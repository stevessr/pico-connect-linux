mod args;
mod ffmpeg_loop;
mod native;

use std::sync::Arc;
use std::sync::atomic::AtomicU8;

use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use super::pipewire::{nvenc_encoder, run_gstreamer_pipewire_capture};
use super::{
    ACTIVE_DESKTOP_STREAMS, DesktopStreamGuard, native_desktop_requested, niri_gpu_candidate,
    prefer_native_screencopy, prefer_niri_pipewire, prefer_screencopy,
};
use crate::desktop::virtual_display::VirtualDisplayManager;
use crate::media::dynamic_packet::VideoPacketFormat;
use crate::media::encoder::{CaptureSource, VideoEncoderConfig};
use crate::transport::tcp::PeerSender;

pub(crate) use args::vaapi_hevc_lacks_pframes;
pub(super) use args::{OutputTransform, recorder_in_memory, rotation_of};
#[cfg(test)]
pub(super) use args::{
    direct_nvenc_args, dmabuf_args, should_skip_dmabuf_for_intel_hevc,
    vaapi_dmabuf_device_eligible,
};
#[cfg(all(test, any(native_qsv, native_vpl, all(native_svt_hevc, native_desktop))))]
pub(super) use native::run_qsv_until_fallback;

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
                crate::desktop::backend::primary()
                    .output_transform(&output)
                    .as_deref()
                    == Some("Normal")
                    && (native_desktop_requested() || nvenc_encoder(codec).is_some())
            })
            .await
            .unwrap_or(false)
        } else {
            false
        };
        let screencopy_output = managed_target.or(physical_output);
        #[allow(unused_mut)]
        let mut frame_index = sender.desktop_start_index();
        #[cfg(any(
            native_qsv,
            native_vpl,
            all(native_svt_hevc, native_desktop),
            native_vaapi,
            native_vulkan_video,
            native_desktop
        ))]
        {
            let Some((rx, next)) = native::try_native_backends(
                &display_id,
                screencopy_output.as_deref(),
                &video_channel,
                package_type,
                capture_source,
                &cfg,
                pad_right,
                &sender,
                keyframe_rx,
                &mut stop_rx,
                frame_index,
            )
            .await
            else {
                return;
            };
            keyframe_rx = rx;
            frame_index = next;
        }
        let wayfire_monitor = vdisp_mgr.uses_wayfire_monitor(&display_id).await;
        let resolved_capture = if wayfire_monitor {
            CaptureSource::PipeWire
        } else {
            match capture_source {
                CaptureSource::Auto if niri_gpu => CaptureSource::PipeWire,
                CaptureSource::Auto
                    if screencopy_output.is_some()
                        && (prefer_screencopy() || prefer_native_screencopy(cfg.backend)) =>
                {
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

        ffmpeg_loop::run_ffmpeg_loop(
            display_id,
            screencopy_output,
            effective_capture,
            video_channel,
            package_type,
            cfg,
            pad_right,
            sender,
            frame_index,
            keyframe_rx,
            stop_rx,
            measuring,
        )
        .await;
    })
}
