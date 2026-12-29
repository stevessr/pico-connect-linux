mod direct;
mod fallback;
mod wire;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

use tokio::sync::{mpsc, watch};

use super::hub::VrTrackingHub;
use super::types::VrFrameSource;
use crate::media::dynamic_packet::VideoPacketFormat;
use crate::media::encoder::VideoEncoderConfig;
use crate::transport::tcp::PeerSender;

pub(super) use wire::{EncodedStereoGate, EyePacket, FramePoseMeta, StereoWire, package_shm_eye_parts};
#[cfg(test)]
pub(super) use direct::{ensure_bytes_mut, read_exact_into_bytes_mut};
#[cfg(test)]
pub(super) use fallback::{fallback_rate_due, render_vr_horizon_frame};
#[cfg(test)]
pub(super) use wire::{DriverOrder, package_shm_eye, package_shm_eye_slice};

/// Spawn synchronized dual-eye VR streaming (`left_eye` + `right_eye`):
/// - Primary path: zero-copy Vulkan->CUDA->NVENC inside `driver_pico_linux.so` streaming compressed
///   bitstreams + exact render-time pose directly over `vr-encoded.sock` (ZERO FFmpeg, ZERO CPU copy!).
/// - Automatic fallback: if no direct NVENC frames arrive within 2s (e.g. AMD/Intel GPU or `TestScene`),
///   transparently starts the legacy `vr-frames.shm` + VAAPI/SW fallback pipeline.
#[allow(clippy::too_many_arguments)]
pub fn spawn_vr_stereo_streamer(
    left_channel: Arc<AtomicU8>,
    right_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    frame_source: VrFrameSource,
    per_eye_cfg: VideoEncoderConfig,
    hub: Arc<VrTrackingHub>,
    sender: PeerSender,
    left_kf_rx: mpsc::Receiver<()>,
    right_kf_rx: mpsc::Receiver<()>,
    stop_rx: watch::Receiver<bool>,
) {
    spawn_vr_stereo_streamer_at(
        left_channel, right_channel, package_type, frame_source, per_eye_cfg, hub, sender,
        left_kf_rx, right_kf_rx, stop_rx, None, Arc::new(std::sync::Mutex::new(StereoWire::default())),
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_vr_stereo_streamer_at(
    left_channel: Arc<AtomicU8>,
    right_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    frame_source: VrFrameSource,
    mut per_eye_cfg: VideoEncoderConfig,
    hub: Arc<VrTrackingHub>,
    sender: PeerSender,
    mut left_kf_rx: mpsc::Receiver<()>,
    mut right_kf_rx: mpsc::Receiver<()>,
    stop_rx: watch::Receiver<bool>,
    encoded_path: Option<PathBuf>,
    wire: Arc<std::sync::Mutex<StereoWire>>,
) {
    per_eye_cfg.width = per_eye_cfg.width.clamp(320, 8192) & !1;
    per_eye_cfg.height = per_eye_cfg.height.clamp(320, 8192) & !1;
    per_eye_cfg.fps = per_eye_cfg.fps.clamp(30, 144);

    let (fb_stop_tx, fb_stop_rx) = watch::channel(false);
    let (fb_lkf_tx, fb_lkf_rx) = mpsc::channel::<()>(8);
    let (fb_rkf_tx, fb_rkf_rx) = mpsc::channel::<()>(8);

    // Forward keyframe requests to BOTH direct in-driver NVENC (zero-restart IDR) AND fallback encoders
    {
        let hub_kf = Arc::clone(&hub);
        let mut stop_kf = stop_rx.clone();
        let fb_stop_tx_c = fb_stop_tx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = stop_kf.changed() => {
                        if res.is_err() || *stop_kf.borrow() {
                            let _ = fb_stop_tx_c.send(true);
                            break;
                        }
                    }
                    msg = left_kf_rx.recv() => {
                        if msg.is_none() {
                            break;
                        }
                        hub_kf.request_vr_keyframe();
                        let _ = fb_lkf_tx.try_send(());
                    }
                    msg = right_kf_rx.recv() => {
                        if msg.is_none() {
                            break;
                        }
                        hub_kf.request_vr_keyframe();
                        let _ = fb_rkf_tx.try_send(());
                    }
                }
            }
        });
    }

    // Primary zero-copy receiver: reads directly-encoded NVENC eye frames from `vr-encoded.sock`
    let try_direct = frame_source != VrFrameSource::TestScene && per_eye_cfg.direct_nvenc();
    if try_direct {
        direct::spawn_direct_receiver(
            Arc::clone(&left_channel),
            Arc::clone(&right_channel),
            package_type,
            per_eye_cfg.fps,
            Arc::clone(&hub),
            sender.clone(),
            encoded_path,
            Arc::clone(&wire),
            fb_stop_tx.clone(),
            stop_rx.clone(),
        );
    }

    fallback::spawn_fallback_pipeline(
        try_direct,
        left_channel,
        right_channel,
        package_type,
        frame_source,
        per_eye_cfg,
        hub,
        sender,
        fb_lkf_rx,
        fb_rkf_rx,
        fb_stop_rx,
        stop_rx,
        wire,
    );
}
