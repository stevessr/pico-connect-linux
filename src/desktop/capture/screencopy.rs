use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::pipewire::{
    die_with_parent, keyframe_interval, nvenc_encoder, run_gstreamer_pipewire_capture, vbv_kbps,
};
use super::{
    ACTIVE_DESKTOP_STREAMS, DesktopStreamGuard, STREAM_STALL_TIMEOUT,
    desktop_idr_recovery_timeout, emit_desktop_au, native_desktop_requested, native_nvenc_device,
    native_qsv_quality_enabled, native_svt_hevc_enabled, native_transform,
    native_vpl_quality_enabled, niri_gpu_candidate, prefer_native_screencopy, prefer_niri_pipewire,
    prefer_screencopy,
};
use crate::desktop::virtual_display::VirtualDisplayManager;
use crate::media::dynamic_packet::VideoPacketFormat;
use crate::media::encoder::{
    CaptureSource, EncoderBackend, EncoderPipe, VideoEncoderConfig, build_ffmpeg_encoder_args,
    effective_backend, spawn_stderr_drain,
};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;

// wf-recorder hardcodes /tmp/wf-recorder-shared-* for its mmap buffers.
// With a disk-backed /tmp, compositor writes to those mappings can block even
// the physical pointer on writeback. Isolate only the recorder's /tmp.
fn recorder_tmp() -> (bool, bool) {
    use std::sync::OnceLock;
    static PRIVATE_TMP: OnceLock<(bool, bool)> = OnceLock::new();
    *PRIVATE_TMP.get_or_init(|| {
        let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: statfs initializes fs on success; the pathname is NUL terminated.
        if unsafe { libc::statfs(c"/tmp".as_ptr(), fs.as_mut_ptr()) } == 0
            && unsafe { fs.assume_init() }.f_type == libc::TMPFS_MAGIC
        {
            return (false, true);
        }
        let ok = std::process::Command::new("bwrap")
            .args([
                "--bind", "/", "/", "--dev-bind", "/dev", "/dev", "--tmpfs", "/tmp", "--", "true",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            warn!("{}", crate::i18n::tr("disk-backed /tmp: install bubblewrap or mount /tmp on tmpfs to avoid screencopy writeback stalls; continuing without private /tmp", "磁盘后端的 /tmp：建议安装 bubblewrap 或将 /tmp 挂载为 tmpfs 以避免录屏回写卡顿；继续以无私有 /tmp 模式运行"));
        }
        (ok, ok)
    })
}

pub(super) fn recorder_in_memory() -> bool {
    recorder_tmp().1
}

pub(super) fn screencopy_command() -> Command {
    if recorder_tmp().0 {
        let mut cmd = Command::new("bwrap");
        cmd.args([
            "--die-with-parent",
            "--bind",
            "/",
            "/",
            "--dev-bind",
            "/dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--",
            "wf-recorder",
        ]);
        cmd
    } else {
        Command::new("wf-recorder")
    }
}

// wf-recorder applies the output transform *after* our filters. Downsample before
// rotating and feed NVENC here instead of piping full-size raw frames to ffmpeg.
pub(super) fn direct_nvenc_args(
    cfg: &VideoEncoderConfig,
    output: &str,
    transform: OutputTransform,
    pad_right: u32,
) -> Vec<String> {
    let (w, h) = if transform.swap {
        (cfg.height, cfg.width)
    } else {
        (cfg.width, cfg.height)
    };
    let pad = if pad_right > 0 {
        transform.pad_filter(w, h, pad_right)
    } else {
        String::new()
    };
    let (codec, mux) = if cfg.codec == VideoCodecType::KH265 {
        ("hevc_nvenc", "hevc")
    } else {
        ("h264_nvenc", "h264")
    };
    let rate = cfg.bitrate_kbps.max(500);
    // wf-recorder derives the encoder rate control from the input frame size it sees *at
    // start* (a 1 fps testsrc). A real 90 Hz panel changes those properties right away, so the
    // CBR/bitrate/rc options must be re-applied after the change or the stream runs with
    // whatever VBV the stale size produced: catch-up bursts, then long stalls.
    // Pass -B instead of -r so wf-recorder sets codec/buffer framerate without
    // appending a second trailing `,fps=<fps>` after our leading `fps=` filter.
    let mut args: Vec<String> = [
        "-o",
        output,
        "--no-dmabuf",
        "-D",
        "-B",
        &cfg.fps.to_string(),
        "-F",
        &format!("fps={},scale={w}:{h}:flags=fast_bilinear{pad}", cfg.fps),
        "-x",
        "nv12",
        "-c",
        codec,
        "-b",
        "0",
        "-m",
        mux,
        "-f",
        "pipe:1",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    for opt in [
        "preset=p1".into(),
        "tune=ull".into(),
        "zerolatency=1".into(),
        "delay=0".into(),
        "rc-lookahead=0".into(),
        "rc=cbr".into(),
        "forced-idr=1".into(),
        format!("b={rate}k"),
        format!("maxrate={rate}k"),
        // VBV sized to a couple of frames, not a quarter second. A large buffer lets the
        // encoder spend several frames' worth of bits on one picture, and those bursts
        // arrive in the headset as a stall followed by catch-up. Measured on a 1200x1920
        // desktop at 30 Mbps: rate/4 peaked at 565 KB per frame, rate/120 at 114 KB.
        format!("bufsize={}k", vbv_kbps(rate, cfg.fps)),
        format!("g={}", keyframe_interval(cfg.fps)),
    ] {
        args.extend(["-p".into(), opt]);
    }
    // Re-assert the rate-control and shape options at the end of an AVOption output string, so
    // they are the last ones applied if wf-recorder rebuilds its encoder output string (e.g.
    // after an input frame-property change) and the CBR budget is sized from the real
    // resolution rather than whatever wf-recorder derived at start.
    args.extend([
        "-o".into(),
        format!(
            "rc=cbr|b={rate}k|maxrate={rate}k|bufsize={}k|g={}|delay=0|rc-lookahead=0",
            vbv_kbps(rate, cfg.fps),
            keyframe_interval(cfg.fps)
        ),
    ]);
    args
}

// Where pre-rotation black padding must sit so it lands on the right edge after
// wf-recorder applies the output transform.
#[derive(Clone, Copy, Debug)]
pub(super) enum PadPlacement {
    Left,
    Right,
    Top,
    Bottom,
}

// Rotation is applied after scaling, matching wf-recorder's SHM path. Specifying
// transpose_vaapi explicitly also prevents wf-recorder appending a CPU transpose.
#[derive(Clone, Copy, Debug)]
pub(super) struct OutputTransform {
    swap: bool,
    filters: &'static str,
    pad: PadPlacement,
}

impl OutputTransform {
    pub(super) fn parse(name: &str) -> Option<Self> {
        let (swap, filters, pad) = match name {
            "Normal" => (false, "", PadPlacement::Right),
            "90" => (true, ",transpose_vaapi=dir=clock", PadPlacement::Top),
            "180" => (false, ",transpose_vaapi=dir=reversal", PadPlacement::Left),
            "270" => (true, ",transpose_vaapi=dir=cclock", PadPlacement::Bottom),
            "Flipped" => (false, ",transpose_vaapi=dir=hflip", PadPlacement::Left),
            "Flipped90" => (
                true,
                ",transpose_vaapi=dir=clock,transpose_vaapi=dir=hflip",
                PadPlacement::Bottom,
            ),
            "Flipped180" => (false, ",transpose_vaapi=dir=vflip", PadPlacement::Right),
            "Flipped270" => (
                true,
                ",transpose_vaapi=dir=cclock,transpose_vaapi=dir=hflip",
                PadPlacement::Top,
            ),
            _ => return None,
        };
        Some(Self { swap, filters, pad })
    }

    fn pad_filter(self, w: u32, h: u32, pad: u32) -> String {
        match self.pad {
            PadPlacement::Right => format!(",pad={}:{h}:0:0:black", w + pad),
            PadPlacement::Left => format!(",pad={}:{h}:{pad}:0:black", w + pad),
            PadPlacement::Bottom => format!(",pad={w}:{}:0:0:black", h + pad),
            PadPlacement::Top => format!(",pad={w}:{}:0:{pad}:black", h + pad),
        }
    }

    /// `glvideoflip` `video-direction` enum for this transform, `None` when upright. Only the
    /// pure rotations are expressible; flipped modes keep falling back to the CPU chain.
    pub(super) fn gl_video_direction(self) -> Option<u32> {
        match self.filters {
            ",transpose_vaapi=dir=clock" => Some(1),
            ",transpose_vaapi=dir=reversal" => Some(2),
            ",transpose_vaapi=dir=cclock" => Some(3),
            _ => None,
        }
    }
}

/// The output transform of a physical monitor, for capture paths that must rotate frames
/// themselves (the ScreenCast portal streams an output in its physical orientation).
pub(super) fn rotation_of(output: &Option<String>) -> Option<OutputTransform> {
    let name = output.as_deref()?;
    OutputTransform::parse(&crate::desktop::backend::primary().output_transform(name)?)
}

/// Returns true when the primary DRM render node is an Intel GPU.
pub(crate) fn is_intel_vaapi_render_node() -> bool {
    std::fs::read_to_string("/sys/class/drm/renderD128/device/vendor")
        .map(|s| s.trim().eq_ignore_ascii_case("0x8086"))
        .unwrap_or(false)
}

/// Intel iHD `hevc_vaapi` emits HEVC B-slices (`slice_type = 0`, `has_b_frames = 1`) for every
/// inter-frame even with `-bf 0`, which stalls low-latency mobile decoders. Set `PICO_VAAPI_HEVC=1`
/// to opt back in on Intel hardware.
pub(crate) fn vaapi_hevc_lacks_pframes() -> bool {
    if std::env::var("PICO_VAAPI_HEVC").is_ok_and(|v| v == "1") {
        return false;
    }
    is_intel_vaapi_render_node()
}

pub(super) fn should_skip_dmabuf_for_intel_hevc(
    backend_pref: EncoderBackend,
    resolved_backend: EncoderBackend,
    codec: VideoCodecType,
    intel_hevc_no_pframes: bool,
) -> bool {
    backend_pref == EncoderBackend::Auto
        && codec == VideoCodecType::KH265
        && resolved_backend == EncoderBackend::Nvenc
        && intel_hevc_no_pframes
}

pub(super) fn vaapi_prefer_low_power() -> bool {
    if let Ok(v) = std::env::var("PICO_VAAPI_LOW_POWER") {
        return v != "0";
    }
    is_intel_vaapi_render_node()
}

pub(super) fn vaapi_dmabuf_device_eligible(device: Option<&str>) -> bool {
    match device {
        None => true,
        Some(d) => d.starts_with("/dev/dri/renderD") && std::path::Path::new(d).exists(),
    }
}

pub(super) fn dmabuf_args(
    cfg: &VideoEncoderConfig,
    output: &str,
    transform: OutputTransform,
    low_power: bool,
) -> Vec<String> {
    // No hwupload/hwdownload: the VAAPI-only filter must accept a hardware frame
    // or fail. When an explicit DRM render node is selected, pass `-d <node>`.
    // Place scale_vaapi before wf-recorder's implicit trailing fps=<fps> filter
    // so downscaling happens before rate pacing without stalling 3-display VDENC.
    let (w, h) = if transform.swap {
        (cfg.height, cfg.width)
    } else {
        (cfg.width, cfg.height)
    };
    let (enc, mux) = match cfg.codec {
        VideoCodecType::KAv1 => ("av1_vaapi", "ivf"),
        VideoCodecType::KH265 => ("hevc_vaapi", "hevc"),
        _ => ("h264_vaapi", "h264"),
    };
    let pix_fmt = if cfg.bit_depth_10 && cfg.codec == VideoCodecType::KH265 {
        "p010"
    } else {
        "nv12"
    };
    let rate = cfg.bitrate_kbps.max(500);
    let gop = (cfg.fps / 2).max(15);
    let filter = format!(
        "scale_vaapi=w={w}:h={h}:format={pix_fmt}:mode=fast{}",
        transform.filters
    );
    let mut args: Vec<String> = [
        "-o",
        output,
        "-D",
        "-r",
        &cfg.fps.to_string(),
        "-F",
        &filter,
        "-c",
        enc,
        "-b",
        "0",
        "-p",
        "async_depth=1",
        "-p",
        "rc_mode=CBR",
        "-p",
        &format!("g={gop}"),
        "-p",
        &format!("b={rate}k"),
        "-p",
        &format!("maxrate={rate}k"),
        "-p",
        &format!("bufsize={}k", vbv_kbps(rate, cfg.fps)),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if let Some(dev) = cfg.device.as_deref() {
        args.extend(["-d".into(), dev.into()]);
    }
    if cfg.bit_depth_10 && cfg.codec == VideoCodecType::KH265 {
        args.extend(["-p".into(), "profile=main10".into()]);
    }
    if low_power && cfg.codec != VideoCodecType::KAv1 {
        args.extend(["-p".into(), "low_power=1".into()]);
    }
    args.extend(["-m".into(), mux.into(), "-f".into(), "pipe:1".into()]);
    args
}

// Return the feedback receiver and cursor only for an actual encoder fallback.
// While a connector is missing, release GPU/worker resources between probes.
#[cfg(any(native_qsv, native_vpl, all(native_svt_hevc, native_desktop)))]
pub(super) async fn run_qsv_until_fallback(
    output: &str,
    sender: &PeerSender,
    channel: &AtomicU8,
    stop: &mut watch::Receiver<bool>,
    mut keyframes: mpsc::Receiver<()>,
    mut index: u32,
    attempt: impl FnOnce(&mut mpsc::Receiver<()>, &mut u32) -> anyhow::Result<()>
        + Clone + Send + 'static,
) -> Option<(mpsc::Receiver<()>, u32)> {
    let initial_delay = Duration::from_millis(250);
    let mut delay = initial_delay;
    loop {
        if *stop.borrow() || stop.has_changed().is_err() { return None; }
        let run = attempt.clone();
        let start = index;
        let worker = tokio::task::spawn_blocking(move || {
            let result = run(&mut keyframes, &mut index);
            (result, keyframes, index)
        }).await;
        let err;
        (err, keyframes, index) = match worker {
            Ok((Ok(()), _, _)) => return None,
            Ok((Err(err), rx, next)) => (err, rx, next),
            Err(err) => {
                warn!(%output, %err, "QSV/VPL desktop worker failed");
                return None;
            }
        };
        if *stop.borrow() || stop.has_changed().is_err() { return None; }
        let waiting = {
            #[cfg(native_qsv)]
            let q = crate::desktop::native_qsv::waiting_for_output(&err);
            #[cfg(not(native_qsv))]
            let q = false;
            #[cfg(native_vpl)]
            let v = crate::desktop::native_vpl::waiting_for_output(&err);
            #[cfg(not(native_vpl))]
            let v = false;
            #[cfg(all(native_svt_hevc, native_desktop))]
            let svt = crate::desktop::native_svt_hevc::waiting_for_output(&err);
            #[cfg(not(all(native_svt_hevc, native_desktop)))]
            let svt = false;
            q || v || svt
        };
        if !waiting {
            warn!(%output, %err, "QSV/VPL DMA-BUF unavailable; falling back to external encoder");
            return Some((keyframes, index));
        }
        // A completed pipeline joins before we invalidate its admission tag.
        if start != index { delay = initial_delay; }
        if delay == initial_delay {
            if !sender.pause_desktop_encoder(channel.load(Ordering::Acquire)) {
                return None;
            }
            info!(%output, %err, "waiting for same desktop connector");
        }
        tokio::select! {
            biased;
            _ = stop.wait_for(|quit| *quit) => return None,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(4));
    }
}


/// Spawn a desktop video streaming task sending frames on `video_channel` (updated dynamically
/// when the HMD returns its remote RX channel in `SetStreamingSessionParamResponse`).
#[allow(clippy::too_many_arguments)]
pub fn spawn_desktop_video_streamer(
    display_id: String,
    physical_output: Option<String>,
    video_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    capture_source: CaptureSource,
    vdisp_mgr: VirtualDisplayManager,
    mut cfg: VideoEncoderConfig,
    pad_right: u32,
    sender: PeerSender,
    mut keyframe_rx: mpsc::Receiver<()>,
    mut stop_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    // Normalize dimensions to valid even values
    cfg.width = (cfg.width.max(320)) & !1;
    cfg.height = (cfg.height.max(240)) & !1;
    cfg.fps = cfg.fps.clamp(15, crate::refresh_rate::MAX_DESKTOP_FPS);

    ACTIVE_DESKTOP_STREAMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _stream_guard = DesktopStreamGuard;

    tokio::spawn(async move {
        let _stream_guard = _stream_guard;
        let measuring = sender.benchmark_origin.is_some();
        let managed_target = vdisp_mgr.screencopy_target(&display_id);
        let niri_gpu = capture_source == CaptureSource::Auto
            && prefer_niri_pipewire(cfg.backend)
            && niri_gpu_candidate(
                physical_output.is_some(),
                managed_target.is_some(),
                pad_right,
                &cfg,
            );
        // Rotated outputs and HEVC widths requiring padding retain the proven
        // screencopy path until the GL pipeline supports their exact geometry.
        let niri_gpu = if niri_gpu {
            let output = physical_output.clone().unwrap_or_default();
            let codec = cfg.codec;
            tokio::task::spawn_blocking(move || {
                crate::desktop::backend::primary().output_transform(&output).as_deref() == Some("Normal")
                    && (native_desktop_requested() || nvenc_encoder(codec).is_some())
            })
            .await
            .unwrap_or(false)
        } else {
            false
        };
        let screencopy_output = managed_target.or(physical_output);
        let mut frame_index = sender.desktop_start_index();
        #[cfg(native_qsv)]
        if native_qsv_quality_enabled(capture_source, cfg.backend, cfg.device.as_deref())
            && (cfg.codec == VideoCodecType::KH265 || (!cfg.bit_depth_10 && cfg.codec == VideoCodecType::KH264))
            && let Some(output) = screencopy_output.clone()
            && !std::env::var("PICO_NATIVE_SHM_OUTPUTS").is_ok_and(|names|
                names.split(',').any(|name| name.trim() == output))
        {
            let sender_qsv = sender.clone();
            let config = cfg.clone();
            let ch = video_channel.clone();
            let stop = stop_rx.clone();
            let name = output.clone();
            let Some((rx, next)) = run_qsv_until_fallback(
                &output, &sender, &video_channel, &mut stop_rx, keyframe_rx, frame_index,
                move |rx, index| crate::desktop::native_qsv::run(
                    &name, &config, pad_right,
                    sender_qsv.for_desktop_encoder(EncoderBackend::Qsv, config.device.as_deref()),
                    ch.clone(), package_type, stop.clone(), rx, index,
                ),
            ).await else { return; };
            keyframe_rx = rx;
            frame_index = next;
        }
        #[cfg(native_vpl)]
        if native_vpl_quality_enabled(capture_source, cfg.backend, cfg.device.as_deref())
            && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1)
            && let Some(output) = screencopy_output.clone()
            && !std::env::var("PICO_NATIVE_SHM_OUTPUTS").is_ok_and(|names|
                names.split(',').any(|name| name.trim() == output))
        {
            let sender_vpl = sender.clone();
            let config = cfg.clone();
            let ch = video_channel.clone();
            let stop = stop_rx.clone();
            let name = output.clone();
            let Some((rx, next)) = run_qsv_until_fallback(
                &output, &sender, &video_channel, &mut stop_rx, keyframe_rx, frame_index,
                move |rx, index| crate::desktop::native_vpl::run(
                    &name, &config, pad_right,
                    sender_vpl.for_desktop_encoder(EncoderBackend::Vpl, config.device.as_deref()),
                    ch.clone(), package_type, stop.clone(), rx, index,
                ),
            ).await else { return; };
            keyframe_rx = rx;
            frame_index = next;
        }
        #[cfg(all(native_svt_hevc, native_desktop))]
        if native_svt_hevc_enabled(capture_source, cfg.backend, cfg.codec)
            && let Some(output) = screencopy_output.clone()
        {
            let sender_svt = sender.clone();
            let config = cfg.clone();
            let ch = video_channel.clone();
            let stop = stop_rx.clone();
            let name = output.clone();
            let Some((rx, next)) = run_qsv_until_fallback(
                &output, &sender, &video_channel, &mut stop_rx, keyframe_rx, frame_index,
                move |rx, index| crate::desktop::native_svt_hevc::run(
                    &name, &config,
                    sender_svt.for_desktop_encoder(EncoderBackend::Svt, None),
                    ch.clone(), package_type, stop.clone(), rx, index,
                ),
            ).await else { return; };
            keyframe_rx = rx;
            frame_index = next;
        }
        #[cfg(native_vaapi)]
        if matches!(capture_source, CaptureSource::Auto | CaptureSource::Screencopy)
            && cfg.backend == EncoderBackend::Vaapi
            && vaapi_dmabuf_device_eligible(cfg.device.as_deref())
            && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1)
            && std::env::var_os("PICO_NATIVE_VAAPI").is_none_or(|v| v != "0")
            && let Some(output) = screencopy_output.clone()
        {
            let name = output.clone();
            let rotation = tokio::task::spawn_blocking(move || {
                native_transform(&crate::desktop::backend::primary().output_transform(&name)?)
            }).await.ok().flatten().unwrap_or(0);
            if rotation < 4 {
                let sender_va = sender.for_desktop_encoder(EncoderBackend::Vaapi, cfg.device.as_deref());
                let config = cfg.clone();
                let ch = video_channel.clone();
                let stop = stop_rx.clone();
                let mut rx = keyframe_rx;
                let mut next = frame_index;
                let res = tokio::task::spawn_blocking(move || {
                    let r = crate::desktop::native_vaapi::run(&output, &config, pad_right, rotation, sender_va, ch, package_type, stop, &mut rx, &mut next);
                    (r, rx, next)
                }).await;
                if let Ok((r, rx_back, next_idx)) = res {
                    keyframe_rx = rx_back;
                    frame_index = next_idx;
                    if r.is_ok() || *stop_rx.borrow() || stop_rx.has_changed().is_err() {
                        return;
                    }
                    warn!(%display_id, err = %r.unwrap_err(), "native VA-API failed; falling back to wf-recorder");
                } else {
                    return;
                }
            }
        }
        #[cfg(native_vulkan_video)]
        if matches!(capture_source, CaptureSource::Auto | CaptureSource::Screencopy)
            && cfg.backend == EncoderBackend::Vulkan
            && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1)
            && std::env::var_os("PICO_NATIVE_VULKAN_VIDEO").is_none_or(|v| v != "0")
            && let Some(output) = screencopy_output.clone()
        {
            let name = output.clone();
            let rotation = tokio::task::spawn_blocking(move || {
                native_transform(&crate::desktop::backend::primary().output_transform(&name)?)
            }).await.ok().flatten().unwrap_or(0);
            if rotation < 4 {
                let sender_vk = sender.for_desktop_encoder(EncoderBackend::Vulkan, cfg.device.as_deref());
                let config = cfg.clone();
                let ch = video_channel.clone();
                let stop = stop_rx.clone();
                let mut rx = keyframe_rx;
                let mut next = frame_index;
                let res = tokio::task::spawn_blocking(move || {
                    let r = crate::desktop::native_vulkan_video::run(&output, &config, pad_right, rotation, sender_vk, ch, package_type, stop, &mut rx, &mut next);
                    (r, rx, next)
                }).await;
                if let Ok((r, rx_back, next_idx)) = res {
                    keyframe_rx = rx_back;
                    frame_index = next_idx;
                    if r.is_ok() || *stop_rx.borrow() || stop_rx.has_changed().is_err() {
                        return;
                    }
                    warn!(%display_id, err = %r.unwrap_err(), "native Vulkan Video failed; falling back to FFmpeg");
                } else {
                    return;
                }
            }
        }
        #[cfg(native_desktop)]
        if matches!(capture_source, CaptureSource::Auto | CaptureSource::Screencopy)
            && native_nvenc_device(cfg.device.as_deref()) && prefer_native_screencopy(cfg.backend)
            && (!cfg.bit_depth_10 || (cfg!(desktop_color_shader) && cfg.codec == VideoCodecType::KH265))
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1)
            && let Some(output) = screencopy_output.as_ref() {
            let name = output.clone();
            let transform = tokio::task::spawn_blocking(move || {
                native_transform(&crate::desktop::backend::primary().output_transform(&name)?)
            }).await.ok().flatten();
            if let Some(transform) = transform {
                let dma = cfg.nvenc_vulkan_fallback && std::env::var_os("PICO_NATIVE_DMABUF").is_none_or(|v| v != "0")
                    && !std::env::var("PICO_NATIVE_SHM_OUTPUTS").is_ok_and(|names|
                        names.split(',').any(|name| name.trim() == output.as_str()));
                for use_dma in [true, false] {
                    if use_dma && !dma { continue; }
                    info!(%display_id, %output, use_dma, transform, pad_right, width = cfg.width, height = cfg.height, fps = cfg.fps, bitrate_kbps = cfg.bitrate_kbps, "{}", crate::i18n::tr("trying portal-free native niri screencopy / NVENC", "正在尝试免门户的原生 niri 屏幕采集 / NVENC"));
                    frame_index = crate::desktop::native_desktop::run_source(
                        crate::desktop::native_desktop::Source::Wayland(output.clone()), cfg.clone(), sender.clone(),
                        video_channel.clone(), package_type, &mut stop_rx, &mut keyframe_rx,
                        frame_index, use_dma, pad_right, transform).await;
                    if *stop_rx.borrow() || stop_rx.has_changed().is_err() { return; }
                }
                warn!(%display_id, "{}", crate::i18n::tr("native niri capture failed; falling back to existing screencopy", "原生 niri 采集失败；正在回退至原有屏幕采集路径"));
            }
        }
        let wayfire_monitor = vdisp_mgr.uses_wayfire_monitor(&display_id).await;
        let resolved_capture = if wayfire_monitor {
            CaptureSource::PipeWire
        } else {
            match capture_source {
                CaptureSource::Auto if niri_gpu => CaptureSource::PipeWire,
                CaptureSource::Auto if screencopy_output.is_some() && (prefer_screencopy() || prefer_native_screencopy(cfg.backend)) => {
                    CaptureSource::Screencopy
                }
                CaptureSource::Screencopy if screencopy_output.is_none() => CaptureSource::PipeWire,
                CaptureSource::Auto => {
                    // On Wayland (e.g. KDE Plasma 6), WAYLAND_DISPLAY is set even when XWayland
                    // also sets DISPLAY=:0; always prefer PipeWire ScreenCast over X11 on Wayland!
                    if vdisp_mgr.pipewire_node_id(&display_id).await.is_some()
                        || std::env::var("WAYLAND_DISPLAY").is_ok()
                    {
                        CaptureSource::PipeWire
                    } else if std::env::var("DISPLAY").is_ok() {
                        CaptureSource::X11
                    } else {
                        CaptureSource::TestPattern
                    }
                }
                other => other,
            }
        };

        if resolved_capture == CaptureSource::PipeWire {
            // If the Wayland ScreenCast portal prompt is still waiting for user approval in the
            // background, wait here without blocking PeerSession KeepAlive!
            if vdisp_mgr.pipewire_node_id(&display_id).await.is_none()
                && vdisp_mgr.is_physical_in_flight()
            {
                info!(
                    display = %display_id,
                    "{}",
                    crate::i18n::tr("waiting for Wayland ScreenCast portal approval in background...", "正在后台等待 Wayland ScreenCast 门户授权...")
                );
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return;
                        }
                    }
                    _ = vdisp_mgr.wait_physical_attempt() => {}
                }
            }

            let has_pw = wayfire_monitor
                || vdisp_mgr.pipewire_node_id(&display_id).await.is_some()
                || std::env::var("PICO_PW_NODE")
                    .ok()
                    .and_then(|s| s.parse::<u32>().ok())
                    .is_some();

            if has_pw {
                let retry_screencopy = run_gstreamer_pipewire_capture(
                    display_id.clone(),
                    vdisp_mgr.clone(),
                    screencopy_output.clone(),
                    video_channel.clone(),
                    package_type,
                    cfg.clone(),
                    pad_right,
                    sender.clone(),
                    frame_index,
                    &mut keyframe_rx,
                    &mut stop_rx,
                    !measuring && niri_gpu && prefer_screencopy(),
                )
                .await;
                if !retry_screencopy || *stop_rx.borrow() {
                    return;
                }
                warn!(display = %display_id, "{}", crate::i18n::tr("GPU PipeWire initialization failed; falling back to niri screencopy", "GPU PipeWire 初始化失败；正在回退至 niri 屏幕采集"));
            } else {
                warn!(
                    display = %display_id,
                    "{}",
                    crate::i18n::tr("no PipeWire node available; trying capture fallback", "没有可用的 PipeWire 节点；尝试备用采集路径")
                );
            }
        }

        let effective_capture = if resolved_capture == CaptureSource::PipeWire {
            if !measuring && niri_gpu && screencopy_output.is_some() && prefer_screencopy() {
                CaptureSource::Screencopy
            } else {
                CaptureSource::TestPattern
            }
        } else {
            resolved_capture
        };

        if measuring && effective_capture == CaptureSource::TestPattern {
            return;
        }
        if measuring && effective_capture == CaptureSource::Screencopy && !recorder_in_memory() {
            return;
        }
        let mut backend = effective_backend(cfg.backend);
        let scale_filter = if pad_right > 0 {
            format!(
                "scale={}:{}:flags=fast_bilinear,pad={}:{}:0:0:black",
                cfg.width,
                cfg.height,
                cfg.width + pad_right,
                cfg.height
            )
        } else {
            format!("scale={}:{}", cfg.width, cfg.height)
        };

        let vaapi_candidate = matches!(cfg.backend, EncoderBackend::Auto | EncoderBackend::Vaapi)
            && vaapi_dmabuf_device_eligible(cfg.device.as_deref())
            && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1);
        let nvenc_candidate = backend == EncoderBackend::Nvenc
            && cfg.device.is_none()
            && !cfg.bit_depth_10
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265);
        let mut transform = None;
        if effective_capture == CaptureSource::Screencopy
            && (vaapi_candidate || nvenc_candidate)
            && let Some(output) = screencopy_output.clone()
        {
            transform = tokio::task::spawn_blocking(move || {
                OutputTransform::parse(&crate::desktop::backend::primary().output_transform(&output)?)
            })
            .await
            .ok()
            .flatten();
        }

        let skip_vaapi_hevc = should_skip_dmabuf_for_intel_hevc(
            cfg.backend,
            backend,
            cfg.codec,
            vaapi_hevc_lacks_pframes(),
        );
        let mut dma = transform.filter(|_| vaapi_candidate && !skip_vaapi_hevc);
        let mut nvenc = transform.filter(|_| nvenc_candidate);
        let mut vaapi_low_power = vaapi_prefer_low_power();

        'encoder_loop: while !*stop_rx.borrow() {
            let direct = dma.is_some() || nvenc.is_some();
            let actual_backend = if dma.is_some() { EncoderBackend::Vaapi } else if nvenc.is_some() {
                EncoderBackend::Nvenc
            } else { backend };
            let active_sender = sender.for_desktop_encoder(actual_backend, cfg.device.as_deref());
            let (mut enc_name, pre_input, mut post_input) =
                build_ffmpeg_encoder_args(&cfg, backend, Some(&scale_filter));
            let size_arg = format!("{}x{}", cfg.width, cfg.height);
            let fps_arg = cfg.fps.to_string();

            let mut args: Vec<String> =
                vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
            args.extend(pre_input);
            // Keep the producer in this iteration's scope: stream stop, IDR
            // restarts and encoder fallback must also close the Wayland client.
            let mut producer = None;
            let mut stdin = Stdio::null();
            let mut program = "ffmpeg";
            match effective_capture {
                CaptureSource::Screencopy if dma.is_some() => {
                    program = "wf-recorder";
                    args = dmabuf_args(
                        &cfg,
                        screencopy_output.as_deref().unwrap(),
                        dma.unwrap(),
                        vaapi_low_power,
                    );
                    enc_name = match cfg.codec {
                        VideoCodecType::KAv1 => "av1_vaapi",
                        VideoCodecType::KH265 => "hevc_vaapi",
                        _ => "h264_vaapi",
                    };
                }
                CaptureSource::Screencopy if nvenc.is_some() => {
                    program = "wf-recorder";
                    args = direct_nvenc_args(
                        &cfg,
                        screencopy_output.as_deref().unwrap(),
                        nvenc.unwrap(),
                        pad_right,
                    );
                }
                CaptureSource::Screencopy => {
                    let output = screencopy_output
                        .as_deref()
                        .expect("physical screencopy output");
                    // wf-recorder handles wl_output transforms and shm stride. NUT
                    // preserves frame dimensions/pixel format without a lossy encode.
                    let mut cmd = screencopy_command();
                    die_with_parent(&mut cmd);
                    let proc = cmd
                        .args([
                            "-o",
                            output,
                            "--no-dmabuf",
                            "-D",
                            "-r",
                            &fps_arg,
                            "-c",
                            "rawvideo",
                            "-x",
                            "yuv420p",
                            "-m",
                            "nut",
                            "-f",
                            "pipe:1",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .kill_on_drop(true)
                        .spawn();
                    let mut proc = match proc {
                        Ok(proc) => proc,
                        Err(e) => {
                            warn!(%output, %e, "{}", crate::i18n::tr("could not start wf-recorder", "无法启动 wf-recorder"));
                            return;
                        }
                    };
                    if let Some(stderr) = proc.stderr.take() {
                        spawn_stderr_drain(stderr, "screencopy");
                    }
                    let Some(fd) = proc.stdout.take().and_then(|s| s.into_owned_fd().ok()) else {
                        warn!(%output, "{}", crate::i18n::tr("could not open screencopy frame pipe", "无法打开录屏帧管道"));
                        return;
                    };
                    stdin = Stdio::from(fd);
                    producer = Some(proc);
                    args.extend([
                        "-fflags".into(),
                        "+nobuffer".into(),
                        "-flags".into(),
                        "low_delay".into(),
                        "-f".into(),
                        "nut".into(),
                        "-analyzeduration".into(),
                        "0".into(),
                        "-probesize".into(),
                        "32".into(),
                        "-i".into(),
                        "pipe:0".into(),
                    ]);
                }
                CaptureSource::X11 => {
                    let mut display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
                    if let Some((x, y)) = sender.benchmark_origin {
                        display.push_str(&format!("+{x},{y}"));
                    }
                    args.extend([
                        "-f".into(),
                        "x11grab".into(),
                        "-framerate".into(),
                        fps_arg,
                        "-video_size".into(),
                        size_arg,
                        "-i".into(),
                        display,
                    ]);
                }
                _ => {
                    args.extend([
                        "-re".into(),
                        "-f".into(),
                        "lavfi".into(),
                        "-i".into(),
                        format!("testsrc2=size={size_arg}:rate={fps_arg}"),
                    ]);
                }
            }
            if !direct && effective_capture == CaptureSource::Screencopy {
                // NUT timestamps may have a much finer timebase than the
                // requested rate. Do not let FFmpeg duplicate frames at 1 kHz.
                args.extend(["-r".into(), cfg.fps.to_string()]);
            }
            let mut splitter = EncoderPipe::new(cfg.codec, (!direct).then_some(&mut post_input));
            if !direct {
                args.extend(post_input);
            }

            info!(
                display = %display_id,
                channel = video_channel.load(Ordering::Relaxed),
                capture = ?effective_capture,
                program,
                dmabuf_requested = dma.is_some(),
                encoder = enc_name,
                width = cfg.width,
                height = cfg.height,
                fps = cfg.fps,
                bitrate_kbps = cfg.bitrate_kbps,
                "{}",
                crate::i18n::tr("starting desktop video stream", "正在启动桌面视频流")
            );

            let mut command = if direct {
                screencopy_command()
            } else {
                cfg.ffmpeg_command()
            };
            die_with_parent(&mut command);
            let mut child = match command
                .args(&args)
                .stdin(stdin)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    if dma.take().is_some() || nvenc.take().is_some() {
                        warn!(%e, "{}", crate::i18n::tr("direct screencopy unavailable; trying next capture path", "直通录屏不可用；尝试下一个采集路径"));
                        continue;
                    }
                    if !measuring && backend != EncoderBackend::Software {
                        warn!(
                            display = %display_id,
                            encoder = enc_name,
                            err = %e,
                            "{}",
                            crate::i18n::tr("ffmpeg spawn failed; falling back to software encoder", "ffmpeg 启动失败；回退到软件编码器")
                        );
                        backend = EncoderBackend::Software;
                        continue;
                    }
                    warn!(
                        display = %display_id,
                        err = %e,
                        "{}",
                        crate::i18n::tr("ffmpeg failed to spawn", "ffmpeg 启动失败")
                    );
                    return;
                }
            };

            let mut stdout = child.stdout.take().unwrap();
            if let Some(stderr) = child.stderr.take() {
                spawn_stderr_drain(
                    stderr,
                    if dma.is_some() {
                        "screencopy-dmabuf"
                    } else if direct {
                        "screencopy-nvenc"
                    } else {
                        "desktop-ffmpeg"
                    },
                );
            }

            let mut aus = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            let mut frames_this_run: u64 = 0;
            let mut frames_sent: u64 = 0;
            let mut last_sent_ch: u8 = 0;
            let mut awaiting_initial_idr = true;
            let mut restart_for_keyframe = false;
            let mut stalled = false;
            let mut recovery_deadline: Option<tokio::time::Instant> = None;

            let stall_sleep = tokio::time::sleep(STREAM_STALL_TIMEOUT);
            tokio::pin!(stall_sleep);
            loop {
                tokio::select! {
                    _ = &mut stall_sleep => {
                        if frames_this_run == 0 && dma.is_some() {
                            warn!(%display_id, "{}", crate::i18n::tr("DMA-BUF capture timed out before first access unit", "DMA-BUF 采集在首个编码单元前超时"));
                            break;
                        } else if frames_this_run > 0 {
                            warn!(%display_id, aus = frames_this_run, "{}", crate::i18n::tr("desktop video capture stalled; restarting stream", "桌面视频采集卡顿；正在重启流"));
                            stalled = true;
                            break;
                        } else {
                            stall_sleep.as_mut().reset(tokio::time::Instant::now() + STREAM_STALL_TIMEOUT);
                        }
                    }
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            info!(
                                display = %display_id,
                                channel = video_channel.load(Ordering::Relaxed),
                                "{}",
                                crate::i18n::tr("stopping desktop video stream", "正在停止桌面视频流")
                            );
                            let _ = child.kill().await;
                            if let Some(mut producer) = producer.take() {
                                let _ = producer.kill().await;
                            }
                            break 'encoder_loop;
                        }
                    }
                    Some(()) = keyframe_rx.recv() => {
                        // The first AU of a fresh encoder is already an IDR.
                        // A running FFmpeg encoder emits one every configured
                        // GOP. Do not tear down capture on a transient queue
                        // overflow: wait for an admitted independent AU first.
                        if !direct && frames_this_run != 0 && recovery_deadline.is_none() {
                            awaiting_initial_idr = true;
                            recovery_deadline = Some(tokio::time::Instant::now()
                                + desktop_idr_recovery_timeout(cfg.gop, cfg.fps));
                            debug!(%display_id, "desktop recovery requested; waiting for periodic IDR");
                        }
                    }
                    _ = tokio::time::sleep_until(recovery_deadline.unwrap_or_else(tokio::time::Instant::now)),
                        if recovery_deadline.is_some() => {
                        warn!(%display_id, "desktop IDR recovery timed out; restarting encoder");
                        restart_for_keyframe = true;
                        break;
                    }
                    res = stdout.read(&mut buf) => {
                        match res {
                            Ok(0) => {
                                debug!(display = %display_id, encoder = enc_name, frames = frames_this_run, "{}", crate::i18n::tr("ffmpeg desktop stream EOF", "FFmpeg 桌面视频流已结束"));
                                break;
                            }
                            Ok(n) => {
                                stall_sleep.as_mut().reset(tokio::time::Instant::now() + STREAM_STALL_TIMEOUT);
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
                                        None,
                                    );
                                    if recovery_deadline.is_some() && !awaiting_initial_idr {
                                        recovery_deadline = None;
                                        debug!(%display_id, "desktop recovery IDR admitted without encoder restart");
                                    }
                                }
                            }
                            Err(e) => {
                                debug!(display = %display_id, "{}", crate::tr_fmt!("ffmpeg read error: {e}", "FFmpeg 读取错误：{e}"));
                                break;
                            }
                        }
                    }
                }
            }

            let _ = child.kill().await;

            if let Some(mut producer) = producer {
                let _ = producer.kill().await;
            }
            if restart_for_keyframe {
                continue;
            }
            if stalled && dma.is_some() && vaapi_low_power {
                warn!(%display_id, "{}", crate::i18n::tr("low-power VA-API stalled mid-stream; trying standard VA-API", "低功耗 VA-API 流中途卡顿；尝试标准 VA-API"));
                vaapi_low_power = false;
                continue;
            }
            if !measuring && stalled && !direct && backend != EncoderBackend::Software {
                warn!(%display_id, "{}", crate::i18n::tr("hardware desktop encoder stalled mid-stream; trying software", "硬件桌面编码器中途卡顿；尝试软件编码"));
                backend = EncoderBackend::Software;
                continue;
            }
            if frames_this_run == 0 && dma.is_some() && vaapi_low_power {
                warn!(%display_id, "{}", crate::i18n::tr("DMA-BUF low_power=1 produced 0 frames; retrying standard VA-API", "DMA-BUF low_power=1 未输出帧；重试标准 VA-API"));
                vaapi_low_power = false;
                continue;
            }
            if dma.take().is_some() || nvenc.take().is_some() {
                warn!(%display_id, frames_this_run, "{}", crate::i18n::tr("direct screencopy stopped; trying next capture path", "直通录屏已停止；尝试下一个采集路径"));
                continue;
            }
            if !measuring && frames_this_run == 0 && backend != EncoderBackend::Software {
                warn!(
                    display = %display_id,
                    encoder = enc_name,
                    "{}",
                    crate::i18n::tr("hardware desktop encoder produced 0 frames; falling back to software encoder", "硬件桌面编码器未输出任何帧；回退到软件编码器")
                );
                backend = EncoderBackend::Software;
                continue;
            }
            break;
        }
    })
}

