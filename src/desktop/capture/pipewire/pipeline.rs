use std::process::Stdio;

use bytes::{Buf, Bytes, BytesMut};
use tokio::process::Command;
use tracing::debug;

use crate::desktop::virtual_display::PipeWireCrop;
use crate::media::encoder::{EncoderBackend, VideoEncoderConfig};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;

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
pub(in crate::desktop::capture) unsafe fn inherit_portal_fd(fd: i32) -> std::io::Result<()> {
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
pub(in crate::desktop::capture) fn vbv_kbps(rate_kbps: u32, fps: u32) -> u32 {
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
pub(in crate::desktop::capture) fn supports_gst_nvenc(
    cfg: &VideoEncoderConfig,
    backend: EncoderBackend,
    gdp: bool,
) -> bool {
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

pub(crate) struct GdpFrames {
    pending: BytesMut,
}

impl Default for GdpFrames {
    fn default() -> Self {
        Self {
            pending: BytesMut::with_capacity(512 * 1024),
        }
    }
}

impl GdpFrames {
    const HEADER_LEN: usize = 62;
    const BUFFER_TYPE: u16 = 1;
    const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

    pub(crate) fn read_buf_mut(&mut self, min_spare: usize) -> &mut BytesMut {
        let mut want = min_spare;
        if self.pending.len() >= 10 && self.pending[..2] == [1, 0] {
            let size = u32::from_be_bytes(self.pending[6..10].try_into().unwrap()) as usize;
            if size <= Self::MAX_PAYLOAD {
                let total = Self::HEADER_LEN.saturating_add(size);
                want = want.max(total.saturating_sub(self.pending.len()));
            }
        }
        if self.pending.capacity() - self.pending.len() < want {
            self.pending.reserve(want);
        }
        &mut self.pending
    }

    pub(crate) fn drain_into(&mut self, frames: &mut Vec<Bytes>) -> std::io::Result<()> {
        frames.clear();
        while self.pending.len() >= Self::HEADER_LEN {
            let kind = u16::from_be_bytes(self.pending[4..6].try_into().unwrap());
            let size = u32::from_be_bytes(self.pending[6..10].try_into().unwrap()) as usize;
            if self.pending[..2] != [1, 0] || size > Self::MAX_PAYLOAD {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid GStreamer Data Protocol header",
                ));
            }
            if self.pending.len() < Self::HEADER_LEN + size {
                break;
            }
            self.pending.advance(Self::HEADER_LEN);
            if kind == Self::BUFFER_TYPE && size != 0 {
                frames.push(self.pending.split_to(size).freeze());
            } else {
                self.pending.advance(size);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn push(&mut self, data: &[u8]) -> std::io::Result<Vec<Bytes>> {
        self.pending.extend_from_slice(data);
        let mut frames = Vec::new();
        self.drain_into(&mut frames)?;
        Ok(frames)
    }
}
