use std::time::{SystemTime, UNIX_EPOCH};

mod body;
mod hand;
mod pose;
mod state;

pub use body::{
    BODY_JOINT_COUNT, BODY_TRACKER_JOINTS, BodyJointSnapshot, BodyTrackingSnapshot,
    MotionTrackerSnapshot,
};
pub use hand::{HAND_JOINT_COUNT, HandJointPose, HandSnapshot};
pub(super) use hand::build_bridge_hand;
pub use pose::{
    ControllerSnapshot, FovSnapshot, PoseAdjustment, PoseSnapshot, SpaceCalibration,
    TrackingOriginLevel,
};
pub(super) use pose::battery_reading;
pub(crate) use state::CapturePoseSample;
pub use state::{VrFrameSource, VrTrackingState};

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

// 10.x expects HMD-domain pose timestamps. Do not turn a missing pose into
// a PC Unix epoch timestamp; the capture clock mapping has not been verified.
pub(super) fn sdk_1067_pose_timestamp(ts: i64) -> i64 {
    if ts > 0 && ts < 1_000_000_000_000_000_000 { ts } else { 0 }
}

pub(super) fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}

pub(super) fn sanitize_f32(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

pub(super) fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

pub(super) fn quat_rotate_vec(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [v[0], v[1], v[2], 0.0];
    let q_conj = [-q[0], -q[1], -q[2], q[3]];
    let res = quat_mul(quat_mul(q, qv), q_conj);
    [res[0], res[1], res[2]]
}

pub(super) fn euler_deg_to_quat(pitch_deg: f32, yaw_deg: f32, roll_deg: f32) -> [f32; 4] {
    let (sp, cp) = (0.5 * pitch_deg.to_radians()).sin_cos();
    let (sy, cy) = (0.5 * yaw_deg.to_radians()).sin_cos();
    let (sr, cr) = (0.5 * roll_deg.to_radians()).sin_cos();
    let qy = [0.0, sy, 0.0, cy];
    let qx = [sp, 0.0, 0.0, cp];
    let qz = [0.0, 0.0, sr, cr];
    sanitize_quat(quat_mul(qy, quat_mul(qx, qz)))
}

pub(super) fn extract_yaw_rad(q: [f32; 4]) -> f32 {
    // Forward vector is -Z in OpenXR/SteamVR: rotate [0, 0, -1] by q
    let fwd = quat_rotate_vec(q, [0.0, 0.0, -1.0]);
    (-fwd[0]).atan2(-fwd[2])
}

#[inline]
pub(super) fn sanitize_finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

#[inline]
pub(super) fn sanitize_unit01(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
pub(super) fn sanitize_quat(q: [f32; 4]) -> [f32; 4] {
    let x = sanitize_finite(q[0]);
    let y = sanitize_finite(q[1]);
    let z = sanitize_finite(q[2]);
    let w = sanitize_finite(q[3]);
    let n2 = x * x + y * y + z * z + w * w;
    if !n2.is_finite() || n2 < 1e-8 {
        [0.0, 0.0, 0.0, 1.0]
    } else {
        let inv = n2.sqrt().recip();
        [x * inv, y * inv, z * inv, w * inv]
    }
}
