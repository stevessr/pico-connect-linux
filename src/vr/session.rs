//! VR Streaming engine (SteamVR / OpenXR mode) + real-time 6DoF, Face & Eye Tracking hub.
//!
//! Supports BOTH:
//! - Live SteamVR game frames captured via our ALVR-style Vulkan layer (`vr-frames.shm`)
//! - Procedural 6DoF-reactive 3D stereo test scene (automatic fallback when SteamVR isn't presenting)
//! - PICO Face Tracking (`FacialSimulationDataEvent`) + Eye Tracking (`EyeTrackingDataEvent`)
//!   with built-in VRChat OSC (`127.0.0.1:9000`) forwarder!

use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tracing::{debug, info, trace, warn};

use crate::media::dynamic_packet::{
    VideoPacketFormat, DynamicExtension, PicoDynamicHeader, PoseHeader,
};
use crate::media::encoder::{VideoEncoderConfig, is_keyframe_au, spawn_rate_controlled_encoder};
use crate::proto::ps_rpc::package_config::PackageType;
use crate::proto::ps_rpc::pico_connect::{DevicePoseAdjustment, DevicePoseAdjustmentEvent};
use crate::proto::ps_rpc::{
    BodyJointLocationsEvent, ControllerButtonEvent, ControllerStateEvent,
    DeviceBatteryVolumesEvent, DevicePose, DevicePoseEvent, DeviceTrackingOriginEvent,
    DeviceType, EyeTrackingDataEvent, FacialSimulationDataEvent, FovChangedEvent,
    HandJointLocations, HandJointLocationsEvent, IpdChangedEvent, SideType,
    UpdateBodyTrackerStateEvent, UpdateBodyTrackingStateEvent, UpdateLocalSpaceHeightEvent,
    ViewLocationsEvent,
};
use crate::transport::tcp::PeerSender;
use crate::vr::face_tracking::{
    EyeTrackingSnapshot, FaceTrackingSnapshot, OscFaceForwarder, OscQueryDiscoveryState,
    VrcftOutputMode, spawn_vrcft_oscquery_service,
};
use crate::vr::steamvr_bridge::{
    ENCODED_MAGIC, EncodedEyePacketHeader, SteamVrShmReader, encoded_socket_path,
};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

// 10.x expects HMD-domain pose timestamps. Do not turn a missing pose into
// a PC Unix epoch timestamp; the capture clock mapping has not been verified.
fn sdk_1067_pose_timestamp(ts: i64) -> i64 {
    if ts > 0 && ts < 1_000_000_000_000_000_000 { ts } else { 0 }
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}

fn sanitize_f32(v: f32) -> f32 {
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

    pub fn apply_to_point_and_rot(
        &self,
        pos: &mut [f32; 3],
        rot: Option<&mut [f32; 4]>,
        lin_vel: Option<&mut [f32; 3]>,
    ) {
        if self.is_identity() {
            return;
        }
        let shifted = [
            pos[0] + self.pos_offset[0],
            pos[1] + self.pos_offset[1] + self.height_offset_m,
            pos[2] + self.pos_offset[2],
        ];
        let q_yaw = [
            0.0,
            (0.5 * self.yaw_offset_rad).sin(),
            0.0,
            (0.5 * self.yaw_offset_rad).cos(),
        ];
        *pos = quat_rotate_vec(q_yaw, shifted);
        if let Some(r) = rot {
            *r = sanitize_quat(quat_mul(q_yaw, *r));
        }
        if let Some(v) = lin_vel {
            *v = quat_rotate_vec(q_yaw, *v);
        }
    }
}

fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

fn quat_rotate_vec(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [v[0], v[1], v[2], 0.0];
    let q_conj = [-q[0], -q[1], -q[2], q[3]];
    let res = quat_mul(quat_mul(q, qv), q_conj);
    [res[0], res[1], res[2]]
}

fn euler_deg_to_quat(pitch_deg: f32, yaw_deg: f32, roll_deg: f32) -> [f32; 4] {
    let (sp, cp) = (0.5 * pitch_deg.to_radians()).sin_cos();
    let (sy, cy) = (0.5 * yaw_deg.to_radians()).sin_cos();
    let (sr, cr) = (0.5 * roll_deg.to_radians()).sin_cos();
    let qy = [0.0, sy, 0.0, cy];
    let qx = [sp, 0.0, 0.0, cp];
    let qz = [0.0, 0.0, sr, cr];
    sanitize_quat(quat_mul(qy, quat_mul(qx, qz)))
}

fn extract_yaw_rad(q: [f32; 4]) -> f32 {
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
    updated: std::collections::BTreeMap<u32, Instant>,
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
fn battery_reading(active: bool, percent: i32) -> i32 {
    if active && (0..=100).contains(&percent) {
        percent
    } else {
        -1
    }
}

impl ControllerSnapshot {
    fn update_battery(&mut self, active: bool, percent: i32) {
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
fn sanitize_finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

#[inline]
fn sanitize_unit01(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn sanitize_quat(q: [f32; 4]) -> [f32; 4] {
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

/// Shared VR tracking hub receiving 6DoF poses, controller inputs, face tracking & eye tracking.
pub struct VrTrackingHub {
    state: RwLock<VrTrackingState>,
    ipc_tx: broadcast::Sender<String>,
    osc_tx: mpsc::Sender<()>,
    osc_stop_tx: watch::Sender<bool>,
    bridge_notify: Arc<Notify>,
    osc_enabled: AtomicBool,
    osc_target: RwLock<SocketAddr>,
    vrcft_mode: RwLock<VrcftOutputMode>,
    vrcft_eye: RwLock<crate::vr::vrcft::EyeOptions>,
    pub steamvr_frames_captured: AtomicU64,
    /// Controller pose diagnostics (left, right).
    pose_stats: std::sync::Mutex<[crate::vr::pose_stats::ControllerPoseStats; 2]>,
    /// Recent `(hmd_pose_ts_ns, pc_arrival_epoch_ms)` pairs used to measure real PC game/compositor
    /// render latency (`encode_start_ms - pose_arrival_ms`) without relying on clock offset.
    pose_arrivals: std::sync::Mutex<std::collections::VecDeque<(i64, i64)>>,
    /// The connected headset and the controller family for the official pose offsets.
    headset: RwLock<(
        crate::headset::HeadsetModel,
        crate::vr::controller_offset::ControllerModel,
    )>,
    /// The peer session whose headset this hub currently describes (0 = none). A session that is
    /// shutting down after a newer one took over must not reset the newer session's state.
    owner_session: AtomicU64,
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

// PICO firmware reports IPD in metres; also accept an unambiguous
// millimetre representation, never arbitrary scaling.
fn normalize_ipd(raw:f32)->Option<f32>{
    if !raw.is_finite(){return None;}
    let m=if (40.0..=90.0).contains(&raw){raw*0.001}else{raw};
    (0.04..=0.09).contains(&m).then_some(m)
}
fn eye_pair_ipd(l:[f32;3],r:[f32;3])->Option<f32>{
    if !l.iter().chain(r.iter()).all(|v|v.is_finite() && v.abs()<=0.25) || l[0]>=r[0]{return None;}
    let d=(0..3).map(|i|(r[i]-l[i]).powi(2)).sum::<f32>().sqrt();
    (0.04..=0.09).contains(&d).then_some(d)
}
fn rescale_eye_pair(l:[f32;3],r:[f32;3],ipd:f32)->([f32;3],[f32;3]){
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
            ipc_tx,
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
                            fwd.set_enabled(h.osc_enabled.load(Ordering::Relaxed));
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
        self.bridge_notify.notify_one();
    }

    pub fn set_render_resolution(&self, eye_width: u32, eye_height: u32) {
        let mut st = self.state.write().unwrap();
        st.render_eye_width = eye_width.clamp(320, 8192) & !1;
        st.render_eye_height = eye_height.clamp(320, 8192) & !1;
        drop(st);
        self.bridge_notify.notify_one();
    }

    pub fn set_dp_mode(&self, dp_mode: u32, dp_rotation: u32) {
        let mut st = self.state.write().unwrap();
        st.dp_mode = dp_mode.min(3);
        st.dp_rotation = dp_rotation.min(3);
        drop(st);
        self.bridge_notify.notify_one();
    }

    /// Configure zero-copy in-driver NVENC encoder (`codec`: 0=off/SHM, 1=H264, 2=H265, 3=AV1).
    pub fn set_stream_encoder(&self, codec: u32, per_eye_bitrate_kbps: u32) {
        let mut st = self.state.write().unwrap();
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
        self.bridge_notify.notify_one();
    }

    /// Request an immediate zero-restart IDR keyframe from `driver_pico_linux.so` NVENC.
    pub fn request_vr_keyframe(&self) {
        let mut st = self.state.write().unwrap();
        st.enc_force_idr_seq = st.enc_force_idr_seq.wrapping_add(1).max(1);
        drop(st);
        self.bridge_notify.notify_one();
    }

    /// Make the driver restart the DP output: CRTC off, lease released and taken again, full
    /// modeset (the DP link retrains and the HMD's DP-in sees a fresh video start).
    pub fn request_dp_relink(&self) {
        let mut st = self.state.write().unwrap();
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

    pub fn snapshot(&self) -> VrTrackingState {
        let mut snap = self.state.read().unwrap().clone();
        let now = Instant::now();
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
        let mut eff_cal = snap.space_calibration;
        if snap.tracking_origin == TrackingOriginLevel::EyeLevel && snap.local_space_height > 0.1 {
            eff_cal.height_offset_m += snap.local_space_height;
        }
        if !eff_cal.is_identity() {
            eff_cal.apply_to_point_and_rot(
                &mut snap.hmd.position,
                Some(&mut snap.hmd.orientation),
                Some(&mut snap.hmd.linear_velocity),
            );
            if snap.left_controller_pose.active {
                eff_cal.apply_to_point_and_rot(
                    &mut snap.left_controller_pose.position,
                    Some(&mut snap.left_controller_pose.orientation),
                    Some(&mut snap.left_controller_pose.linear_velocity),
                );
            }
            if snap.right_controller_pose.active {
                eff_cal.apply_to_point_and_rot(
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
                    eff_cal.apply_to_point_and_rot(
                        &mut hand.aim_pos,
                        Some(&mut hand.aim_rot),
                        None,
                    );
                }
                for j in &mut hand.joints {
                    if j.valid {
                        eff_cal.apply_to_point_and_rot(&mut j.pos, Some(&mut j.rot), None);
                    }
                }
            }
            for j in snap.motion_trackers.poses.values_mut() {
                eff_cal.apply_to_point_and_rot(&mut j.pos, Some(&mut j.rot), Some(&mut j.lin_vel));
            }
            if snap.body_tracking.active {
                for j in &mut snap.body_tracking.joints {
                    if j.valid {
                        eff_cal.apply_to_point_and_rot(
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
    }

    fn record_pose_arrival(&self, pose_ts_ns: i64, arrival_ms: i64) {
        if pose_ts_ns <= 0 {
            return;
        }
        if let Ok(mut q) = self.pose_arrivals.lock() {
            if q.back().is_some_and(|&(ts, _)| ts == pose_ts_ns) {
                return;
            }
            if q.len() >= 256 {
                q.pop_front();
            }
            q.push_back((pose_ts_ns, arrival_ms));
        }
    }

    /// Measure PC render + compositor wait time (ms) from when `pose_ts_ns` arrived on PC
    /// until `encode_start_ms` when encoding began. Clamped to `1..=500` to satisfy the
    /// 10.6.6 `>= 1` legacy Dynamic header check while reflecting real frame render time.
    pub(crate) fn measure_render_time_ms(&self, pose_ts_ns: i64, encode_start_ms: i64) -> u32 {
        if pose_ts_ns <= 0 || encode_start_ms <= 0 {
            return 1;
        }
        let arrival_ms = self.pose_arrivals.lock().ok().and_then(|q| {
            if let Some(&(_, ms)) = q.iter().rev().find(|&&(ts, _)| ts == pose_ts_ns) {
                return Some(ms);
            }
            q.iter()
                .rev()
                .find(|&&(ts, _)| ts <= pose_ts_ns && pose_ts_ns - ts <= 25_000_000)
                .map(|&(_, ms)| ms)
        });
        arrival_ms
            .map(|arr| encode_start_ms.saturating_sub(arr).clamp(1, 500) as u32)
            .unwrap_or(1)
    }

    pub fn on_device_pose(&self, ev: &DevicePoseEvent) {
        use std::sync::atomic::{AtomicI64, AtomicU32};
        static MOTION_LOG_COUNT: AtomicU32 = AtomicU32::new(0);
        static LAST_LOG_TS_NS: AtomicI64 = AtomicI64::new(0);
        static PREV_HEAD_TS_NS: AtomicI64 = AtomicI64::new(0);
        static PREV_HEAD_QY_BITS: AtomicU32 = AtomicU32::new(0);
        type PoseLogSample = (i64, [f32; 4], Option<(i64, [f32; 4])>, u64);
        let mut log_sample: Option<PoseLogSample> = None;
        {
            let mut st = self.state.write().unwrap();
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
                            self.record_pose_arrival(snap.timestamp_ns, now_ms());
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
                        st.left_controller_pose = PoseSnapshot::from(p);
                        if let Ok(mut stats) = self.pose_stats.lock() {
                            stats[0].observe("left", &st.left_controller_pose, st.clock_offset_us);
                        }
                        if !p.active {
                            st.left_controller.clear_inputs();
                        }
                    }
                    (DeviceType::KDeviceTypeHandController, SideType::KSideRight) => {
                        st.right_controller_pose = PoseSnapshot::from(p);
                        if let Ok(mut stats) = self.pose_stats.lock() {
                            stats[1].observe(
                                "right",
                                &st.right_controller_pose,
                                st.clock_offset_us,
                            );
                        }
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
        st.hand_tracking_active = active;
        if !active {
            st.left_hand.clear_active();
            st.right_hand.clear_active();
        }
    }

    pub fn on_motion_tracker_locations(&self, ev: &crate::proto::ps_rpc::LocateMotionTrackerData) {
        self.state.write().unwrap().motion_trackers.update(ev, Instant::now());
        self.bridge_notify.notify_one();
    }
    pub fn on_motion_tracker_connection(&self, id: u64, state: i32) {
        if let Ok(id) = u32::try_from(id) && (0..=1).contains(&state) {
            self.state.write().unwrap().motion_trackers.connection(id, state == 1);
            self.bridge_notify.notify_one();
        }
    }
    pub fn assign_motion_tracker(&self, slot: usize, id: Option<u32>) {
        self.state.write().unwrap().motion_trackers.assign(slot, id);
        self.bridge_notify.notify_one();
    }

    pub fn on_body_tracking(&self, ev: &BodyJointLocationsEvent) {
        {
            let mut st = self.state.write().unwrap();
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
        self.bridge_notify.notify_one();
    }

    pub fn on_tracking_origin(&self, ev: &DeviceTrackingOriginEvent) {
        let level = TrackingOriginLevel::from_proto(ev.level);
        self.state.write().unwrap().tracking_origin = level;
        debug!(origin = ?level, "{}", crate::i18n::tr("HMD DeviceTrackingOriginEvent updated", "头显已更新追踪原点（DeviceTrackingOriginEvent）"));
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn set_tracking_origin(&self, level: TrackingOriginLevel) {
        self.state.write().unwrap().tracking_origin = level;
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_local_space_height(&self, ev: &UpdateLocalSpaceHeightEvent) {
        let h = sanitize_f32(ev.height).clamp(-3.0, 5.0);
        self.state.write().unwrap().local_space_height = h;
        debug!(height_m = h, "{}", crate::i18n::tr("HMD UpdateLocalSpaceHeightEvent updated", "头显已更新本地空间高度（UpdateLocalSpaceHeightEvent）"));
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn set_local_space_height(&self, height: f32) {
        let h = sanitize_f32(height).clamp(-3.0, 5.0);
        self.state.write().unwrap().local_space_height = h;
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn set_height_offset(&self, offset_m: f32) {
        let h = sanitize_f32(offset_m).clamp(-2.0, 2.0);
        self.state.write().unwrap().space_calibration.height_offset_m = h;
        self.bridge_notify.notify_one();
        self.broadcast_ipc();
    }

    pub fn on_device_pose_adjustment(&self, ev: &DevicePoseAdjustmentEvent) {
        {
            let mut st = self.state.write().unwrap();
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

    fn broadcast_ipc(&self) {
        if self.ipc_tx.receiver_count() > 0
            && let Ok(line) = serde_json::to_string(&self.snapshot())
        {
            let _ = self.ipc_tx.send(line);
        }
    }

    /// Spawn a Unix domain socket server streaming live 6DoF + face/eye tracking JSON lines.
    pub fn spawn_ipc_server(
        self: &Arc<Self>,
        sock_path: PathBuf,
        mut stop_rx: watch::Receiver<bool>,
    ) {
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
            info!(path = %sock_path.display(), "{}", crate::i18n::tr("VR 6DoF + Face/Eye tracking JSON IPC listening", "VR 6DoF + 面部/眼动追踪 JSON IPC 正在监听"));
            loop {
                tokio::select! {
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
                                tokio::spawn(async move {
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
            if let Some(id) = bound_id
                && std::fs::metadata(&sock_path)
                    .ok()
                    .map(|m| (m.dev(), m.ino()))
                    == Some(id)
            {
                let _ = std::fs::remove_file(&sock_path);
            }
            debug!("{}", crate::i18n::tr("VR JSON IPC server stopped", "VR JSON IPC 服务已停止"));
        });
    }
}

/// Exact render/capture-time pose metadata paired 1:1 with each raw frame sent into the encoder,
/// ensuring accurate HMD Asynchronous TimeWarp (ATW) and exact left/right `frame_index` pairing!
#[derive(Clone, Copy)]
struct FramePoseMeta {
    frame_index: u32,
    pose: PoseHeader,
    pose_ts: i64,
    capture_ns: i64,
    gaze: [f32; 2],
}

#[derive(Default)]
struct EncodedEyeGate {
    channel: u8,
    ready: bool,
}

impl EncodedEyeGate {
    /// Returns (forward, request IDR). A fresh socket has no decodable reference chain.
    fn frame(&mut self, channel: u8, is_idr: bool) -> (bool, bool) {
        let rebound = self.channel != channel;
        if rebound {
            self.channel = channel;
            self.ready = false;
        }
        if channel == 0 {
            return (false, false);
        }
        self.ready |= is_idr;
        (self.ready, rebound)
    }
}

#[cfg(test)]
#[test]
fn encoded_eye_requires_a_fresh_idr_after_reconnect_or_rebind() {
    let mut eyes: [EncodedEyeGate; 2] = Default::default();
    assert_eq!(eyes[0].frame(7, true), (true, true));
    assert_eq!(eyes[0].frame(7, false), (true, false));
    assert_eq!(eyes[1].frame(8, false), (false, true));
    assert_eq!(eyes[0].frame(0, false), (false, false));
    assert_eq!(eyes[0].frame(7, false), (false, true));
    assert_eq!(eyes[0].frame(7, true), (true, false));

    let mut reconnected: [EncodedEyeGate; 2] = Default::default();
    assert_eq!(reconnected[0].frame(7, false), (false, true));
    assert_eq!(reconnected[1].frame(8, false), (false, true));
    assert_eq!(reconnected[0].frame(7, true), (true, false));
    reconnected[0].ready = false; // queue dropped part of the reference chain
    assert_eq!(reconnected[0].frame(7, false), (false, false));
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
    mut per_eye_cfg: VideoEncoderConfig,
    hub: Arc<VrTrackingHub>,
    sender: PeerSender,
    mut left_kf_rx: mpsc::Receiver<()>,
    mut right_kf_rx: mpsc::Receiver<()>,
    stop_rx: watch::Receiver<bool>,
) {
    per_eye_cfg.width = per_eye_cfg.width.clamp(320, 8192) & !1;
    per_eye_cfg.height = per_eye_cfg.height.clamp(320, 8192) & !1;
    per_eye_cfg.fps = per_eye_cfg.fps.clamp(30, 144);

    let direct_active = Arc::new(AtomicBool::new(false));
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
        let direct_c = Arc::clone(&direct_active);
        let fb_stop_tx_c = fb_stop_tx.clone();
        let mut stop_enc = stop_rx.clone();

        tokio::spawn(async move {
            let sock_path = encoded_socket_path();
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

            let mut logged_first_l = false;
            let mut logged_first_r = false;
            let mut last_drop_kf_req = Instant::now() - Duration::from_secs(10);
            let mut logged_unbound = false;
            let mut stat_frames_l: u64 = 0;
            let mut stat_bytes_l: u64 = 0;
            let mut last_stat_at = Instant::now();

            loop {
                tokio::select! {
                    res = stop_enc.changed() => {
                        if res.is_err() || *stop_enc.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        let Ok((mut stream, _)) = accept_res else {
                            break;
                        };
                        info!("{}", crate::i18n::tr("driver_pico_linux.so connected to vr-encoded.sock (zero-copy NVENC active!)", "driver_pico_linux.so 已连接到 vr-encoded.sock（零拷贝 NVENC 已激活！）"));
                        hub_c.request_vr_keyframe();
                        let mut eyes: [EncodedEyeGate; 2] = Default::default();
                        let mut hdr_buf = [0u8; std::mem::size_of::<EncodedEyePacketHeader>()];
                        let mut payload_buf: Vec<u8> = Vec::with_capacity(256 * 1024);

                        loop {
                            let read_hdr = tokio::select! {
                                res = stop_enc.changed() => {
                                    if res.is_err() || *stop_enc.borrow() {
                                        break;
                                    }
                                    continue;
                                }
                                r = stream.read_exact(&mut hdr_buf) => r,
                            };
                            if read_hdr.is_err() {
                                break;
                            }
                            let hdr: EncodedEyePacketHeader =
                                unsafe { std::ptr::read_unaligned(hdr_buf.as_ptr() as *const _) };
                            if hdr.magic != ENCODED_MAGIC
                                || hdr.payload_len == 0
                                || hdr.payload_len > 16 * 1024 * 1024
                            {
                                warn!(magic = format_args!("{:#x}", hdr.magic), len = hdr.payload_len, "{}", crate::i18n::tr("invalid vr-encoded.sock header", "无效的 vr-encoded.sock 帧头"));
                                break;
                            }
                            payload_buf.resize(hdr.payload_len as usize, 0);
                            let read_pay = tokio::select! {
                                res = stop_enc.changed() => {
                                    if res.is_err() || *stop_enc.borrow() {
                                        break;
                                    }
                                    continue;
                                }
                                r = stream.read_exact(&mut payload_buf) => r,
                            };
                            if read_pay.is_err() {
                                break;
                            }

                            if !direct_c.swap(true, Ordering::AcqRel) {
                                // Stop any SHM/FFmpeg fallback immediately once direct NVENC delivers frames
                                let _ = fb_stop_tx_c.send(true);
                            }

                            let is_left = hdr.eye == 0;
                            let is_idr = (hdr.flags & 1) != 0;
                            let tx_ch = if is_left {
                                lch.load(Ordering::Relaxed)
                            } else {
                                rch.load(Ordering::Relaxed)
                            };
                            let (forward, request_idr) = eyes[usize::from(!is_left)].frame(tx_ch, is_idr);
                            if request_idr {
                                hub_c.request_vr_keyframe();
                            }
                            if !forward {
                                if tx_ch == 0 && !logged_unbound {
                                    logged_unbound = true;
                                    debug!(eye = hdr.eye, "{}", crate::i18n::tr("dropping VR frames until the HMD binds the eye streams (SetStreamingSessionParamResponse)", "头显绑定双眼视频流前暂时丢弃 VR 帧（SetStreamingSessionParamResponse）"));
                                }
                                continue;
                            }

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

                            let pkt = match package_type.kind {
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
                                    package_type.serialize_extensions(
                                        hdr.frame_index,
                                        &exts,
                                        &payload_buf,
                                    )
                                }
                                PackageType::KRaw => Bytes::copy_from_slice(&payload_buf),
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
                                    ph.serialize_versioned(&payload_buf, package_type.legacy_dynamic)
                                }
                            };

                            let pkt_len = pkt.len();
                            let queued = sender_c.try_send_video_frame(tx_ch, pkt, is_idr);
                            if is_left {
                                hub_c.steamvr_frames_captured.fetch_add(1, Ordering::Relaxed);
                                stat_frames_l += 1;
                                stat_bytes_l += payload_buf.len() as u64;
                                if queued && !logged_first_l {
                                    logged_first_l = true;
                                    debug!(
                                        eye = "left_eye",
                                        channel = tx_ch,
                                        frame_index = hdr.frame_index,
                                        width = hdr.width,
                                        height = hdr.height,
                                        codec = hdr.codec,
                                        bytes = pkt_len,
                                        idr = (hdr.flags & 1) != 0,
                                        "{}",
                                        crate::i18n::tr("first zero-copy NVENC VR eye frame admitted to the send queue", "首帧零拷贝 NVENC VR 画面已进入发送队列")
                                    );
                                }
                                if last_stat_at.elapsed() >= Duration::from_secs(5) {
                                    let avg_kb = stat_bytes_l.checked_div(stat_frames_l).unwrap_or(0) / 1024;
                                    debug!(
                                        direct_nvenc_frames_5s = stat_frames_l,
                                        avg_eye_kb = avg_kb,
                                        res = format_args!("{}x{}", hdr.width, hdr.height),
                                        "{}",
                                        crate::i18n::tr("zero-copy NVENC VR stats", "零拷贝 NVENC VR 统计")
                                    );
                                    stat_frames_l = 0;
                                    stat_bytes_l = 0;
                                    last_stat_at = Instant::now();
                                }
                            } else if queued && !logged_first_r {
                                logged_first_r = true;
                                debug!(
                                    eye = "right_eye",
                                    channel = tx_ch,
                                    frame_index = hdr.frame_index,
                                    width = hdr.width,
                                    height = hdr.height,
                                    codec = hdr.codec,
                                    bytes = pkt_len,
                                    idr = (hdr.flags & 1) != 0,
                                    "{}",
                                    crate::i18n::tr("first zero-copy NVENC VR eye frame admitted to the send queue", "首帧零拷贝 NVENC VR 画面已进入发送队列")
                                );
                            }
                            if !queued {
                                for eye in &mut eyes {
                                    eye.ready = false;
                                }
                                if last_drop_kf_req.elapsed() >= Duration::from_millis(500) {
                                    last_drop_kf_req = Instant::now();
                                    hub_c.request_vr_keyframe();
                                }
                            }
                        }
                        debug!("{}", crate::i18n::tr("driver_pico_linux.so disconnected from vr-encoded.sock", "driver_pico_linux.so 已断开与 vr-encoded.sock 的连接"));
                    }
                }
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
            if direct_active.load(Ordering::Acquire) || *stop_rx.borrow() || *fb_stop_rx.borrow() {
                return;
            }
            info!("{}", crate::i18n::tr("direct NVENC not active after 2.5s -> starting SHM/FFmpeg VR fallback pipeline", "2.5s 后直通 NVENC 仍未激活 -> 启动 SHM/FFmpeg VR 回退管线"));
        }

        let (left_raw_tx, left_raw_rx) = mpsc::channel::<(Vec<u8>, FramePoseMeta)>(3);
        let (right_raw_tx, right_raw_rx) = mpsc::channel::<(Vec<u8>, FramePoseMeta)>(3);
        let (rate_tx, rate_rx) = watch::channel(per_eye_cfg.bitrate_kbps);

        spawn_eye_encode_and_send(
            "left_eye",
            true,
            left_channel,
            package_type,
            per_eye_cfg.clone(),
            Arc::clone(&hub),
            sender.clone(),
            left_raw_rx,
            fb_lkf_rx,
            fb_stop_rx.clone(),
            rate_rx.clone(),
        );
        spawn_eye_encode_and_send(
            "right_eye",
            false,
            right_channel,
            package_type,
            per_eye_cfg.clone(),
            Arc::clone(&hub),
            sender,
            right_raw_rx,
            fb_rkf_rx,
            fb_stop_rx.clone(),
            rate_rx,
        );

        let w = per_eye_cfg.width as usize;
        let h = per_eye_cfg.height as usize;
        let fps = per_eye_cfg.fps.max(1);
        let stop_prod = fb_stop_rx;

        let _ = std::thread::Builder::new()
            .name("pico-vr-capture".into())
            .spawn(move || {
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

                    let snap = hub.snapshot();
                    // Unlike direct NVENC, the FFmpeg path must restart both
                    // processes. Apply only the latest target, on a shared clock.
                    if fallback_rate_due(rate, snap.enc_bitrate_kbps, last_rate_change.elapsed()) {
                        rate = snap.enc_bitrate_kbps;
                        last_rate_change = Instant::now();
                        rate_tx.send_replace(rate);
                    }
                    if snap.hmd.active && !logged_first_pose {
                        logged_first_pose = true;
                        debug!(
                            pos = ?snap.hmd.position,
                            rot = ?snap.hmd.orientation,
                            eye_active = snap.eye.active,
                            left_gaze = ?snap.eye.left_gaze_2d,
                            "{}",
                            crate::i18n::tr("first live HMD 6DoF pose received during VR streaming", "VR 串流期间已收到首帧头显实时 6DoF 位姿")
                        );
                    }
                    let capture_ns = now_ns();
                    let pose_hdr = PoseHeader {
                        orientation: snap.hmd.orientation,
                        position: snap.hmd.position,
                    };
                    let pose_ts = if snap.hmd.timestamp_ns > 0 {
                        snap.hmd.timestamp_ns
                    } else {
                        capture_ns
                    };
                    let left_gaze = if snap.eye.active
                        && (snap.eye.left_gaze_2d[0] != 0.0 || snap.eye.left_gaze_2d[1] != 0.0)
                    {
                        snap.eye.left_gaze_2d
                    } else {
                        [0.5, 0.5]
                    };
                    let right_gaze = if snap.eye.active
                        && (snap.eye.right_gaze_2d[0] != 0.0 || snap.eye.right_gaze_2d[1] != 0.0)
                    {
                        snap.eye.right_gaze_2d
                    } else {
                        [0.5, 0.5]
                    };

                    let mut pushed_real = false;
                    if let Some(reader) = shm_reader.as_mut()
                        && let Some((left_rgba, right_rgba, shm_ts, shm_lg, shm_rg)) =
                            reader.try_read_stereo_rgba(w, h)
                        {
                            let meta_ts = if shm_ts > 0 { shm_ts } else { capture_ns };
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
                            let lg = sanitize_gaze(shm_lg, left_gaze);
                            let rg = sanitize_gaze(shm_rg, right_gaze);
                            if left_raw_tx.capacity() > 0 && right_raw_tx.capacity() > 0 {
                                let fidx = pair_frame_index;
                                pair_frame_index = pair_frame_index.wrapping_add(1).max(1);
                                let _ = left_raw_tx.try_send((
                                    left_rgba,
                                    FramePoseMeta {
                                        frame_index: fidx,
                                        pose: pose_hdr,
                                        pose_ts,
                                        capture_ns: meta_ts,
                                        gaze: lg,
                                    },
                                ));
                                let _ = right_raw_tx.try_send((
                                    right_rgba,
                                    FramePoseMeta {
                                        frame_index: fidx,
                                        pose: pose_hdr,
                                        pose_ts,
                                        capture_ns: meta_ts,
                                        gaze: rg,
                                    },
                                ));
                                hub.steamvr_frames_captured.fetch_add(1, Ordering::Relaxed);
                                stat_shm_frames += 1;
                            }
                            last_shm_frame_at = Instant::now();
                            pushed_real = true;
                        }
                    if last_stat_at.elapsed() >= Duration::from_secs(5) {
                        debug!(
                            shm_frames_5s = stat_shm_frames,
                            hmd_active = snap.hmd.active,
                            hmd_pos = ?snap.hmd.position,
                            "{}",
                            crate::i18n::tr("VR capture stats", "VR 采集统计")
                        );
                        stat_shm_frames = 0;
                        last_stat_at = Instant::now();
                    }

                    if !pushed_real
                        && frame_source != VrFrameSource::SteamVrOnly
                        && last_shm_frame_at.elapsed() > Duration::from_millis(500)
                        && left_raw_tx.capacity() > 0 && right_raw_tx.capacity() > 0 {
                            let fidx = pair_frame_index;
                            pair_frame_index = pair_frame_index.wrapping_add(1).max(1);
                            let left_rgba =
                                render_vr_horizon_frame(w, h, &snap.hmd.orientation, -0.5, frame_no);
                            let right_rgba =
                                render_vr_horizon_frame(w, h, &snap.hmd.orientation, 0.5, frame_no);
                            let _ = left_raw_tx.try_send((
                                left_rgba,
                                FramePoseMeta {
                                    frame_index: fidx,
                                    pose: pose_hdr,
                                    pose_ts,
                                    capture_ns,
                                    gaze: left_gaze,
                                },
                            ));
                            let _ = right_raw_tx.try_send((
                                right_rgba,
                                FramePoseMeta {
                                    frame_index: fidx,
                                    pose: pose_hdr,
                                    pose_ts,
                                    capture_ns,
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

fn fallback_rate_due(current: u32, next: u32, elapsed: Duration) -> bool {
    next != current && elapsed >= Duration::from_secs(if next < current { 1 } else { 4 })
}

#[allow(clippy::too_many_arguments)]
fn spawn_eye_encode_and_send(
    eye_name: &'static str,
    is_left: bool,
    video_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    cfg: VideoEncoderConfig,
    hub: Arc<VrTrackingHub>,
    sender: PeerSender,
    raw_rx: mpsc::Receiver<(Vec<u8>, FramePoseMeta)>,
    keyframe_rx: mpsc::Receiver<()>,
    mut stop_rx: watch::Receiver<bool>,
    rate: watch::Receiver<u32>,
) {
    tokio::spawn(async move {
        let (enc_tx, mut enc_rx) = mpsc::channel::<(Bytes, Option<FramePoseMeta>)>(8);
        // Use `rgb0` (4-byte RGBA ignoring alpha) so NVENC performs RGB->YUV420p directly in silicon
        // with zero CPU swscale overhead, while VAAPI/SW automatically convert `rgb0` -> `nv12`/`yuv420p`.
        spawn_rate_controlled_encoder(
            cfg.clone(),
            "rgb0",
            raw_rx,
            enc_tx,
            keyframe_rx,
            stop_rx.clone(),
            rate,
        );

        info!(
            eye = eye_name,
            channel = video_channel.load(Ordering::Relaxed),
            width = cfg.width,
            height = cfg.height,
            fps = cfg.fps,
            bitrate_kbps = cfg.bitrate_kbps,
            "{}",
            crate::i18n::tr("VR eye encoder pipeline active", "VR 眼图编码管线已启动")
        );

        let mut fallback_frame_index: u32 = 1;
        let mut logged_first_sent = false;
        let mut logged_unbound = false;
        // As on the direct NVENC path: after the channel changes (bind), send nothing until a
        // keyframe, since the headset's decoder starts fresh on the new channel.
        let mut last_ch = 0u8;
        let mut awaiting_idr = true;
        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        info!(eye = eye_name, channel = video_channel.load(Ordering::Relaxed), "{}", crate::i18n::tr("stopping VR eye video stream", "正在停止 VR 眼图视频流"));
                        break;
                    }
                }
                maybe_au = enc_rx.recv() => {
                    let Some((au, maybe_meta)) = maybe_au else {
                        debug!(eye = eye_name, channel = video_channel.load(Ordering::Relaxed), "{}", crate::i18n::tr("VR eye encoder channel closed", "VR 单眼编码器通道已关闭"));
                        break;
                    };
                    let tx_ch = video_channel.load(Ordering::Relaxed);
                    if tx_ch == 0 {
                        // the HMD has not bound this eye's stream yet
                        if !logged_unbound {
                            logged_unbound = true;
                            debug!(eye = eye_name, "{}", crate::i18n::tr("dropping VR frames until the HMD binds this eye's stream", "头显绑定此眼视频流前暂时丢弃 VR 帧"));
                        }
                        continue;
                    }
                    if tx_ch != last_ch {
                        last_ch = tx_ch;
                        awaiting_idr = true;
                    }
                    if awaiting_idr {
                        if !is_keyframe_au(cfg.codec, &au) {
                            continue;
                        }
                        awaiting_idr = false;
                    }
                    let t_ms = now_ms();
                    let t_ns = now_ns();
                    let meta = maybe_meta.unwrap_or_else(|| {
                        let snap = hub.snapshot();
                        let g = if is_left {
                            snap.eye.left_gaze_2d
                        } else {
                            snap.eye.right_gaze_2d
                        };
                        let gaze = if snap.eye.active && (g[0] != 0.0 || g[1] != 0.0) {
                            g
                        } else {
                            [0.5, 0.5]
                        };
                        FramePoseMeta {
                            frame_index: fallback_frame_index,
                            pose: PoseHeader {
                                orientation: snap.hmd.orientation,
                                position: snap.hmd.position,
                            },
                            pose_ts: if snap.hmd.timestamp_ns > 0 {
                                snap.hmd.timestamp_ns
                            } else {
                                t_ns
                            },
                            capture_ns: t_ns,
                            gaze,
                        }
                    });
                    let frame_index = meta.frame_index;
                    fallback_frame_index = frame_index.wrapping_add(1).max(1);

                    let is_kf = is_keyframe_au(cfg.codec, &au);
                    let pkt = match package_type.kind {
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
                            package_type.serialize_extensions(frame_index, &exts, &au)
                        }
                        PackageType::KRaw => au,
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
                                    let cap_ms = meta.capture_ns / 1_000_000;
                                    let render_cost = hub.measure_render_time_ms(ts, cap_ms);
                                    let enc_cost = t_ms.saturating_sub(cap_ms).clamp(1, 500) as u32;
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
                            hdr.serialize_versioned(&au, package_type.legacy_dynamic)
                        }
                    };
                    if !logged_first_sent {
                        logged_first_sent = true;
                        debug!(
                            eye = eye_name,
                            channel = tx_ch,
                            frame_index,
                            bytes = pkt.len(),
                            "{}",
                            crate::i18n::tr("first VR eye video frame transmitted to HMD", "已向头显发送首帧 VR 眼图视频帧")
                        );
                    }
                    sender.try_send_video_frame(tx_ch, pkt, is_kf);
                }
            }
        }
    });
}

/// Fast CPU procedural stereo VR sky/grid renderer reacting to real-time HMD yaw & pitch.
fn render_vr_horizon_frame(
    width: usize,
    height: usize,
    quat: &[f32; 4],
    eye_offset: f32,
    frame_no: u32,
) -> Vec<u8> {
    let [qx, qy, qz, qw] = *quat;
    let sinp = (2.0 * (qw * qx - qy * qz)).clamp(-1.0, 1.0);
    let pitch = sinp.asin();
    let yaw = (2.0 * (qw * qy + qx * qz)).atan2(1.0 - 2.0 * (qx * qx + qy * qy));

    let horizon_y = ((0.5 + pitch * 0.45) * height as f32) as i32;
    let yaw_px = ((yaw * 220.0 + eye_offset * 40.0) as i32).rem_euclid(128);
    let pulse = ((frame_no % 120) as i32 - 60).unsigned_abs() as u8;

    let mut rgba = vec![255u8; width * height * 4];
    for y in 0..height {
        let row_off = y * width * 4;
        let is_sky = (y as i32) < horizon_y;
        let is_horizon = ((y as i32) - horizon_y).abs() <= 2;
        for x in 0..width {
            let px = row_off + x * 4;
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
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::ps_rpc::{HandAimState, HandJointLocation, Pose, Quaternion, Vector};

    #[test]
    fn rate_updates_cannot_revive_a_stopped_or_replaced_session() {
        let hub = VrTrackingHub::new();
        hub.claim(2);
        hub.set_stream_encoder(1, 60_000);
        hub.set_stream_bitrate(1, 10_000);
        assert_eq!(hub.snapshot().enc_bitrate_kbps, 60_000);
        hub.set_stream_encoder(0, 0);
        hub.set_stream_bitrate(2, 30_000);
        let snap = hub.snapshot();
        assert_eq!((snap.enc_codec, snap.enc_bitrate_kbps), (0, 60_000));
    }

    #[test]
    fn ffmpeg_coalesces_rate_changes_and_recovers_slower_than_backoff() {
        assert!(!fallback_rate_due(50_000, 40_000, Duration::from_millis(999)));
        assert!(fallback_rate_due(50_000, 40_000, Duration::from_secs(1)));
        assert!(!fallback_rate_due(40_000, 50_000, Duration::from_secs(3)));
        assert!(fallback_rate_due(40_000, 50_000, Duration::from_secs(4)));
        assert!(!fallback_rate_due(40_000, 40_000, Duration::from_secs(10)));
    }

    #[test]
    fn ipd_only_updates_both_eye_transforms_and_rejects_invalid_values(){
        let hub=VrTrackingHub::new();
        hub.on_ipd_changed(&IpdChangedEvent{ipd:68.0,..Default::default()});
        let snap=hub.snapshot();
        assert!(snap.eye_to_head_valid);
        assert!((snap.ipd-0.068).abs()<1e-6);
        assert!((snap.left_eye_pos[0]+0.034).abs()<1e-6);
        assert!((snap.right_eye_pos[0]-0.034).abs()<1e-6);
        hub.on_ipd_changed(&IpdChangedEvent{ipd:f32::NAN,..Default::default()});
        assert!((hub.snapshot().ipd-0.068).abs()<1e-6);
        assert_eq!(normalize_ipd(0.0),None);
        assert_eq!(eye_pair_ipd([0.;3],[0.;3]),None);
        assert_eq!(eye_pair_ipd([1.,0.,0.],[1.064,0.,0.]),None);
        let (l,r)=rescale_eye_pair([-0.030,0.01,0.02],[0.034,0.01,0.02],0.070);
        assert!((eye_pair_ipd(l,r).unwrap()-0.070).abs()<1e-6);
        assert!(((l[0]+r[0])*0.5-0.002).abs()<1e-6);
        assert_eq!(l[1],0.01);
    }

    #[test]
    fn desktop_input_survives_a_stale_vr_pose_without_reviving_tracking() {
        let hub = VrTrackingHub::new();
        {
            let mut state = hub.state.write().unwrap();
            state.left_controller_pose.active = true;
            state.left_controller_pose.last_updated = Some(Instant::now() - Duration::from_secs(1));
        }
        hub.on_controller_button(&ControllerButtonEvent {
            hand_side: SideType::KSideLeft as i32,
            active: true,
            trigger_value: 0.8,
            ..Default::default()
        });
        let snap = hub.snapshot();
        assert!(!snap.left_controller_pose.active);
        assert!(snap.left_controller.active);
        assert_eq!(snap.left_controller.trigger, 0.8);
    }

    #[test]
    fn seamless_controller_to_hand_and_back_switch() {
        let hub = VrTrackingHub::new();

        // 1. Both physical controllers active
        hub.on_device_pose(&DevicePoseEvent {
            timestamp_ns: 1,
            pose_arr: vec![
                DevicePose {
                    device_type: DeviceType::KDeviceTypeHandController as i32,
                    hand_side: Some(SideType::KSideLeft as i32),
                    active: true,
                    ..Default::default()
                },
                DevicePose {
                    device_type: DeviceType::KDeviceTypeHandController as i32,
                    hand_side: Some(SideType::KSideRight as i32),
                    active: true,
                    ..Default::default()
                },
            ],
        });
        hub.on_controller_button(&ControllerButtonEvent {
            hand_side: SideType::KSideLeft as i32,
            active: true,
            trigger_value: 0.9,
            ..Default::default()
        });
        let s1 = hub.snapshot();
        assert!(s1.left_controller_pose.active && s1.right_controller_pose.active);
        assert!((s1.left_controller.trigger - 0.9).abs() < 1e-4);

        // 2. Left controller reports active=false via button event while left bare hand arrives ->
        //    Left switches seamlessly to hand, Right stays physical controller!
        hub.on_controller_button(&ControllerButtonEvent {
            hand_side: SideType::KSideLeft as i32,
            active: false,
            trigger_value: 0.9,
            ..Default::default()
        });
        hub.on_hand_tracking(&HandJointLocationsEvent {
            hand_joints: vec![HandJointLocations {
                side_type: SideType::KSideLeft as i32,
                timestamp_ns: 2,
                is_active: true,
                joint_locations: vec![HandJointLocation {
                    location_flags: 0x3,
                    pose: Some(Pose {
                        position: Some(Vector {
                            x: -0.2,
                            y: 1.2,
                            z: -0.3,
                        }),
                        orientation: Some(Quaternion {
                            x: 0.0,
                            y: 0.0,
                            z: 0.0,
                            w: 1.0,
                        }),
                    }),
                    radius: 0.01,
                }],
                joint_velocities: Vec::new(),
                aim_state: Some(HandAimState {
                    status: 0x3,
                    aim_pose: Some(Pose {
                        position: Some(Vector {
                            x: -0.2,
                            y: 1.2,
                            z: -0.3,
                        }),
                        orientation: Some(Quaternion {
                            x: 0.0,
                            y: 0.0,
                            z: 0.0,
                            w: 1.0,
                        }),
                    }),
                    pinch_strength_index: 0.8,
                    ..Default::default()
                }),
                interaction_state: None,
            }],
        });
        let s2 = hub.snapshot();
        assert!(!s2.left_controller_pose.active);
        assert_eq!(s2.left_controller.trigger, 0.0);
        assert!(s2.left_hand.active && s2.left_hand.aim_valid);
        assert!(s2.right_controller_pose.active);

        // 3. Simulate right controller set down on desk without active=false (stale > 500ms) ->
        //    Right controller auto-expires so bare hand can take over seamlessly!
        {
            let mut st = hub.state.write().unwrap();
            st.right_controller_pose.last_updated =
                Some(Instant::now() - Duration::from_millis(600));
            st.right_controller.trigger = 0.5;
        }
        let s3 = hub.snapshot();
        assert!(!s3.right_controller_pose.active);
        assert_eq!(s3.right_controller.trigger, 0.0);

        // 4. Pick left controller back up -> immediately switches back to physical controller
        hub.on_device_pose(&DevicePoseEvent {
            timestamp_ns: 3,
            pose_arr: vec![DevicePose {
                device_type: DeviceType::KDeviceTypeHandController as i32,
                hand_side: Some(SideType::KSideLeft as i32),
                active: true,
                ..Default::default()
            }],
        });
        let s4 = hub.snapshot();
        assert!(s4.left_controller_pose.active);
    }

    #[test]
    fn body_tracking_origin_height_and_pose_calibration() {
        let hub = VrTrackingHub::new();

        // 1. Body tracking 24 joints
        let mut joints = Vec::with_capacity(BODY_JOINT_COUNT);
        for i in 0..BODY_JOINT_COUNT {
            joints.push(crate::proto::ps_rpc::BodyJointLocation {
                location_flags: 0x3,
                pose: Some(Pose {
                    position: Some(Vector {
                        x: i as f32 * 0.01,
                        y: 1.0,
                        z: 0.0,
                    }),
                    orientation: Some(Quaternion {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    }),
                }),
                radius: 0.05,
            });
        }
        hub.on_body_tracking(&BodyJointLocationsEvent {
            timestamp_ns: 100,
            is_active: true,
            joint_locations: joints,
            ..Default::default()
        });
        hub.on_body_tracker_state(&UpdateBodyTrackerStateEvent {
            calibrate_flag: true,
            motion_tracker_mode: 1,
            connected_tracker_id: vec![1, 2, 3],
            connected_tracker_sn: vec!["SN1".into()],
        });

        let s1 = hub.snapshot();
        assert!(s1.body_tracking.active);
        assert!(s1.body_tracking.calibrated);
        assert_eq!(s1.body_tracking.connected_tracker_ids, vec![1, 2, 3]);
        hub.on_body_tracker_state(&UpdateBodyTrackerStateEvent {
            calibrate_flag: false, motion_tracker_mode: 2,
            connected_tracker_id: vec![3, 1, 3, 2],
            connected_tracker_sn: vec!["SN1".into()],
        });
        assert_eq!(hub.snapshot().body_tracking.connected_tracker_ids, vec![1, 2, 3]);
        hub.on_body_tracker_state(&UpdateBodyTrackerStateEvent {
            connected_tracker_id: vec![0; 65], ..Default::default()
        });
        assert_eq!(hub.snapshot().body_tracking.connected_tracker_ids, vec![1, 2, 3]);
        // Restore calibrated state for the subsequent origin/recenter assertions.
        hub.on_body_tracker_state(&UpdateBodyTrackerStateEvent {
            calibrate_flag: true, motion_tracker_mode: 1,
            connected_tracker_id: vec![1, 2, 3], connected_tracker_sn: vec!["SN1".into()],
        });
        assert!((s1.body_tracking.joints[10].pos[0] - 0.10).abs() < 1e-5);

        // 2. Tracking origin EyeLevel + LocalSpaceHeight lifts poses
        hub.on_tracking_origin(&DeviceTrackingOriginEvent {
            level: TrackingOriginLevel::EyeLevel as i32,
        });
        hub.on_local_space_height(&UpdateLocalSpaceHeightEvent { height: 1.65 });
        hub.on_device_pose(&DevicePoseEvent {
            timestamp_ns: 200,
            pose_arr: vec![DevicePose {
                device_type: DeviceType::KDeviceTypeHead as i32,
                active: true,
                position: Some(Vector {
                    x: 1.0,
                    y: 0.0,
                    z: 2.0,
                }),
                rotation: Some(Quaternion {
                    x: 0.0,
                    y: std::f32::consts::FRAC_1_SQRT_2,
                    z: 0.0,
                    w: std::f32::consts::FRAC_1_SQRT_2,
                }),
                ..Default::default()
            }],
        });

        let s2 = hub.snapshot();
        assert_eq!(s2.tracking_origin, TrackingOriginLevel::EyeLevel);
        assert!((s2.hmd.position[1] - 1.65).abs() < 1e-4);

        // 3. Per-device pose adjustment + space recenter
        hub.on_device_pose_adjustment(&DevicePoseAdjustmentEvent {
            data_arr: vec![DevicePoseAdjustment {
                device_type: DeviceType::KDeviceTypeHead as i32,
                hand_side: None,
                x: 0.0,
                y: 0.1,
                z: 0.0,
                pitch: 0.0,
                yaw: 0.0,
                roll: 0.0,
            }],
        });
        hub.recenter_vr_space();
        let s3 = hub.snapshot();
        assert!(s3.hmd.position[0].abs() < 1e-4);
        assert!(s3.hmd.position[2].abs() < 1e-4);
        assert!((s3.hmd.position[1] - 1.75).abs() < 1e-4);

        hub.reset_space_calibration();
        let s4 = hub.snapshot();
        assert!((s4.hmd.position[0] - 1.0).abs() < 1e-4);
        assert!((s4.hmd.position[2] - 2.0).abs() < 1e-4);
    }
}

#[cfg(test)]
#[test]
fn apk_battery_volumes_route_by_device_and_side() {
    use crate::proto::ps_rpc::DeviceBatteryVolume;
    let hub = VrTrackingHub::new();
    let entry = |device_type: DeviceType, hand_side: Option<SideType>, active: bool, battery_percent| DeviceBatteryVolume {
        device_type: device_type as i32, hand_side: hand_side.map(|v| v as i32), active, battery_percent,
    };
    hub.on_battery_volumes(&DeviceBatteryVolumesEvent { device_battery_volume: vec![
        entry(DeviceType::KDeviceTypeHandController, Some(SideType::KSideRight), true, 43),
        entry(DeviceType::KDeviceTypeHead, None, true, 87),
        entry(DeviceType::KDeviceTypeHandController, Some(SideType::KSideLeft), true, 0),
        entry(DeviceType::KDeviceTypeHandController, None, true, 99),
    ] });
    let snap = hub.snapshot();
    assert_eq!(snap.hmd_battery_percent, 87);
    assert_eq!(snap.left_controller.battery_percent, 0);
    assert_eq!(snap.right_controller.battery_percent, 43);
    hub.reset_tracking_inputs();
    assert_eq!(hub.snapshot().right_controller.battery_percent, 43);
    hub.on_battery_volumes(&DeviceBatteryVolumesEvent { device_battery_volume: vec![
        entry(DeviceType::KDeviceTypeHandController, Some(SideType::KSideRight), false, 100),
    ] });
    assert_eq!(hub.snapshot().right_controller.battery_percent, -1);
    assert_eq!(hub.snapshot().right_controller.battery_active, Some(false));
    assert_eq!(hub.snapshot().left_controller.battery_percent, 0);
    hub.reset_device_batteries();
    assert_eq!(hub.snapshot().hmd_battery_percent, -1);
    assert_eq!(hub.snapshot().left_controller.battery_active, None);
}

#[cfg(test)]
#[test]
fn explicit_motion_tracker_roles_and_stale_pose_invalidation() {
    use crate::proto::ps_rpc::{LocateMotionTrackerData, MotionTrackerSpaceLocation, Pose, Quaternion, Vector};
    let mut state = MotionTrackerSnapshot::default();
    let now = Instant::now();
    let mut loc = MotionTrackerSpaceLocation { tracker_id: 17, location_flags: 3,
        pose: Some(Pose { position: Some(Vector { x: 1., y: 2., z: 3. }), orientation: Some(Quaternion { x: 0., y: 0., z: 0., w: 1. }) }),
        ..Default::default() };
    state.assign(0, Some(17)); state.assign(2, Some(17));
    assert_eq!(state.roles[0], None); assert_eq!(state.roles[2], Some(17));
    state.update(&LocateMotionTrackerData { timestamp_ns: 1, tracker_locations: vec![loc.clone()] }, now);
    assert!(state.poses[&17].valid);
    state.expire(now + Duration::from_millis(501));
    assert!(state.poses.is_empty());
    loc.location_flags = 1;
    state.update(&LocateMotionTrackerData { timestamp_ns: 2, tracker_locations: vec![loc.clone()] }, now);
    assert!(state.poses.is_empty());
    loc.location_flags = 3;
    state.connection(17,false);
    state.update(&LocateMotionTrackerData { timestamp_ns: 3, tracker_locations: vec![loc] }, now);
    assert!(state.poses.is_empty());
}

#[cfg(test)]
#[test]
fn vr_render_time_measures_pose_arrival_to_encode_start() {
    let hub = VrTrackingHub::new();
    hub.record_pose_arrival(100_000_000_000, 1_700_000_000_000);
    hub.record_pose_arrival(100_011_000_000, 1_700_000_000_011);
    assert_eq!(hub.measure_render_time_ms(100_000_000_000, 1_700_000_000_018), 18);
    assert_eq!(hub.measure_render_time_ms(100_011_000_000, 1_700_000_000_054), 43);
    // Slightly shifted timestamp within 25 ms matches the nearest prior pose.
    assert_eq!(hub.measure_render_time_ms(100_015_000_000, 1_700_000_000_030), 19);
    // Missing or invalid timestamps stay at the 10.6.6 >= 1 floor.
    assert_eq!(hub.measure_render_time_ms(0, 1_700_000_000_030), 1);
    assert_eq!(hub.measure_render_time_ms(50_000_000_000, 1_700_000_000_030), 1);
}

#[cfg(test)]
#[test]
fn battery_volumes_route_by_device_and_side() {
    use crate::proto::ps_rpc::DeviceBatteryVolume;
    let hub = VrTrackingHub::new();
    let entry =
        |device_type: DeviceType, hand_side: Option<SideType>, active: bool, battery_percent| {
            DeviceBatteryVolume {
                device_type: device_type as i32,
                hand_side: hand_side.map(|v| v as i32),
                active,
                battery_percent,
            }
        };
    assert_eq!(hub.snapshot().hmd_battery_percent, -1);
    assert_eq!(hub.snapshot().left_controller.battery_percent, -1);
    hub.on_battery_volumes(&DeviceBatteryVolumesEvent {
        device_battery_volume: vec![
            entry(
                DeviceType::KDeviceTypeHandController,
                Some(SideType::KSideRight),
                true,
                43,
            ),
            entry(DeviceType::KDeviceTypeHead, None, true, 87),
            entry(
                DeviceType::KDeviceTypeHandController,
                Some(SideType::KSideLeft),
                true,
                0,
            ),
            entry(DeviceType::KDeviceTypeHandController, None, true, 99),
        ],
    });
    let snap = hub.snapshot();
    assert_eq!(snap.hmd_battery_percent, 87);
    assert_eq!(snap.left_controller.battery_percent, 0);
    assert_eq!(snap.right_controller.battery_percent, 43);
    // A VR stop clears inputs but keeps the readings.
    hub.reset_tracking_inputs();
    assert_eq!(hub.snapshot().right_controller.battery_percent, 43);
    hub.on_battery_volumes(&DeviceBatteryVolumesEvent {
        device_battery_volume: vec![entry(
            DeviceType::KDeviceTypeHandController,
            Some(SideType::KSideRight),
            false,
            100,
        )],
    });
    assert_eq!(hub.snapshot().right_controller.battery_percent, -1);
    assert_eq!(hub.snapshot().left_controller.battery_percent, 0);
    hub.reset_device_batteries();
    assert_eq!(hub.snapshot().hmd_battery_percent, -1);
    assert_eq!(hub.snapshot().left_controller.battery_percent, -1);
}

#[test]
fn hub_ownership_survives_a_stale_session_teardown() {
    let hub = VrTrackingHub::new();
    assert!(hub.held_by(1) && hub.release(1)); // unowned: anyone may reset
    hub.claim(1);
    hub.claim(2); // a reconnect took over before session 1 finished closing
    assert!(!hub.held_by(1));
    assert!(!hub.release(1));
    assert!(hub.held_by(2));
    assert!(hub.release(2));
    assert!(hub.held_by(1));
}


/// E2E: a simulated driver writes stereo RGBA into `vr-frames.shm` (seqlock like
/// `driver_pico_linux.cpp`); the real `SteamVrShmReader` + real FFmpeg QSV encoder
/// pipeline must produce H.265 access units with an initial keyframe.
#[test]
fn shm_fallback_pipeline_produces_qsv_access_units() {
    use crate::media::encoder::EncoderBackend;
    use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
    use crate::vr::steamvr_bridge::{SteamVrShmReader, SHM_HEADER_SIZE, SHM_MAGIC, SHM_TOTAL_SIZE};

    // --- simulated driver side (seqlock writer) ---
    std::thread::spawn(|| {
        use std::os::fd::AsRawFd;
        let path = crate::vr::steamvr_bridge::shm_frame_path();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .expect("open shm");
        let _ = file.set_len(SHM_TOTAL_SIZE as u64);
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                SHM_TOTAL_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        unsafe {
            let base = ptr as *mut u8;
            (base as *mut u32).add(0).write_volatile(SHM_MAGIC);
            (base as *mut u32).add(1).write_volatile(1); // version
            let seq: *mut std::sync::atomic::AtomicU64 =
                unsafe { base.cast::<std::sync::atomic::AtomicU64>().add(1) }; // offset 8
            (base as *mut u32).add(4).write_volatile(2944); // width
            (base as *mut u32).add(5).write_volatile(1472); // height
            (base as *mut u32).add(6).write_volatile(2944 * 4); // stride
            (base as *mut u32).add(7).write_volatile(1); // RGBA8
            let mut seqv = unsafe { (*seq).load(std::sync::atomic::Ordering::Relaxed) }.max(2);
            for i in 0..240u32 {
                let v = ((i * 7) & 0xff) as u8;
                let mut img = vec![0u8; 2944 * 1472 * 4];
                for (pi, px) in img.chunks_mut(4).enumerate() {
                    px[0] = v.wrapping_add(pi as u8);
                    px[1] = i as u8;
                    px[2] = 255u8.wrapping_sub(v);
                    px[3] = 255;
                }
                unsafe { (*seq).store(seqv + 1, std::sync::atomic::Ordering::Release) }; // odd = writing
                std::ptr::copy_nonoverlapping(img.as_ptr(), base.add(SHM_HEADER_SIZE), img.len());
                unsafe { (*seq).store(seqv + 2, std::sync::atomic::Ordering::Release) }; // even = stable
                seqv += 2;
                std::thread::sleep(std::time::Duration::from_millis(11));
            }
        }
    });

    // --- server side: capture thread feeding the real QSV encoder ---
    let (enc_tx, mut enc_rx) = mpsc::channel::<(bytes::Bytes, Option<()>)>(8);
    let cfg = VideoEncoderConfig {
        width: 1472,
        height: 1472,
        fps: 90,
        bitrate_kbps: 67_500,
        codec: VideoCodecType::KH265,
        backend: EncoderBackend::Qsv,
        device: crate::media::gpu::resolve_gpu(EncoderBackend::Qsv, None)
            .ok()
            .and_then(|(_, d)| d),
        gop: 90,
        bit_depth_10: false,
        qsv_color: Default::default(),
    };
    let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let (_rate_tx, rate_rx) = tokio::sync::watch::channel(cfg.bitrate_kbps);
    let (_kf_tx, kf_rx) = mpsc::channel::<()>(8);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let aus: Vec<(usize, bool)> = rt.block_on(async move {
        let (raw_tx, raw_rx) = mpsc::channel::<(Vec<u8>, ())>(3);
        spawn_rate_controlled_encoder(cfg.clone(), "rgb0", raw_rx, enc_tx, kf_rx, stop_rx, rate_rx);
        let push_tx = raw_tx;
        std::thread::spawn(move || {
            let mut reader = SteamVrShmReader::open_or_create().expect("open shm reader");
            for _ in 0..2400 {
                if let Some((l, r, _ts, _lg, _rg)) = reader.try_read_stereo_rgba(1472, 1472) {
                    let _ = push_tx.try_send((l, ()));
                    let _ = push_tx.try_send((r, ()));
                }
                std::thread::sleep(std::time::Duration::from_micros(11_100));
            }
        });
        let mut aus = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let next = tokio::select! {
                _ = tokio::time::sleep_until(deadline) => None,
                msg = enc_rx.recv() => msg,
            };
            match next {
                Some((au, _)) => {
                    let kf = is_keyframe_au(VideoCodecType::KH265, &au);
                    aus.push((au.len(), kf));
                    if aus.len() >= 30 {
                        break;
                    }
                }
                None => break,
            }
        }
        aus
    });
    assert!(
        !aus.is_empty(),
        "no encoded AUs produced by the QSV fallback pipeline"
    );
    assert!(aus.iter().any(|(_, kf)| *kf), "no keyframe among the first AUs");
    eprintln!("SHM->QSV e2e AUs: {} first={:?}", aus.len(), &aus[..aus.len().min(6)]);
}

