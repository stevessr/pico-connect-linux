use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use tokio::io::AsyncWriteExt;
use tokio::net::UnixListener;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tracing::{debug, info, warn};

use super::types::VrTrackingState;
use crate::vr::face_tracking::{
    OscFaceForwarder, OscQueryDiscoveryState, VrcftOutputMode, spawn_vrcft_oscquery_service,
};

mod device_events;
mod snapshot;
mod tracking_events;

#[cfg(test)]
pub(super) use device_events::{eye_pair_ipd, normalize_ipd, rescale_eye_pair};

// A rapid stream switch may replace this listener without restarting the server.
pub(super) struct EncodedReceiver {
    cancel: tokio::sync::oneshot::Sender<()>,
    pub(super) task: tokio::task::JoinHandle<()>,
}

impl EncodedReceiver {
    async fn stop(self) -> Result<(), tokio::task::JoinError> {
        let _ = self.cancel.send(());
        self.task.await
    }
}

#[derive(Clone, Copy)]
pub(super) struct PoseArrival {
    pub(super) pose_ts_ns: i64,
    pub(super) wall_ms: i64,
    pub(super) monotonic: Instant,
}

#[derive(Default)]
struct IpcScratch {
    state: VrTrackingState,
    buf: Vec<u8>,
}

#[derive(Clone, Copy)]
struct OscConfig {
    target: SocketAddr,
    mode: VrcftOutputMode,
    eye: crate::vr::vrcft::EyeOptions,
}

/// Shared VR tracking hub receiving 6DoF poses, controller inputs, face tracking & eye tracking.
pub struct VrTrackingHub {
    pub(super) state: RwLock<VrTrackingState>,
    revision: AtomicU64,
    #[cfg(test)]
    pub(super) ipc_tx: broadcast::Sender<bytes::Bytes>,
    #[cfg(not(test))]
    ipc_tx: broadcast::Sender<bytes::Bytes>,
    ipc_scratch: std::sync::Mutex<IpcScratch>,
    ipc_notify: Arc<Notify>,
    ipc_bg_active: bool,
    pub(super) encoded_receiver: std::sync::Mutex<Option<EncodedReceiver>>,
    osc_tx: mpsc::Sender<()>,
    osc_stop_tx: watch::Sender<bool>,
    pub(super) bridge_notify: Arc<Notify>,
    pub(super) osc_enabled: Arc<AtomicBool>,
    osc_cfg: RwLock<OscConfig>,
    osc_cfg_gen: AtomicU64,
    pub steamvr_frames_captured: AtomicU64,
    /// Controller pose diagnostics (left, right).
    pose_stats: std::sync::Mutex<[crate::vr::pose_stats::ControllerPoseStats; 2]>,
    /// Recent HMD pose arrivals used to measure real PC render + compositor wait until
    /// encoding starts, without relying on a headset/PC clock offset.
    pub(super) pose_arrivals: std::sync::Mutex<std::collections::VecDeque<PoseArrival>>,
    /// The connected headset and the controller family for the official pose offsets.
    headset: RwLock<(
        crate::headset::HeadsetModel,
        crate::vr::controller_offset::ControllerModel,
    )>,
    controller_model_code: std::sync::atomic::AtomicU8,
    /// The peer session whose headset this hub currently describes (0 = none). A session that is
    /// shutting down after a newer one took over must not reset the newer session's state.
    pub(super) owner_session: AtomicU64,
    /// Lock-free mirror of `state.enc_bitrate_kbps` for miss-poll checks.
    enc_bitrate_kbps: AtomicU32,
    /// DP output state last reported by the driver (`DP_STATUS_*`, `DP_STATUS_UNKNOWN` = none)
    /// and its full-modeset count.
    dp_driver_status: AtomicU32,
    dp_driver_modesets: AtomicU32,
    /// "Reconnect DP" pressed in the GUI; the DP-VR session picks it up.
    dp_reconnect_req: AtomicBool,
    /// "Refresh VRCFT" pressed in the GUI; wakes the OSCQuery discovery.
    osc_refresh: Arc<Notify>,
}

/// DP output states reported by `driver_pico_linux.so` (`DpDirectOutput::kStatus*`).
pub const DP_STATUS_IDLE: u32 = 0;
pub const DP_STATUS_NO_LEASE: u32 = 1;
pub const DP_STATUS_NO_VR_MODE: u32 = 2;
pub const DP_STATUS_SCANOUT: u32 = 3;
const DP_STATUS_UNKNOWN: u32 = u32::MAX;

fn dp_status_name(status: u32) -> &'static str {
    match status {
        DP_STATUS_IDLE => "idle",
        DP_STATUS_NO_LEASE => "waiting for lease",
        DP_STATUS_NO_VR_MODE => "leased, no DP-VR mode (HMD desktop EDID)",
        DP_STATUS_SCANOUT => "scanning out",
        DP_STATUS_UNKNOWN => "driver disconnected",
        _ => "unknown",
    }
}

impl Drop for VrTrackingHub {
    fn drop(&mut self) {
        let _ = self.osc_stop_tx.send(true);
    }
}

impl VrTrackingHub {
    pub fn new() -> Arc<Self> {
        let (ipc_tx, _) = broadcast::channel(128);
        let (osc_tx, mut osc_rx) = mpsc::channel::<()>(16);
        let (osc_stop_tx, osc_stop_rx) = watch::channel(false);
        let default_osc: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let rt_handle = tokio::runtime::Handle::try_current().ok();

        let initial_state = VrTrackingState::default();
        let initial_bitrate = initial_state.enc_bitrate_kbps;
        let hub = Arc::new(Self {
            state: RwLock::new(initial_state),
            revision: AtomicU64::new(1),
            ipc_tx,
            ipc_scratch: Default::default(),
            ipc_notify: Arc::new(Notify::new()),
            ipc_bg_active: rt_handle.is_some(),
            encoded_receiver: Default::default(),
            osc_tx,
            osc_stop_tx,
            bridge_notify: Arc::new(Notify::new()),
            osc_enabled: Arc::new(AtomicBool::new(true)),
            osc_cfg: RwLock::new(OscConfig {
                target: default_osc,
                mode: VrcftOutputMode::VrcftStandalone,
                eye: Default::default(),
            }),
            osc_cfg_gen: AtomicU64::new(1),
            steamvr_frames_captured: AtomicU64::new(0),
            pose_stats: Default::default(),
            pose_arrivals: std::sync::Mutex::new(std::collections::VecDeque::with_capacity(256)),
            headset: RwLock::new((
                crate::headset::HeadsetModel::Unknown,
                crate::vr::controller_offset::ControllerModel::Pico4S,
            )),
            controller_model_code: std::sync::atomic::AtomicU8::new(3),
            owner_session: AtomicU64::new(0),
            enc_bitrate_kbps: AtomicU32::new(initial_bitrate),
            dp_driver_status: AtomicU32::new(DP_STATUS_UNKNOWN),
            dp_driver_modesets: AtomicU32::new(0),
            dp_reconnect_req: AtomicBool::new(false),
            osc_refresh: Arc::new(Notify::new()),
        });

        // Background VRCFT / OSC forwarder + bidirectional OSCQuery mDNS discovery
        // and coalescing JSON IPC broadcaster (offloading ~10 KB JSON serialization from
        // PeerSession's packet receive hot path).
        if let Some(rt) = rt_handle {
            let hub_weak = Arc::downgrade(&hub);
            let osc_refresh = Arc::clone(&hub.osc_refresh);
            let osc_enabled = Arc::clone(&hub.osc_enabled);
            let mut fwd_stop = osc_stop_rx.clone();
            let ipc_stop_rx = osc_stop_rx.clone();
            rt.spawn(async move {
                let discovery = Arc::new(RwLock::new(OscQueryDiscoveryState::default()));
                spawn_vrcft_oscquery_service(
                    osc_stop_rx,
                    Arc::clone(&discovery),
                    osc_refresh,
                    osc_enabled,
                );
                let mut fwd = OscFaceForwarder::new(default_osc, true, discovery);
                let mut face = crate::vr::face_tracking::FaceTrackingSnapshot::default();
                let mut last_cfg_gen = 0u64;
                loop {
                    tokio::select! {
                        res = fwd_stop.changed() => {
                            if res.is_err() || *fwd_stop.borrow() {
                                break;
                            }
                        }
                        msg = osc_rx.recv() => {
                            if msg.is_none() {
                                break;
                            }
                            // Coalesce bursty face + eye wakeups before snapshotting and sending.
                            while osc_rx.try_recv().is_ok() {}
                            let Some(h) = hub_weak.upgrade() else {
                                break;
                            };
                            let enabled = h.osc_enabled.load(Ordering::Acquire);
                            fwd.set_enabled(enabled);
                            if !enabled {
                                continue;
                            }
                            let cfg_gen = h.osc_cfg_gen.load(Ordering::Acquire);
                            if cfg_gen != last_cfg_gen {
                                let cfg = *h.osc_cfg.read().unwrap();
                                fwd.set_target(cfg.target);
                                fwd.set_mode(cfg.mode);
                                fwd.set_eye_options(cfg.eye);
                                last_cfg_gen = cfg_gen;
                            }
                            let eye = {
                                let st = h.state.read().unwrap();
                                face.copy_from(&st.face);
                                st.eye
                            };
                            fwd.send_face_and_eye(&face, &eye).await;
                        }
                    }
                }
            });

            let ipc_hub_weak = Arc::downgrade(&hub);
            let ipc_notify = Arc::clone(&hub.ipc_notify);
            let mut ipc_stop = ipc_stop_rx;
            rt.spawn(async move {
                loop {
                    tokio::select! {
                        res = ipc_stop.changed() => {
                            if res.is_err() || *ipc_stop.borrow() {
                                break;
                            }
                        }
                        _ = ipc_notify.notified() => {
                            let Some(h) = ipc_hub_weak.upgrade() else {
                                break;
                            };
                            if h.ipc_tx.receiver_count() > 0 {
                                h.flush_ipc_now();
                            }
                        }
                    }
                }
            });
        }

        hub
    }

    pub fn shutdown(&self) {
        let _ = self.osc_stop_tx.send(true);
    }

    pub fn bridge_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.bridge_notify)
    }

    pub fn set_refresh_rate(&self, fps: f32) {
        self.state.write().unwrap().refresh_rate = fps.clamp(30.0, 144.0);
        self.mark_state_changed();
        self.bridge_notify.notify_one();
    }

    pub fn set_render_resolution(&self, eye_width: u32, eye_height: u32) {
        let mut st = self.state.write().unwrap();
        self.mark_state_changed();
        st.render_eye_width = eye_width.clamp(320, 8192) & !1;
        st.render_eye_height = eye_height.clamp(320, 8192) & !1;
        drop(st);
        self.bridge_notify.notify_one();
    }

    pub fn set_dp_mode(&self, dp_mode: u32, dp_rotation: u32) {
        let mut st = self.state.write().unwrap();
        self.mark_state_changed();
        st.dp_mode = dp_mode.min(3);
        st.dp_rotation = dp_rotation.min(3);
        drop(st);
        self.bridge_notify.notify_one();
    }

    /// Configure zero-copy in-driver NVENC encoder (`codec`: 0=off/SHM, 1=H264, 2=H265, 3=AV1).
    pub fn set_stream_encoder(&self, codec: u32, per_eye_bitrate_kbps: u32) {
        let mut st = self.state.write().unwrap();
        self.mark_state_changed();
        st.enc_codec = codec;
        if per_eye_bitrate_kbps >= 2_000 {
            st.enc_bitrate_kbps = per_eye_bitrate_kbps;
            self.enc_bitrate_kbps
                .store(per_eye_bitrate_kbps, Ordering::Release);
        }
        drop(st);
        self.bridge_notify.notify_one();
    }

    pub fn enc_bitrate_kbps(&self) -> u32 {
        self.enc_bitrate_kbps.load(Ordering::Acquire)
    }

    /// Update both eyes through the existing bridge without changing the
    /// codec, forcing an IDR, or reviving a stopped/replaced session.
    pub(crate) fn set_stream_bitrate(&self, session_id: u64, kbps: u32) {
        let mut st = self.state.write().unwrap();
        self.mark_state_changed();
        if self.owner_session.load(Ordering::Acquire) != session_id || st.enc_codec == 0 {
            return;
        }
        st.enc_bitrate_kbps = kbps;
        self.enc_bitrate_kbps.store(kbps, Ordering::Release);
        drop(st);
        self.bridge_notify.notify_one();
    }

    /// Configure `driver_pico_linux.so` AADT warp mode:
    /// `0` = ET-AADT + Fixed-AADT Curve 1 (`20.6.7+`),
    /// `1` = Fixed-AADT Curve 1/2 only (`10.6.6` / PICO 4 Ultra),
    /// `2` = plain copy (no warp).
    pub fn set_stream_aadt_mode(&self, aadt_mode: u32) {
        self.state.write().unwrap().enc_aadt_mode = aadt_mode.min(2);
        self.mark_state_changed();
        self.bridge_notify.notify_one();
    }

    /// Request an immediate zero-restart IDR keyframe from `driver_pico_linux.so` NVENC.
    pub fn request_vr_keyframe(&self) {
        let mut st = self.state.write().unwrap();
        self.mark_state_changed();
        st.enc_force_idr_seq = st.enc_force_idr_seq.wrapping_add(1).max(1);
        drop(st);
        self.bridge_notify.notify_one();
    }

    /// Make the driver restart the DP output: CRTC off, lease released and taken again, full
    /// modeset (the DP link retrains and the HMD's DP-in sees a fresh video start).
    pub fn request_dp_relink(&self) {
        let mut st = self.state.write().unwrap();
        self.mark_state_changed();
        st.dp_relink_seq = st.dp_relink_seq.wrapping_add(1);
        drop(st);
        self.bridge_notify.notify_one();
    }

    /// Record the driver's DP status report; `None` when the driver disconnected.
    pub fn set_dp_driver_status(&self, report: Option<(u32, u32)>) {
        let (status, modesets) = report.unwrap_or((DP_STATUS_UNKNOWN, 0));
        let prev = self.dp_driver_status.swap(status, Ordering::AcqRel);
        self.dp_driver_modesets.store(modesets, Ordering::Release);
        if prev != status {
            debug!(
                status = dp_status_name(status),
                modesets, "{}", crate::i18n::tr("SteamVR driver DP output status", "SteamVR 驱动 DP 输出状态")
            );
        }
    }

    /// (status, modeset count) last reported by the driver.
    pub fn dp_driver_status(&self) -> Option<(u32, u32)> {
        let status = self.dp_driver_status.load(Ordering::Acquire);
        (status != DP_STATUS_UNKNOWN)
            .then(|| (status, self.dp_driver_modesets.load(Ordering::Acquire)))
    }

    /// Re-discover VRChat's OSCQuery server and re-sync the avatar parameters (GUI button).
    pub fn request_osc_refresh(&self) {
        self.osc_refresh.notify_one();
    }

    /// Ask the DP-VR session to reconnect the DP output (GUI button).
    pub fn request_dp_reconnect(&self) {
        self.dp_reconnect_req.store(true, Ordering::Release);
    }

    pub fn take_dp_reconnect_request(&self) -> bool {
        self.dp_reconnect_req.swap(false, Ordering::AcqRel)
    }

    pub fn set_osc_config(&self, enabled: bool, target: SocketAddr) {
        self.osc_cfg.write().unwrap().target = target;
        self.osc_cfg_gen.fetch_add(1, Ordering::Release);
        self.osc_enabled.store(enabled, Ordering::Release);
    }

    pub fn set_vrcft_eye_options(&self, options: crate::vr::vrcft::EyeOptions) {
        self.osc_cfg.write().unwrap().eye = options;
        self.osc_cfg_gen.fetch_add(1, Ordering::Release);
    }

    pub fn set_vrcft_mode(&self, mode: VrcftOutputMode) {
        self.osc_cfg.write().unwrap().mode = mode;
        self.osc_cfg_gen.fetch_add(1, Ordering::Release);
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    #[inline]
    fn mark_state_changed(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    /// Recognise the headset from its `device_name`: picks the controller pose offsets and
    /// tells the SteamVR driver the model name (read when SteamVR activates the headset).
    pub fn set_hmd_device_name(&self, device_name: &str) {
        let headset = crate::headset::HeadsetModel::from_device_name(device_name);
        let controllers = headset.controller_model(device_name);
        if let Ok(mut h) = self.headset.write()
            && *h != (headset, controllers)
        {
            info!(device_name, ?headset, ?controllers, "{}", crate::i18n::tr("headset recognised", "已识别头显"));
            *h = (headset, controllers);
            let code = match controllers {
                crate::vr::controller_offset::ControllerModel::Neo2 => 0,
                crate::vr::controller_offset::ControllerModel::Neo3 => 1,
                crate::vr::controller_offset::ControllerModel::Pico4 => 2,
                crate::vr::controller_offset::ControllerModel::Pico4S => 3,
            };
            self.controller_model_code.store(code, Ordering::Release);
            if let Err(e) = crate::vr::steamvr_install::write_headset_model(headset.display_name())
            {
                warn!("{}", crate::tr_fmt!("could not save the headset model for the SteamVR driver: {e}", "无法为 SteamVR 驱动保存头显型号：{e}"));
            }
        }
    }

    pub fn headset_model(&self) -> crate::headset::HeadsetModel {
        self.headset.read().map(|h| h.0).unwrap_or_default()
    }

    pub fn controller_model(&self) -> crate::vr::controller_offset::ControllerModel {
        match self.controller_model_code.load(Ordering::Acquire) {
            0 => crate::vr::controller_offset::ControllerModel::Neo2,
            1 => crate::vr::controller_offset::ControllerModel::Neo3,
            2 => crate::vr::controller_offset::ControllerModel::Pico4,
            _ => crate::vr::controller_offset::ControllerModel::Pico4S,
        }
    }

    pub fn update_clock_offset(&self, offset_us: i64) {
        self.state.write().unwrap().clock_offset_us = offset_us;
        self.mark_state_changed();
    }

    /// Battery readings outlive a VR stop (the desktop channel keeps reporting them);
    /// only a disconnect from the headset clears them.
    /// Mark `session_id` as the session whose headset this hub describes.
    pub fn claim(&self, session_id: u64) {
        self.owner_session.store(session_id, Ordering::Release);
    }

    /// True if `session_id` may reset per-headset state: it owns the hub, or nobody does.
    pub fn held_by(&self, session_id: u64) -> bool {
        let cur = self.owner_session.load(Ordering::Acquire);
        cur == session_id || cur == 0
    }

    /// Give up ownership. Returns false (and changes nothing) if another session took over, in
    /// which case the caller must leave the per-headset state alone.
    pub fn release(&self, session_id: u64) -> bool {
        match self.owner_session.compare_exchange(
            session_id,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(cur) => cur == 0,
        }
    }

    fn flush_ipc_now(&self) {
        let mut scratch = self.ipc_scratch.lock().unwrap();
        let IpcScratch { state, buf } = &mut *scratch;
        self.snapshot_into_at(Instant::now(), state);
        buf.clear();
        if buf.capacity() < 4096 {
            buf.reserve(4096);
        }
        if serde_json::to_writer(&mut *buf, state).is_ok() {
            buf.push(b'\n');
            let _ = self.ipc_tx.send(bytes::Bytes::copy_from_slice(buf));
        }
    }

    pub(super) fn broadcast_ipc(&self) {
        if self.ipc_tx.receiver_count() == 0 {
            return;
        }
        if self.ipc_bg_active {
            self.ipc_notify.notify_one();
        } else {
            self.flush_ipc_now();
        }
    }

    pub(crate) async fn stop_encoded_receiver(&self) -> Result<(), tokio::task::JoinError> {
        let previous = self.encoded_receiver.lock().unwrap().take();
        if let Some(previous) = previous {
            previous.stop().await?;
        }
        Ok(())
    }

    pub(super) fn spawn_encoded_receiver<F: Future<Output = ()> + Send + 'static>(
        &self,
        sock_path: PathBuf,
        mut stop: watch::Receiver<bool>,
        serve: impl FnOnce(UnixListener) -> F + Send + 'static,
    ) {
        let mut slot = self.encoded_receiver.lock().unwrap();
        let previous = slot.take();
        let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.stop().await;
            }
            if *stop.borrow() || stop.has_changed().is_err() || cancelled.try_recv().is_ok() {
                return;
            }
            let _ = std::fs::remove_file(&sock_path);
            let listener = match UnixListener::bind(&sock_path) {
                Ok(l) => l,
                Err(e) => {
                    warn!(path = %sock_path.display(), err = %e, "{}", crate::i18n::tr("failed to bind vr-encoded.sock; will use SHM fallback", "绑定 vr-encoded.sock 失败；将使用 SHM 回退管线"));
                    return;
                }
            };
            let bound_id = std::fs::metadata(&sock_path)
                .ok()
                .map(|m| (m.dev(), m.ino()));
            info!(path = %sock_path.display(), "{}", crate::i18n::tr("zero-copy VR encoded stream socket listening", "零拷贝 VR 编码流套接字正在监听"));

            // One stop branch covers accept, header and payload reads. An inner
            // read must not consume the only stop event and fall back to accept.
            tokio::select! {
                biased;
                _ = &mut cancelled => {}
                _ = stop.wait_for(|s| *s) => {}
                _ = serve(listener) => {}
            }
            if let Some(id) = bound_id
                && std::fs::metadata(&sock_path)
                    .ok()
                    .map(|m| (m.dev(), m.ino()))
                    == Some(id)
            {
                let _ = std::fs::remove_file(&sock_path);
            }
            debug!("{}", crate::i18n::tr("zero-copy VR encoded receiver stopped", "零拷贝 VR 编码流接收已停止"));
        });
        *slot = Some(EncodedReceiver { cancel, task });
    }

    /// Spawn a Unix domain socket server streaming live 6DoF + face/eye tracking JSON lines.
    pub fn spawn_ipc_server(
        self: &Arc<Self>,
        sock_path: PathBuf,
        mut stop_rx: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let _ = std::fs::remove_file(&sock_path);
            let listener = match UnixListener::bind(&sock_path) {
                Ok(l) => l,
                Err(e) => {
                    warn!(path = %sock_path.display(), err = %e, "{}", crate::i18n::tr("failed to bind VR JSON IPC socket", "绑定 VR JSON IPC 套接字失败"));
                    return;
                }
            };
            let bound_id = std::fs::metadata(&sock_path)
                .ok()
                .map(|m| (m.dev(), m.ino()));
            let mut clients = tokio::task::JoinSet::new();
            info!(path = %sock_path.display(), "{}", crate::i18n::tr("VR 6DoF + Face/Eye tracking JSON IPC listening", "VR 6DoF + 面部/眼动追踪 JSON IPC 正在监听"));
            loop {
                tokio::select! {
                    Some(_) = clients.join_next(), if !clients.is_empty() => {}
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((mut stream, _)) => {
                                let mut rx = hub.ipc_tx.subscribe();
                                let mut client_stop = stop_rx.clone();
                                clients.spawn(async move {
                                    loop {
                                        tokio::select! {
                                            res = client_stop.changed() => {
                                                if res.is_err() || *client_stop.borrow() {
                                                    break;
                                                }
                                            }
                                            msg = rx.recv() => {
                                                match msg {
                                                    Ok(line) => {
                                                        if stream.write_all(&line).await.is_err() {
                                                            break;
                                                        }
                                                    }
                                                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                                    Err(broadcast::error::RecvError::Closed) => break,
                                                }
                                            }
                                        }
                                    }
                                });
                            }
                            Err(e) => {
                                debug!("{}", crate::tr_fmt!("VR IPC accept error: {e}", "VR IPC 接受连接失败：{e}"));
                                break;
                            }
                        }
                    }
                }
            }
            clients.shutdown().await;
            if let Some(id) = bound_id
                && std::fs::metadata(&sock_path)
                    .ok()
                    .map(|m| (m.dev(), m.ino()))
                    == Some(id)
            {
                let _ = std::fs::remove_file(&sock_path);
            }
            debug!("{}", crate::i18n::tr("VR JSON IPC server stopped", "VR JSON IPC 服务已停止"));
        })
    }
}
