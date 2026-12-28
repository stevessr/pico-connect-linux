use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use tokio::io::AsyncWriteExt;
use tokio::net::UnixListener;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tracing::{debug, info, trace, warn};

use super::types::{
    BODY_TRACKER_JOINTS, CapturePoseSample, ControllerSnapshot, FovSnapshot,
    MotionTrackerSnapshot, PoseAdjustment, PoseSnapshot, SpaceCalibration, TrackingOriginLevel,
    VrTrackingState, battery_reading, build_bridge_hand, extract_yaw_rad, now_ms, sanitize_f32,
};
use crate::proto::ps_rpc::pico_connect::DevicePoseAdjustmentEvent;
use crate::proto::ps_rpc::{
    BodyJointLocationsEvent, ControllerButtonEvent, ControllerStateEvent,
    DeviceBatteryVolumesEvent, DevicePoseEvent, DeviceTrackingOriginEvent, DeviceType,
    EyeTrackingDataEvent, FacialSimulationDataEvent, FovChangedEvent, HandJointLocationsEvent,
    IpdChangedEvent, SideType, UpdateBodyTrackerStateEvent, UpdateBodyTrackingStateEvent,
    UpdateLocalSpaceHeightEvent, ViewLocationsEvent,
};
use crate::vr::face_tracking::{
    OscFaceForwarder, OscQueryDiscoveryState, VrcftOutputMode, spawn_vrcft_oscquery_service,
};
use crate::vr::steamvr_bridge::{
    BRIDGE_MAGIC, BRIDGE_VERSION, BridgeBodyTrackerData, BridgeTrackingPacket, battery_fraction,
};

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

/// Shared VR tracking hub receiving 6DoF poses, controller inputs, face tracking & eye tracking.
pub struct VrTrackingHub {
    pub(super) state: RwLock<VrTrackingState>,
    revision: AtomicU64,
    ipc_tx: broadcast::Sender<String>,
    pub(super) encoded_receiver: std::sync::Mutex<Option<EncodedReceiver>>,
    osc_tx: mpsc::Sender<()>,
    osc_stop_tx: watch::Sender<bool>,
    pub(super) bridge_notify: Arc<Notify>,
    pub(super) osc_enabled: AtomicBool,
    pub(super) osc_target: RwLock<SocketAddr>,
    pub(super) vrcft_mode: RwLock<VrcftOutputMode>,
    pub(super) vrcft_eye: RwLock<crate::vr::vrcft::EyeOptions>,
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
    /// The peer session whose headset this hub currently describes (0 = none). A session that is
    /// shutting down after a newer one took over must not reset the newer session's state.
    pub(super) owner_session: AtomicU64,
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
pub(super) const DP_STATUS_UNKNOWN: u32 = u32::MAX;

pub(super) fn dp_status_name(status: u32) -> &'static str {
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

// PICO firmware reports IPD in metres; also accept an unambiguous
// millimetre representation, never arbitrary scaling.
pub(super) fn normalize_ipd(raw:f32)->Option<f32>{
    if !raw.is_finite(){return None;}
    let m=if (40.0..=90.0).contains(&raw){raw*0.001}else{raw};
    (0.04..=0.09).contains(&m).then_some(m)
}
pub(super) fn eye_pair_ipd(l:[f32;3],r:[f32;3])->Option<f32>{
    if !l.iter().chain(r.iter()).all(|v|v.is_finite() && v.abs()<=0.25) || l[0]>=r[0]{return None;}
    let d=(0..3).map(|i|(r[i]-l[i]).powi(2)).sum::<f32>().sqrt();
    (0.04..=0.09).contains(&d).then_some(d)
}
pub(super) fn rescale_eye_pair(l:[f32;3],r:[f32;3],ipd:f32)->([f32;3],[f32;3]){
    if let Some(old)=eye_pair_ipd(l,r){
        let mut a=[0.;3];let mut b=[0.;3];
        for i in 0..3{
            let center=(l[i]+r[i])*0.5;
            let half=(r[i]-l[i])*0.5*ipd/old;
            a[i]=center-half;b[i]=center+half;
        }
        (a,b)
    }else{([-ipd*0.5,0.,0.],[ipd*0.5,0.,0.])}
}

impl VrTrackingHub {
    pub fn new() -> Arc<Self> {
        let (ipc_tx, _) = broadcast::channel(128);
        let (osc_tx, mut osc_rx) = mpsc::channel::<()>(16);
        let (osc_stop_tx, osc_stop_rx) = watch::channel(false);
        let default_osc: SocketAddr = "127.0.0.1:9000".parse().unwrap();

        let hub = Arc::new(Self {
            state: RwLock::new(VrTrackingState::default()),
            revision: AtomicU64::new(1),
            ipc_tx,
            encoded_receiver: Default::default(),
            osc_tx,
            osc_stop_tx,
            bridge_notify: Arc::new(Notify::new()),
            osc_enabled: AtomicBool::new(true),
            osc_target: RwLock::new(default_osc),
            vrcft_mode: RwLock::new(VrcftOutputMode::VrcftStandalone),
            vrcft_eye: RwLock::new(Default::default()),
            steamvr_frames_captured: AtomicU64::new(0),
            pose_stats: Default::default(),
            pose_arrivals: std::sync::Mutex::new(std::collections::VecDeque::with_capacity(256)),
            headset: RwLock::new((
                crate::headset::HeadsetModel::Unknown,
                crate::vr::controller_offset::ControllerModel::Pico4S,
            )),
            owner_session: AtomicU64::new(0),
            dp_driver_status: AtomicU32::new(DP_STATUS_UNKNOWN),
            dp_driver_modesets: AtomicU32::new(0),
            dp_reconnect_req: AtomicBool::new(false),
            osc_refresh: Arc::new(Notify::new()),
        });

        // Background VRCFT / OSC forwarder + bidirectional OSCQuery mDNS discovery
        let hub_weak = Arc::downgrade(&hub);
        let osc_refresh = Arc::clone(&hub.osc_refresh);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let mut fwd_stop = osc_stop_rx.clone();
            rt.spawn(async move {
                let discovery = Arc::new(RwLock::new(OscQueryDiscoveryState::default()));
                spawn_vrcft_oscquery_service(osc_stop_rx, Arc::clone(&discovery), osc_refresh);
                let mut fwd = OscFaceForwarder::new(default_osc, true, discovery);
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
                            let Some(h) = hub_weak.upgrade() else {
                                break;
                            };
                            let enabled = h.osc_enabled.load(Ordering::Relaxed);
                            fwd.set_enabled(enabled);
                            if !enabled {
                                continue;
                            }
                            fwd.set_target(*h.osc_target.read().unwrap());
                            fwd.set_mode(*h.vrcft_mode.read().unwrap());
                            fwd.set_eye_options(*h.vrcft_eye.read().unwrap());
                            let (face, eye) = {
                                let st = h.state.read().unwrap();
                                (st.face.clone(), st.eye.clone())
                            };
                            fwd.send_face_and_eye(&face, &eye).await;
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
        }
        drop(st);
        self.bridge_notify.notify_one();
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
        self.osc_enabled.store(enabled, Ordering::Relaxed);
        *self.osc_target.write().unwrap() = target;
    }

    pub fn set_vrcft_eye_options(&self, options: crate::vr::vrcft::EyeOptions) {
        *self.vrcft_eye.write().unwrap() = options;
    }

    pub fn set_vrcft_mode(&self, mode: VrcftOutputMode) {
        *self.vrcft_mode.write().unwrap() = mode;
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    #[inline]
    fn mark_state_changed(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub fn snapshot(&self) -> VrTrackingState {
        self.snapshot_at(Instant::now())
    }

    pub(crate) fn snapshot_at(&self, now: Instant) -> VrTrackingState {
        let mut snap = self.state.read().unwrap().clone();
        if snap.left_controller_pose.expire_if_stale(now) {
            snap.left_controller.clear_inputs();
        }
        if snap.right_controller_pose.expire_if_stale(now) {
            snap.right_controller.clear_inputs();
        }
        snap.left_hand.expire_if_stale(now);
        snap.right_hand.expire_if_stale(now);
        snap.body_tracking.expire_if_stale(now);
        snap.motion_trackers.expire(now);
        snap.hand_tracking_active = snap.left_hand.active || snap.right_hand.active;

        // Apply per-device pose calibration offsets
        if snap.hmd.active {
            snap.hmd_adjustment
                .apply_to_pose(&mut snap.hmd.position, &mut snap.hmd.orientation);
        }
        if snap.left_controller_pose.active {
            snap.left_ctrl_adjustment.apply_to_pose(
                &mut snap.left_controller_pose.position,
                &mut snap.left_controller_pose.orientation,
            );
        }
        if snap.right_controller_pose.active {
            snap.right_ctrl_adjustment.apply_to_pose(
                &mut snap.right_controller_pose.position,
                &mut snap.right_controller_pose.orientation,
            );
        }

        // Apply eye-level local space height lift + global VR space calibration
        let eff_cal = snap.effective_calibration();
        if !eff_cal.is_identity() {
            let q_yaw = eff_cal.yaw_quat();
            eff_cal.apply_with_yaw_quat(
                q_yaw,
                &mut snap.hmd.position,
                Some(&mut snap.hmd.orientation),
                Some(&mut snap.hmd.linear_velocity),
            );
            if snap.left_controller_pose.active {
                eff_cal.apply_with_yaw_quat(
                    q_yaw,
                    &mut snap.left_controller_pose.position,
                    Some(&mut snap.left_controller_pose.orientation),
                    Some(&mut snap.left_controller_pose.linear_velocity),
                );
            }
            if snap.right_controller_pose.active {
                eff_cal.apply_with_yaw_quat(
                    q_yaw,
                    &mut snap.right_controller_pose.position,
                    Some(&mut snap.right_controller_pose.orientation),
                    Some(&mut snap.right_controller_pose.linear_velocity),
                );
            }
            for hand in [&mut snap.left_hand, &mut snap.right_hand] {
                if !hand.active {
                    continue;
                }
                if hand.aim_valid {
                    eff_cal.apply_with_yaw_quat(
                        q_yaw,
                        &mut hand.aim_pos,
                        Some(&mut hand.aim_rot),
                        None,
                    );
                }
                for j in &mut hand.joints {
                    if j.valid {
                        eff_cal.apply_with_yaw_quat(q_yaw, &mut j.pos, Some(&mut j.rot), None);
                    }
                }
            }
            for j in snap.motion_trackers.poses.values_mut() {
                eff_cal.apply_with_yaw_quat(
                    q_yaw,
                    &mut j.pos,
                    Some(&mut j.rot),
                    Some(&mut j.lin_vel),
                );
            }
            if snap.body_tracking.active {
                for j in &mut snap.body_tracking.joints {
                    if j.valid {
                        eff_cal.apply_with_yaw_quat(
                            q_yaw,
                            &mut j.pos,
                            Some(&mut j.rot),
                            Some(&mut j.lin_vel),
                        );
                    }
                }
            }
        }
        snap
    }

    /// Build `BridgeTrackingPacket` directly under the read lock without cloning `VrTrackingState`.
    pub fn build_bridge_packet(&self) -> BridgeTrackingPacket {
        self.build_bridge_packet_at(Instant::now())
    }

    pub(crate) fn build_bridge_packet_at(&self, now: Instant) -> BridgeTrackingPacket {
        let model = self.controller_model();
        let st = self.state.read().unwrap();

        let eff_cal = st.effective_calibration();
        let apply_cal = !eff_cal.is_identity();
        let q_yaw = if apply_cal {
            eff_cal.yaw_quat()
        } else {
            [0.0, 0.0, 0.0, 1.0]
        };

        let mut hmd_pos = st.hmd.position;
        let mut hmd_rot = st.hmd.orientation;
        let mut hmd_lin_vel = st.hmd.linear_velocity;
        if st.hmd.active {
            st.hmd_adjustment.apply_to_pose(&mut hmd_pos, &mut hmd_rot);
        }
        if apply_cal {
            eff_cal.apply_with_yaw_quat(q_yaw, &mut hmd_pos, Some(&mut hmd_rot), Some(&mut hmd_lin_vel));
        }

        let map_ctrl = |pose: &PoseSnapshot,
                        ctrl: &ControllerSnapshot,
                        adj: &PoseAdjustment,
                        is_left: bool| {
            let active = pose.is_active_at(now);
            let expired = pose.active && !active;
            let mut pos = pose.position;
            let mut rot = pose.orientation;
            let mut lin_vel = pose.linear_velocity;
            if active {
                adj.apply_to_pose(&mut pos, &mut rot);
                if apply_cal {
                    eff_cal.apply_with_yaw_quat(q_yaw, &mut pos, Some(&mut rot), Some(&mut lin_vel));
                }
            }
            // The official driver's controller origin (render models and bindings expect it).
            crate::vr::controller_offset::apply(&model.offset(is_left), &mut pos, &mut rot);
            let (buttons, joy_x, joy_y, trigger, grip) = if expired {
                (0, 0.0, 0.0, 0.0, 0.0)
            } else {
                (
                    ctrl.state_bitmask,
                    ctrl.joystick_x,
                    ctrl.joystick_y,
                    ctrl.trigger,
                    ctrl.grip,
                )
            };
            (active, pos, rot, lin_vel, buttons, joy_x, joy_y, trigger, grip)
        };

        let (
            left_active,
            left_pos,
            left_rot,
            left_lin_vel,
            left_buttons,
            left_joy_x,
            left_joy_y,
            left_trigger,
            left_grip,
        ) = map_ctrl(
            &st.left_controller_pose,
            &st.left_controller,
            &st.left_ctrl_adjustment,
            true,
        );
        let (
            right_active,
            right_pos,
            right_rot,
            right_lin_vel,
            right_buttons,
            right_joy_x,
            right_joy_y,
            right_trigger,
            right_grip,
        ) = map_ctrl(
            &st.right_controller_pose,
            &st.right_controller,
            &st.right_ctrl_adjustment,
            false,
        );

        let left_hand = build_bridge_hand(&st.left_hand, now, &eff_cal, apply_cal, q_yaw);
        let right_hand = build_bridge_hand(&st.right_hand, now, &eff_cal, apply_cal, q_yaw);
        let body_active = st.body_tracking.is_active_at(now);
        let body_expired = st.body_tracking.active && !body_active;
        let steamvr_gaze = st.eye.steamvr_gaze_dir();

        BridgeTrackingPacket {
            magic: BRIDGE_MAGIC,
            version: BRIDGE_VERSION,
            timestamp_ns: st.hmd.timestamp_ns,
            hmd_active: u32::from(st.hmd.active),
            hmd_pos,
            hmd_rot,
            hmd_lin_vel,
            hmd_ang_vel: st.hmd.angular_velocity,
            ipd: st.ipd,
            refresh_rate: st.refresh_rate.clamp(30.0, 144.0),
            eye_width: st.render_eye_width.clamp(320, 8192) & !1,
            eye_height: st.render_eye_height.clamp(320, 8192) & !1,
            dp_mode: st.dp_mode,
            dp_rotation: st.dp_rotation,
            enc_codec: st.enc_codec,
            enc_bitrate_kbps: st.enc_bitrate_kbps,
            enc_force_idr_seq: st.enc_force_idr_seq,
            enc_aadt_mode: st.enc_aadt_mode,
            dp_relink_seq: st.dp_relink_seq,
            left_gaze: st.eye.left_gaze_2d,
            right_gaze: st.eye.right_gaze_2d,
            left_fov: [
                st.left_fov.left,
                st.left_fov.right,
                st.left_fov.up,
                st.left_fov.down,
            ],
            right_fov: [
                st.right_fov.left,
                st.right_fov.right,
                st.right_fov.up,
                st.right_fov.down,
            ],
            left_active: u32::from(left_active),
            left_pos,
            left_rot,
            left_lin_vel,
            left_ang_vel: st.left_controller_pose.angular_velocity,
            left_buttons,
            left_joy_x,
            left_joy_y,
            left_trigger,
            left_grip,
            right_active: u32::from(right_active),
            right_pos,
            right_rot,
            right_lin_vel,
            right_ang_vel: st.right_controller_pose.angular_velocity,
            right_buttons,
            right_joy_x,
            right_joy_y,
            right_trigger,
            right_grip,
            left_hand,
            right_hand,
            eye_to_head_valid: u32::from(st.eye_to_head_valid),
            eye_to_head_pad: 0,
            left_eye_pos: st.left_eye_pos,
            left_eye_rot: st.left_eye_rot,
            right_eye_pos: st.right_eye_pos,
            right_eye_rot: st.right_eye_rot,
            tracking_origin: st.tracking_origin as u32,
            local_space_height: st.local_space_height,
            hmd_battery: battery_fraction(st.hmd_battery_percent),
            left_battery: battery_fraction(st.left_controller.battery_percent),
            right_battery: battery_fraction(st.right_controller.battery_percent),
            left_lin_acc: st.left_controller_pose.linear_acceleration,
            right_lin_acc: st.right_controller_pose.linear_acceleration,
            gaze_valid: u32::from(steamvr_gaze.is_some()),
            gaze_dir: steamvr_gaze.unwrap_or([0.0, 0.0, -1.0]),
            body_trackers: std::array::from_fn(|slot| {
                let j_idx = BODY_TRACKER_JOINTS[slot];
                let enabled = (st.body_tracking.enabled_tracker_mask & (1u32 << slot)) != 0;
                let mapped = st.motion_trackers.roles[slot];
                let j = if let Some(id) = mapped {
                    let mut pose = st.motion_trackers.pose_at(id, now).unwrap_or_default();
                    if pose.valid && apply_cal {
                        eff_cal.apply_with_yaw_quat(
                            q_yaw,
                            &mut pose.pos,
                            Some(&mut pose.rot),
                            Some(&mut pose.lin_vel),
                        );
                    }
                    pose
                } else {
                    let mut pose = st.body_tracking.joints[j_idx];
                    if body_expired {
                        pose.valid = false;
                    } else if body_active && pose.valid && apply_cal {
                        eff_cal.apply_with_yaw_quat(
                            q_yaw,
                            &mut pose.pos,
                            Some(&mut pose.rot),
                            Some(&mut pose.lin_vel),
                        );
                    }
                    pose
                };
                let active = enabled && j.valid && (mapped.is_some() || body_active);
                BridgeBodyTrackerData {
                    active: u32::from(active),
                    joint_type: j_idx as u32,
                    pos: j.pos,
                    rot: j.rot,
                    lin_vel: j.lin_vel,
                    ang_vel: j.ang_vel,
                    pad: 0,
                }
            }),
        }
    }

    pub(crate) fn capture_pose_sample(&self) -> CapturePoseSample {
        let st = self.state.read().unwrap();
        let mut hmd_position = st.hmd.position;
        let mut hmd_orientation = st.hmd.orientation;
        if st.hmd.active {
            st.hmd_adjustment
                .apply_to_pose(&mut hmd_position, &mut hmd_orientation);
        }
        let eff_cal = st.effective_calibration();
        if !eff_cal.is_identity() {
            eff_cal.apply_with_yaw_quat(
                eff_cal.yaw_quat(),
                &mut hmd_position,
                Some(&mut hmd_orientation),
                None,
            );
        }
        CapturePoseSample {
            hmd_active: st.hmd.active,
            hmd_position,
            hmd_orientation,
            hmd_timestamp_ns: st.hmd.timestamp_ns,
            eye_active: st.eye.active,
            left_gaze_2d: st.eye.left_gaze_2d,
            right_gaze_2d: st.eye.right_gaze_2d,
            enc_bitrate_kbps: st.enc_bitrate_kbps,
        }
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
        self.headset
            .read()
            .map(|h| h.1)
            .unwrap_or(crate::vr::controller_offset::ControllerModel::Pico4S)
    }

    pub fn update_clock_offset(&self, offset_us: i64) {
        self.state.write().unwrap().clock_offset_us = offset_us;
        self.mark_state_changed();
    }

    pub(super) fn record_pose_arrival(&self, pose_ts_ns: i64) {
        if pose_ts_ns <= 0 {
            return;
        }
        let arrival = PoseArrival {
            pose_ts_ns,
            wall_ms: now_ms(),
            monotonic: Instant::now(),
        };
        if let Ok(mut q) = self.pose_arrivals.lock() {
            if q.back().is_some_and(|last| last.pose_ts_ns == pose_ts_ns) {
                return;
            }
            if q.len() >= 256 {
                q.pop_front();
            }
            q.push_back(arrival);
        }
    }

    /// Measure PC-side wait time (ms) from when `pose_ts_ns` arrived on PC until `until_ms`
    /// (encode start for direct NVENC, frame capture for the SHM/FFmpeg fallback). Uses the
    /// greatest arrival timestamp at or before the pose (within 25 ms) so out-of-order
    /// delivery does not skew the result. A PC wall-clock step between arrival and
    /// measurement is rejected. Clamped to `1..=500` to satisfy the 10.6.6 `>= 1` legacy
    /// Dynamic header check while reflecting real frame latency; 1 is the protocol floor
    /// when no measurement is available.
    pub(crate) fn measure_render_time_ms(&self, pose_ts_ns: i64, until_ms: i64) -> u32 {
        if pose_ts_ns <= 0 || until_ms <= 0 {
            return 1;
        }
        let Some(arrival) = self.pose_arrivals.lock().ok().and_then(|q| {
            q.iter()
                .filter(|a| {
                    a.pose_ts_ns <= pose_ts_ns
                        && pose_ts_ns.saturating_sub(a.pose_ts_ns) <= 25_000_000
                })
                .max_by_key(|a| a.pose_ts_ns)
                .copied()
        }) else {
            return 1;
        };
        // The arrival and encode timestamps share the PC wall clock. A step between them
        // would fabricate a latency, so reject measurements whose wall elapsed time
        // disagrees with the monotonic clock (abrupt steps are far larger than this).
        let wall_elapsed_ms = now_ms() - arrival.wall_ms;
        let mono_elapsed_ms = Instant::now()
            .saturating_duration_since(arrival.monotonic)
            .as_millis() as i64;
        if (wall_elapsed_ms - mono_elapsed_ms).abs() > 50 {
            return 1;
        }
        until_ms.saturating_sub(arrival.wall_ms).clamp(1, 500) as u32
    }

    pub fn on_device_pose(&self, ev: &DevicePoseEvent) {
        use std::sync::atomic::{AtomicI64, AtomicU32};
        static MOTION_LOG_COUNT: AtomicU32 = AtomicU32::new(0);
        static LAST_LOG_TS_NS: AtomicI64 = AtomicI64::new(0);
        static PREV_HEAD_TS_NS: AtomicI64 = AtomicI64::new(0);
        static PREV_HEAD_QY_BITS: AtomicU32 = AtomicU32::new(0);
        type PoseLogSample = (i64, [f32; 4], Option<(i64, [f32; 4])>, u64);
        let mut log_sample: Option<PoseLogSample> = None;
        let mut primary_head_ts_ns = 0i64;
        let mut left_ctrl_pose: Option<PoseSnapshot> = None;
        let mut right_ctrl_pose: Option<PoseSnapshot> = None;
        let mut clock_offset_us = 0i64;
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            // HMD `NotifyUpdateDevicePose` packs both `KDeviceTypeHead` (primary predicted
            // head pose) and `KDeviceTypeHeadBackup` (secondary backup prediction timestamp)
            // in the same `pose_arr`. Never let `HeadBackup` overwrite primary `Head`!
            let mut saw_primary_head = false;
            let mut primary_dt_us = 0i64;
            let mut primary_head: Option<PoseSnapshot> = None;
            let mut backup_head: Option<PoseSnapshot> = None;
            for p in &ev.pose_arr {
                let dev =
                    DeviceType::try_from(p.device_type).unwrap_or(DeviceType::KDeviceTypeUndef);
                let side = p
                    .hand_side
                    .and_then(|s| SideType::try_from(s).ok())
                    .unwrap_or(SideType::KSideUndef);
                match (dev, side) {
                    (DeviceType::KDeviceTypeHead, _) => {
                        let snap = PoseSnapshot::from(p);
                        let q = snap.orientation;
                        let norm2 = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
                        if p.active && norm2.is_finite() && norm2 >= 0.5 {
                            let prev_ts =
                                PREV_HEAD_TS_NS.swap(snap.timestamp_ns, Ordering::Relaxed);
                            primary_dt_us = if prev_ts > 0 {
                                (snap.timestamp_ns - prev_ts) / 1000
                            } else {
                                0
                            };
                            primary_head = Some(snap.clone());
                            primary_head_ts_ns = snap.timestamp_ns;
                            st.hmd = snap;
                            saw_primary_head = true;
                            trace!(pos = ?st.hmd.position, rot = ?st.hmd.orientation, "{}", crate::i18n::tr("HMD 6DoF pose", "头显 6DoF 位姿"));
                        }
                    }
                    (DeviceType::KDeviceTypeHeadBackup, _) => {
                        let snap = PoseSnapshot::from(p);
                        let q = snap.orientation;
                        let norm2 = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
                        if p.active && norm2.is_finite() && norm2 >= 0.5 {
                            backup_head = Some(snap);
                        }
                    }
                    (DeviceType::KDeviceTypeHandController, SideType::KSideLeft) => {
                        let snap = PoseSnapshot::from(p);
                        left_ctrl_pose = Some(snap.clone());
                        clock_offset_us = st.clock_offset_us;
                        st.left_controller_pose = snap;
                        if !p.active {
                            st.left_controller.clear_inputs();
                        }
                    }
                    (DeviceType::KDeviceTypeHandController, SideType::KSideRight) => {
                        let snap = PoseSnapshot::from(p);
                        right_ctrl_pose = Some(snap.clone());
                        clock_offset_us = st.clock_offset_us;
                        st.right_controller_pose = snap;
                        if !p.active {
                            st.right_controller.clear_inputs();
                        }
                    }
                    _ => {}
                }
            }
            if let Some(ref ph) = primary_head {
                let prev_qy = f32::from_bits(
                    PREV_HEAD_QY_BITS.swap(ph.orientation[1].to_bits(), Ordering::Relaxed),
                );
                let dqy = (ph.orientation[1] - prev_qy).abs();
                let prev_log = LAST_LOG_TS_NS.load(Ordering::Relaxed);
                if dqy > 0.008
                    && MOTION_LOG_COUNT.load(Ordering::Relaxed) < 12
                    && (prev_log == 0 || ph.timestamp_ns - prev_log >= 25_000_000)
                {
                    LAST_LOG_TS_NS.store(ph.timestamp_ns, Ordering::Relaxed);
                    MOTION_LOG_COUNT.fetch_add(1, Ordering::Relaxed);
                    let bk = backup_head
                        .as_ref()
                        .map(|b| ((b.timestamp_ns - ph.timestamp_ns) / 1000, b.orientation));
                    log_sample = Some((primary_dt_us, ph.orientation, bk, ph.location_flags));
                }
            }
            if !saw_primary_head && let Some(bh) = backup_head {
                st.hmd = bh;
            }
        }
        if primary_head_ts_ns > 0 {
            self.record_pose_arrival(primary_head_ts_ns);
        }
        if (left_ctrl_pose.is_some() || right_ctrl_pose.is_some())
            && let Ok(mut stats) = self.pose_stats.lock()
        {
            if let Some(ref lp) = left_ctrl_pose {
                stats[0].observe("left", lp, clock_offset_us);
            }
            if let Some(ref rp) = right_ctrl_pose {
                stats[1].observe("right", rp, clock_offset_us);
            }
        }
        if let Some((dt_us, rot, backup, flags)) = log_sample {
            debug!(
                dt_us,
                rot = ?rot,
                backup = ?backup,
                flags,
                "{}",
                crate::i18n::tr("HMD moving DevicePose sample", "头显移动 DevicePose 采样")
            );
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_view_locations(&self, ev: &ViewLocationsEvent) {
        if ev.pose_arr.len() < 2 {
            trace!(
                views = ev.pose_arr.len(),
                ts = ev.timestamp_ns,
                "{}", crate::i18n::tr("ViewLocationsEvent (< 2 views)", "ViewLocationsEvent（少于两个视图）")
            );
            return;
        }
        let mut left_pose: Option<PoseSnapshot> = None;
        let mut right_pose: Option<PoseSnapshot> = None;
        for (idx, p) in ev.pose_arr.iter().enumerate() {
            let snap = PoseSnapshot::from(p);
            let q = snap.orientation;
            let n2 = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
            if !n2.is_finite() || n2 < 0.5 {
                continue;
            }
            let side = p
                .hand_side
                .and_then(|s| SideType::try_from(s).ok())
                .unwrap_or(SideType::KSideUndef);
            match side {
                SideType::KSideLeft => left_pose = Some(snap),
                SideType::KSideRight => right_pose = Some(snap),
                _ => {
                    if idx == 0 && left_pose.is_none() {
                        left_pose = Some(snap);
                    } else if idx == 1 && right_pose.is_none() {
                        right_pose = Some(snap);
                    }
                }
            }
        }
        let (Some(mut lp), Some(mut rp)) = (left_pose, right_pose) else {
            return;
        };
        // Eye locations must be local to the head, in metres, and form a
        // plausible stereo pair. Never forward world-space or empty poses.
        let Some(ipd)=eye_pair_ipd(lp.position,rp.position) else {
            debug!(left=?lp.position,right=?rp.position,"{}", crate::i18n::tr("Rejected invalid eye-to-head geometry", "已拒绝无效的眼睛到头部几何变换"));
            return;
        };
        for q in [&mut lp.orientation,&mut rp.orientation] {
            let len=q.iter().map(|v|v*v).sum::<f32>().sqrt();
            for v in q.iter_mut(){*v/=len;}
        }
        let mut changed = false;
        let mut first = false;
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            let diff = |a: &[f32], b: &[f32]| -> bool {
                a.iter().zip(b.iter()).any(|(x, y)| (x - y).abs() > 1e-4)
            };
            if !st.eye_to_head_valid
                || (st.ipd-ipd).abs()>1e-4
                || diff(&st.left_eye_pos, &lp.position)
                || diff(&st.left_eye_rot, &lp.orientation)
                || diff(&st.right_eye_pos, &rp.position)
                || diff(&st.right_eye_rot, &rp.orientation)
            {
                first = !st.eye_to_head_valid;
                st.eye_to_head_valid = true;
                st.ipd=ipd;
                st.left_eye_pos = lp.position;
                st.left_eye_rot = lp.orientation;
                st.right_eye_pos = rp.position;
                st.right_eye_rot = rp.orientation;
                changed = true;
            }
        }
        if first || changed {
            debug!(
                ipd_mm=ipd*1000.0,
                left_pos = ?lp.position,
                left_rot = ?lp.orientation,
                right_pos = ?rp.position,
                right_rot = ?rp.orientation,
                "{}",
                crate::i18n::tr("HMD ViewLocationsEvent (EyeToHead) updated", "头显 ViewLocationsEvent (EyeToHead) 已更新")
            );
            self.bridge_notify.notify_one();
            self.broadcast_ipc();
        }
    }

    pub fn on_controller_button(&self, ev: &ControllerButtonEvent) {
        {
            let mut guard = self.state.write().unwrap();
            self.mark_state_changed();
            let st = &mut *guard;
            let (target, pose) = match SideType::try_from(ev.hand_side).ok() {
                Some(SideType::KSideLeft) => {
                    (&mut st.left_controller, &mut st.left_controller_pose)
                }
                Some(SideType::KSideRight) => {
                    (&mut st.right_controller, &mut st.right_controller_pose)
                }
                _ => return,
            };
            if ev.active {
                // After VR -> desktop, a stale pose in the backing state would
                // otherwise clear every newer button sample in snapshot().
                pose.expire_if_stale(Instant::now());
                target.active = true;
                target.state_bitmask = ev.state;
                target.joystick_x = ev.joystick_x;
                target.joystick_y = ev.joystick_y;
                target.trigger = ev.trigger_value;
                target.grip = ev.grip_value;
            } else {
                target.clear_inputs();
                pose.active = false;
                pose.last_updated = None;
            }
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_controller_state(&self, ev: &ControllerStateEvent) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            for c in &ev.states {
                match SideType::try_from(c.side_type).ok() {
                    Some(SideType::KSideLeft) => {
                        st.left_controller.active = c.active;
                        st.left_controller.update_battery(c.active, c.battery_percent);
                        if !c.active {
                            st.left_controller_pose.active = false;
                            st.left_controller_pose.last_updated = None;
                            st.left_controller.clear_inputs();
                        }
                    }
                    Some(SideType::KSideRight) => {
                        st.right_controller.active = c.active;
                        st.right_controller.update_battery(c.active, c.battery_percent);
                        if !c.active {
                            st.right_controller_pose.active = false;
                            st.right_controller_pose.last_updated = None;
                            st.right_controller.clear_inputs();
                        }
                    }
                    _ => {}
                }
            }
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_fov_changed(&self, ev: &FovChangedEvent) {
        let mut st = self.state.write().unwrap();
        self.mark_state_changed();
        for f in &ev.fov_infos {
            let snap = FovSnapshot {
                left: f.left,
                right: f.right,
                up: f.up,
                down: f.down,
            };
            match SideType::try_from(f.eye_side).ok() {
                Some(SideType::KSideLeft) => st.left_fov = snap,
                Some(SideType::KSideRight) => st.right_fov = snap,
                Some(SideType::KSideBoth) => {
                    st.left_fov = snap.clone();
                    st.right_fov = snap;
                }
                _ => {}
            }
        }
        debug!(left = ?st.left_fov, right = ?st.right_fov, "{}", crate::i18n::tr("HMD FOV updated", "头显 FOV 已更新"));
        drop(st);
        self.bridge_notify.notify_one();
    }

    pub fn on_ipd_changed(&self, ev: &IpdChangedEvent) {
        let Some(ipd)=normalize_ipd(ev.ipd) else {
            debug!(raw_ipd=ev.ipd,"{}", crate::i18n::tr("Rejected invalid HMD IPD", "已拒绝无效的头显瞳距"));
            return;
        };
        {
            let mut st=self.state.write().unwrap();
            self.mark_state_changed();
            if (st.ipd-ipd).abs()<=1e-4 && st.eye_to_head_valid{return;}
            // Preserve the measured midpoint and baseline direction if available.
            // An IPD-only event is sufficient to establish symmetric eye offsets.
            let (l,r)=rescale_eye_pair(st.left_eye_pos,st.right_eye_pos,ipd);
            if !st.eye_to_head_valid {
                st.left_eye_rot=[0.,0.,0.,1.];
                st.right_eye_rot=[0.,0.,0.,1.];
            }
            st.left_eye_pos=l;st.right_eye_pos=r;
            st.eye_to_head_valid=true;st.ipd=ipd;
        }
        debug!(ipd_mm = ipd * 1000.0, "{}", crate::i18n::tr("HMD IPD updated", "头显瞳距 IPD 已更新"));
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_battery_volumes(&self, ev: &DeviceBatteryVolumesEvent) {
        {
            let mut guard = self.state.write().unwrap();
            self.mark_state_changed();
            let st = &mut *guard;
            for b in &ev.device_battery_volume {
                match DeviceType::try_from(b.device_type).ok() {
                    Some(DeviceType::KDeviceTypeHead) => {
                        st.hmd_battery_percent = battery_reading(true, b.battery_percent);
                    }
                    Some(DeviceType::KDeviceTypeHandController) => {
                        // APK SendBatteryInfo sets hand_side independently of list order.
                        let (ctrl, pose) = match b.hand_side.and_then(|v| SideType::try_from(v).ok()) {
                            Some(SideType::KSideLeft) => (&mut st.left_controller, &mut st.left_controller_pose),
                            Some(SideType::KSideRight) => (&mut st.right_controller, &mut st.right_controller_pose),
                            _ => continue,
                        };
                        ctrl.update_battery(b.active, b.battery_percent);
                        if !b.active {
                            ctrl.clear_inputs();
                            pose.active = false;
                            pose.last_updated = None;
                        }
                    }
                    _ => {}
                }
            }
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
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

    /// A VR stop must not erase the battery data still arriving on the desktop switch.
    /// Only a full device disconnect clears the telemetry.
    pub fn reset_device_batteries(&self) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            st.motion_trackers = MotionTrackerSnapshot::default();
            st.body_tracking.connected_tracker_ids.clear();
            st.body_tracking.connected_tracker_sns.clear();
            st.body_tracking.calibrated = false;
            st.hmd_battery_percent = -1;
            st.left_controller.battery_percent = -1;
            st.right_controller.battery_percent = -1;
            st.left_controller.battery_active = None;
            st.right_controller.battery_active = None;
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_face_tracking(&self, ev: &FacialSimulationDataEvent) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            let was_active = st.face.active;
            st.face.update_from_proto(ev);
            if !was_active && st.face.active {
                debug!(
                    upper_valid = st.face.upper_valid,
                    lower_valid = st.face.lower_valid,
                    weights = st.face.weights.len(),
                    lips = st.face.lip_weights.len(),
                    jaw_open = st.face.weight(7),
                    smile_l = st.face.weight(19),
                    blink_l = st.face.weight(28),
                    blink_r = st.face.weight(38),
                    tongue_out = st.face.weight(51),
                    "{}",
                    crate::i18n::tr("first HMD FacialSimulationDataEvent active", "首帧头显面部追踪 FacialSimulationDataEvent 已激活")
                );
            }
        }
        let _ = self.osc_tx.try_send(());
        self.broadcast_ipc();
    }

    pub fn on_eye_tracking(&self, ev: &EyeTrackingDataEvent) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            let was_active = st.eye.active;
            st.eye.update_from_proto(ev);
            if !was_active && st.eye.active {
                debug!(
                    left_open = st.eye.left_openness,
                    right_open = st.eye.right_openness,
                    left_dir = ?st.eye.left_gaze_dir,
                    right_dir = ?st.eye.right_gaze_dir,
                    left_gaze = ?st.eye.left_gaze_2d,
                    right_gaze = ?st.eye.right_gaze_2d,
                    "{}",
                    crate::i18n::tr("first HMD EyeTrackingDataEvent active", "首帧头显眼动追踪 EyeTrackingDataEvent 已激活")
                );
            }
        }
        let _ = self.osc_tx.try_send(());
        self.broadcast_ipc();
    }

    pub fn on_hand_tracking(&self, ev: &HandJointLocationsEvent) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            let was_active = st.hand_tracking_active;
            for hand in &ev.hand_joints {
                match SideType::try_from(hand.side_type).ok() {
                    Some(SideType::KSideLeft) => st.left_hand.update_from_proto(hand),
                    Some(SideType::KSideRight) => st.right_hand.update_from_proto(hand),
                    _ => {}
                }
            }
            st.hand_tracking_active = st.left_hand.active || st.right_hand.active;
            if !was_active && st.hand_tracking_active {
                debug!(
                    left_active = st.left_hand.active,
                    left_joints = st.left_hand.valid_joint_count(),
                    left_aim = st.left_hand.aim_valid,
                    left_wrist = ?st.left_hand.joints[1].pos,
                    left_aim_pos = ?st.left_hand.aim_pos,
                    left_ctrl_active = st.left_controller_pose.active,
                    right_active = st.right_hand.active,
                    right_joints = st.right_hand.valid_joint_count(),
                    right_aim = st.right_hand.aim_valid,
                    right_wrist = ?st.right_hand.joints[1].pos,
                    right_aim_pos = ?st.right_hand.aim_pos,
                    right_ctrl_active = st.right_controller_pose.active,
                    "{}",
                    crate::i18n::tr("first HMD HandJointLocationsEvent active", "首帧头显手势追踪 HandJointLocationsEvent 已激活")
                );
            }
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn set_hand_tracking_active(&self, active: bool) {
        let mut st = self.state.write().unwrap();
        self.mark_state_changed();
        st.hand_tracking_active = active;
        if !active {
            st.left_hand.clear_active();
            st.right_hand.clear_active();
        }
    }

    pub fn on_motion_tracker_locations(&self, ev: &crate::proto::ps_rpc::LocateMotionTrackerData) {
        self.state.write().unwrap().motion_trackers.update(ev, Instant::now());
        self.mark_state_changed();
        self.bridge_notify.notify_one();
    }
    pub fn on_motion_tracker_connection(&self, id: u64, state: i32) {
        if let Ok(id) = u32::try_from(id) && (0..=1).contains(&state) {
            self.state.write().unwrap().motion_trackers.connection(id, state == 1);
            self.mark_state_changed();
            self.bridge_notify.notify_one();
        }
    }
    pub fn assign_motion_tracker(&self, slot: usize, id: Option<u32>) {
        self.state.write().unwrap().motion_trackers.assign(slot, id);
        self.mark_state_changed();
        self.bridge_notify.notify_one();
    }

    pub fn on_body_tracking(&self, ev: &BodyJointLocationsEvent) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            let was_active = st.body_tracking.active;
            st.body_tracking.update_from_proto(ev);
            if !was_active && st.body_tracking.active {
                let valid_joints = st.body_tracking.joints.iter().filter(|j| j.valid).count();
                debug!(
                    valid_joints,
                    pelvis = ?st.body_tracking.joints[0].pos,
                    "{}",
                    crate::i18n::tr(
                        "first HMD BodyJointLocationsEvent active",
                        "首帧头显体感追踪 BodyJointLocationsEvent 已激活"
                    )
                );
            }
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_body_tracker_state(&self, ev: &UpdateBodyTrackerStateEvent) {
        // The SDK has independent repeated ID and serial fields. Do not zip them
        // into an identity mapping without a verified converter contract.
        if ev.connected_tracker_id.len() > 64 || ev.connected_tracker_sn.len() > 64
            || ev.connected_tracker_sn.iter().any(|sn| sn.len() > 256 || sn.chars().any(char::is_control))
        {
            debug!("{}", crate::i18n::tr("ignoring invalid UpdateBodyTrackerStateEvent inventory", "忽略无效的 UpdateBodyTrackerStateEvent 追踪器列表"));
            return;
        }
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            st.body_tracking.calibrated = ev.calibrate_flag;
            st.body_tracking.motion_tracker_mode = ev.motion_tracker_mode;
            let mut ids = ev.connected_tracker_id.clone();
            ids.sort_unstable();
            ids.dedup();
            st.body_tracking.connected_tracker_ids = ids;
            st.body_tracking.connected_tracker_sns = ev.connected_tracker_sn.clone();
        }
        debug!(
            calibrated = ev.calibrate_flag,
            mode = ev.motion_tracker_mode,
            trackers = ?ev.connected_tracker_id,
            "{}", crate::i18n::tr("HMD UpdateBodyTrackerStateEvent", "收到头显 UpdateBodyTrackerStateEvent")
        );
        self.broadcast_ipc();
    }

    pub fn on_body_tracking_state(&self, ev: &UpdateBodyTrackingStateEvent) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            st.body_tracking.tracking_state_code = ev.state_code;
            st.body_tracking.tracking_status_code = ev.status_code;
        }
        debug!(
            state_code = ev.state_code,
            status_code = ev.status_code,
            error_code = ev.error_code,
            bands = ev.connect_band_count,
            "{}", crate::i18n::tr("HMD UpdateBodyTrackingStateEvent", "收到头显 UpdateBodyTrackingStateEvent")
        );
    }

    pub fn set_body_tracking_active(&self, active: bool) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            st.body_tracking.active = active;
            if !active {
                st.motion_trackers.poses.clear();
                st.motion_trackers.updated.clear();
                for j in &mut st.body_tracking.joints {
                    j.valid = false;
                }
            }
        }
        self.bridge_notify.notify_one();
    }

    pub fn set_body_tracker_enabled_mask(&self, mask: u32) {
        self.state.write().unwrap().body_tracking.enabled_tracker_mask = mask;
        self.mark_state_changed();
        self.bridge_notify.notify_one();
    }

    pub fn on_tracking_origin(&self, ev: &DeviceTrackingOriginEvent) {
        let level = TrackingOriginLevel::from_proto(ev.level);
        self.state.write().unwrap().tracking_origin = level;
        self.mark_state_changed();
        debug!(origin = ?level, "{}", crate::i18n::tr("HMD DeviceTrackingOriginEvent updated", "头显已更新追踪原点（DeviceTrackingOriginEvent）"));
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn set_tracking_origin(&self, level: TrackingOriginLevel) {
        self.state.write().unwrap().tracking_origin = level;
        self.mark_state_changed();
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_local_space_height(&self, ev: &UpdateLocalSpaceHeightEvent) {
        let h = sanitize_f32(ev.height).clamp(-3.0, 5.0);
        self.state.write().unwrap().local_space_height = h;
        self.mark_state_changed();
        debug!(height_m = h, "{}", crate::i18n::tr("HMD UpdateLocalSpaceHeightEvent updated", "头显已更新本地空间高度（UpdateLocalSpaceHeightEvent）"));
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn set_local_space_height(&self, height: f32) {
        let h = sanitize_f32(height).clamp(-3.0, 5.0);
        self.state.write().unwrap().local_space_height = h;
        self.mark_state_changed();
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn set_height_offset(&self, offset_m: f32) {
        let h = sanitize_f32(offset_m).clamp(-2.0, 2.0);
        self.state.write().unwrap().space_calibration.height_offset_m = h;
        self.mark_state_changed();
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_device_pose_adjustment(&self, ev: &DevicePoseAdjustmentEvent) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            for adj in &ev.data_arr {
                let val = PoseAdjustment::from_proto(adj);
                match (
                    DeviceType::try_from(adj.device_type).ok(),
                    adj.hand_side.and_then(|s| SideType::try_from(s).ok()),
                ) {
                    (Some(DeviceType::KDeviceTypeHead), _) => st.hmd_adjustment = val,
                    (Some(DeviceType::KDeviceTypeHandController), Some(SideType::KSideLeft)) => {
                        st.left_ctrl_adjustment = val
                    }
                    (Some(DeviceType::KDeviceTypeHandController), Some(SideType::KSideRight)) => {
                        st.right_ctrl_adjustment = val
                    }
                    _ => {}
                }
            }
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn set_pose_adjustments(
        &self,
        hmd: PoseAdjustment,
        left_ctrl: PoseAdjustment,
        right_ctrl: PoseAdjustment,
    ) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            st.hmd_adjustment = hmd;
            st.left_ctrl_adjustment = left_ctrl;
            st.right_ctrl_adjustment = right_ctrl;
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn recenter_vr_space(&self) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            let raw_pos = st.hmd.position;
            let raw_yaw = extract_yaw_rad(st.hmd.orientation);
            st.space_calibration.pos_offset = [-raw_pos[0], 0.0, -raw_pos[2]];
            st.space_calibration.yaw_offset_rad = -raw_yaw;
            info!(
                yaw_deg = (-raw_yaw).to_degrees(),
                pos_offset = ?st.space_calibration.pos_offset,
                "{}", crate::i18n::tr("VR play space recentered to current HMD pose", "已按当前头显位姿重置 VR 游戏空间中心")
            );
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn reset_space_calibration(&self) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            st.space_calibration = SpaceCalibration::default();
            st.hmd_adjustment = PoseAdjustment::default();
            st.left_ctrl_adjustment = PoseAdjustment::default();
            st.right_ctrl_adjustment = PoseAdjustment::default();
        }
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    /// Clear transient VR controller & hand tracking active flags (called on VR stop or disconnect).
    pub fn reset_tracking_inputs(&self) {
        let mut st = self.state.write().unwrap();
        self.mark_state_changed();
        st.left_controller_pose.active = false;
        st.right_controller_pose.active = false;
        st.left_controller.clear_inputs();
        st.right_controller.clear_inputs();
        st.hand_tracking_active = false;
        st.left_hand.clear_active();
        st.right_hand.clear_active();
        st.motion_trackers.poses.clear();
        st.motion_trackers.updated.clear();
        st.body_tracking.active = false;
        for j in &mut st.body_tracking.joints {
            j.valid = false;
        }
    }

    pub(super) fn broadcast_ipc(&self) {
        if self.ipc_tx.receiver_count() > 0
            && let Ok(line) = serde_json::to_string(&self.snapshot())
        {
            let _ = self.ipc_tx.send(line);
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
                                                        if stream.write_all(line.as_bytes()).await.is_err()
                                                            || stream.write_all(b"\n").await.is_err()
                                                        {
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
