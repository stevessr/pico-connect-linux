use std::os::fd::AsRawFd;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::hdr_test::{hdr_test_frame_p010, hdr_test_gst_args, hdr_test_metadata, hdr_test_mode, insert_hevc_cll_sei};
use super::screencopy::{OutputTransform, rotation_of};
use super::{
    FramePacing, STREAM_STALL_TIMEOUT, emit_desktop_au,
    native_nvenc_device, native_transform, strip_leading_aud,
};
use crate::desktop::virtual_display::{PipeWireCrop, PipeWireSource, VirtualDisplayManager};
use crate::media::dynamic_packet::VideoPacketFormat;
use crate::media::encoder::{
    EncoderBackend, EncoderPipe, VideoEncoderConfig, build_ffmpeg_encoder_args, effective_backend,
    spawn_stderr_drain,
};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;

/// Make a capture child die with the server: a leftover `gst-launch-1.0` keeps the ScreenCast
/// stream busy (the next one fails with "target not found").
pub(crate) fn die_with_parent(cmd: &mut Command) {
    // SAFETY: only an async-signal-safe syscall runs between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Called only after fork. dup2(fd, fd) is a no-op, including FD_CLOEXEC.
pub(super) unsafe fn inherit_portal_fd(fd: i32) -> std::io::Result<()> {
    let rc = if fd == 3 {
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }
    } else {
        unsafe { libc::dup2(fd, 3) }
    };
    if rc < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

/// Whether GStreamer can actually create `name`. `gst-inspect-1.0 --exists` only reads the
/// registry: nvcodec registers `cudaconvertscale` without NVRTC, and the element then fails to
/// load in the pipeline ("link has no sink"). A full inspect loads the plugin. Cached per name.
pub(crate) fn gst_element_available(name: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(&known) = cache.lock().unwrap().get(name) {
        return known;
    }
    let ok = std::process::Command::new("gst-inspect-1.0")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        debug!(element = name, "GStreamer element unavailable");
    }
    cache.lock().unwrap().insert(name.to_string(), ok);
    ok
}

/// Some GStreamer releases call these `zero-reorder-delay` / `b-frames` (Ubuntu 24.04), others
/// keep the older names (1.28 on NixOS). An unknown property makes the whole pipeline fail.
pub(crate) fn nvenc_low_latency_props(element: &str) -> [&'static str; 2] {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, [&'static str; 2]>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(&known) = cache.lock().unwrap().get(element) {
        return known;
    }
    let inspect = std::process::Command::new("gst-inspect-1.0")
        .arg(element)
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let has = |prop: &str| {
        inspect.lines().any(|l| {
            l.trim_start()
                .strip_prefix(prop)
                .is_some_and(|rest| rest.trim_start().starts_with(':'))
        })
    };
    let props = [
        if has("zero-reorder-delay") && !has("zerolatency") {
            "zero-reorder-delay=true"
        } else {
            "zerolatency=true"
        },
        if has("b-frames") && !has("bframes") {
            "b-frames=0"
        } else {
            "bframes=0"
        },
    ];
    cache.lock().unwrap().insert(element.to_string(), props);
    props
}

pub fn missing_pipewire_target(line: &str) -> bool {
    line.contains("GstPipeWireSrc") && line.contains("defined target not found")
}

/// The NVENC element for desktop streams and how its output is finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvencEncoder {
    pub element: &'static str,
    /// Parser that re-inserts VPS/SPS/PPS before every keyframe (`nvautogpu*enc` has no
    /// `repeat-sequence-header`); `None` for the older elements, which repeat headers themselves.
    pub parser: Option<&'static str>,
    pub out_caps: &'static str,
}

/// Pick the NVENC encoder for `codec`. Prefers `nvautogpuh26xenc`: it takes GL memory without
/// stalling, while `nvh26xenc` held the GL frames long enough to starve the compositor of
/// buffers (a 240 Hz desktop arrived at ~48 uneven fps; see `examples/capture_probe.rs`).
pub fn nvenc_encoder(codec: VideoCodecType) -> Option<NvencEncoder> {
    let (auto, legacy, parser, out_caps) = match codec {
        VideoCodecType::KH265 => (
            "nvautogpuh265enc",
            "nvh265enc",
            "h265parse",
            "video/x-h265,stream-format=byte-stream,alignment=au",
        ),
        VideoCodecType::KH264 => (
            "nvautogpuh264enc",
            "nvh264enc",
            "h264parse",
            "video/x-h264,stream-format=byte-stream,alignment=au",
        ),
        _ => return None,
    };
    if gst_element_available(auto) && gst_element_available(parser) {
        Some(NvencEncoder {
            element: auto,
            parser: Some(parser),
            out_caps,
        })
    } else if gst_element_available(legacy) {
        Some(NvencEncoder {
            element: legacy,
            parser: None,
            out_caps,
        })
    } else {
        None
    }
}

/// How frames reach NVENC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvencInput {
    /// Compositor DMA-BUF imported as GL textures, converted and scaled on the GPU.
    ZeroCopy,
    /// System-memory frames uploaded to CUDA and scaled there (needs NVRTC).
    CudaScale,
    /// System-memory frames scaled on the CPU, then uploaded to CUDA.
    CpuScale,
}

impl NvencInput {
    pub fn describe(self) -> &'static str {
        match self {
            NvencInput::ZeroCopy => "DMA-BUF -> GL -> NVENC (zero-copy)",
            NvencInput::CudaScale => "system memory -> CUDA scale -> NVENC",
            NvencInput::CpuScale => "system memory -> CPU scale -> CUDA -> NVENC",
        }
    }
}

/// Everything that shapes the `gst-launch-1.0` NVENC desktop pipeline.
#[derive(Debug, Clone)]
pub struct NvencPipeline {
    pub node_id: u32,
    /// The ScreenCast portal's PipeWire remote is passed as fd 3.
    pub portal_fd: bool,
    pub input: NvencInput,
    pub crop: Option<PipeWireCrop>,
    /// Encoded size (exactly what the headset was told).
    pub width: u32,
    pub height: u32,
    /// Most frames per second to take from the compositor (the rate the headset asked for).
    pub max_fps: u32,
    pub bitrate_kbps: u32,
    pub encoder: NvencEncoder,
}

/// Desktop rate-control budget: one frame, or two with the compatibility switch.
/// This is a virtual rate-control buffer, not a physical frame queue.
pub(super) fn vbv_kbps(rate_kbps: u32, fps: u32) -> u32 {
    let frames = if crate::transport::tcp::desktop_low_buffer() { 1 } else { 2 };
    (rate_kbps.saturating_mul(frames) / fps.max(1)).max(100)
}

/// Frames between encoder IDRs in the streaming pipelines.
///
/// An IDR is an order of magnitude larger than a P-frame (measured on a 1200x1920 desktop:
/// ~200 KB vs <1 KB), so on a rate-limited link one keyframe alone occupies ~80 ms of the
/// available bandwidth. Sending them every `fps / 2` therefore produced a visible burst of
/// late frames twice a second — the exact "stutter forwards and backwards" symptom. A full
/// second is the compromise: it still bounds how long a dropped frame can freeze the picture,
/// without turning the stream into a periodic burst.
pub(crate) fn keyframe_interval(fps: u32) -> u32 {
    fps.max(30)
}

// The normal GStreamer fast path negotiates NV12, not P010/Main10.
// Keep 10-bit jobs on the explicit pixel-format/profile encoder path.
pub(super) fn supports_gst_nvenc(cfg: &VideoEncoderConfig, backend: EncoderBackend, gdp: bool) -> bool {
    gdp && cfg.device.is_none() && backend == EncoderBackend::Nvenc && !cfg.bit_depth_10
}

/// `gst-launch-1.0` arguments for an NVENC desktop stream writing Annex-B access units to stdout.
pub fn nvenc_gst_args(p: &NvencPipeline) -> Vec<String> {
    let mut a: Vec<String> = vec!["-q".into(), "pipewiresrc".into()];
    if p.portal_fd {
        a.push("fd=3".into());
    }
    a.extend([
        format!("path={}", p.node_id),
        // Never let WirePlumber link a different source (e.g. a USB capture card / webcam) when
        // the target node is gone: a stale portal node id must fail, not stream the wrong video.
        "stream-properties=props,node.dont-fallback=(boolean)true,node.dont-reconnect=(boolean)true"
            .into(),
        "do-timestamp=true".into(),
        // `max-buffers` caps the PipeWire buffer range negotiated with the ScreenCast
        // source. KWin advertises SPA_PARAM_BUFFERS_buffers as 3 (range 2..4); PipeWire 1.6
        // rejects a consumer range whose maximum is below that minimum with EINVAL
        // ("error alloc buffers: Invalid argument"), so `max-buffers=1` breaks KDE capture.
        // Ask for the smallest count KWin accepts; the leaky queue below, not the PipeWire
        // buffer pool, is what bounds frame latency.
        "max-buffers=2".into(),
    ]);
    let fps = p.max_fps.clamp(15, crate::refresh_rate::MAX_DESKTOP_FPS);
    let size =
        |feature: &str| format!("video/x-raw{feature},width={},height={}", p.width, p.height);
    let mut tail: Vec<String> = Vec::new();
    match p.input {
        NvencInput::ZeroCopy => {
            // The compositor paces frames at `max-framerate` (as Sunshine negotiates), evenly
            // instead of every vblank of a high-refresh desktop.
            a.extend([
                "!".into(),
                format!("video/x-raw(memory:DMABuf),max-framerate={fps}/1"),
            ]);
            tail.extend([
                "glupload".into(),
                "!".into(),
                "glcolorconvert".into(),
                "!".into(),
                "glcolorscale".into(),
                "!".into(),
                // NV12 (NVENC's native input, 3/8 of BGRA) is rendered into the pipeline's own
                // texture, so the compositor's buffer is released right here.
                "glcolorconvert".into(),
                "!".into(),
                format!("{},format=NV12", size("(memory:GLMemory)")),
            ]);
        }
        NvencInput::CudaScale | NvencInput::CpuScale => {
            // Cap capture before any CPU crop/scale or CUDA upload as well.
            a.extend(["!".into(), format!("video/x-raw,max-framerate={fps}/1")]);
            if let Some(c) = p.crop.filter(|c| !c.is_empty()) {
                tail.extend([
                    "videocrop".into(),
                    format!("left={}", c.left),
                    format!("top={}", c.top),
                    format!("right={}", c.right),
                    format!("bottom={}", c.bottom),
                    "!".into(),
                ]);
            }
            if p.input == NvencInput::CudaScale {
                tail.extend([
                    "cudaupload".into(),
                    "!".into(),
                    "cudaconvertscale".into(),
                    "!".into(),
                    size("(memory:CUDAMemory)"),
                ]);
            } else {
                tail.extend([
                    "videoscale".into(),
                    "!".into(),
                    size(""),
                    "!".into(),
                    "cudaupload".into(),
                ]);
            }
        }
    }
    a.extend([
        "!".into(),
        "queue".into(),
        "max-size-buffers=1".into(),
        // Only the buffer count may bound this queue. GStreamer's defaults additionally cap
        // it by time (1 s) and bytes (10 MB), which a 4K frame hits immediately; a queue
        // bounded by size counts effectively stops being leaky and buffers frames instead.
        "max-size-time=0".into(),
        "max-size-bytes=0".into(),
        "leaky=downstream".into(),
        "!".into(),
    ]);
    a.extend(tail);
    a.extend([
        "!".into(),
        p.encoder.element.into(),
        "preset=p1".into(),
        if crate::transport::tcp::desktop_low_buffer() {
            "tune=ultra-low-latency".into()
        } else {
            "tune=low-latency".into()
        },
        "rc-lookahead=0".into(),
        format!("vbv-buffer-size={}", vbv_kbps(p.bitrate_kbps.clamp(4_000, crate::session::MAX_DESKTOP_BITRATE_KBPS), fps)),
        "zerolatency=true".into(),
        "rc-mode=cbr".into(),
        format!("bitrate={}", p.bitrate_kbps.clamp(4_000, crate::session::MAX_DESKTOP_BITRATE_KBPS)),
        // A finite GOP is the decoder's only recovery point: the transport legitimately drops
        // frames (stale purges, gating, channel switches) and NVENC never recovers from that
        // with `gop-size=-1` (infinite = no further IDR ever), so the picture can freeze for
        // the rest of the stream. Half a second keeps recovery within a couple of frames.
        format!("gop-size={}", keyframe_interval(fps)),
        "bframes=0".into(),
        "aud=false".into(),
        // Adaptive I-frames need lookahead, which queues frames before encoding (latency).
        "i-adapt=false".into(),
    ]);
    match p.encoder.parser {
        Some(parser) => a.extend(["!".into(), parser.into(), "config-interval=-1".into()]),
        None => {
            // gst-launch accepts element properties directly, not wf-recorder's -p flags.
            // GOP, i-adapt and AUD were already set above.
            a.push("repeat-sequence-header=true".into());
        }
    }
    a.extend([
        "!".into(),
        p.encoder.out_caps.into(),
        "!".into(),
        "fdsink".into(),
        "fd=1".into(),
        "sync=false".into(),
        "async=false".into(),
    ]);
    a
}

#[allow(dead_code)]
pub(crate) fn vaapi_gst_args(
    node_id: u32,
    portal_fd: bool,
    width: u32,
    height: u32,
    max_fps: u32,
    bitrate_kbps: u32,
    codec: VideoCodecType,
    low_power: bool,
) -> Option<Vec<String>> {
    let fps = max_fps.max(1);
    let (enc, parser, out_caps) = match codec {
        VideoCodecType::KH264 => (
            if low_power { "vah264lpenc" } else { "vah264enc" },
            "h264parse",
            "video/x-h264,stream-format=byte-stream,alignment=au",
        ),
        VideoCodecType::KH265 => (
            if low_power { "vah265lpenc" } else { "vah265enc" },
            "h265parse",
            "video/x-h265,stream-format=byte-stream,alignment=au",
        ),
        _ => return None,
    };
    let mut a = vec!["-q".into(), "pipewiresrc".into()];
    if portal_fd {
        a.push("fd=3".into());
    }
    a.extend([
        format!("path={node_id}"),
        "stream-properties=props,node.dont-fallback=(boolean)true,node.dont-reconnect=(boolean)true".into(),
        "do-timestamp=true".into(),
        format!("keepalive-time={}", (1000 / fps).max(1)),
        "max-buffers=2".into(),
        "!".into(),
        format!("video/x-raw(memory:DMABuf),max-framerate={fps}/1"),
        "!".into(),
        "queue".into(),
        "max-size-buffers=1".into(),
        "max-size-time=0".into(),
        "max-size-bytes=0".into(),
        "leaky=downstream".into(),
        "!".into(),
        "vapostproc".into(),
        "!".into(),
        format!("video/x-raw(memory:VAMemory),format=NV12,width={width},height={height}"),
        "!".into(),
        enc.into(),
        "rate-control=cbr".into(),
        format!("bitrate={}", bitrate_kbps.clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS)),
        format!("key-int-max={}", keyframe_interval(fps)),
        "b-frames=0".into(),
        "!".into(),
        parser.into(),
        "config-interval=-1".into(),
        "!".into(),
        out_caps.into(),
        "!".into(),
        "gdppay".into(),
        "!".into(),
        "fdsink".into(),
        "fd=1".into(),
        "sync=false".into(),
        "async=false".into(),
    ]);
    Some(a)
}

#[derive(Default)]
pub(crate) struct GdpFrames {
    pending: BytesMut,
}

impl GdpFrames {
    pub(crate) fn push(&mut self, data: &[u8]) -> std::io::Result<Vec<Bytes>> {
        const HEADER_LEN: usize = 62;
        const BUFFER_TYPE: u16 = 1;
        const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

        self.pending.extend_from_slice(data);
        let mut frames = Vec::new();
        while self.pending.len() >= HEADER_LEN {
            let kind = u16::from_be_bytes(self.pending[4..6].try_into().unwrap());
            let size = u32::from_be_bytes(self.pending[6..10].try_into().unwrap()) as usize;
            if self.pending[..2] != [1, 0] || size > MAX_PAYLOAD {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid GStreamer Data Protocol header",
                ));
            }
            if self.pending.len() < HEADER_LEN + size {
                break;
            }
            self.pending.advance(HEADER_LEN);
            if kind == BUFFER_TYPE && size != 0 {
                frames.push(self.pending.split_to(size).freeze());
            } else {
                self.pending.advance(size);
            }
        }
        Ok(frames)
    }
}

/// Low-latency Wayland ScreenCast PipeWire capture & encode pipeline.
/// - On NVIDIA GPUs with GStreamer `nvcodec`, one `gst-launch-1.0` process encodes with NVENC.
///   Preferred: the compositor's DMA-BUF frames are imported as GL textures (`glupload`), converted
///   and scaled on the GPU and handed to NVENC as GL memory, so pixels never leave video memory.
///   If that produces no frames (no DMA-BUF from the compositor, no EGL import), it falls back to
///   system-memory frames uploaded with `cudaupload` (scaled by `cudaconvertscale` when NVRTC is
///   available, else `videoscale`).
///   Either way the encoded size is exactly the size announced to the headset.
/// - On AMD/Intel/Software or AV1, falls back to kernel-piped `gst-launch-1.0 -> ffmpeg`.
///
/// Opens a fresh exclusive `OpenPipeWireRemote` FD per launch so multi-display and IDR restarts
/// never share or corrupt a PipeWire Unix socket.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_gstreamer_pipewire_capture(
    display_id: String,
    vdisp_mgr: VirtualDisplayManager,
    // Physical output being captured, if this stream maps one (used for its transform).
    physical_output: Option<String>,
    video_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    cfg: VideoEncoderConfig,
    pad_right: u32,
    sender: PeerSender,
    start_index: u32,
    keyframe_rx: &mut mpsc::Receiver<()>,
    stop_rx: &mut watch::Receiver<bool>,
    fallback_screencopy: bool,
) -> bool {
    let mut backend = effective_backend(cfg.backend);
    let mut frame_index = start_index;
    let mut last_kf_restart = Instant::now() - Duration::from_secs(5);
    let measuring = sender.benchmark_origin.is_some();
    let mut skip_portal_fd = false;
    let mut portal_reopens: u32 = 0;
    let wayfire_monitor = vdisp_mgr.uses_wayfire_monitor(&display_id).await;
    let mut reconnect = Reconnect::new();
    let mut import_dmabuf = false;
    let has_gdp = backend == EncoderBackend::Nvenc && gst_element_available("gdppay");
    let mut direct_gst_nvenc = if supports_gst_nvenc(&cfg, backend, has_gdp) {
        nvenc_encoder(cfg.codec)
    } else {
        None
    };
    // GPU-resident DMA-BUF -> GL -> NVENC; turned off for this stream if it yields no frames.
    let mut nv_zero_copy = direct_gst_nvenc.is_some();
    let cuda_scale = direct_gst_nvenc.is_some() && gst_element_available("cudaconvertscale");
    // The headset was told this size; the encoder always outputs exactly it.
    let (out_w, out_h) = (cfg.width.max(2) & !1, cfg.height.max(2) & !1);
    let mut hdr_test_frame: Option<std::path::PathBuf> = None;
    #[cfg(native_desktop)]
    let pw_transform = physical_output
        .as_ref()
        .and_then(|name| native_transform(&crate::desktop::backend::primary().output_transform(name)?))
        .unwrap_or(0);
    #[cfg(native_desktop)]
    let try_native = native_nvenc_device(cfg.device.as_deref())
        && std::env::var_os("PICO_NATIVE_DESKTOP").is_none_or(|v| v != "0")
        && backend == EncoderBackend::Nvenc
        && (!cfg.bit_depth_10 || (cfg!(desktop_color_shader) && cfg.codec == VideoCodecType::KH265))
        && (package_type.legacy_dynamic || !hdr_test_mode())
        && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1);
    #[cfg(native_desktop)]
    let mut native_attempts = if try_native {
        if cfg.nvenc_vulkan_fallback && std::env::var_os("PICO_NATIVE_DMABUF").is_none_or(|v| v != "0") { 2 } else { 1 }
    } else { 0 };
    #[cfg(any(native_vpl, native_qsv, native_vaapi, native_vulkan_video))]
    let mut tried_non_nvenc_native = false;
    let mut tried_vaapi_gst = false;

    'pipeline_loop: while !*stop_rx.borrow() && stop_rx.has_changed().is_ok() {
        let pw = match vdisp_mgr.open_pipewire_source(&display_id).await {
            Some(src) => src,
            None if measuring || wayfire_monitor => return false,
            None => match std::env::var("PICO_PW_NODE")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
            {
                Some(node_id) => PipeWireSource {
                    physical_generation: None,
                    portal_fd_required: false,
                    node_id,
                    pw_fd: None,
                    crop: None,
                    capture_size: None,
                },
                None => {
                    warn!(display = %display_id, "{}", crate::i18n::tr("PipeWire source unavailable on pipeline launch", "启动管线时 PipeWire 采集源不可用"));
                    return fallback_screencopy && frame_index == start_index;
                }
            },
        };

        #[cfg(native_desktop)]
        if native_attempts > 0 && pw.crop.is_none_or(|c| c.is_empty()) {
            let dma = native_attempts == 2;
            native_attempts -= 1;
            info!(display = %display_id, dma, pad_right, transform = pw_transform, "{}", crate::i18n::tr("trying native PipeWire / NVENC desktop", "正在尝试原生 PipeWire / NVENC 桌面串流"));
            frame_index = crate::desktop::native_desktop::run_source(
                crate::desktop::native_desktop::Source::PipeWire(pw),
                cfg.clone(),
                sender.clone(),
                video_channel.clone(),
                package_type,
                stop_rx,
                keyframe_rx,
                frame_index,
                dma,
                pad_right,
                pw_transform,
            ).await;
            if *stop_rx.borrow() { return false; }
            // Native consumed its exclusive remote; reopen a fresh portal connection.
            continue;
        }
        #[cfg(any(native_vpl, native_qsv, native_vaapi, native_vulkan_video))]
        if !tried_non_nvenc_native
            && pw.crop.is_none_or(|c| c.is_empty())
            && std::env::var_os("PICO_NATIVE_DMABUF").is_none_or(|v| v != "0")
            && matches!(cfg.backend, EncoderBackend::Vpl | EncoderBackend::Qsv | EncoderBackend::Vaapi | EncoderBackend::Vulkan)
        {
            tried_non_nvenc_native = true;
            let rotation = physical_output
                .as_ref()
                .and_then(|name| native_transform(&crate::desktop::backend::primary().output_transform(name)?))
                .unwrap_or(0);
            if rotation < 4 {
                let b = cfg.backend;
                let config = cfg.clone();
                let ch = video_channel.clone();
                let stop = stop_rx.clone();
                let s = sender.for_desktop_encoder(b, cfg.device.as_deref());
                let (rx_tx, rx_rx) = tokio::sync::oneshot::channel();
                let mut rx_moved = std::mem::replace(keyframe_rx, tokio::sync::mpsc::channel(1).1);
                let mut next = frame_index;
                let joined = tokio::task::spawn_blocking(move || {
                    let res = match b {
                        #[cfg(native_vpl)]
                        EncoderBackend::Vpl => crate::desktop::native_vpl::run_pipewire(pw, &config, pad_right, rotation, s, ch, package_type, &stop, &mut rx_moved, &mut next),
                        #[cfg(native_qsv)]
                        EncoderBackend::Qsv => crate::desktop::native_qsv::run_pipewire(pw, &config, pad_right, rotation, s, ch, package_type, &stop, &mut rx_moved, &mut next),
                        #[cfg(native_vaapi)]
                        EncoderBackend::Vaapi => crate::desktop::native_vaapi::run_pipewire(pw, &config, pad_right, rotation, s, ch, package_type, &stop, &mut rx_moved, &mut next),
                        #[cfg(native_vulkan_video)]
                        EncoderBackend::Vulkan => crate::desktop::native_vulkan_video::run_pipewire(pw, &config, pad_right, rotation, s, ch, package_type, &stop, &mut rx_moved, &mut next),
                        _ => Err(anyhow::anyhow!("native PipeWire backend unavailable")),
                    };
                    let _ = rx_tx.send(rx_moved);
                    (res, next)
                }).await;
                if let Ok(rx_back) = rx_rx.await {
                    *keyframe_rx = rx_back;
                }
                if let Ok((res, next_idx)) = joined {
                    frame_index = next_idx;
                    if *stop_rx.borrow() { return false; }
                    if res.is_ok() { return false; }
                    warn!(display = %display_id, backend = ?b, err = %res.unwrap_err(), "native PipeWire DMA-BUF encoder failed; falling back");
                }
                continue;
            }
        }
        let use_fd = pw.pw_fd.is_some() && (!skip_portal_fd || pw.portal_fd_required);
        let path_arg = format!("path={}", pw.node_id);
        // Never let WirePlumber link a different source (e.g. a USB capture card / webcam) when
        // the target node is gone: a stale portal node id must fail, not stream the wrong video.
        let no_fallback_arg =
            "stream-properties=props,node.dont-fallback=(boolean)true,node.dont-reconnect=(boolean)true"
                .to_string();

        // ---- FAST PATH: Single-process GStreamer PipeWire -> CUDA -> NVENC (zero CPU convert/scale!) ----
        if let Some(encoder) = direct_gst_nvenc {
            let active_sender = sender.for_desktop_encoder(EncoderBackend::Nvenc, cfg.device.as_deref());
            // videocrop works on system memory only, so cropped streams skip the GL path.
            let crop = pw.crop.filter(|c| !c.is_empty());
            let zero_copy = nv_zero_copy && crop.is_none();
            let input = if zero_copy {
                NvencInput::ZeroCopy
            } else if cuda_scale {
                NvencInput::CudaScale
            } else {
                NvencInput::CpuScale
            };
            // The 10.6.7 descriptor has no 10-bit codec field. Never send the
            // synthetic Main10 test chart to a legacy-profile peer.
            let hdr_test = !package_type.legacy_dynamic && hdr_test_mode() && cfg.codec == VideoCodecType::KH265;
            if hdr_test && hdr_test_frame.is_none() {
                let path =
                    std::env::temp_dir().join(format!("pico-hdr-test-{}.p010", std::process::id()));
                let frame = hdr_test_frame_p010(out_w, out_h);
                match std::fs::write(&path, frame) {
                    Ok(()) => hdr_test_frame = Some(path),
                    Err(e) => warn!("{}", crate::tr_fmt!("HDR test chart not written: {e}", "HDR 测试图写入失败：{e}")),
                }
            }
            let hdr_meta = if hdr_test && hdr_test_frame.is_some() {
                hdr_test_metadata()
            } else {
                None
            };
            let mut gst_args = if let (true, Some(frame)) = (hdr_test, hdr_test_frame.as_ref()) {
                warn!(display = %display_id, metadata = ?hdr_meta, "{}", crate::i18n::tr("HDR test mode: streaming a PQ / BT.2020 test chart instead of the desktop", "HDR 测试模式：正在串流 PQ / BT.2020 测试图而非桌面"));
                hdr_test_gst_args(
                    &frame.to_string_lossy(),
                    out_w,
                    out_h,
                    cfg.fps,
                    cfg.bitrate_kbps,
                    hdr_meta,
                )
            } else {
                nvenc_gst_args(&NvencPipeline {
                    node_id: pw.node_id,
                    portal_fd: use_fd,
                    input,
                    crop,
                    width: out_w,
                    height: out_h,
                    max_fps: cfg.fps,
                    bitrate_kbps: cfg.bitrate_kbps,
                    encoder,
                })
            };
            // Direct capture deliberately has no keepalive: an isolated edit
            // must be delimited by GDP, not by waiting for another picture.
            insert_gdp_framing(&mut gst_args);
            let bitrate_kbps = cfg.bitrate_kbps.clamp(4_000, crate::session::MAX_DESKTOP_BITRATE_KBPS);

            // Our helper instead of gst-launch-1.0: it takes keyframe requests on stdin.
            let mut gst_cmd = crate::desktop::gst_pipeline::command(&gst_args);
            gst_cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            die_with_parent(&mut gst_cmd);
            if use_fd && let Some(ref owned_fd) = pw.pw_fd {
                let raw_fd = owned_fd.as_raw_fd();
                unsafe {
                    gst_cmd.pre_exec(move || inherit_portal_fd(raw_fd));
                }
            }

            info!(
                display = %display_id,
                channel = video_channel.load(Ordering::Relaxed),
                pw_node = pw.node_id,
                use_portal_fd = use_fd,
                encoder = encoder.element,
                capture_size = ?pw.capture_size,
                encoded_size = %format!("{out_w}x{out_h}"),
                path = input.describe(),
                framed_output = true,
                max_fps = cfg.fps,
                bitrate_kbps,
                "{}",
                crate::i18n::tr("starting NVENC desktop stream", "正在启动 NVENC 桌面视频流")
            );

            let mut gst_child = match gst_cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("gst-launch-1.0 spawn failed; falling back to FFmpeg", "gst-launch-1.0 启动失败；回退到 FFmpeg"));
                    if fallback_screencopy && frame_index == start_index {
                        return true;
                    }
                    direct_gst_nvenc = None;
                    continue;
                }
            };
            drop(pw.pw_fd);

            let mut stdout = gst_child.stdout.take().unwrap();
            let mut control = gst_child.stdin.take();
            if let Some(stderr) = gst_child.stderr.take() {
                spawn_stderr_drain(stderr, "pipewire-nvenc-gst");
            }

            let mut framing_failed = false;
            let mut gdp = GdpFrames::default();
            let mut buf = vec![0u8; 64 * 1024];
            let mut frames_this_run: u64 = 0;
            let mut frames_sent: u64 = 0;
            let mut last_sent_ch: u8 = 0;
            let mut awaiting_initial_idr = true;
            let mut restart_for_keyframe = false;
            let mut pacing = FramePacing::default();
            let startup_timeout = tokio::time::sleep(STREAM_STALL_TIMEOUT);
            tokio::pin!(startup_timeout);

            loop {
                tokio::select! {
                    _ = &mut startup_timeout, if frames_this_run == 0 => {
                        framing_failed = true;
                        warn!(display = %display_id, "{}", crate::i18n::tr("GPU PipeWire startup stalled; trying fallback", "GPU PipeWire 启动超时；正在尝试备用路径"));
                        break;
                    }
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            info!(
                                display = %display_id,
                                channel = video_channel.load(Ordering::Relaxed),
                                frames = frames_this_run,
                                "{}",
                                crate::i18n::tr("stopping GPU PipeWire desktop video stream", "正在停止 GPU PipeWire 桌面视频流")
                            );
                            let _ = gst_child.kill().await;
                            break 'pipeline_loop;
                        }
                    }
                    Some(()) = keyframe_rx.recv() => {
                        // A newly started encoder already begins with a keyframe. Initial
                        // channel negotiation can arrive while the portal is still starting.
                        if frames_this_run != 0 && last_kf_restart.elapsed() >= Duration::from_millis(250) {
                            last_kf_restart = Instant::now();
                            let asked = match control.as_mut() {
                                Some(c) => matches!(tokio::time::timeout(Duration::from_millis(100), c.write_all(b"k")).await, Ok(Ok(()))),
                                None => false,
                            };
                            if asked {
                                info!(display = %display_id, "keyframe requested -> forcing an IDR");
                            } else {
                                warn!(display = %display_id, "keyframe requested; encoder control closed -> restarting GPU PipeWire encoder");
                                restart_for_keyframe = true;
                                break;
                            }
                        }
                    }
                    res = stdout.read(&mut buf) => {
                        match res {
                            Ok(0) => {
                                warn!(display = %display_id, encoder = encoder.element, frames = frames_this_run, use_portal_fd = use_fd, "{}", crate::i18n::tr("GPU PipeWire stream EOF", "GPU PipeWire 流已结束 (EOF)"));
                                break;
                            }
                            Ok(n) => {
                                let frames = match gdp.push(&buf[..n]) {
                                    Ok(frames) => frames,
                                    Err(e) => {
                                        warn!(display = %display_id, "GPU PipeWire frame reader: {e}");
                                        framing_failed = true;
                                        break;
                                    }
                                };
                                for au in frames {
                                    let au = strip_leading_aud(cfg.codec, au);
                                    let au = match hdr_meta {
                                        Some(m) => insert_hevc_cll_sei(au, m.max_cll, m.max_fall),
                                        None => au,
                                    };
                                    let bytes = au.len();
                                    emit_desktop_au(
                                        au,
                                        cfg.codec,
                                        cfg.fps,
                                        package_type,
                                        &mut frame_index,
                                        &mut frames_this_run,
                                        &mut frames_sent,
                                        &video_channel,
                                        &active_sender,
                                        &mut last_sent_ch,
                                        &mut awaiting_initial_idr,
                                        &display_id,
                                        Some(crate::i18n::tr("first GPU PipeWire desktop video frame transmitted to HMD", "已向头显发送首帧 GPU PipeWire 桌面视频帧")),
                                    );
                                    pacing.frame(bytes, &display_id);
                                }
                            }
                            Err(e) => {
                                warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("GPU PipeWire read error", "GPU PipeWire 读取错误"));
                                break;
                            }
                        }
                    }
                }
            }

            let _ = gst_child.kill().await;
            if *stop_rx.borrow() || stop_rx.has_changed().is_err() { return false; }
            if restart_for_keyframe {
                continue;
            }
            if frames_this_run == 0
                && wayfire_monitor
                && portal_reopens == 0
                && !measuring
                && !*stop_rx.borrow()
            {
                portal_reopens += 1;
                vdisp_mgr.invalidate_wayfire_capture(&display_id, pw.node_id).await;
                continue;
            }
            if framing_failed || frames_this_run == 0 {
                if zero_copy && !framing_failed {
                    // A DMA import failure can still use GDP with CPU input.
                    nv_zero_copy = false;
                    continue;
                }
                // Re-open the exclusive portal and switch permanently to the
                // paced NV12 + length-framed FFmpeg path for this stream.
                warn!(display = %display_id, "GPU PipeWire framing unavailable; using PipeWire -> FFmpeg");
                direct_gst_nvenc = None;
                skip_portal_fd = false;
                continue;
            }
            if reconnect.should_retry(stop_rx, &display_id).await {
                continue;
            }
            break;
        }

        // ---- FAST PATH 2: Single-process GStreamer PipeWire DMA-BUF -> vapostproc -> va*enc -> gdppay ----
        let vaapi_gst_el = if !tried_vaapi_gst
            && backend == EncoderBackend::Vaapi
            && direct_gst_nvenc.is_none()
            && pw.crop.is_none_or(|c| c.is_empty())
            && !cfg.bit_depth_10
            && gst_element_available("vapostproc")
            && gst_element_available("gdppay")
        {
            match cfg.codec {
                VideoCodecType::KH264 if gst_element_available("vah264lpenc") => Some(true),
                VideoCodecType::KH264 if gst_element_available("vah264enc") => Some(false),
                VideoCodecType::KH265 if gst_element_available("vah265lpenc") => Some(true),
                VideoCodecType::KH265 if gst_element_available("vah265enc") => Some(false),
                _ => None,
            }
        } else {
            None
        };
        if let Some(lp) = vaapi_gst_el
            && let Some(va_args) = vaapi_gst_args(
                pw.node_id, use_fd, out_w, out_h, cfg.fps, cfg.bitrate_kbps, cfg.codec, lp,
            )
        {
            tried_vaapi_gst = true;
            let active_sender = sender.for_desktop_encoder(EncoderBackend::Vaapi, cfg.device.as_deref());
            let mut gst_cmd = crate::desktop::gst_pipeline::command(&va_args);
            gst_cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
            die_with_parent(&mut gst_cmd);
            if use_fd && let Some(ref owned_fd) = pw.pw_fd {
                let raw_fd = owned_fd.as_raw_fd();
                unsafe { gst_cmd.pre_exec(move || inherit_portal_fd(raw_fd)); }
            }
            if let Ok(mut gst_child) = gst_cmd.spawn() {
                drop(pw.pw_fd);
                let mut stdout = gst_child.stdout.take().unwrap();
                let mut control = gst_child.stdin.take();
                if let Some(stderr) = gst_child.stderr.take() {
                    spawn_stderr_drain(stderr, "pipewire-vaapi-gst");
                }
                let mut gdp = GdpFrames::default();
                let mut buf = vec![0u8; 64 * 1024];
                let mut frames_this_run: u64 = 0;
                let mut frames_sent: u64 = 0;
                let mut last_sent_ch: u8 = 0;
                let mut awaiting_initial_idr = true;
                let startup_timeout = tokio::time::sleep(STREAM_STALL_TIMEOUT);
                tokio::pin!(startup_timeout);
                loop {
                    tokio::select! {
                        _ = &mut startup_timeout, if frames_this_run == 0 => break,
                        res = stop_rx.changed() => {
                            if res.is_err() || *stop_rx.borrow() {
                                let _ = gst_child.kill().await;
                                break 'pipeline_loop;
                            }
                        }
                        Some(()) = keyframe_rx.recv() => {
                            if let Some(c) = control.as_mut() {
                                let _ = c.write_all(b"k").await;
                            }
                        }
                        res = stdout.read(&mut buf) => {
                            match res {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let Ok(frames) = gdp.push(&buf[..n]) else { break; };
                                    for au in frames {
                                        let au = strip_leading_aud(cfg.codec, au);
                                        emit_desktop_au(
                                            au, cfg.codec, cfg.fps, package_type,
                                            &mut frame_index, &mut frames_this_run, &mut frames_sent,
                                            &video_channel, &active_sender, &mut last_sent_ch,
                                            &mut awaiting_initial_idr, &display_id,
                                            Some("first GStreamer VA-API DMA-BUF desktop frame sent"),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                let _ = gst_child.kill().await;
                if *stop_rx.borrow() || stop_rx.has_changed().is_err() { return false; }
                if frames_this_run > 0 && reconnect.should_retry(stop_rx, &display_id).await {
                    tried_vaapi_gst = false;
                    continue;
                }
            } else {
                drop(pw.pw_fd);
            }
            continue;
        }

        // ---- FALLBACK PATH: PipeWire (GStreamer) -> FFmpeg (VA-API / Software / AV1) ----
        // Exactly the size the headset was told (see `align_stream_size`).
        let enc_w = cfg.width.max(320) & !1;
        let enc_h = cfg.height.max(240) & !1;
        let (src_w, src_h) = pw.capture_size.unwrap_or((enc_w, enc_h));
        let rotation = rotation_of(&physical_output);
        let gst_caps = format!("video/x-raw,format=NV12,width={enc_w},height={enc_h}");

        let mut gst_args: Vec<String> = vec!["-q".into(), "pipewiresrc".into()];
        if use_fd {
            gst_args.push("fd=3".into());
        }
        gst_args.extend([
            path_arg,
            no_fallback_arg,
            "do-timestamp=true".into(),
            format!("keepalive-time={}", (1000 / cfg.fps.max(1)).max(1)),
            // Keep the same PipeWire buffer floor as the NVENC pipeline above: KWin needs
            // at least two negotiated buffers (max-buffers=1 fails with EINVAL).
            "max-buffers=2".into(),
            "!".into(),
            pipewire_input_caps(import_dmabuf, cfg.fps),
            "!".into(),
            "queue".into(),
            "max-size-buffers=1".into(),
            "max-size-time=0".into(),
            "max-size-bytes=0".into(),
            "leaky=downstream".into(),
        ]);
        let gl_ready = gst_element_available("glupload")
            && gst_element_available("glcolorconvert")
            && gst_element_available("glcolorscale")
            && gst_element_available("gldownload");
        // When GL scaling is available it imports directly; only a CPU crop
        // or the software scaler needs an intermediate readback.
        if import_dmabuf && (!gl_ready || pw.crop.as_ref().is_some_and(|c| !c.is_empty())) {
            // Some compositors advertise only DMA-BUF. Import their native
            // buffers with GL before the system-memory crop/convert pipeline.
            gst_args.extend(
                [
                    "!",
                    "glupload",
                    "!",
                    "glcolorconvert",
                    "!",
                    "video/x-raw(memory:GLMemory),format=RGBA",
                    "!",
                    "gldownload",
                    "!",
                    "video/x-raw,format=RGBA",
                ]
                .map(String::from),
            );
        }
        if let Some(crop) = pw.crop.filter(|c| !c.is_empty()) {
            gst_args.extend([
                "!".into(),
                "videocrop".into(),
                format!("left={}", crop.left),
                format!("top={}", crop.top),
                format!("right={}", crop.right),
                format!("bottom={}", crop.bottom),
            ]);
        }
        // Rotate and scale on the GPU. The compositor delivers the output in its own physical
        // orientation; a portrait output (niri transform 90/270) would otherwise reach the
        // headset unrotated *and* be downscaled on the CPU, which is what made the stream
        // feel both wrong and slower than the physical panel. `glvideoflip` takes the numeric
        // enum (1 = clockwise, 2 = 180, 3 = counter-clockwise) and only accepts RGBA, hence
        // the RGBA caps around it; NV12 is produced at the very end.
        // Only use the GL chain when the elements really exist: otherwise a missing
        // glcolorscale/glvideoflip would break the whole fallback instead of merely being slow.
        let dir = rotation
            .and_then(OutputTransform::gl_video_direction)
            .filter(|_| gst_element_available("glvideoflip"));
        if !gl_ready {
            gst_args.extend([
                "!".into(),
                "videoconvert".into(),
                "n-threads=4".into(),
                "!".into(),
                "videoscale".into(),
                "n-threads=4".into(),
                "add-borders=false".into(),
                "!".into(),
                gst_caps,
            ]);
        } else {
            gst_args.extend([
                "!".into(),
                "glupload".into(),
                "!".into(),
                "glcolorconvert".into(),
            ]);
            if let Some(dir) = dir {
                // Rotate at the panel's own size: the compositor hands over the output in its
                // physical orientation, so a portrait panel must be turned before the final
                // scale or the geometry gets squashed. `glvideoflip` only takes RGBA.
                gst_args.extend([
                    "!".into(),
                    "glcolorscale".into(),
                    "!".into(),
                    format!(
                        "video/x-raw(memory:GLMemory),format=RGBA,width={src_w},height={src_h}"
                    ),
                    "!".into(),
                    "glvideoflip".into(),
                    format!("video-direction={dir}"),
                ]);
            }
            gst_args.extend([
                "!".into(),
                "glcolorscale".into(),
                "!".into(),
                format!("video/x-raw(memory:GLMemory),format=RGBA,width={enc_w},height={enc_h}"),
                "!".into(),
                "glcolorconvert".into(),
                "!".into(),
                "gldownload".into(),
                "!".into(),
                gst_caps,
            ]);
        }
        gst_args.extend(["!".into(), "fdsink".into(), "fd=1".into(), "sync=false".into()]);

        let mut gst_cmd = Command::new("gst-launch-1.0");
        gst_cmd
            .args(&gst_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        die_with_parent(&mut gst_cmd);
        if use_fd && let Some(ref owned_fd) = pw.pw_fd {
            let raw_fd = owned_fd.as_raw_fd();
            // SAFETY: only async-signal-safe dup2/fcntl operations in the child.
            unsafe {
                gst_cmd.pre_exec(move || inherit_portal_fd(raw_fd));
            }
        }

        let mut gst_child = match gst_cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("gst-launch-1.0 unavailable", "gst-launch-1.0 不可用"));
                return false;
            }
        };
        // Drop parent's copy of the exclusive PipeWire remote fd now that the child inherited fd 3.
        drop(pw.pw_fd);

        if let Some(stderr) = gst_child.stderr.take() {
            spawn_stderr_drain(stderr, "pipewire-gst");
        }
        let gst_stdout_std: Stdio =
            match gst_child.stdout.take().and_then(|s| s.into_owned_fd().ok()) {
                Some(fd) => Stdio::from(fd),
                None => {
                    let _ = gst_child.kill().await;
                    warn!(display = %display_id, "{}", crate::i18n::tr("failed to convert gst-launch stdout to raw fd", "将 gst-launch 标准输出转换为原始 fd 失败"));
                    return false;
                }
            };

        let mut ff_cfg = cfg.clone();
        ff_cfg.width = enc_w;
        ff_cfg.height = enc_h;
        let (enc_name, ff_args, mut splitter) = pipewire_encoder(&ff_cfg, backend);

        info!(
            display = %display_id,
            channel = video_channel.load(Ordering::Relaxed),
            pw_node = pw.node_id,
            use_portal_fd = use_fd,
            encoder = enc_name,
            width = enc_w,
            height = enc_h,
            fps = cfg.fps,
            bitrate_kbps = cfg.bitrate_kbps,
            "{}",
            crate::i18n::tr("starting PipeWire -> FFmpeg desktop video stream", "正在启动 PipeWire -> FFmpeg 桌面视频流")
        );

        let active_sender = sender.for_desktop_encoder(backend, ff_cfg.device.as_deref());
        let mut ff_cmd = ff_cfg.ffmpeg_command();
        ff_cmd
            .args(&ff_args)
            .stdin(gst_stdout_std)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        die_with_parent(&mut ff_cmd);
        let mut ff_child = match ff_cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = gst_child.kill().await;
                if !measuring && backend != EncoderBackend::Software {
                    warn!(display = %display_id, encoder = enc_name, err = %e, "{}", crate::i18n::tr("ffmpeg spawn failed; falling back to software", "ffmpeg 启动失败；回退到软件编码"));
                    backend = EncoderBackend::Software;
                    continue;
                }
                warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("ffmpeg unavailable", "ffmpeg 不可用"));
                return false;
            }
        };

        let mut stdout = ff_child.stdout.take().unwrap();
        if let Some(stderr) = ff_child.stderr.take() {
            spawn_stderr_drain(stderr, "desktop-pw-ffmpeg");
        }

        let mut aus = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut frames_this_run: u64 = 0;
        let mut frames_sent: u64 = 0;
        let mut last_sent_ch: u8 = 0;
        let mut awaiting_initial_idr = true;
        let mut restart_for_keyframe = false;
        let startup_timeout = tokio::time::sleep(STREAM_STALL_TIMEOUT);
        tokio::pin!(startup_timeout);

        loop {
            tokio::select! {
                _ = &mut startup_timeout, if frames_this_run == 0 => {
                    warn!(%display_id, "PipeWire -> FFmpeg startup stalled");
                    break;
                }
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        info!(
                            display = %display_id,
                            channel = video_channel.load(Ordering::Relaxed),
                            frames = frames_this_run,
                            "{}",
                            crate::i18n::tr("stopping PipeWire desktop video stream", "正在停止 PipeWire 桌面视频流")
                        );
                        let _ = ff_child.kill().await;
                        let _ = gst_child.kill().await;
                        break 'pipeline_loop;
                    }
                }
                Some(()) = keyframe_rx.recv() => {
                    if frames_this_run != 0 && last_kf_restart.elapsed() >= Duration::from_millis(250) {
                        last_kf_restart = Instant::now();
                        debug!(display = %display_id, "{}", crate::i18n::tr("keyframe requested -> restarting PipeWire encoder for immediate IDR", "收到关键帧请求；正在重启 PipeWire 编码器以立即生成 IDR"));
                        restart_for_keyframe = true;
                        break;
                    }
                }
                res = stdout.read(&mut buf) => {
                    match res {
                        Ok(0) => {
                            warn!(display = %display_id, encoder = enc_name, frames = frames_this_run, use_portal_fd = use_fd, "{}", crate::i18n::tr("PipeWire desktop ffmpeg EOF", "PipeWire 桌面 ffmpeg 流已结束 (EOF)"));
                            break;
                        }
                        Ok(n) => {
                            if let Err(e) = splitter.push(&buf[..n], &mut aus) {
                                warn!(%display_id, "desktop frame reader: {e}");
                                break;
                            }
                            for au in aus.drain(..) {
                                emit_desktop_au(
                                    au,
                                    cfg.codec,
                                    cfg.fps,
                                    package_type,
                                    &mut frame_index,
                                    &mut frames_this_run,
                                    &mut frames_sent,
                                    &video_channel,
                                    &active_sender,
                                    &mut last_sent_ch,
                                    &mut awaiting_initial_idr,
                                    &display_id,
                                    Some(crate::i18n::tr("first PipeWire desktop video frame transmitted to HMD", "已向头显发送首帧 PipeWire 桌面视频帧")),
                                );
                            }
                        }
                        Err(e) => {
                            warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("PipeWire desktop ffmpeg read error", "PipeWire 桌面 ffmpeg 读取错误"));
                            break;
                        }
                    }
                }
            }
        }

        let _ = ff_child.kill().await;
        let _ = gst_child.kill().await;

        if *stop_rx.borrow() || stop_rx.has_changed().is_err() { return false; }
        if restart_for_keyframe {
            continue;
        }
        if frames_this_run == 0
            && !measuring && !import_dmabuf
            && !*stop_rx.borrow()
            && ["glupload", "glcolorconvert", "gldownload"]
                .into_iter()
                .all(gst_element_available)
        {
            warn!(display = %display_id, "PipeWire capture produced 0 frames; retrying with GL DMA-BUF import");
            import_dmabuf = true;
            continue;
        }
        if frames_this_run == 0
            && wayfire_monitor
            && portal_reopens == 0
            && !measuring
            && !*stop_rx.borrow()
        {
            portal_reopens += 1;
            vdisp_mgr.invalidate_wayfire_capture(&display_id, pw.node_id).await;
            continue;
        }
        if frames_this_run == 0
            && use_fd
            && portal_reopens == 0
            && !measuring && let Some(generation) = pw.physical_generation
        {
            portal_reopens += 1;
            warn!(display = %display_id, "PipeWire capture with portal fd=3 produced 0 frames; re-opening ScreenCast session");
            vdisp_mgr.reopen_physical(generation).await;
            continue;
        }
        if frames_this_run == 0 && use_fd && !measuring && !pw.portal_fd_required {
            warn!(
                display = %display_id,
                "{}",
                crate::i18n::tr("PipeWire capture with portal fd=3 produced 0 frames; retrying direct PipeWire socket", "使用门户 fd=3 的 PipeWire 采集未输出帧；重试直连 PipeWire 套接字")
            );
            skip_portal_fd = true;
            continue;
        }
        if !measuring && frames_this_run == 0 && backend != EncoderBackend::Software {
            warn!(
                display = %display_id,
                encoder = enc_name,
                "{}",
                crate::i18n::tr("PipeWire hardware encoder produced 0 frames; falling back to software encoder", "PipeWire 硬件编码器未输出帧；回退到软件编码器")
            );
            backend = EncoderBackend::Software;
            continue;
        }
        if frames_this_run == 0 && fallback_screencopy && frame_index == start_index { return true; }
        if frames_this_run > 0 && reconnect.should_retry(stop_rx, &display_id).await {
            continue;
        }
        break;
    }
    false
}

// Input is raw NV12 with a known size. FFmpeg's "nobuffer" discards
// the first probed picture, which may be the only desktop update.
pub(super) fn pipewire_encoder(cfg: &VideoEncoderConfig, backend: EncoderBackend) -> (&'static str, Vec<String>, EncoderPipe) {
    let (enc_name, pre_input, mut post_input) = build_ffmpeg_encoder_args(cfg, backend, None);
    let mut ff_args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-flags".into(),
        "low_delay".into(),
        "-probesize".into(),
        "32".into(),
        "-analyzeduration".into(),
        "0".into(),
    ];
    ff_args.extend(pre_input);
    ff_args.extend([
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "nv12".into(),
        "-s".into(),
        format!("{}x{}", cfg.width, cfg.height),
        "-framerate".into(),
        cfg.fps.to_string(),
        "-i".into(),
        "pipe:0".into(),
    ]);
    let splitter = EncoderPipe::new(cfg.codec, Some(&mut post_input));
    ff_args.extend(post_input);
    (enc_name, ff_args, splitter)
}

pub(super) fn insert_gdp_framing(args: &mut Vec<String>) {
    // HDR and low-latency pipelines have different numbers of sink properties.
    let sink = args.iter().rposition(|arg| arg == "fdsink").expect("encoded stdout sink");
    args.splice(sink..sink, ["gdppay", "crc-header=false", "!"].map(String::from));
}

pub(super) fn pipewire_input_caps(import_dmabuf: bool, fps: u32) -> String {
    let memory = if import_dmabuf { "(memory:DMABuf)" } else { "" };
    format!("video/x-raw{memory},max-framerate={fps}/1")
}

/// A stream that was delivering frames and then ended (EOF or a read error) without being
/// stopped: its PipeWire node went away, e.g. the physical-monitor ScreenCast session was
/// re-opened for another display or KWin restarted the stream. Open the source again (it
/// resolves the current node) instead of leaving the headset on a frozen picture, at most a
/// few times a minute.
pub(super) struct Reconnect {
    pub(super) recent: std::collections::VecDeque<Instant>,
}

impl Reconnect {
    const WINDOW: Duration = Duration::from_secs(60);
    pub(super) const MAX_PER_WINDOW: usize = 5;

    pub(super) fn new() -> Self {
        Self {
            recent: std::collections::VecDeque::new(),
        }
    }

    pub(super) async fn should_retry(&mut self, stop_rx: &mut watch::Receiver<bool>, display_id: &str) -> bool {
        if *stop_rx.borrow() {
            return false;
        }
        let now = Instant::now();
        while self
            .recent
            .front()
            .is_some_and(|t| now.duration_since(*t) > Self::WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= Self::MAX_PER_WINDOW {
            warn!(display = %display_id, "PipeWire desktop stream keeps ending; giving up");
            return false;
        }
        self.recent.push_back(now);
        warn!(display = %display_id, "PipeWire desktop stream ended; reconnecting");
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(300)) => !*stop_rx.borrow() && stop_rx.has_changed().is_ok(),
            _ = stop_rx.changed() => false,
        }
    }
}

