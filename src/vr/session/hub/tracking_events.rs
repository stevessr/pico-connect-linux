use std::time::Instant;

use tracing::{debug, info};

use super::super::types::{
    PoseAdjustment, SpaceCalibration, TrackingOriginLevel, extract_yaw_rad, sanitize_f32,
};
use super::VrTrackingHub;
use crate::proto::ps_rpc::pico_connect::DevicePoseAdjustmentEvent;
use crate::proto::ps_rpc::{
    BodyJointLocationsEvent, DeviceTrackingOriginEvent, DeviceType, EyeTrackingDataEvent,
    FacialSimulationDataEvent, HandJointLocationsEvent, SideType, UpdateBodyTrackerStateEvent,
    UpdateBodyTrackingStateEvent, UpdateLocalSpaceHeightEvent,
};

impl VrTrackingHub {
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
        self.on_hand_tracking_slice(&ev.hand_joints);
    }

    pub fn on_hand_tracking_slice(&self, hand_joints: &[crate::proto::ps_rpc::HandJointLocations]) {
        {
            let mut st = self.state.write().unwrap();
            self.mark_state_changed();
            let was_active = st.hand_tracking_active;
            for hand in hand_joints {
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
}
