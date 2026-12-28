#[cfg(any(
    native_qsv,
    native_vpl,
    all(native_svt_hevc, native_desktop),
    native_vaapi,
    native_vulkan_video,
    native_desktop
))]
use std::sync::Arc;
#[cfg(any(
    native_qsv,
    native_vpl,
    all(native_svt_hevc, native_desktop),
    native_vaapi,
    native_vulkan_video,
    native_desktop
))]
use std::sync::atomic::AtomicU8;
#[cfg(any(native_qsv, native_vpl, all(native_svt_hevc, native_desktop)))]
use std::sync::atomic::Ordering;
#[cfg(any(native_qsv, native_vpl, all(native_svt_hevc, native_desktop)))]
use std::time::Duration;

#[cfg(any(
    native_qsv,
    native_vpl,
    all(native_svt_hevc, native_desktop),
    native_vaapi,
    native_vulkan_video,
    native_desktop
))]
use tokio::sync::{mpsc, watch};
#[cfg(any(native_qsv, native_vpl, native_desktop))]
use tracing::info;
#[cfg(any(
    native_qsv,
    native_vpl,
    all(native_svt_hevc, native_desktop),
    native_vaapi,
    native_vulkan_video,
    native_desktop
))]
use tracing::warn;

#[cfg(native_vaapi)]
use super::args::vaapi_dmabuf_device_eligible;
#[cfg(native_desktop)]
use super::super::{native_nvenc_device, prefer_native_screencopy};
#[cfg(native_qsv)]
use super::super::native_qsv_quality_enabled;
#[cfg(all(native_svt_hevc, native_desktop))]
use super::super::native_svt_hevc_enabled;
#[cfg(any(native_vaapi, native_vulkan_video, native_desktop))]
use super::super::native_transform;
#[cfg(native_vpl)]
use super::super::native_vpl_quality_enabled;
#[cfg(any(
    native_qsv,
    native_vpl,
    all(native_svt_hevc, native_desktop),
    native_vaapi,
    native_vulkan_video,
    native_desktop
))]
use crate::media::dynamic_packet::VideoPacketFormat;
#[cfg(any(
    native_qsv,
    native_vpl,
    all(native_svt_hevc, native_desktop),
    native_vaapi,
    native_vulkan_video
))]
use crate::media::encoder::EncoderBackend;
#[cfg(any(
    native_qsv,
    native_vpl,
    all(native_svt_hevc, native_desktop),
    native_vaapi,
    native_vulkan_video,
    native_desktop
))]
use crate::media::encoder::{CaptureSource, VideoEncoderConfig};
#[cfg(any(native_qsv, native_vpl, native_vaapi, native_vulkan_video, native_desktop))]
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
#[cfg(any(
    native_qsv,
    native_vpl,
    all(native_svt_hevc, native_desktop),
    native_vaapi,
    native_vulkan_video,
    native_desktop
))]
use crate::transport::tcp::PeerSender;

// Return the feedback receiver and cursor only for an actual encoder fallback.
// While a connector is missing, release GPU/worker resources between probes.
#[cfg(any(native_qsv, native_vpl, all(native_svt_hevc, native_desktop)))]
pub(in crate::desktop::capture) async fn run_qsv_until_fallback(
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

#[cfg(any(
    native_qsv,
    native_vpl,
    all(native_svt_hevc, native_desktop),
    native_vaapi,
    native_vulkan_video,
    native_desktop
))]
#[allow(clippy::too_many_arguments, unused_variables, unused_mut)]
pub(super) async fn try_native_backends(
    display_id: &str,
    screencopy_output: Option<&str>,
    video_channel: &Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    capture_source: CaptureSource,
    cfg: &VideoEncoderConfig,
    pad_right: u32,
    sender: &PeerSender,
    mut keyframe_rx: mpsc::Receiver<()>,
    stop_rx: &mut watch::Receiver<bool>,
    mut frame_index: u32,
) -> Option<(mpsc::Receiver<()>, u32)> {
    #[cfg(native_qsv)]
    if native_qsv_quality_enabled(capture_source, cfg.backend, cfg.device.as_deref())
        && (cfg.codec == VideoCodecType::KH265
            || (!cfg.bit_depth_10 && cfg.codec == VideoCodecType::KH264))
        && let Some(output) = screencopy_output
        && !std::env::var("PICO_NATIVE_SHM_OUTPUTS")
            .is_ok_and(|names| names.split(',').any(|name| name.trim() == output))
    {
        let sender_qsv = sender.clone();
        let config = cfg.clone();
        let ch = video_channel.clone();
        let stop = stop_rx.clone();
        let name = output.to_owned();
        let (rx, next) = run_qsv_until_fallback(
            output,
            sender,
            video_channel,
            stop_rx,
            keyframe_rx,
            frame_index,
            move |rx, index| {
                crate::desktop::native_qsv::run(
                    &name,
                    &config,
                    pad_right,
                    sender_qsv.for_desktop_encoder(EncoderBackend::Qsv, config.device.as_deref()),
                    ch.clone(),
                    package_type,
                    stop.clone(),
                    rx,
                    index,
                )
            },
        )
        .await?;
        keyframe_rx = rx;
        frame_index = next;
    }
    #[cfg(native_vpl)]
    if native_vpl_quality_enabled(capture_source, cfg.backend, cfg.device.as_deref())
        && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
        && matches!(
            cfg.codec,
            VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1
        )
        && let Some(output) = screencopy_output
        && !std::env::var("PICO_NATIVE_SHM_OUTPUTS")
            .is_ok_and(|names| names.split(',').any(|name| name.trim() == output))
    {
        let sender_vpl = sender.clone();
        let config = cfg.clone();
        let ch = video_channel.clone();
        let stop = stop_rx.clone();
        let name = output.to_owned();
        let (rx, next) = run_qsv_until_fallback(
            output,
            sender,
            video_channel,
            stop_rx,
            keyframe_rx,
            frame_index,
            move |rx, index| {
                crate::desktop::native_vpl::run(
                    &name,
                    &config,
                    pad_right,
                    sender_vpl.for_desktop_encoder(EncoderBackend::Vpl, config.device.as_deref()),
                    ch.clone(),
                    package_type,
                    stop.clone(),
                    rx,
                    index,
                )
            },
        )
        .await?;
        keyframe_rx = rx;
        frame_index = next;
    }
    #[cfg(all(native_svt_hevc, native_desktop))]
    if native_svt_hevc_enabled(capture_source, cfg.backend, cfg.codec)
        && let Some(output) = screencopy_output
    {
        let sender_svt = sender.clone();
        let config = cfg.clone();
        let ch = video_channel.clone();
        let stop = stop_rx.clone();
        let name = output.to_owned();
        let (rx, next) = run_qsv_until_fallback(
            output,
            sender,
            video_channel,
            stop_rx,
            keyframe_rx,
            frame_index,
            move |rx, index| {
                crate::desktop::native_svt_hevc::run(
                    &name,
                    &config,
                    sender_svt.for_desktop_encoder(EncoderBackend::Svt, None),
                    ch.clone(),
                    package_type,
                    stop.clone(),
                    rx,
                    index,
                )
            },
        )
        .await?;
        keyframe_rx = rx;
        frame_index = next;
    }
    #[cfg(native_vaapi)]
    if matches!(
        capture_source,
        CaptureSource::Auto | CaptureSource::Screencopy
    ) && cfg.backend == EncoderBackend::Vaapi
        && vaapi_dmabuf_device_eligible(cfg.device.as_deref())
        && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
        && matches!(
            cfg.codec,
            VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1
        )
        && std::env::var_os("PICO_NATIVE_VAAPI").is_none_or(|v| v != "0")
        && let Some(output) = screencopy_output.map(str::to_owned)
    {
        let name = output.clone();
        let rotation = tokio::task::spawn_blocking(move || {
            native_transform(&crate::desktop::backend::primary().output_transform(&name)?)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(0);
        if rotation < 4 {
            let sender_va = sender.for_desktop_encoder(EncoderBackend::Vaapi, cfg.device.as_deref());
            let config = cfg.clone();
            let ch = video_channel.clone();
            let stop = stop_rx.clone();
            let mut rx = keyframe_rx;
            let mut next = frame_index;
            let res = tokio::task::spawn_blocking(move || {
                let r = crate::desktop::native_vaapi::run(
                    &output,
                    &config,
                    pad_right,
                    rotation,
                    sender_va,
                    ch,
                    package_type,
                    stop,
                    &mut rx,
                    &mut next,
                );
                (r, rx, next)
            })
            .await;
            if let Ok((r, rx_back, next_idx)) = res {
                keyframe_rx = rx_back;
                frame_index = next_idx;
                if r.is_ok() || *stop_rx.borrow() || stop_rx.has_changed().is_err() {
                    return None;
                }
                warn!(%display_id, err = %r.unwrap_err(), "native VA-API failed; falling back to wf-recorder");
            } else {
                return None;
            }
        }
    }
    #[cfg(native_vulkan_video)]
    if matches!(
        capture_source,
        CaptureSource::Auto | CaptureSource::Screencopy
    ) && cfg.backend == EncoderBackend::Vulkan
        && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
        && matches!(
            cfg.codec,
            VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1
        )
        && std::env::var_os("PICO_NATIVE_VULKAN_VIDEO").is_none_or(|v| v != "0")
        && let Some(output) = screencopy_output.map(str::to_owned)
    {
        let name = output.clone();
        let rotation = tokio::task::spawn_blocking(move || {
            native_transform(&crate::desktop::backend::primary().output_transform(&name)?)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(0);
        if rotation < 4 {
            let sender_vk =
                sender.for_desktop_encoder(EncoderBackend::Vulkan, cfg.device.as_deref());
            let config = cfg.clone();
            let ch = video_channel.clone();
            let stop = stop_rx.clone();
            let mut rx = keyframe_rx;
            let mut next = frame_index;
            let res = tokio::task::spawn_blocking(move || {
                let r = crate::desktop::native_vulkan_video::run(
                    &output,
                    &config,
                    pad_right,
                    rotation,
                    sender_vk,
                    ch,
                    package_type,
                    stop,
                    &mut rx,
                    &mut next,
                );
                (r, rx, next)
            })
            .await;
            if let Ok((r, rx_back, next_idx)) = res {
                keyframe_rx = rx_back;
                frame_index = next_idx;
                if r.is_ok() || *stop_rx.borrow() || stop_rx.has_changed().is_err() {
                    return None;
                }
                warn!(%display_id, err = %r.unwrap_err(), "native Vulkan Video failed; falling back to FFmpeg");
            } else {
                return None;
            }
        }
    }
    #[cfg(native_desktop)]
    if matches!(
        capture_source,
        CaptureSource::Auto | CaptureSource::Screencopy
    ) && native_nvenc_device(cfg.device.as_deref())
        && prefer_native_screencopy(cfg.backend)
        && (!cfg.bit_depth_10
            || (cfg!(desktop_color_shader) && cfg.codec == VideoCodecType::KH265))
        && matches!(
            cfg.codec,
            VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1
        )
        && let Some(output) = screencopy_output
    {
        let name = output.to_owned();
        let transform = tokio::task::spawn_blocking(move || {
            native_transform(&crate::desktop::backend::primary().output_transform(&name)?)
        })
        .await
        .ok()
        .flatten();
        if let Some(transform) = transform {
            let dma = cfg.nvenc_vulkan_fallback
                && std::env::var_os("PICO_NATIVE_DMABUF").is_none_or(|v| v != "0")
                && !std::env::var("PICO_NATIVE_SHM_OUTPUTS")
                    .is_ok_and(|names| names.split(',').any(|name| name.trim() == output));
            for use_dma in [true, false] {
                if use_dma && !dma {
                    continue;
                }
                info!(%display_id, %output, use_dma, transform, pad_right, width = cfg.width, height = cfg.height, fps = cfg.fps, bitrate_kbps = cfg.bitrate_kbps, "{}", crate::i18n::tr("trying portal-free native niri screencopy / NVENC", "正在尝试免门户的原生 niri 屏幕采集 / NVENC"));
                frame_index = crate::desktop::native_desktop::run_source(
                    crate::desktop::native_desktop::Source::Wayland(output.to_owned()),
                    cfg.clone(),
                    sender.clone(),
                    video_channel.clone(),
                    package_type,
                    stop_rx,
                    &mut keyframe_rx,
                    frame_index,
                    use_dma,
                    pad_right,
                    transform,
                )
                .await;
                if *stop_rx.borrow() || stop_rx.has_changed().is_err() {
                    return None;
                }
            }
            warn!(%display_id, "{}", crate::i18n::tr("native niri capture failed; falling back to existing screencopy", "原生 niri 采集失败；正在回退至原有屏幕采集路径"));
        }
    }
    Some((keyframe_rx, frame_index))
}
