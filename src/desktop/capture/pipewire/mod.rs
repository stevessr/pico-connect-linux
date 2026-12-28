mod direct_gst;
mod ffmpeg_fallback;
mod pipeline;

pub use pipeline::{
    NvencEncoder, NvencInput, NvencPipeline, missing_pipewire_target, nvenc_encoder, nvenc_gst_args,
};
pub(crate) use pipeline::{
    GdpFrames, die_with_parent, gst_element_available, keyframe_interval, nvenc_low_latency_props,
    vaapi_gst_args,
};
pub(super) use pipeline::{inherit_portal_fd, supports_gst_nvenc, vbv_kbps};
#[cfg(test)]
pub(super) use direct_gst::insert_gdp_framing;
#[cfg(test)]
pub(super) use ffmpeg_fallback::{pipewire_encoder, pipewire_input_caps};

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tracing::warn;

use crate::desktop::virtual_display::{PipeWireSource, VirtualDisplayManager};
use crate::media::dynamic_packet::VideoPacketFormat;
use crate::media::encoder::{EncoderBackend, VideoEncoderConfig, effective_backend};
#[cfg(native_desktop)]
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;

enum Step {
    Continue,
    Stop(bool),
}

struct StreamState {
    display_id: String,
    vdisp_mgr: VirtualDisplayManager,
    physical_output: Option<String>,
    video_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    cfg: VideoEncoderConfig,
    sender: PeerSender,
    start_index: u32,
    fallback_screencopy: bool,
    measuring: bool,
    wayfire_monitor: bool,
    cuda_scale: bool,
    out_w: u32,
    out_h: u32,
    backend: EncoderBackend,
    frame_index: u32,
    last_kf_restart: Instant,
    skip_portal_fd: bool,
    portal_reopens: u32,
    reconnect: Reconnect,
    import_dmabuf: bool,
    direct_gst_nvenc: Option<NvencEncoder>,
    // GPU-resident DMA-BUF -> GL -> NVENC; turned off for this stream if it yields no frames.
    nv_zero_copy: bool,
    hdr_test_frame: Option<std::path::PathBuf>,
    tried_vaapi_gst: bool,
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
    let backend = effective_backend(cfg.backend);
    let measuring = sender.benchmark_origin.is_some();
    let wayfire_monitor = vdisp_mgr.uses_wayfire_monitor(&display_id).await;
    let has_gdp = backend == EncoderBackend::Nvenc && gst_element_available("gdppay");
    let direct_gst_nvenc = if supports_gst_nvenc(&cfg, backend, has_gdp) {
        nvenc_encoder(cfg.codec)
    } else {
        None
    };
    let nv_zero_copy = direct_gst_nvenc.is_some();
    let cuda_scale = direct_gst_nvenc.is_some() && gst_element_available("cudaconvertscale");
    // The headset was told this size; the encoder always outputs exactly it.
    let (out_w, out_h) = (cfg.width.max(2) & !1, cfg.height.max(2) & !1);
    #[cfg(native_desktop)]
    let pw_transform = physical_output
        .as_ref()
        .and_then(|name| {
            super::native_transform(&crate::desktop::backend::primary().output_transform(name)?)
        })
        .unwrap_or(0);
    #[cfg(native_desktop)]
    let try_native = super::native_nvenc_device(cfg.device.as_deref())
        && std::env::var_os("PICO_NATIVE_DESKTOP").is_none_or(|v| v != "0")
        && backend == EncoderBackend::Nvenc
        && (!cfg.bit_depth_10 || (cfg!(desktop_color_shader) && cfg.codec == VideoCodecType::KH265))
        && (package_type.legacy_dynamic || !super::hdr_test::hdr_test_mode())
        && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1);
    #[cfg(native_desktop)]
    let mut native_attempts = if try_native {
        if cfg.nvenc_vulkan_fallback && std::env::var_os("PICO_NATIVE_DMABUF").is_none_or(|v| v != "0") { 2 } else { 1 }
    } else { 0 };
    #[cfg(any(native_vpl, native_qsv, native_vaapi, native_vulkan_video))]
    let mut tried_non_nvenc_native = false;

    let mut state = StreamState {
        display_id,
        vdisp_mgr,
        physical_output,
        video_channel,
        package_type,
        cfg,
        sender,
        start_index,
        fallback_screencopy,
        measuring,
        wayfire_monitor,
        cuda_scale,
        out_w,
        out_h,
        backend,
        frame_index: start_index,
        last_kf_restart: Instant::now() - Duration::from_secs(5),
        skip_portal_fd: false,
        portal_reopens: 0,
        reconnect: Reconnect::new(),
        import_dmabuf: false,
        direct_gst_nvenc,
        nv_zero_copy,
        hdr_test_frame: None,
        tried_vaapi_gst: false,
    };

    while !*stop_rx.borrow() && stop_rx.has_changed().is_ok() {
        let pw = match state.vdisp_mgr.open_pipewire_source(&state.display_id).await {
            Some(src) => src,
            None if state.measuring || state.wayfire_monitor => return false,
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
                    warn!(display = %state.display_id, "{}", crate::i18n::tr("PipeWire source unavailable on pipeline launch", "启动管线时 PipeWire 采集源不可用"));
                    return state.fallback_screencopy && state.frame_index == state.start_index;
                }
            },
        };

        #[cfg(native_desktop)]
        if native_attempts > 0 && pw.crop.is_none_or(|c| c.is_empty()) {
            let dma = native_attempts == 2;
            native_attempts -= 1;
            tracing::info!(display = %state.display_id, dma, pad_right, transform = pw_transform, "{}", crate::i18n::tr("trying native PipeWire / NVENC desktop", "正在尝试原生 PipeWire / NVENC 桌面串流"));
            state.frame_index = crate::desktop::native_desktop::run_source(
                crate::desktop::native_desktop::Source::PipeWire(pw),
                state.cfg.clone(),
                state.sender.clone(),
                state.video_channel.clone(),
                state.package_type,
                stop_rx,
                keyframe_rx,
                state.frame_index,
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
            && matches!(state.cfg.backend, EncoderBackend::Vpl | EncoderBackend::Qsv | EncoderBackend::Vaapi | EncoderBackend::Vulkan)
        {
            tried_non_nvenc_native = true;
            let rotation = state
                .physical_output
                .as_ref()
                .and_then(|name| {
                    super::native_transform(&crate::desktop::backend::primary().output_transform(name)?)
                })
                .unwrap_or(0);
            if rotation < 4 {
                let b = state.cfg.backend;
                let config = state.cfg.clone();
                let ch = state.video_channel.clone();
                let stop = stop_rx.clone();
                let s = state.sender.for_desktop_encoder(b, state.cfg.device.as_deref());
                let pkg = state.package_type;
                let (rx_tx, rx_rx) = tokio::sync::oneshot::channel();
                let mut rx_moved = std::mem::replace(keyframe_rx, tokio::sync::mpsc::channel(1).1);
                let mut next = state.frame_index;
                let joined = tokio::task::spawn_blocking(move || {
                    let res = match b {
                        #[cfg(native_vpl)]
                        EncoderBackend::Vpl => crate::desktop::native_vpl::run_pipewire(pw, &config, pad_right, rotation, s, ch, pkg, &stop, &mut rx_moved, &mut next),
                        #[cfg(native_qsv)]
                        EncoderBackend::Qsv => crate::desktop::native_qsv::run_pipewire(pw, &config, pad_right, rotation, s, ch, pkg, &stop, &mut rx_moved, &mut next),
                        #[cfg(native_vaapi)]
                        EncoderBackend::Vaapi => crate::desktop::native_vaapi::run_pipewire(pw, &config, pad_right, rotation, s, ch, pkg, &stop, &mut rx_moved, &mut next),
                        #[cfg(native_vulkan_video)]
                        EncoderBackend::Vulkan => crate::desktop::native_vulkan_video::run_pipewire(pw, &config, pad_right, rotation, s, ch, pkg, &stop, &mut rx_moved, &mut next),
                        _ => Err(anyhow::anyhow!("native PipeWire backend unavailable")),
                    };
                    let _ = rx_tx.send(rx_moved);
                    (res, next)
                }).await;
                if let Ok(rx_back) = rx_rx.await {
                    *keyframe_rx = rx_back;
                }
                if let Ok((res, next_idx)) = joined {
                    state.frame_index = next_idx;
                    if *stop_rx.borrow() { return false; }
                    if res.is_ok() { return false; }
                    warn!(display = %state.display_id, backend = ?b, err = %res.unwrap_err(), "native PipeWire DMA-BUF encoder failed; falling back");
                }
                continue;
            }
        }
        let use_fd = pw.pw_fd.is_some() && (!state.skip_portal_fd || pw.portal_fd_required);

        // ---- FAST PATH: Single-process GStreamer PipeWire -> CUDA -> NVENC (zero CPU convert/scale!) ----
        if let Some(encoder) = state.direct_gst_nvenc {
            match direct_gst::run_nvenc_gst_attempt(&mut state, pw, encoder, use_fd, keyframe_rx, stop_rx).await {
                Step::Continue => continue,
                Step::Stop(ret) => return ret,
            }
        }

        // ---- FAST PATH 2: Single-process GStreamer PipeWire DMA-BUF -> vapostproc -> va*enc -> gdppay ----
        if let Some(va_args) = direct_gst::vaapi_gst_pipeline(&state, &pw, use_fd) {
            match direct_gst::run_vaapi_gst_attempt(&mut state, pw, use_fd, va_args, keyframe_rx, stop_rx).await {
                Step::Continue => continue,
                Step::Stop(ret) => return ret,
            }
        }

        // ---- FALLBACK PATH: PipeWire (GStreamer) -> FFmpeg (VA-API / Software / AV1) ----
        match ffmpeg_fallback::run_ffmpeg_attempt(&mut state, pw, use_fd, keyframe_rx, stop_rx).await {
            Step::Continue => continue,
            Step::Stop(ret) => return ret,
        }
    }
    false
}

/// A stream that was delivering frames and then ended (EOF or a read error) without being
/// stopped: its PipeWire node went away, e.g. the physical-monitor ScreenCast session was
/// re-opened for another display or KWin restarted the stream. Open the source again (it
/// resolves the current node) instead of leaving the headset on a frozen picture, at most a
/// few times a minute.
pub(super) struct Reconnect {
    pub(super) recent: VecDeque<Instant>,
}

impl Reconnect {
    const WINDOW: Duration = Duration::from_secs(60);
    pub(super) const MAX_PER_WINDOW: usize = 5;

    pub(super) fn new() -> Self {
        Self {
            recent: VecDeque::new(),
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
