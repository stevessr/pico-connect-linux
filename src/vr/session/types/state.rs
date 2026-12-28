use serde::Serialize;

use crate::vr::face_tracking::{EyeTrackingSnapshot, FaceTrackingSnapshot};

use super::{
    BodyTrackingSnapshot, ControllerSnapshot, FovSnapshot, HandSnapshot, MotionTrackerSnapshot,
    PoseAdjustment, PoseSnapshot, SpaceCalibration, TrackingOriginLevel,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VrFrameSource {
    /// Use live SteamVR Vulkan capture frames whenever available, else render 6DoF test scene.
    Auto,
    /// Only stream SteamVR Vulkan capture frames.
    SteamVrOnly,
    /// Always render built-in 6DoF-reactive 3D test scene.
    TestScene,
}

#[derive(Debug, Clone, Serialize)]
pub struct VrTrackingState {
    pub hmd: PoseSnapshot,
    pub left_controller_pose: PoseSnapshot,
    pub right_controller_pose: PoseSnapshot,
    pub left_controller: ControllerSnapshot,
    pub right_controller: ControllerSnapshot,
    pub left_fov: FovSnapshot,
    pub right_fov: FovSnapshot,
    pub eye_to_head_valid: bool,
    pub left_eye_pos: [f32; 3],
    pub left_eye_rot: [f32; 4],
    pub right_eye_pos: [f32; 3],
    pub right_eye_rot: [f32; 4],
    pub ipd: f32,
    pub refresh_rate: f32,
    pub render_eye_width: u32,
    pub render_eye_height: u32,
    pub dp_mode: u32,
    pub dp_rotation: u32,
    pub enc_codec: u32,
    pub enc_bitrate_kbps: u32,
    pub enc_force_idr_seq: u32,
    /// 0 = ET-AADT + Fixed Curve 1 (20.6.7+), 1 = Fixed-AADT Curve 1/2 (10.6.6 / PICO 4 Ultra), 2 = plain copy.
    pub enc_aadt_mode: u32,
    /// Bumped to make `driver_pico_linux.so` restart the DP output (fresh DP link start).
    pub dp_relink_seq: u32,
    pub hmd_battery_percent: i32,
    pub clock_offset_us: i64,
    pub face: FaceTrackingSnapshot,
    pub eye: EyeTrackingSnapshot,
    pub hand_tracking_active: bool,
    pub left_hand: HandSnapshot,
    pub right_hand: HandSnapshot,
    pub body_tracking: BodyTrackingSnapshot,
    pub motion_trackers: MotionTrackerSnapshot,
    pub tracking_origin: TrackingOriginLevel,
    pub local_space_height: f32,
    pub hmd_adjustment: PoseAdjustment,
    pub left_ctrl_adjustment: PoseAdjustment,
    pub right_ctrl_adjustment: PoseAdjustment,
    pub space_calibration: SpaceCalibration,
}

impl VrTrackingState {
    pub(crate) fn effective_calibration(&self) -> SpaceCalibration {
        let mut eff_cal = self.space_calibration;
        if self.tracking_origin == TrackingOriginLevel::EyeLevel && self.local_space_height > 0.1 {
            eff_cal.height_offset_m += self.local_space_height;
        }
        eff_cal
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CapturePoseSample {
    pub hmd_active: bool,
    pub hmd_position: [f32; 3],
    pub hmd_orientation: [f32; 4],
    pub hmd_timestamp_ns: i64,
    pub eye_active: bool,
    pub left_gaze_2d: [f32; 2],
    pub right_gaze_2d: [f32; 2],
    pub enc_bitrate_kbps: u32,
}

impl Default for VrTrackingState {
    fn default() -> Self {
        Self {
            hmd: PoseSnapshot {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.0, 1.6, 0.0],
                ..Default::default()
            },
            left_controller_pose: PoseSnapshot::default(),
            right_controller_pose: PoseSnapshot::default(),
            left_controller: ControllerSnapshot::default(),
            right_controller: ControllerSnapshot::default(),
            left_fov: FovSnapshot {
                left: -0.9162734,
                right: 0.7417405,
                up: 0.7523713,
                down: -0.7523713,
            },
            right_fov: FovSnapshot {
                left: -0.7417405,
                right: 0.9162734,
                up: 0.7523713,
                down: -0.7523713,
            },
            eye_to_head_valid: false,
            left_eye_pos: [-0.032, 0.0, 0.0],
            left_eye_rot: [0.0, 0.0, 0.0, 1.0],
            right_eye_pos: [0.032, 0.0, 0.0],
            right_eye_rot: [0.0, 0.0, 0.0, 1.0],
            ipd: 0.064,
            refresh_rate: 90.0,
            render_eye_width: 3840,
            render_eye_height: 3840,
            dp_mode: 0,
            dp_rotation: 0,
            enc_codec: 0,
            enc_bitrate_kbps: 75_000,
            enc_force_idr_seq: 0,
            enc_aadt_mode: 0,
            dp_relink_seq: 0,
            hmd_battery_percent: -1,
            clock_offset_us: 0,
            face: FaceTrackingSnapshot::default(),
            eye: EyeTrackingSnapshot::default(),
            hand_tracking_active: false,
            left_hand: HandSnapshot::default(),
            right_hand: HandSnapshot::default(),
            body_tracking: BodyTrackingSnapshot::default(),
            motion_trackers: MotionTrackerSnapshot::default(),
            tracking_origin: TrackingOriginLevel::FloorLevel,
            local_space_height: 0.0,
            hmd_adjustment: PoseAdjustment::default(),
            left_ctrl_adjustment: PoseAdjustment::default(),
            right_ctrl_adjustment: PoseAdjustment::default(),
            space_calibration: SpaceCalibration::default(),
        }
    }
}
