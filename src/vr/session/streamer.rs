use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::hub::VrTrackingHub;
use super::shm_encoder;
use super::types::{VrFrameSource, now_ms, now_ns, sdk_1067_pose_timestamp};
use crate::media::dynamic_packet::{
    DynamicExtension, PicoDynamicHeader, PoseHeader, VideoPacketFormat,
};
use crate::media::encoder::VideoEncoderConfig;
use crate::proto::ps_rpc::package_config::PackageType;
use crate::transport::tcp::PeerSender;
use crate::vr::steamvr_bridge::{
    ENCODED_MAGIC, EncodedEyePacketHeader, SteamVrShmReader, encoded_socket_path,
};

/// Exact render/capture-time pose metadata paired 1:1 with each raw frame sent into the encoder,
/// ensuring accurate HMD Asynchronous TimeWarp (ATW) and exact left/right `frame_index` pairing!
#[derive(Clone, Copy)]
pub(super) struct FramePoseMeta {
    pub(super) frame_index: u32,
    pub(super) pose: PoseHeader,
    pub(super) pose_ts: i64,
    pub(super) capture_ns: i64,
    /// PC wall-clock epoch ms when the frame was captured/generated, for local latency stats.
    pub(super) capture_ms: i64,
    /// Monotonic capture/generation timestamp for queue-age diagnostics.
    pub(super) captured_at: Option<Instant>,
    pub(super) gaze: [f32; 2],
}

// A driver can recreate NVENC and reset its counter without replacing the
// headset's streams. Number both eyes at the same admission point, not at
// encoder startup. Raw packets have no wire header and stay byte-identical.
#[derive(Default)]
pub(super) struct StereoWire {
    pub(super) direct: bool,
    pub(super) last: u32,
}

impl StereoWire {
    pub(super) fn submit(&mut self, direct: bool, joint_idr: bool, kind: PackageType,
              mut eyes: [Bytes; 2], enqueue: impl FnOnce([Bytes; 2]) -> bool) -> bool {
        if (self.direct && !direct) || ((self.direct != direct || self.last == 0) && !joint_idr) {
            return false;
        }
        let index = self.last.wrapping_add(1).max(1);
        if matches!(kind, PackageType::KDynamic | PackageType::KDynamicExtension) {
            for eye in &mut eyes {
                let Some(old) = eye.first_chunk::<4>() else { return false; };
                if u32::from_be_bytes(*old) != index {
                    let mut bytes = std::mem::take(eye).try_into_mut()
                        .unwrap_or_else(|b| bytes::BytesMut::from(b.as_ref()));
                    bytes[..4].copy_from_slice(&index.to_be_bytes());
                    *eye = bytes.freeze();
                }
            }
        }
        if !enqueue(eyes) { return false; }
        self.last = index;
        self.direct = direct;
        true
    }
}

#[derive(Default)]
pub(super) struct DriverOrder(Option<u32>);

impl DriverOrder {
    pub(super) fn accept(&mut self, index: u32, joint_idr: bool) -> bool {
        // Older drivers restart at 1 when recreating NVENC. A socket
        // reconnect gets its own DriverOrder but keeps the wire sequence.
        if let Some(last) = self.0 {
            let delta = index.wrapping_sub(last);
            if (!joint_idr && index != last.wrapping_add(1).max(1))
                || delta == 0 || (delta >= 1 << 31 && !(joint_idr && index <= 1))
            {
                return false;
            }
        }
        self.0 = Some(index);
        true
    }
}

#[derive(Default)]
pub(super) struct EncodedStereoGate {
    channels: [u8; 2],
    pub(super) ready: bool,
    requested_at: Option<Instant>,
}

impl EncodedStereoGate {
    /// After Unix reconnect, channel change (including between the eyes), or
    /// queue rejection, neither reference chain is usable without a joint IDR.
    pub(super) fn admit(&mut self, left: [u8; 2], right: [u8; 2], joint_idr: bool) -> bool {
        if self.channels != right || left != right {
            self.channels = right;
            self.ready = false;
        }
        if left != right || right.contains(&0) || right[0] == right[1] {
            return false;
        }
        self.ready |= joint_idr;
        self.ready
    }

    // Retry even when the gate is closed. A second overflow during the old
    // 500 ms cooldown otherwise waited for the next GOP or the global TCP tick.
    pub(super) fn request_due(&mut self, now: Instant) -> bool {
        self.ready = false;
        if self.channels.contains(&0) || self.channels[0] == self.channels[1]
            || self.requested_at.is_some_and(|t| now.duration_since(t) < Duration::from_millis(150))
        {
            return false;
        }
        self.requested_at = Some(now);
        true
    }
}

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
        let lch = Arc::clone(&left_channel);
        let rch = Arc::clone(&right_channel);
        let hub_c = Arc::clone(&hub);
        let sender_c = sender.clone();
        let wire_c = Arc::clone(&wire);
        let direct_stop = stop_rx.clone();
        let fb_stop_tx_c = fb_stop_tx.clone();
        let fps = per_eye_cfg.fps;
        hub.spawn_encoded_receiver(encoded_path.unwrap_or_else(encoded_socket_path), stop_rx.clone(), move |listener| async move {
            let mut logged_first_pair = false;
            let mut stat_admitted = 0_u64;
            let mut logged_unbound = false;
            let mut stat_frames_l: u64 = 0;
            let mut stat_bytes_l: u64 = 0;
            let mut last_stat_at = Instant::now();

            while let Ok((mut stream, _)) = listener.accept().await {
                info!("{}", crate::i18n::tr("driver_pico_linux.so connected to vr-encoded.sock (zero-copy NVENC active!)", "driver_pico_linux.so 已连接到 vr-encoded.sock（零拷贝 NVENC 已激活！）"));
                hub_c.request_vr_keyframe();
                let mut gate = EncodedStereoGate {
                    requested_at: Some(Instant::now()), ..Default::default()
                };
                let mut order = DriverOrder::default();
                let mut pending_left = None::<(EncodedEyePacketHeader, [u8; 2], Bytes)>;
                let mut hdr_buf = [0u8; std::mem::size_of::<EncodedEyePacketHeader>()];
                let mut rx_slab = BytesMut::with_capacity(256 * 1024);

                loop {
                    if stream.read_exact(&mut hdr_buf).await.is_err() {
                        break;
                    }
                    let hdr: EncodedEyePacketHeader =
                        unsafe { std::ptr::read_unaligned(hdr_buf.as_ptr() as *const _) };
                    if hdr.magic != ENCODED_MAGIC
                        || hdr.eye != u32::from(pending_left.is_some())
                        || hdr.payload_len == 0
                        || hdr.payload_len > 16 * 1024 * 1024
                    {
                        warn!(magic = format_args!("{:#x}", hdr.magic), len = hdr.payload_len, "{}", crate::i18n::tr("invalid vr-encoded.sock header", "无效的 vr-encoded.sock 帧头"));
                        break;
                    }
                    let payload_len = hdr.payload_len as usize;
                    let channels = [lch.load(Ordering::Acquire), rch.load(Ordering::Acquire)];
                    let pose = PoseHeader {
                        orientation: hdr.orientation,
                        position: hdr.position,
                    };
                    let pose_ts = if hdr.pose_ts_ns > 0 {
                        hdr.pose_ts_ns
                    } else {
                        now_ns()
                    };
                    let cap_ts = if hdr.capture_ts_ns > 0 {
                        hdr.capture_ts_ns
                    } else {
                        now_ns()
                    };

                    rx_slab.clear();
                    match package_type.kind {
                        PackageType::KDynamicExtension => {
                            let exts = [
                                DynamicExtension::LayerInfo(pose),
                                DynamicExtension::TimeStatics {
                                    pose_generated_timestamp_ns: if package_type.legacy_dynamic { sdk_1067_pose_timestamp(hdr.pose_ts_ns) } else { pose_ts },
                                    capture_start_timestamp_ns: if package_type.legacy_dynamic { 0 } else { cap_ts },
                                    present_time_cost_ns: 0,
                                },
                                DynamicExtension::CodecInfo {
                                    start_timestamp_ms: hdr.encode_start_ms,
                                    finish_timestamp_ms: hdr.encode_finish_ms,
                                },
                                DynamicExtension::GazePoint2D {
                                    x: hdr.gaze[0],
                                    y: hdr.gaze[1],
                                },
                            ];
                            package_type.write_extensions_header_into(
                                &mut rx_slab,
                                hdr.frame_index,
                                &exts,
                                payload_len,
                            );
                        }
                        PackageType::KRaw => {
                            if rx_slab.capacity() < payload_len {
                                rx_slab.reserve(payload_len.max(256 * 1024));
                            }
                        }
                        _ => {
                            let (timestamp_ns, stat_encode_start, stat_encode_finish) =
                                if package_type.legacy_dynamic {
                                    let ts = if hdr.pose_ts_ns > 0 {
                                        hdr.pose_ts_ns
                                    } else {
                                        0
                                    };
                                    let render_cost =
                                        hub_c.measure_render_time_ms(ts, hdr.encode_start_ms);
                                    let enc_cost = hdr
                                        .encode_finish_ms
                                        .saturating_sub(hdr.encode_start_ms)
                                        .clamp(1, 500)
                                        as u32;
                                    (ts, render_cost, enc_cost)
                                } else {
                                    (pose_ts, 0, 0)
                                };
                            let ph = PicoDynamicHeader {
                                frame_index: hdr.frame_index,
                                pose,
                                gaze_x: hdr.gaze[0],
                                gaze_y: hdr.gaze[1],
                                timestamp_ns,
                                stat_encode_start,
                                stat_encode_finish,
                                stat_present_cost: 0,
                            };
                            let need = PicoDynamicHeader::header_size(package_type.legacy_dynamic)
                                + payload_len;
                            if rx_slab.capacity() < need {
                                rx_slab.reserve(need.max(256 * 1024));
                            }
                            ph.write_header_versioned(&mut rx_slab, package_type.legacy_dynamic);
                        }
                    }
                    if read_exact_into_bytes_mut(&mut stream, &mut rx_slab, payload_len)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    let pkt = rx_slab.split().freeze();

                    if hdr.eye == 0 {
                        pending_left = Some((hdr, channels, pkt));
                        continue;
                    }
                    // SendEncodedStereoLocked writes L then R for one index.
                    // Never publish a partial pair, including at Unix EOF.
                    let Some((left, bound, left_pkt)) = pending_left.take() else { break };
                    if left.frame_index != hdr.frame_index || left.codec != hdr.codec
                        || left.width != hdr.width || left.height != hdr.height
                    {
                        warn!("vr-encoded.sock stereo metadata mismatch");
                        break;
                    }
                    if channels.contains(&0) && !logged_unbound {
                        logged_unbound = true;
                        debug!("{}", crate::i18n::tr("dropping VR frames until the HMD binds the eye streams (SetStreamingSessionParamResponse)", "头显绑定双眼视频流前暂时丢弃 VR 帧（SetStreamingSessionParamResponse）"));
                    }
                    let joint_idr = (left.flags & hdr.flags & 1) != 0;
                    let queued = order.accept(hdr.frame_index, joint_idr)
                        && gate.admit(bound, channels, joint_idr)
                        && {
                            let mut wire = wire_c.lock().unwrap();
                            let switching = !wire.direct;
                            if *direct_stop.borrow() || direct_stop.has_changed().is_err() { return; }
                            let ok = channels == [lch.load(Ordering::Acquire), rch.load(Ordering::Acquire)]
                                && wire.submit(true, joint_idr, package_type.kind, [left_pkt, pkt],
                                |[l, r]| sender_c.try_send_stereo_pair(
                                    (channels[0], l), (channels[1], r), joint_idr, fps,
                                ));
                            if switching && ok { let _ = fb_stop_tx_c.send(true); }
                            ok
                        };
                    if !queued && gate.request_due(Instant::now()) {
                        hub_c.request_vr_keyframe();
                    }
                    if queued && !logged_first_pair {
                        logged_first_pair = true;
                        debug!(
                            ?channels, frame_index = hdr.frame_index, width = hdr.width,
                            height = hdr.height, codec = hdr.codec, idr = joint_idr,
                            "{}",
                            crate::i18n::tr("first zero-copy NVENC VR stereo pair admitted to the send queue", "首对零拷贝 NVENC VR 双眼画面已进入发送队列")
                        );
                    }
                    hub_c.steamvr_frames_captured.fetch_add(1, Ordering::Relaxed);
                    stat_frames_l += 1;
                    stat_bytes_l += u64::from(left.payload_len);
                    stat_admitted += u64::from(queued);
                    if last_stat_at.elapsed() >= Duration::from_secs(5) {
                        let avg_kb = stat_bytes_l.checked_div(stat_frames_l).unwrap_or(0) / 1024;
                        debug!(
                            direct_nvenc_frames_5s = stat_frames_l,
                            stereo_pairs_admitted_5s = stat_admitted,
                            stereo_pairs_skipped_5s = stat_frames_l - stat_admitted,
                            avg_eye_kb = avg_kb,
                            res = format_args!("{}x{}", hdr.width, hdr.height),
                            "{}",
                            crate::i18n::tr("zero-copy NVENC VR stats", "零拷贝 NVENC VR 统计")
                        );
                        stat_admitted = 0;
                        stat_frames_l = 0;
                        stat_bytes_l = 0;
                        last_stat_at = Instant::now();
                    }
                }
                debug!("{}", crate::i18n::tr("driver_pico_linux.so disconnected from vr-encoded.sock", "driver_pico_linux.so 已断开与 vr-encoded.sock 的连接"));
            }
        });
    }

    // Only wait for the driver when direct NVENC is actually requested.
    tokio::spawn(async move {
        if try_direct {
            let mut stop_wait = stop_rx.clone();
            tokio::select! {
                _ = stop_wait.changed() => {
                    if *stop_wait.borrow() {
                        return;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(2500)) => {}
            }
            if wire.lock().unwrap().direct || *stop_rx.borrow() || *fb_stop_rx.borrow() {
                return;
            }
            info!("{}", crate::i18n::tr("direct NVENC not active after 2.5s -> starting SHM/FFmpeg VR fallback pipeline", "2.5s 后直通 NVENC 仍未激活 -> 启动 SHM/FFmpeg VR 回退管线"));
        }

        let (left_raw_tx, left_raw_rx) = mpsc::channel::<(shm_encoder::RawEyeFrame, FramePoseMeta)>(3);
        let (right_raw_tx, right_raw_rx) = mpsc::channel::<(shm_encoder::RawEyeFrame, FramePoseMeta)>(3);
        let (rate_tx, rate_rx) = watch::channel(per_eye_cfg.bitrate_kbps);

        let requested = std::env::var_os("PICO_VR_NATIVE_QSV").is_none_or(|v| v != "0");
        #[cfg(any(native_qsv, native_vpl))]
        let native = shm_encoder::eligible(&per_eye_cfg, requested);
        #[cfg(not(any(native_qsv, native_vpl)))]
        let native = false;
        if std::env::var_os("PICO_VR_NATIVE_QSV").is_some_and(|v| v == "1") && !native {
            warn!("Native VR QSV/VPL unavailable; using paired FFmpeg encoders");
        }
        #[cfg(any(native_qsv, native_vpl))]
        let use_dmabuf = native
            && frame_source != VrFrameSource::TestScene
            && std::env::var_os("PICO_VR_DMABUF").is_none_or(|v| v != "0");
        #[cfg(not(any(native_qsv, native_vpl)))]
        let use_dmabuf = false;
        let dmabuf_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (dmabuf_stop_tx, dmabuf_stop_rx) = watch::channel(!use_dmabuf);

        shm_encoder::spawn(
            per_eye_cfg.clone(), [left_raw_rx, right_raw_rx], [fb_lkf_rx, fb_rkf_rx],
            fb_stop_rx.clone(), rate_rx, [left_channel, right_channel], sender,
            package_type, Arc::clone(&hub), native, Arc::clone(&dmabuf_failed),
            dmabuf_stop_tx, wire, stop_rx,
        );

        let w = per_eye_cfg.width as usize;
        let h = per_eye_cfg.height as usize;
        let fps = per_eye_cfg.fps.max(1);
        let stop_prod = fb_stop_rx;

        let _ = std::thread::Builder::new()
            .name("pico-vr-capture".into())
            .spawn(move || {
                #[cfg(any(native_qsv, native_vpl))]
                let mut dmabuf_receiver = if use_dmabuf {
                    match crate::vr::steamvr_bridge::SteamVrDmabufReceiver::bind(
                        crate::vr::steamvr_bridge::dmabuf_socket_path(),
                    ) {
                        Ok(rx) => {
                            info!(
                                path = %crate::vr::steamvr_bridge::dmabuf_socket_path().display(),
                                "Listening for zero-copy VR DMA-BUF frames (Intel QSV)"
                            );
                            Some(rx)
                        }
                        Err(e) => {
                            warn!(err = %e, "Failed to bind vr-dmabuf.sock; using SHM v2");
                            None
                        }
                    }
                } else {
                    None
                };

                let mut shm_reader = if frame_source != VrFrameSource::TestScene {
                    match SteamVrShmReader::open_or_create() {
                        Ok(r) => Some(r),
                        Err(e) => {
                            warn!(err = %e, "{}", crate::i18n::tr("failed to open SteamVR SHM frame buffer; falling back to test scene", "打开 SteamVR SHM 帧缓冲失败；回退到测试画面"));
                            None
                        }
                    }
                } else {
                    None
                };

                let frame_interval = Duration::from_nanos(1_000_000_000 / fps as u64);
                let mut next_tick = Instant::now();
                let mut frame_no: u32 = 0;
                let mut pair_frame_index: u32 = 1;
                let shm_pool = Arc::new(shm_encoder::ShmBufferPool::default());
                let mut last_shm_frame_at = Instant::now() - Duration::from_secs(10);
                let mut last_stat_at = Instant::now();
                let mut stat_shm_frames: u64 = 0;
                let mut logged_first_pose = false;
                let mut last_rate_change = Instant::now();
                let mut rate = per_eye_cfg.bitrate_kbps;

                while !*stop_prod.borrow() {
                    if left_raw_tx.is_closed() && right_raw_tx.is_closed() {
                        break;
                    }

                    let snap = hub.capture_pose_sample();
                    // Apply only the latest target on a shared clock.
                    if fallback_rate_due(rate, snap.enc_bitrate_kbps, last_rate_change.elapsed()) {
                        rate = snap.enc_bitrate_kbps;
                        last_rate_change = Instant::now();
                        rate_tx.send_replace(rate);
                    }
                    if snap.hmd_active && !logged_first_pose {
                        logged_first_pose = true;
                        debug!(
                            pos = ?snap.hmd_position,
                            rot = ?snap.hmd_orientation,
                            eye_active = snap.eye_active,
                            left_gaze = ?snap.left_gaze_2d,
                            "{}",
                            crate::i18n::tr("first live HMD 6DoF pose received during VR streaming", "VR 串流期间已收到首帧头显实时 6DoF 位姿")
                        );
                    }
                    let capture_ns = now_ns();
                    let pose_hdr = PoseHeader {
                        orientation: snap.hmd_orientation,
                        position: snap.hmd_position,
                    };
                    let pose_ts = if snap.hmd_timestamp_ns > 0 {
                        snap.hmd_timestamp_ns
                    } else {
                        capture_ns
                    };
                    let left_gaze = if snap.eye_active
                        && (snap.left_gaze_2d[0] != 0.0 || snap.left_gaze_2d[1] != 0.0)
                    {
                        snap.left_gaze_2d
                    } else {
                        [0.5, 0.5]
                    };
                    let right_gaze = if snap.eye_active
                        && (snap.right_gaze_2d[0] != 0.0 || snap.right_gaze_2d[1] != 0.0)
                    {
                        snap.right_gaze_2d
                    } else {
                        [0.5, 0.5]
                    };
                    let sanitize_gaze = |g: [f32; 2], fallback: [f32; 2]| {
                        if g[0].is_finite()
                            && g[1].is_finite()
                            && (g[0].abs() > 1e-4 || g[1].abs() > 1e-4)
                        {
                            [g[0].clamp(0.1875, 0.8125), g[1].clamp(0.1875, 0.8125)]
                        } else {
                            fallback
                        }
                    };

                    #[cfg(any(native_qsv, native_vpl))]
                    {
                        if let Some(rx) = dmabuf_receiver.as_ref()
                            && (*dmabuf_stop_rx.borrow()
                                || dmabuf_failed.load(Ordering::Acquire)
                                || rx.was_rejected())
                        {
                            info!("Closing vr-dmabuf.sock and falling back to SHM v2");
                            dmabuf_receiver = None;
                            next_tick = Instant::now();
                        }
                        if let Some(rx) = dmabuf_receiver.as_mut() {
                            let timeout_ms = if rx.is_connected() { 50 } else { 0 };
                            if let Some(df) = rx.poll_next(timeout_ms) {
                                let meta_ts = if df.timestamp_ns > 0 {
                                    df.timestamp_ns
                                } else {
                                    capture_ns
                                };
                                let (frame_pose, frame_pose_ts) = if let Some(p) = df.pose {
                                    (
                                        PoseHeader {
                                            orientation: p.orientation,
                                            position: p.position,
                                        },
                                        if p.timestamp_ns > 0 {
                                            p.timestamp_ns
                                        } else {
                                            pose_ts
                                        },
                                    )
                                } else {
                                    (pose_hdr, pose_ts)
                                };
                                let lg = sanitize_gaze(df.left_gaze, left_gaze);
                                let rg = sanitize_gaze(df.right_gaze, right_gaze);
                                if left_raw_tx.capacity() > 0 && right_raw_tx.capacity() > 0 {
                                    let fidx = if df.frame_index > 0 {
                                        df.frame_index
                                    } else {
                                        let next = pair_frame_index;
                                        pair_frame_index = pair_frame_index.wrapping_add(1).max(1);
                                        next
                                    };
                                    if let Some(ref sfd) = df.sync_fd {
                                        use std::os::fd::AsRawFd;
                                        crate::vr::steamvr_bridge::import_dmabuf_write_sync_fd(
                                            df.set.fds[df.slot].as_raw_fd(),
                                            sfd.as_raw_fd(),
                                        );
                                    }
                                    let capture_ms = now_ms();
                                    let captured_at = Some(Instant::now());
                                    if let Some((left_slot, right_slot)) = shm_encoder::reserve_raw_pair(&left_raw_tx, &right_raw_tx) {
                                        left_slot.send((
                                            shm_encoder::RawEyeFrame::Dmabuf {
                                                set: Arc::clone(&df.set),
                                                slot: df.slot,
                                                lease: Arc::clone(&df.lease),
                                            },
                                            FramePoseMeta {
                                                frame_index: fidx,
                                                pose: frame_pose,
                                                pose_ts: frame_pose_ts,
                                                capture_ns: meta_ts,
                                                capture_ms,
                                                captured_at,
                                                gaze: lg,
                                            },
                                        ));
                                        right_slot.send((
                                            shm_encoder::RawEyeFrame::Dmabuf {
                                                set: Arc::clone(&df.set),
                                                slot: df.slot,
                                                lease: Arc::clone(&df.lease),
                                            },
                                            FramePoseMeta {
                                                frame_index: fidx,
                                                pose: frame_pose,
                                                pose_ts: frame_pose_ts,
                                                capture_ns: meta_ts,
                                                capture_ms,
                                                captured_at,
                                                gaze: rg,
                                            },
                                        ));
                                    }
                                    hub.steamvr_frames_captured.fetch_add(1, Ordering::Relaxed);
                                    stat_shm_frames += 1;
                                }
                                last_shm_frame_at = Instant::now();
                                if last_stat_at.elapsed() >= Duration::from_secs(5) {
                                    debug!(
                                        shm_frames_5s = stat_shm_frames,
                                        hmd_active = snap.hmd_active,
                                        hmd_pos = ?snap.hmd_position,
                                        dmabuf = true,
                                        "{}",
                                        crate::i18n::tr("VR capture stats", "VR 采集统计")
                                    );
                                    stat_shm_frames = 0;
                                    last_stat_at = Instant::now();
                                }
                                continue;
                            }
                            if rx.was_rejected() {
                                info!("DMA-BUF receiver rejected by driver/consumer; switching to SHM v2");
                                dmabuf_receiver = None;
                                next_tick = Instant::now();
                            } else if rx.is_connected() {
                                // Stay event-driven on vr-dmabuf.sock while connected.
                                continue;
                            }
                        }
                    }

                    let mut pushed_real = false;
                    // Do not memcpy tens of MiB and then discover that the pair
                    // cannot enter the raw queues. The latest SHM seq is retained
                    // for the next tick. Only synthesize when a real read was tried.
                    let mut checked_shm = shm_reader.is_none();
                    if let Some(reader) = shm_reader.as_mut()
                        && let Some((left_slot, right_slot)) = shm_encoder::reserve_raw_pair(&left_raw_tx, &right_raw_tx)
                    {
                        checked_shm = true;
                        let mut left_rgba = shm_pool.acquire();
                        let mut right_rgba = shm_pool.acquire();
                        if let Some((shm_ts, shm_lg, shm_rg, shm_pose)) = reader.try_read_stereo_rgba_into(
                            w, h, left_rgba.bytes_mut(), right_rgba.bytes_mut(),
                        ) {
                            let meta_ts = if shm_ts > 0 { shm_ts } else { capture_ns };
                            let (frame_pose, frame_pose_ts) = if let Some(p) = shm_pose {
                                (
                                    PoseHeader {
                                        orientation: p.orientation,
                                        position: p.position,
                                    },
                                    if p.timestamp_ns > 0 {
                                        p.timestamp_ns
                                    } else {
                                        pose_ts
                                    },
                                )
                            } else {
                                (pose_hdr, pose_ts)
                            };
                            let lg = sanitize_gaze(shm_lg, left_gaze);
                            let rg = sanitize_gaze(shm_rg, right_gaze);
                            let fidx = pair_frame_index;
                            pair_frame_index = pair_frame_index.wrapping_add(1).max(1);
                            let capture_ms = now_ms();
                            let captured_at = Some(Instant::now());
                            left_slot.send((
                                shm_encoder::RawEyeFrame::Shm(left_rgba),
                                FramePoseMeta {
                                    frame_index: fidx,
                                    pose: frame_pose,
                                    pose_ts: frame_pose_ts,
                                    capture_ns: meta_ts,
                                    capture_ms,
                                    captured_at,
                                    gaze: lg,
                                },
                            ));
                            right_slot.send((
                                shm_encoder::RawEyeFrame::Shm(right_rgba),
                                FramePoseMeta {
                                    frame_index: fidx,
                                    pose: frame_pose,
                                    pose_ts: frame_pose_ts,
                                    capture_ns: meta_ts,
                                    capture_ms,
                                    captured_at,
                                    gaze: rg,
                                },
                            ));
                            hub.steamvr_frames_captured.fetch_add(1, Ordering::Relaxed);
                            stat_shm_frames += 1;
                            last_shm_frame_at = Instant::now();
                            pushed_real = true;
                        }
                    }
                    if last_stat_at.elapsed() >= Duration::from_secs(5) {
                        debug!(
                            shm_frames_5s = stat_shm_frames,
                            hmd_active = snap.hmd_active,
                            hmd_pos = ?snap.hmd_position,
                            "{}",
                            crate::i18n::tr("VR capture stats", "VR 采集统计")
                        );
                        stat_shm_frames = 0;
                        last_stat_at = Instant::now();
                    }

                    if checked_shm && !pushed_real
                        && frame_source != VrFrameSource::SteamVrOnly
                        && last_shm_frame_at.elapsed() > Duration::from_millis(500)
                        && let Some((left_slot, right_slot)) = shm_encoder::reserve_raw_pair(&left_raw_tx, &right_raw_tx) {
                            let fidx = pair_frame_index;
                            pair_frame_index = pair_frame_index.wrapping_add(1).max(1);
                            let mut left_rgba = shm_pool.acquire();
                            let mut right_rgba = shm_pool.acquire();
                            render_vr_horizon_frame(w, h, &snap.hmd_orientation, -0.5, frame_no, left_rgba.bytes_mut());
                            render_vr_horizon_frame(w, h, &snap.hmd_orientation, 0.5, frame_no, right_rgba.bytes_mut());
                            let capture_ms = now_ms();
                            let captured_at = Some(Instant::now());
                            left_slot.send((
                                shm_encoder::RawEyeFrame::Shm(left_rgba),
                                FramePoseMeta {
                                    frame_index: fidx,
                                    pose: pose_hdr,
                                    pose_ts,
                                    capture_ns,
                                    capture_ms,
                                    captured_at,
                                    gaze: left_gaze,
                                },
                            ));
                            right_slot.send((
                                shm_encoder::RawEyeFrame::Shm(right_rgba),
                                FramePoseMeta {
                                    frame_index: fidx,
                                    pose: pose_hdr,
                                    pose_ts,
                                    capture_ns,
                                    capture_ms,
                                    captured_at,
                                    gaze: right_gaze,
                                },
                            ));
                        }

                    frame_no = frame_no.wrapping_add(1);
                    next_tick += frame_interval;
                    let now = Instant::now();
                    if next_tick > now {
                        std::thread::sleep(next_tick - now);
                    } else {
                        next_tick = now;
                    }
                }
                debug!("{}", crate::i18n::tr("VR stereo SHM fallback producer thread exited", "VR 双眼共享内存后备生产线程已退出"));
            });
    });
}

pub(super) async fn read_exact_into_bytes_mut<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut BytesMut,
    len: usize,
) -> std::io::Result<()> {
    buf.reserve(len);
    let mut remaining = len;
    while remaining > 0 {
        let n = tokio::io::AsyncReadExt::take(&mut *reader, remaining as u64)
            .read_buf(buf)
            .await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "early EOF reading encoded eye payload",
            ));
        }
        remaining -= n;
    }
    Ok(())
}

pub(super) fn fallback_rate_due(current: u32, next: u32, elapsed: Duration) -> bool {
    next != current && elapsed >= Duration::from_secs(if next < current { 1 } else { 4 })
}

pub(super) fn package_shm_eye_slice(
    package_type: VideoPacketFormat,
    hub: &VrTrackingHub,
    meta: FramePoseMeta,
    au: &[u8],
    t_ms: i64,
) -> Bytes {
    let frame_index = meta.frame_index;
    match package_type.kind {
        PackageType::KDynamicExtension => {
            let exts = [
                DynamicExtension::LayerInfo(meta.pose),
                DynamicExtension::TimeStatics {
                    pose_generated_timestamp_ns: if package_type.legacy_dynamic { sdk_1067_pose_timestamp(meta.pose_ts) } else { meta.pose_ts },
                    capture_start_timestamp_ns: if package_type.legacy_dynamic { 0 } else { meta.capture_ns },
                    present_time_cost_ns: 0,
                },
                DynamicExtension::CodecInfo {
                    start_timestamp_ms: t_ms,
                    finish_timestamp_ms: t_ms,
                },
                DynamicExtension::GazePoint2D {
                    x: meta.gaze[0],
                    y: meta.gaze[1],
                },
            ];
            package_type.serialize_extensions(frame_index, &exts, au)
        }
        PackageType::KRaw => Bytes::copy_from_slice(au),
        _ => {
            let (timestamp_ns, stat_encode_start, stat_encode_finish) =
                if package_type.legacy_dynamic {
                    let ts = if meta.pose_ts > 0
                        && meta.pose_ts < 1_000_000_000_000_000_000
                    {
                        meta.pose_ts
                    } else {
                        0
                    };
                    let render_cost = hub.measure_render_time_ms(ts, meta.capture_ms);
                    let enc_cost = t_ms.saturating_sub(meta.capture_ms).clamp(1, 500) as u32;
                    (ts, render_cost, enc_cost)
                } else {
                    (meta.pose_ts, 0, 0)
                };
            let hdr = PicoDynamicHeader {
                frame_index,
                pose: meta.pose,
                gaze_x: meta.gaze[0],
                gaze_y: meta.gaze[1],
                timestamp_ns,
                stat_encode_start,
                stat_encode_finish,
                stat_present_cost: 0,
            };
            hdr.serialize_versioned(au, package_type.legacy_dynamic)
        }
    }
}

pub(super) fn package_shm_eye(
    package_type: VideoPacketFormat,
    hub: &VrTrackingHub,
    meta: FramePoseMeta,
    au: Bytes,
    t_ms: i64,
) -> Bytes {
    if package_type.kind == PackageType::KRaw {
        return au;
    }
    package_shm_eye_slice(package_type, hub, meta, &au, t_ms)
}

/// Fast CPU procedural stereo VR sky/grid renderer reacting to real-time HMD yaw & pitch.
pub(super) fn render_vr_horizon_frame(
    width: usize,
    height: usize,
    quat: &[f32; 4],
    eye_offset: f32,
    frame_no: u32,
    rgba: &mut Vec<u8>,
) {
    let [qx, qy, qz, qw] = *quat;
    let sinp = (2.0 * (qw * qx - qy * qz)).clamp(-1.0, 1.0);
    let pitch = sinp.asin();
    let yaw = (2.0 * (qw * qy + qx * qz)).atan2(1.0 - 2.0 * (qx * qx + qy * qy));

    let horizon_y = ((0.5 + pitch * 0.45) * height as f32) as i32;
    let yaw_px = ((yaw * 220.0 + eye_offset * 40.0) as i32).rem_euclid(128);
    let pulse = ((frame_no % 120) as i32 - 60).unsigned_abs() as u8;

    rgba.resize(width * height * 4, 255);
    for y in 0..height {
        let row_off = y * width * 4;
        let is_sky = (y as i32) < horizon_y;
        let is_horizon = ((y as i32) - horizon_y).abs() <= 2;
        for x in 0..width {
            let px = row_off + x * 4;
            rgba[px + 3] = 255; // pooled buffers may have come from a real capture
            if is_horizon {
                rgba[px] = 255;
                rgba[px + 1] = 210;
                rgba[px + 2] = 60;
            } else if is_sky {
                let g = ((y * 120) / height.max(1)) as u8;
                rgba[px] = 18;
                rgba[px + 1] = 40 + g / 2;
                rgba[px + 2] = 90 + g;
            } else {
                let gx = ((x as i32 + yaw_px) & 63) < 3;
                let gy = (((y as i32 - horizon_y) * 2) & 63) < 3;
                if gx || gy {
                    rgba[px] = 40 + pulse;
                    rgba[px + 1] = 200;
                    rgba[px + 2] = 180;
                } else {
                    rgba[px] = 22;
                    rgba[px + 1] = 28;
                    rgba[px + 2] = 36;
                }
            }
        }
    }
}
