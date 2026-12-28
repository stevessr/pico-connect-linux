use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::proto::ps_rpc::pico_connect::DevicePoseAdjustment;
use crate::proto::ps_rpc::{
    BodyJointLocationsEvent, DevicePose, DeviceType, HandJointLocations, SideType,
};
use crate::vr::face_tracking::{EyeTrackingSnapshot, FaceTrackingSnapshot};
use crate::vr::steamvr_bridge::BridgeHandData;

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

/// Tracking universe / origin level (`ps_rpc.DeviceTrackingOriginEvent.TrackingOriginLevelType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[repr(u32)]
pub enum TrackingOriginLevel {
    Undefined = 0,
    EyeLevel = 1,
    #[default]
    FloorLevel = 2,
    StageLevel = 3,
}

impl TrackingOriginLevel {
    pub fn from_proto(v: i32) -> Self {
        match v {
            1 => Self::EyeLevel,
            2 => Self::FloorLevel,
            3 => Self::StageLevel,
            _ => Self::Undefined,
        }
    }
}

/// Per-device local pose calibration offset (`ps_rpc.pico_connect.DevicePoseAdjustment`).
/// Translation `(x, y, z)` is in meters and rotation `(pitch, yaw, roll)` is in degrees.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PoseAdjustment {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub pitch: f32,
    pub yaw: f32,
    pub roll: f32,
}

impl PoseAdjustment {
    pub fn is_zero(&self) -> bool {
        self.x.abs() < 1e-6
            && self.y.abs() < 1e-6
            && self.z.abs() < 1e-6
            && self.pitch.abs() < 1e-4
            && self.yaw.abs() < 1e-4
            && self.roll.abs() < 1e-4
    }

    pub fn from_proto(p: &DevicePoseAdjustment) -> Self {
        Self {
            x: sanitize_f32(p.x as f32),
            y: sanitize_f32(p.y as f32),
            z: sanitize_f32(p.z as f32),
            pitch: sanitize_f32(p.pitch as f32),
            yaw: sanitize_f32(p.yaw as f32),
            roll: sanitize_f32(p.roll as f32),
        }
    }

    pub fn to_proto(&self, device_type: DeviceType, hand_side: Option<SideType>) -> DevicePoseAdjustment {
        DevicePoseAdjustment {
            device_type: device_type as i32,
            hand_side: hand_side.map(|s| s as i32),
            x: self.x as f64,
            y: self.y as f64,
            z: self.z as f64,
            pitch: self.pitch as f64,
            yaw: self.yaw as f64,
            roll: self.roll as f64,
        }
    }

    pub fn apply_to_pose(&self, pos: &mut [f32; 3], rot: &mut [f32; 4]) {
        if self.is_zero() {
            return;
        }
        let rotated_offset = quat_rotate_vec(*rot, [self.x, self.y, self.z]);
        pos[0] += rotated_offset[0];
        pos[1] += rotated_offset[1];
        pos[2] += rotated_offset[2];
        let q_off = euler_deg_to_quat(self.pitch, self.yaw, self.roll);
        *rot = sanitize_quat(quat_mul(*rot, q_off));
    }
}

/// Global VR play-space calibration (yaw recenter + XZ/Y origin offset).
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SpaceCalibration {
    pub yaw_offset_rad: f32,
    pub pos_offset: [f32; 3],
    pub height_offset_m: f32,
}

impl SpaceCalibration {
    pub fn is_identity(&self) -> bool {
        self.yaw_offset_rad.abs() < 1e-6
            && self.pos_offset[0].abs() < 1e-6
            && self.pos_offset[1].abs() < 1e-6
            && self.pos_offset[2].abs() < 1e-6
            && self.height_offset_m.abs() < 1e-6
    }

    pub(crate) fn yaw_quat(&self) -> [f32; 4] {
        let (sy, cy) = (0.5 * self.yaw_offset_rad).sin_cos();
        [0.0, sy, 0.0, cy]
    }

    pub(crate) fn apply_with_yaw_quat(
        &self,
        q_yaw: [f32; 4],
        pos: &mut [f32; 3],
        rot: Option<&mut [f32; 4]>,
        lin_vel: Option<&mut [f32; 3]>,
    ) {
        let shifted = [
            pos[0] + self.pos_offset[0],
            pos[1] + self.pos_offset[1] + self.height_offset_m,
            pos[2] + self.pos_offset[2],
        ];
        *pos = quat_rotate_vec(q_yaw, shifted);
        if let Some(r) = rot {
            *r = sanitize_quat(quat_mul(q_yaw, *r));
        }
        if let Some(v) = lin_vel {
            *v = quat_rotate_vec(q_yaw, *v);
        }
    }

    pub fn apply_to_point_and_rot(
        &self,
        pos: &mut [f32; 3],
        rot: Option<&mut [f32; 4]>,
        lin_vel: Option<&mut [f32; 3]>,
    ) {
        if self.is_identity() {
            return;
        }
        self.apply_with_yaw_quat(self.yaw_quat(), pos, rot, lin_vel);
    }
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

/// PICO Motion Tracker / OpenXR body skeleton joint count (`OpenXrProgramImpl::GetBodyTrackingData`).
pub const BODY_JOINT_COUNT: usize = 24;
/// Standard SteamVR FBT tracker joint indices within the 24-joint PICO body skeleton:
/// Pelvis(0), Spine3/Chest(9), LeftFoot(10), RightFoot(11), LeftKnee(4), RightKnee(5),
/// LeftElbow(18), RightElbow(19).
pub const BODY_TRACKER_JOINTS: [usize; 8] = [0, 9, 10, 11, 4, 5, 18, 19];

#[derive(Debug, Clone, Copy, Serialize)]
pub struct BodyJointSnapshot {
    pub valid: bool,
    pub pos: [f32; 3],
    pub rot: [f32; 4], // x, y, z, w
    pub lin_vel: [f32; 3],
    pub ang_vel: [f32; 3],
}

impl Default for BodyJointSnapshot {
    fn default() -> Self {
        Self {
            valid: false,
            pos: [0.0; 3],
            rot: [0.0, 0.0, 0.0, 1.0],
            lin_vel: [0.0; 3],
            ang_vel: [0.0; 3],
        }
    }
}

/// Physical tracker poses are opt-in; no assumption is made about ID-to-body role order.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MotionTrackerSnapshot {
    pub roles: [Option<u32>; 8],
    pub connected: std::collections::BTreeMap<u32, bool>,
    pub poses: std::collections::BTreeMap<u32, BodyJointSnapshot>,
    #[serde(skip)]
    pub(super) updated: std::collections::BTreeMap<u32, Instant>,
}
impl MotionTrackerSnapshot {
    pub fn assign(&mut self, slot: usize, id: Option<u32>) {
        if slot >= self.roles.len() { return; }
        if let Some(id) = id {
            for role in &mut self.roles { if *role == Some(id) { *role = None; } }
        }
        self.roles[slot] = id;
    }
    pub fn connection(&mut self, id: u32, connected: bool) {
        if self.connected.len() >= 64 && !self.connected.contains_key(&id) { return; }
        self.connected.insert(id, connected);
        if !connected { self.poses.remove(&id); self.updated.remove(&id); }
    }
    pub fn expire(&mut self, now: Instant) {
        self.updated.retain(|_, t| now.saturating_duration_since(*t) <= Duration::from_millis(500));
        self.poses.retain(|id, _| self.updated.contains_key(id));
    }
    pub fn pose_at(&self, id: u32, now: Instant) -> Option<BodyJointSnapshot> {
        let updated = self.updated.get(&id)?;
        if now.saturating_duration_since(*updated) > Duration::from_millis(500) {
            return None;
        }
        self.poses.get(&id).copied()
    }
    pub fn update(&mut self, event: &crate::proto::ps_rpc::LocateMotionTrackerData, now: Instant) {
        self.expire(now);
        for loc in event.tracker_locations.iter().take(64) {
            let id = loc.tracker_id;
            if self.connected.get(&id) == Some(&false) { continue; }
            let Some(joint) = motion_tracker_joint(loc) else {
                self.poses.remove(&id); self.updated.remove(&id); continue;
            };
            if self.poses.len() >= 64 && !self.poses.contains_key(&id) { continue; }
            self.poses.insert(id, joint);
            self.updated.insert(id, now);
        }
    }
}
fn motion_tracker_joint(loc: &crate::proto::ps_rpc::MotionTrackerSpaceLocation) -> Option<BodyJointSnapshot> {
    // OpenXR-style orientation/position valid bits. Explicit role selection is required
    // because the SDK descriptor does not establish the tracking coordinate convention.
    if loc.location_flags & 3 != 3 { return None; }
    let pose = loc.pose.as_ref()?;
    let p = pose.position.as_ref()?;
    let q = pose.orientation.as_ref()?;
    let pos = [p.x,p.y,p.z];
    let rot = [q.x,q.y,q.z,q.w];
    if !pos.iter().all(|x| x.is_finite()) || !rot.iter().all(|x| x.is_finite()) || rot.iter().map(|x| x*x).sum::<f32>() < 0.5 { return None; }
    let mut result = BodyJointSnapshot { valid: true, pos, rot: sanitize_quat(rot), ..Default::default() };
    if let Some(v) = &loc.space_velocity {
        let read = |v: Option<&crate::proto::ps_rpc::Vector>| v.map(|v| [sanitize_f32(v.x),sanitize_f32(v.y),sanitize_f32(v.z)]).unwrap_or([0.0;3]);
        if v.velocity_flags & 1 != 0 { result.lin_vel = read(v.linear_velocity.as_ref()); }
        if v.velocity_flags & 2 != 0 { result.ang_vel = read(v.angular_velocity.as_ref()); }
    }
    Some(result)
}

#[derive(Debug, Clone, Serialize)]
pub struct BodyTrackingSnapshot {
    pub active: bool,
    pub calibrated: bool,
    pub motion_tracker_mode: i32,
    pub tracking_state_code: i32,
    pub tracking_status_code: i32,
    pub connected_tracker_ids: Vec<u32>,
    pub connected_tracker_sns: Vec<String>,
    /// Bitmask of enabled slots in `BODY_TRACKER_JOINTS` (default: all 8 enabled = `0xFF`).
    pub enabled_tracker_mask: u32,
    #[serde(skip_serializing)]
    pub last_updated: Option<Instant>,
    pub joints: [BodyJointSnapshot; BODY_JOINT_COUNT],
}

impl Default for BodyTrackingSnapshot {
    fn default() -> Self {
        Self {
            active: false,
            calibrated: false,
            motion_tracker_mode: 0,
            tracking_state_code: 0,
            tracking_status_code: 0,
            connected_tracker_ids: Vec::new(),
            connected_tracker_sns: Vec::new(),
            enabled_tracker_mask: 0xFF,
            last_updated: None,
            joints: [BodyJointSnapshot::default(); BODY_JOINT_COUNT],
        }
    }
}

impl BodyTrackingSnapshot {
    pub fn is_active_at(&self, now: Instant) -> bool {
        self.active
            && !self
                .last_updated
                .is_some_and(|t| now.saturating_duration_since(t) > Duration::from_millis(500))
    }

    pub fn expire_if_stale(&mut self, now: Instant) -> bool {
        if self.active
            && self
                .last_updated
                .is_some_and(|t| now.saturating_duration_since(t) > Duration::from_millis(500))
        {
            self.active = false;
            for j in &mut self.joints {
                j.valid = false;
            }
            return true;
        }
        false
    }

    pub fn update_from_proto(&mut self, ev: &BodyJointLocationsEvent) {
        if !ev.is_active {
            self.active = false;
            for j in &mut self.joints {
                j.valid = false;
            }
            return;
        }
        self.active = true;
        self.last_updated = Some(Instant::now());
        for (i, j) in self.joints.iter_mut().enumerate() {
            let loc = ev.joint_locations.get(i);
            let gp = ev.global_pose.get(i);
            let pose_opt = gp.or_else(|| loc.and_then(|l| l.pose.as_ref()));
            let flags_ok = loc
                .map(|l| l.location_flags == 0 || (l.location_flags & 0x03) != 0)
                .unwrap_or(gp.is_some());
            if flags_ok && let Some(pose) = pose_opt {
                let p = pose.position.as_ref();
                let o = pose.orientation.as_ref();
                let pos = [
                    sanitize_f32(p.map_or(0.0, |v| v.x)),
                    sanitize_f32(p.map_or(0.0, |v| v.y)),
                    sanitize_f32(p.map_or(0.0, |v| v.z)),
                ];
                let raw_q = [
                    o.map_or(0.0, |q| q.x),
                    o.map_or(0.0, |q| q.y),
                    o.map_or(0.0, |q| q.z),
                    o.map_or(1.0, |q| q.w),
                ];
                let qn2 = raw_q[0] * raw_q[0]
                    + raw_q[1] * raw_q[1]
                    + raw_q[2] * raw_q[2]
                    + raw_q[3] * raw_q[3];
                if qn2.is_finite() && qn2 >= 0.5 {
                    j.valid = true;
                    j.pos = pos;
                    j.rot = sanitize_quat(raw_q);
                } else {
                    j.valid = false;
                }
            } else {
                j.valid = false;
            }
            if let Some(vel) = ev.joint_velocities.get(i) {
                if let Some(lv) = &vel.linear_velocity {
                    j.lin_vel = [sanitize_f32(lv.x), sanitize_f32(lv.y), sanitize_f32(lv.z)];
                }
                if let Some(av) = &vel.angular_velocity {
                    j.ang_vel = [sanitize_f32(av.x), sanitize_f32(av.y), sanitize_f32(av.z)];
                }
            }
        }
    }
}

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

#[derive(Debug, Clone, Serialize, Default)]
pub struct PoseSnapshot {
    pub active: bool,
    pub timestamp_ns: i64,
    #[serde(skip)]
    pub last_updated: Option<Instant>,
    pub position: [f32; 3],
    pub orientation: [f32; 4], // x, y, z, w
    pub linear_velocity: [f32; 3],
    /// Linear acceleration (m/s^2); SteamVR uses it for prediction like the official driver.
    pub linear_acceleration: [f32; 3],
    pub angular_velocity: [f32; 3],
    pub location_flags: u64,
}

const CONTROLLER_STALE_TIMEOUT: Duration = Duration::from_millis(500);

impl PoseSnapshot {
    pub fn is_active_at(&self, now: Instant) -> bool {
        self.active
            && self
                .last_updated
                .is_some_and(|t| now.saturating_duration_since(t) <= CONTROLLER_STALE_TIMEOUT)
    }

    pub fn expire_if_stale(&mut self, now: Instant) -> bool {
        if self.active {
            let stale = self
                .last_updated
                .map(|t| now.saturating_duration_since(t) > CONTROLLER_STALE_TIMEOUT)
                .unwrap_or(true);
            if stale {
                self.active = false;
                self.last_updated = None;
                return true;
            }
        }
        false
    }
}

impl From<&DevicePose> for PoseSnapshot {
    fn from(p: &DevicePose) -> Self {
        let pos = p.position.as_ref();
        let rot = p.rotation.as_ref();
        let lin = p.linear.as_ref().and_then(|m| m.velocity.as_ref());
        let ang = p.angular.as_ref().and_then(|m| m.velocity.as_ref());
        let lin_acc = p.linear.as_ref().and_then(|m| m.acceleration.as_ref());
        Self {
            active: p.active,
            timestamp_ns: p.timestamp_ns,
            last_updated: p.active.then(Instant::now),
            position: pos.map(|v| [v.x, v.y, v.z]).unwrap_or([0.0; 3]),
            orientation: rot
                .map(|q| [q.x, q.y, q.z, q.w])
                .unwrap_or([0.0, 0.0, 0.0, 1.0]),
            linear_velocity: lin.map(|v| [v.x, v.y, v.z]).unwrap_or([0.0; 3]),
            linear_acceleration: lin_acc.map(|v| [v.x, v.y, v.z]).unwrap_or([0.0; 3]),
            angular_velocity: ang.map(|v| [v.x, v.y, v.z]).unwrap_or([0.0; 3]),
            location_flags: p.location_flags,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ControllerSnapshot {
    pub active: bool,
    pub state_bitmask: u32,
    pub joystick_x: f32,
    pub joystick_y: f32,
    pub trigger: f32,
    pub grip: f32,
    /// 0..=100, or -1 when no valid reading has arrived (or the controller is off).
    pub battery_percent: i32,
    /// None until a controller-state or battery-volume event is received.
    pub battery_active: Option<bool>,
}

impl Default for ControllerSnapshot {
    fn default() -> Self {
        Self {
            active: false,
            state_bitmask: 0,
            joystick_x: 0.0,
            joystick_y: 0.0,
            trigger: 0.0,
            grip: 0.0,
            battery_percent: -1,
            battery_active: None,
        }
    }
}

/// A battery reading from the headset: valid only for an active device and 0..=100.
pub(super) fn battery_reading(active: bool, percent: i32) -> i32 {
    if active && (0..=100).contains(&percent) {
        percent
    } else {
        -1
    }
}

impl ControllerSnapshot {
    pub(super) fn update_battery(&mut self, active: bool, percent: i32) {
        self.battery_active = Some(active);
        self.battery_percent = battery_reading(active, percent);
    }

    pub fn clear_inputs(&mut self) {
        self.active = false;
        self.state_bitmask = 0;
        self.joystick_x = 0.0;
        self.joystick_y = 0.0;
        self.trigger = 0.0;
        self.grip = 0.0;
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct FovSnapshot {
    pub left: f32,
    pub right: f32,
    pub up: f32,
    pub down: f32,
}

pub const HAND_JOINT_COUNT: usize = 26;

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

#[derive(Debug, Clone, Copy, Serialize)]
pub struct HandJointPose {
    pub valid: bool,
    pub pos: [f32; 3],
    pub rot: [f32; 4], // x, y, z, w
    pub radius: f32,
}

impl Default for HandJointPose {
    fn default() -> Self {
        Self {
            valid: false,
            pos: [0.0; 3],
            rot: [0.0, 0.0, 0.0, 1.0],
            radius: 0.0,
        }
    }
}

/// Decoded PICO / OpenXR `XR_EXT_hand_tracking` 26-joint hand snapshot + aim & pinch/grasp state.
#[derive(Debug, Clone, Serialize)]
pub struct HandSnapshot {
    pub active: bool,
    pub timestamp_ns: i64,
    #[serde(skip)]
    pub last_updated: Option<Instant>,
    pub joints: [HandJointPose; HAND_JOINT_COUNT],
    pub aim_valid: bool,
    pub aim_pos: [f32; 3],
    pub aim_rot: [f32; 4], // x, y, z, w
    pub pinch_index: f32,
    pub pinch_middle: f32,
    pub pinch_ring: f32,
    pub pinch_little: f32,
    pub click_strength: f32,
    pub grasp_value: f32,
    pub poke_active: bool,
    pub menu_pressed: bool,
}

impl Default for HandSnapshot {
    fn default() -> Self {
        Self {
            active: false,
            timestamp_ns: 0,
            last_updated: None,
            joints: [HandJointPose::default(); HAND_JOINT_COUNT],
            aim_valid: false,
            aim_pos: [0.0; 3],
            aim_rot: [0.0, 0.0, 0.0, 1.0],
            pinch_index: 0.0,
            pinch_middle: 0.0,
            pinch_ring: 0.0,
            pinch_little: 0.0,
            click_strength: 0.0,
            grasp_value: 0.0,
            poke_active: false,
            menu_pressed: false,
        }
    }
}

const HAND_STALE_TIMEOUT: Duration = Duration::from_millis(500);

impl HandSnapshot {
    pub fn valid_joint_count(&self) -> usize {
        self.joints.iter().filter(|j| j.valid).count()
    }

    pub fn clear_active(&mut self) {
        self.active = false;
        self.last_updated = None;
        self.aim_valid = false;
        self.pinch_index = 0.0;
        self.pinch_middle = 0.0;
        self.pinch_ring = 0.0;
        self.pinch_little = 0.0;
        self.click_strength = 0.0;
        self.grasp_value = 0.0;
        self.poke_active = false;
        self.menu_pressed = false;
        self.joints = [HandJointPose::default(); HAND_JOINT_COUNT];
    }

    pub fn is_active_at(&self, now: Instant) -> bool {
        self.active
            && self
                .last_updated
                .is_some_and(|t| now.saturating_duration_since(t) <= HAND_STALE_TIMEOUT)
    }

    pub fn expire_if_stale(&mut self, now: Instant) {
        if self.active {
            let stale = self
                .last_updated
                .map(|t| now.saturating_duration_since(t) > HAND_STALE_TIMEOUT)
                .unwrap_or(true);
            if stale {
                self.clear_active();
            }
        }
    }

    pub fn update_from_proto(&mut self, h: &HandJointLocations) {
        self.timestamp_ns = h.timestamp_ns;
        if !h.is_active {
            self.clear_active();
            return;
        }

        self.active = true;
        self.last_updated = Some(Instant::now());
        self.joints = [HandJointPose::default(); HAND_JOINT_COUNT];

        // OpenXR XR_SPACE_LOCATION_POSITION_VALID_BIT (2) | ORIENTATION_VALID_BIT (1).
        // If any joint carries non-zero flags, require both bits so occluded joints (flags == 0)
        // never spike to origin (0, 0, 0). Only if all joints omit flags fall back to non-zero pos.
        let any_flags = h.joint_locations.iter().any(|j| j.location_flags != 0);
        for (i, j) in h.joint_locations.iter().take(HAND_JOINT_COUNT).enumerate() {
            let Some(pose) = &j.pose else { continue };
            let pos = pose
                .position
                .as_ref()
                .map(|v| {
                    [
                        sanitize_finite(v.x),
                        sanitize_finite(v.y),
                        sanitize_finite(v.z),
                    ]
                })
                .unwrap_or([0.0; 3]);
            let rot = pose
                .orientation
                .as_ref()
                .map(|q| sanitize_quat([q.x, q.y, q.z, q.w]))
                .unwrap_or([0.0, 0.0, 0.0, 1.0]);
            let valid = if any_flags {
                (j.location_flags & 0x3) == 0x3
            } else {
                pos[0].abs() + pos[1].abs() + pos[2].abs() > 1e-6
            };
            self.joints[i] = HandJointPose {
                valid,
                pos,
                rot,
                radius: sanitize_finite(j.radius).max(0.0),
            };
        }

        self.aim_valid = false;
        self.pinch_index = 0.0;
        self.pinch_middle = 0.0;
        self.pinch_ring = 0.0;
        self.pinch_little = 0.0;
        self.click_strength = 0.0;
        self.grasp_value = 0.0;
        self.poke_active = false;
        self.menu_pressed = false;

        if let Some(aim) = &h.aim_state {
            self.pinch_index = sanitize_unit01(aim.pinch_strength_index);
            self.pinch_middle = sanitize_unit01(aim.pinch_strength_middle);
            self.pinch_ring = sanitize_unit01(aim.pinch_strength_ring);
            self.pinch_little = sanitize_unit01(aim.pinch_strength_little);
            self.click_strength = sanitize_unit01(aim.click_strength);
            // OpenXR XR_FB_hand_tracking_aim status bitmask:
            // 0x04=INDEX_PINCHING, 0x08=MIDDLE_PINCHING, 0x10=RING_PINCHING,
            // 0x20=LITTLE_PINCHING, 0x100=MENU_PRESSED.
            if (aim.status & 0x04) != 0 {
                self.pinch_index = 1.0;
                self.click_strength = 1.0;
            }
            if (aim.status & 0x08) != 0 {
                self.pinch_middle = 1.0;
            }
            if (aim.status & 0x10) != 0 {
                self.pinch_ring = 1.0;
            }
            if (aim.status & 0x20) != 0 {
                self.pinch_little = 1.0;
            }
            if (aim.status & 0x100) != 0 {
                self.menu_pressed = true;
            }
            // OpenXR XR_FB_hand_tracking_aim: bit 0 = COMPUTED, bit 1 = VALID (0x2).
            // Require VALID bit (0x2) so unvalidated/noisy computed rays never cause pointer jumps!
            if let Some(p) = &aim.aim_pose
                && let Some(v) = &p.position
            {
                let apos = [
                    sanitize_finite(v.x),
                    sanitize_finite(v.y),
                    sanitize_finite(v.z),
                ];
                let non_zero = apos[0].abs() + apos[1].abs() + apos[2].abs() > 1e-6;
                let valid = ((aim.status & 0x2) != 0 && non_zero) || (aim.status == 0 && non_zero);
                if valid {
                    self.aim_pos = apos;
                    self.aim_rot = p
                        .orientation
                        .as_ref()
                        .map(|q| sanitize_quat([q.x, q.y, q.z, q.w]))
                        .unwrap_or([0.0, 0.0, 0.0, 1.0]);
                    self.aim_valid = true;
                }
            }
        }

        if let Some(inter) = &h.interaction_state {
            if let Some(pinch) = &inter.pinch {
                if pinch.active || pinch.value > 0.01 {
                    self.pinch_index = self.pinch_index.max(sanitize_unit01(pinch.value));
                }
                if !self.aim_valid
                    && pinch.pose_valid
                    && let Some(p) = &pinch.pose
                    && let Some(v) = &p.position
                {
                    self.aim_pos = [
                        sanitize_finite(v.x),
                        sanitize_finite(v.y),
                        sanitize_finite(v.z),
                    ];
                    self.aim_rot = p
                        .orientation
                        .as_ref()
                        .map(|q| sanitize_quat([q.x, q.y, q.z, q.w]))
                        .unwrap_or([0.0, 0.0, 0.0, 1.0]);
                    self.aim_valid = true;
                }
            }
            if let Some(aim_act) = &inter.aim_activate {
                if aim_act.active || aim_act.value > 0.01 {
                    self.click_strength = self.click_strength.max(sanitize_unit01(aim_act.value));
                }
                if !self.aim_valid
                    && aim_act.pose_valid
                    && let Some(p) = &aim_act.pose
                    && let Some(v) = &p.position
                {
                    self.aim_pos = [
                        sanitize_finite(v.x),
                        sanitize_finite(v.y),
                        sanitize_finite(v.z),
                    ];
                    self.aim_rot = p
                        .orientation
                        .as_ref()
                        .map(|q| sanitize_quat([q.x, q.y, q.z, q.w]))
                        .unwrap_or([0.0, 0.0, 0.0, 1.0]);
                    self.aim_valid = true;
                }
            }
            if let Some(grasp) = &inter.grasp
                && (grasp.active || grasp.value > 0.01)
            {
                self.grasp_value = sanitize_unit01(grasp.value);
            }
            if let Some(poke) = &inter.poke {
                self.poke_active = poke.active && poke.value > 0.5;
            }
        }

        // ALVR `hand_gestures.rs` finger-radius-aware 3D thumb-tip (joint 5) to fingertip pinch fusion:
        // subtracting thumb + fingertip radii measures skin-to-skin distance rather than bone centers,
        // so natural comfortable fingertip contact cleanly reaches 1.0 every time.
        if self.joints[5].valid {
            let thumb = self.joints[5].pos;
            let thumb_r = if self.joints[5].radius > 0.003 && self.joints[5].radius < 0.025 {
                self.joints[5].radius
            } else {
                0.0075
            };
            let tip_pinch = |tip_idx: usize, fallback_r: f32| -> f32 {
                if !self.joints[tip_idx].valid {
                    return 0.0;
                }
                let tip = self.joints[tip_idx].pos;
                let tip_r =
                    if self.joints[tip_idx].radius > 0.003 && self.joints[tip_idx].radius < 0.025 {
                        self.joints[tip_idx].radius
                    } else {
                        fallback_r
                    };
                let dx = tip[0] - thumb[0];
                let dy = tip[1] - thumb[1];
                let dz = tip[2] - thumb[2];
                let surface_dist =
                    ((dx * dx + dy * dy + dz * dz).sqrt() - (thumb_r + tip_r)).max(0.0);
                // 2.8 cm surface gap -> 0.0 (open), 0.5 cm surface gap -> 1.0 (pinched)
                ((0.028 - surface_dist) / (0.028 - 0.005)).clamp(0.0, 1.0)
            };
            let g_idx = tip_pinch(10, 0.0065);
            let g_mid = tip_pinch(15, 0.0065);
            let g_rng = tip_pinch(20, 0.0060);
            let g_pnk = tip_pinch(25, 0.0050);
            self.pinch_index = self.pinch_index.max(g_idx);
            self.pinch_middle = self.pinch_middle.max(g_mid);
            self.pinch_ring = self.pinch_ring.max(g_rng);
            self.pinch_little = self.pinch_little.max(g_pnk);
            // Also derive fist grasp from middle/ring/little tips close to palm (joint 0)
            if self.joints[0].valid && self.joints[15].valid && self.joints[20].valid {
                let palm = self.joints[0].pos;
                let d_palm = |idx: usize| -> f32 {
                    let p = self.joints[idx].pos;
                    let dx = p[0] - palm[0];
                    let dy = p[1] - palm[1];
                    let dz = p[2] - palm[2];
                    (dx * dx + dy * dy + dz * dz).sqrt()
                };
                let avg_d = 0.5 * (d_palm(15) + d_palm(20));
                let g_grasp = ((0.095 - avg_d) / (0.095 - 0.055)).clamp(0.0, 1.0);
                self.grasp_value = self.grasp_value.max(g_grasp);
            }
        }
    }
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

pub(super) fn build_bridge_hand(
    hand: &HandSnapshot,
    now: Instant,
    eff_cal: &SpaceCalibration,
    apply_cal: bool,
    q_yaw: [f32; 4],
) -> BridgeHandData {
    if hand.active && !hand.is_active_at(now) {
        return BridgeHandData {
            aim_pos: hand.aim_pos,
            aim_rot: hand.aim_rot,
            ..BridgeHandData::default()
        };
    }
    let mut aim_pos = hand.aim_pos;
    let mut aim_rot = hand.aim_rot;
    if hand.active && hand.aim_valid && apply_cal {
        eff_cal.apply_with_yaw_quat(q_yaw, &mut aim_pos, Some(&mut aim_rot), None);
    }
    let mut out = BridgeHandData {
        active: u32::from(hand.active),
        aim_valid: u32::from(hand.aim_valid) | (u32::from(hand.menu_pressed) << 1),
        aim_pos,
        aim_rot,
        pinch_index: hand.pinch_index,
        pinch_middle: hand.pinch_middle,
        pinch_ring: hand.pinch_ring,
        pinch_little: hand.pinch_little,
        grasp_value: hand.grasp_value,
        click_strength: hand.click_strength,
        joint_valid_mask: 0,
        joint_pos: [[0.0; 3]; HAND_JOINT_COUNT],
        joint_rot: [[0.0, 0.0, 0.0, 1.0]; HAND_JOINT_COUNT],
    };
    for (i, j) in hand.joints.iter().enumerate() {
        if j.valid {
            let mut pos = j.pos;
            let mut rot = j.rot;
            if hand.active && apply_cal {
                eff_cal.apply_with_yaw_quat(q_yaw, &mut pos, Some(&mut rot), None);
            }
            out.joint_valid_mask |= 1u32 << i;
            out.joint_pos[i] = pos;
            out.joint_rot[i] = rot;
        }
    }
    out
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
