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

use bytes::{Bytes, BytesMut};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tracing::{debug, info, trace, warn};

use crate::media::dynamic_packet::{
    DynamicExtension, PicoDynamicHeader, PoseHeader, VideoPacketFormat,
};
use crate::media::encoder::VideoEncoderConfig;
#[cfg(test)]
use crate::media::encoder::{is_vr_keyframe_au, spawn_rate_controlled_encoder};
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
    BRIDGE_MAGIC, BRIDGE_VERSION, BridgeBodyTrackerData, BridgeHandData, BridgeTrackingPacket,
    ENCODED_MAGIC, EncodedEyePacketHeader, SteamVrShmReader, battery_fraction, encoded_socket_path,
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

fn build_bridge_hand(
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

// A rapid stream switch may replace this listener without restarting the server.
struct EncodedReceiver {
    cancel: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl EncodedReceiver {
    async fn stop(self) -> Result<(), tokio::task::JoinError> {
        let _ = self.cancel.send(());
        self.task.await
    }
}

#[derive(Clone, Copy)]
struct PoseArrival {
    pose_ts_ns: i64,
    wall_ms: i64,
    monotonic: Instant,
}

/// Shared VR tracking hub receiving 6DoF poses, controller inputs, face tracking & eye tracking.
pub struct VrTrackingHub {
    state: RwLock<VrTrackingState>,
    ipc_tx: broadcast::Sender<String>,
    encoded_receiver: std::sync::Mutex<Option<EncodedReceiver>>,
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
    /// Recent HMD pose arrivals used to measure real PC render + compositor wait until
    /// encoding starts, without relying on a headset/PC clock offset.
    pose_arrivals: std::sync::Mutex<std::collections::VecDeque<PoseArrival>>,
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
    }

    fn record_pose_arrival(&self, pose_ts_ns: i64) {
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

    pub(crate) async fn stop_encoded_receiver(&self) -> Result<(), tokio::task::JoinError> {
        let previous = self.encoded_receiver.lock().unwrap().take();
        if let Some(previous) = previous {
            previous.stop().await?;
        }
        Ok(())
    }

    fn spawn_encoded_receiver<F: Future<Output = ()> + Send + 'static>(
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

/// Exact render/capture-time pose metadata paired 1:1 with each raw frame sent into the encoder,
/// ensuring accurate HMD Asynchronous TimeWarp (ATW) and exact left/right `frame_index` pairing!
#[path = "shm_encoder.rs"]
mod shm_encoder;

#[derive(Clone, Copy)]
struct FramePoseMeta {
    frame_index: u32,
    pose: PoseHeader,
    pose_ts: i64,
    capture_ns: i64,
    /// PC wall-clock epoch ms when the frame was captured/generated, for local latency stats.
    capture_ms: i64,
    /// Monotonic capture/generation timestamp for queue-age diagnostics.
    captured_at: Option<Instant>,
    gaze: [f32; 2],
}

// A driver can recreate NVENC and reset its counter without replacing the
// headset's streams. Number both eyes at the same admission point, not at
// encoder startup. Raw packets have no wire header and stay byte-identical.
#[derive(Default)]
struct StereoWire {
    direct: bool,
    last: u32,
}

impl StereoWire {
    fn submit(&mut self, direct: bool, joint_idr: bool, kind: PackageType,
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
struct DriverOrder(Option<u32>);

impl DriverOrder {
    fn accept(&mut self, index: u32, joint_idr: bool) -> bool {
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
struct EncodedStereoGate {
    channels: [u8; 2],
    ready: bool,
    requested_at: Option<Instant>,
}

impl EncodedStereoGate {
    /// After Unix reconnect, channel change (including between the eyes), or
    /// queue rejection, neither reference chain is usable without a joint IDR.
    fn admit(&mut self, left: [u8; 2], right: [u8; 2], joint_idr: bool) -> bool {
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
    fn request_due(&mut self, now: Instant) -> bool {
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

#[cfg(test)]
#[test]
fn stereo_handoff_owns_both_wire_indices_even_when_driver_resets() {
    let mut wire = StereoWire::default();
    let kind = PackageType::KDynamicExtension;
    let pair = |n: u32| [1u8, 2].map(|eye| {
        let mut packet = n.to_be_bytes().to_vec();
        packet.push(eye);
        Bytes::from(packet)
    });
    let mut delivered = vec![];
    let mut enqueue = |eyes| { delivered.push(eyes); true };
    assert!(wire.submit(false, true, kind, pair(41), &mut enqueue));
    assert!(wire.submit(false, false, kind, pair(42), &mut enqueue));
    assert!(!wire.submit(true, false, kind, pair(9), &mut enqueue));
    assert!(!wire.submit(true, true, kind, pair(10), |_| false));
    assert!(wire.submit(true, true, kind, pair(11), &mut enqueue));
    assert!(!wire.submit(false, true, kind, pair(43), &mut enqueue));
    assert!(wire.submit(true, true, kind, pair(0), &mut enqueue));
    assert!(wire.submit(true, false, kind, pair(1), &mut enqueue));
    assert_eq!(delivered, (1..=5).map(pair).collect::<Vec<_>>());
    assert!(wire.submit(true, true, PackageType::KRaw, pair(99), |p| p == pair(99)));
    wire.last = u32::MAX;
    assert!(wire.submit(true, true, kind, pair(777), |p| p == pair(1)));
    let mut order = DriverOrder::default();
    assert!(order.accept(97,true));
    assert!(!order.accept(97,false));
    assert!(!order.accept(96,false));
    assert!(!order.accept(99,false));
    assert!(order.accept(0,true));
    assert!(order.accept(1,false));
}

#[cfg(test)]
#[test]
fn stereo_reconnect_only_updates_the_serial_of_dynamic_headers() {
    let hub = VrTrackingHub::new();
    for legacy_dynamic in [false,true] {
        for kind in [PackageType::KDynamic,PackageType::KDynamicExtension,PackageType::KRaw] {
            let format = VideoPacketFormat {kind,legacy_dynamic};
            let meta = FramePoseMeta {frame_index:1,pose:Default::default(),pose_ts:123,capture_ns:456,capture_ms:456,captured_at:None,gaze:[0.4,0.6]};
            let packet = package_shm_eye(format,&hub,meta,Bytes::from_static(b"raw-picture"),9);
            assert_eq!(
                package_shm_eye_slice(format, &hub, meta, b"raw-picture", 9),
                packet
            );
            let mut wire = StereoWire {direct:true,last:77};
            let mut gate = EncodedStereoGate::default();
            let mut order = DriverOrder::default();
            let channels = [4,5];
            assert!(!gate.admit(channels,channels,false));
            assert!(order.accept(1,true) && gate.admit(channels,channels,true));
            assert!(wire.submit(true,true,kind,[packet.clone(),packet.clone()],|eyes| {
                for eye in eyes {
                    if kind == PackageType::KRaw {
                        assert_eq!(eye.as_ref(),b"raw-picture");
                    } else {
                        assert_eq!(eye[..4],78u32.to_be_bytes());
                        assert_eq!(eye[4..],packet[4..]);
                    }
                }
                true
            }));
        }
    }
    hub.shutdown();
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires FFmpeg with libx265"]
async fn shm_fallback_pipeline_produces_hevc_access_units_in_wire_order() {
    let (tx, mut rx) = mpsc::channel(16);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
    let (stop, stop_rx) = watch::channel(false);
    let (lk, lkr) = mpsc::channel(1);
    let (_rk, rkr) = mpsc::channel(1);
    let fmt = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
    let cfg = VideoEncoderConfig {
        backend: crate::media::encoder::EncoderBackend::Software,
        codec: crate::proto::ps_rpc::video_codec_config::VideoCodecType::KH265,
        width: 320, height: 320, fps: 60, gop: 120, ..Default::default()
    };
    let hub = VrTrackingHub::new();

    spawn_vr_stereo_streamer(Arc::new(AtomicU8::new(5)), Arc::new(AtomicU8::new(7)),
        fmt, VrFrameSource::TestScene, cfg, hub.clone(), peer, lkr, rkr, stop_rx);
    tokio::time::timeout(Duration::from_secs(12), async {
        let mut ids = vec![];
        let mut order = vec![];
        for n in 1..=36 {
            let mut eyes = [None; 2];
            for _ in 0..2 {
                let pkt = rx.recv().await.unwrap();
                let (index, _, au) = crate::media::dynamic_packet::parse_dynamic_extension_packet(&pkt.payload).unwrap();
                let key = is_vr_keyframe_au(crate::proto::ps_rpc::video_codec_config::VideoCodecType::KH265, au);
                let eye = match pkt.channel {5=>0, 7=>1, _=>panic!("bad channel")};
                order.push((pkt.channel,index));
                eyes[eye] = Some((index, key));
            }
            assert_eq!(eyes[0], eyes[1], "unpaired at {n}: {order:?}");
            let (idx, key) = eyes[0].unwrap();
            assert_eq!(idx,n);
            if key { ids.push(n); }
            if n==18 { lk.send(()).await.unwrap(); }
        }
        assert!(ids[0] == 1 && ids.iter().any(|n| *n > 18), "missing joint recovery IDR: {ids:?}");
        assert!(order.chunks_exact(2).all(|pair| pair[0].0 == 5 && pair[1].0 == 7));
    }).await.expect("stereo fallback stalled");
    stop.send_replace(true);
    hub.shutdown();
}

#[cfg(test)]
#[test]
fn encoded_stereo_requires_a_joint_idr_after_reconnect_rebind_or_drop() {
    let mut gate = EncodedStereoGate::default();
    let a = [7, 8];
    let b = [7, 9];
    assert!(!gate.admit(a, a, false));
    assert!(gate.admit(a, a, true));
    assert!(gate.admit(a, a, false));
    assert!(!gate.admit(a, b, true));
    assert!(!gate.admit(b, b, false));
    assert!(gate.admit(b, b, true));
    assert!(!gate.admit([0, 9], [0, 9], true));
    assert!(!gate.admit(b, b, false));
    assert!(gate.admit(b, b, true));

    let now = Instant::now();
    assert!(gate.request_due(now));
    assert!(!gate.admit(b, b, false));
    assert!(!gate.request_due(now + Duration::from_millis(30)));
    assert!(gate.request_due(now + Duration::from_millis(150)));
    assert!(gate.admit(b, b, true));
    assert!(!EncodedStereoGate::default().admit(b, b, false));
}

#[cfg(test)]
#[tokio::test]
async fn direct_socket_reconnect_keeps_pair_order_and_rejects_retired_fallback() {
    use tokio::{io::AsyncWriteExt, net::UnixStream};
    async fn send(s: &mut UnixStream, index: u32, key: [bool; 2], marker: u8, count: usize) {
        for (eye, idr) in key.into_iter().take(count).enumerate() {
            let mut packet = [0u8; 106];
            let words = [ENCODED_MAGIC, eye as u32, index, 2, 320, 320, 2, u32::from(idr)];
            for (dst, word) in packet[..32].chunks_exact_mut(4).zip(words) {
                dst.copy_from_slice(&word.to_ne_bytes());
            }
            packet[104..].copy_from_slice(&[eye as u8, marker]);
            s.write_all(&packet).await.unwrap();
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vr.sock");
    let wire = Arc::new(std::sync::Mutex::new(StereoWire { direct: false, last: 40 }));
    let hub = VrTrackingHub::new();
    let (tx, mut rx) = mpsc::channel(32);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
    let (stop, stop_rx) = watch::channel(false);
    let (_lk, left) = mpsc::channel(1);
    let (_rk, right) = mpsc::channel(1);
    let fmt = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
    let cfg = VideoEncoderConfig {
        backend: crate::media::encoder::EncoderBackend::Nvenc, ..Default::default()
    };
    spawn_vr_stereo_streamer_at(
        Arc::new(AtomicU8::new(5)), Arc::new(AtomicU8::new(7)), fmt,
        VrFrameSource::SteamVrOnly, cfg, hub.clone(), peer, left, right, stop_rx,
        Some(path.clone()), wire.clone(),
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while !path.exists() { tokio::task::yield_now().await; }
        let mut s = UnixStream::connect(&path).await.unwrap();
        send(&mut s, 98, [true; 2], 1, 2).await;
        send(&mut s, 99, [false; 2], 2, 2).await;
        send(&mut s, 100, [false; 2], 3, 1).await; // EOF between eyes
        drop(s);
        let mut s = UnixStream::connect(&path).await.unwrap();
        send(&mut s, 1, [false; 2], 4, 2).await;
        send(&mut s, 2, [true, false], 5, 2).await;
        send(&mut s, 3, [true; 2], 6, 2).await;
        send(&mut s, 4, [false; 2], 7, 2).await;
        for (serial, marker) in [(41, 1), (42, 2), (43, 6), (44, 7)] {
            for (channel, eye) in [(5, 0), (7, 1)] {
                let pkt = rx.recv().await.unwrap();
                let (idx, _, au) = crate::media::dynamic_packet::parse_dynamic_extension_packet(&pkt.payload).unwrap();
                assert_eq!((pkt.channel, idx, au), (channel, serial, &[eye, marker][..]));
            }
            assert!(!wire.lock().unwrap().submit(
                false, true, PackageType::KRaw, [Bytes::new(), Bytes::new()],
                |_| panic!("retired encoder took over"),
            ));
        }
    }).await.unwrap();
    stop.send_replace(true);
    hub.stop_encoded_receiver().await.unwrap();
    hub.shutdown();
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
fn spawn_vr_stereo_streamer_at(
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

                    let mut pkt_buf = match package_type.kind {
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
                            package_type.write_extensions_header(
                                hdr.frame_index,
                                &exts,
                                payload_len,
                            )
                        }
                        PackageType::KRaw => BytesMut::with_capacity(payload_len),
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
                            let mut buf = BytesMut::with_capacity(
                                PicoDynamicHeader::header_size(package_type.legacy_dynamic)
                                    + payload_len,
                            );
                            ph.write_header_versioned(&mut buf, package_type.legacy_dynamic);
                            buf
                        }
                    };
                    if read_exact_into_bytes_mut(&mut stream, &mut pkt_buf, payload_len)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    let pkt = pkt_buf.freeze();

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
                    match super::steamvr_bridge::SteamVrDmabufReceiver::bind(
                        super::steamvr_bridge::dmabuf_socket_path(),
                    ) {
                        Ok(rx) => {
                            info!(
                                path = %super::steamvr_bridge::dmabuf_socket_path().display(),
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
                                        super::steamvr_bridge::import_dmabuf_write_sync_fd(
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

async fn read_exact_into_bytes_mut<R: tokio::io::AsyncRead + Unpin>(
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

fn fallback_rate_due(current: u32, next: u32, elapsed: Duration) -> bool {
    next != current && elapsed >= Duration::from_secs(if next < current { 1 } else { 4 })
}

fn package_shm_eye_slice(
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

fn package_shm_eye(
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
fn render_vr_horizon_frame(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_rgba_fully_overwrites_reused_shm_buffer() {
        let mut pooled = vec![13; 4*8*8];
        let ptr = pooled.as_ptr();
        let mut fresh = Vec::new();
        render_vr_horizon_frame(8, 8, &[0.0, 0.0, 0.0, 1.0], -0.5, 5, &mut pooled);
        render_vr_horizon_frame(8, 8, &[0.0, 0.0, 0.0, 1.0], -0.5, 5, &mut fresh);
        assert_eq!(pooled, fresh);
        assert_eq!(ptr, pooled.as_ptr());
        assert!(pooled.chunks_exact(4).all(|p| p[3] == 255));
    }

    use crate::proto::ps_rpc::{HandAimState, HandJointLocation, Pose, Quaternion, Vector};

    #[tokio::test]
    async fn restart_encoded_socket_retires_stalled_client_and_preserves_replacement() {
        use tokio::net::UnixStream;
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let hub = VrTrackingHub::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            let (stop, rx) = watch::channel(false);
            let (ready, bound) = tokio::sync::oneshot::channel();
            let (accepted, reading) = tokio::sync::oneshot::channel();
            hub.spawn_encoded_receiver(path.clone(), rx, move |listener| async move {
                ready.send(()).unwrap();
                let (mut stream, _) = listener.accept().await.unwrap();
                accepted.send(()).unwrap();
                stream.read_exact(&mut [0; 32]).await.unwrap();
            });
            bound.await.unwrap();
            let _stalled = UnixStream::connect(&path).await.unwrap();
            reading.await.unwrap();
            // The session stop alone must end the read, even with a live sender.
            stop.send(true).unwrap();
            let receiver = hub.encoded_receiver.lock().unwrap().take().unwrap();
            receiver.task.await.unwrap();
            assert!(!path.exists());

            let (_stop, rx) = watch::channel(false);
            for _ in 0..2 {
                let (ready, bound) = tokio::sync::oneshot::channel();
                hub.spawn_encoded_receiver(path.clone(), rx.clone(), move |listener| async move {
                    ready.send(()).unwrap();
                    let _client = listener.accept().await.unwrap();
                    std::future::pending::<()>().await;
                });
                bound.await.unwrap();
                let _client = UnixStream::connect(&path).await.unwrap();
            }
            hub.stop_encoded_receiver().await.unwrap();
            assert!(!path.exists());
        }).await.unwrap();
        hub.shutdown();
    }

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
    hub.record_pose_arrival(100_000_000_000);
    hub.record_pose_arrival(100_011_000_000);
    let (first_wall, second_wall) = {
        let q = hub.pose_arrivals.lock().unwrap();
        (q[0].wall_ms, q[1].wall_ms)
    };
    assert_eq!(
        hub.measure_render_time_ms(100_000_000_000, first_wall + 18),
        18
    );
    assert_eq!(
        hub.measure_render_time_ms(100_011_000_000, second_wall + 43),
        43
    );
    // Slightly shifted timestamp within 25 ms matches the nearest prior pose.
    assert_eq!(
        hub.measure_render_time_ms(100_015_000_000, second_wall + 19),
        19
    );
    // Missing or invalid timestamps stay at the 10.6.6 >= 1 floor.
    assert_eq!(hub.measure_render_time_ms(0, second_wall + 19), 1);
    assert_eq!(
        hub.measure_render_time_ms(50_000_000_000, second_wall + 19),
        1
    );
}

#[cfg(test)]
#[test]
fn vr_render_time_uses_greatest_prior_pose_out_of_order() {
    let hub = VrTrackingHub::new();
    let now = now_ms();
    let mono = Instant::now();
    {
        let mut q = hub.pose_arrivals.lock().unwrap();
        // Newer pose processed first, older pose second.
        q.push_back(PoseArrival {
            pose_ts_ns: 100_011_000_000,
            wall_ms: now - 10,
            monotonic: mono,
        });
        q.push_back(PoseArrival {
            pose_ts_ns: 100_000_000_000,
            wall_ms: now - 1,
            monotonic: mono,
        });
    }
    // No exact match: the greatest pose timestamp <= 100_015 is 100_011.
    assert_eq!(hub.measure_render_time_ms(100_015_000_000, now + 10), 20);
}

#[cfg(test)]
#[test]
fn vr_render_time_rejects_wall_clock_step() {
    for wall_offset_ms in [5_000i64, -5_000] {
        let hub = VrTrackingHub::new();
        let now = now_ms();
        hub.record_pose_arrival(100_000_000_000);
        hub.pose_arrivals.lock().unwrap()[0].wall_ms = now - wall_offset_ms;
        assert_eq!(hub.measure_render_time_ms(100_000_000_000, now + 10), 1);
    }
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


/// Use a private file, not the active SteamVR session's shared-memory path.
#[tokio::test]
#[ignore = "requires FFmpeg with libx265; run explicitly in desktop CI"]
async fn shm_fallback_pipeline_produces_hevc_access_units() {
    use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
    use crate::media::encoder::EncoderBackend;
    use crate::vr::steamvr_bridge::{SteamVrShmReader, SHM_HEADER_SIZE, SHM_MAGIC};
    use std::os::unix::fs::{DirBuilderExt, FileExt};

    struct TestDir(std::path::PathBuf);
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const EYE: usize = 128;
    const WIDTH: usize = EYE * 2;
    const STRIDE: usize = WIDTH * 4;
    let dir = std::env::temp_dir().join(format!("pico-shm-test-{}", uuid::Uuid::new_v4()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let dir = TestDir(dir);
    let path = dir.0.join("vr-frames.shm");
    let mut reader = SteamVrShmReader::open_path(&path).unwrap();
    let writer = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    for (offset, value) in [
        (0, SHM_MAGIC), (4, 1), (16, WIDTH as u32), (20, EYE as u32),
        (24, STRIDE as u32), (28, 1),
    ] {
        writer.write_all_at(&value.to_ne_bytes(), offset).unwrap();
    }

    let cfg = VideoEncoderConfig {
        width: EYE as u32,
        height: EYE as u32,
        fps: 60,
        codec: VideoCodecType::KH265,
        backend: EncoderBackend::Software,
        gop: 60,
        ..Default::default()
    };
    let (stop, stop_rx) = watch::channel(false);
    let (_rate_tx, rate_rx) = watch::channel(cfg.bitrate_kbps);
    let mut eyes = std::array::from_fn::<_, 2, _>(|_| {
        let (raw, raw_rx) = mpsc::channel(2);
        let (encoded, output) = mpsc::channel(32);
        let (request, keyframes) = mpsc::channel(1);
        spawn_rate_controlled_encoder(
            cfg.clone(), "rgb0", raw_rx, encoded, keyframes, stop_rx.clone(), rate_rx.clone(),
        );
        (raw, output, request)
    });
    let mut rgba = vec![0u8; STRIDE * EYE];
    tokio::time::timeout(Duration::from_secs(12), async {
        for n in 1..=16u64 {
            for row in rgba.chunks_exact_mut(STRIDE) {
                row[..EYE * 4].fill(n as u8);
                row[EYE * 4..].fill(128 + n as u8);
            }
            writer.write_all_at(&(2 * n - 1).to_ne_bytes(), 8).unwrap();
            writer.write_all_at(&rgba, SHM_HEADER_SIZE as u64).unwrap();
            writer.write_all_at(&(2 * n).to_ne_bytes(), 8).unwrap();
            let (left, right, ..) = reader.try_read_stereo_rgba(EYE, EYE).unwrap();
            assert_eq!((left[0], right[0]), (n as u8, 128 + n as u8));
            eyes[0].0.send((left, n)).await.unwrap();
            eyes[1].0.send((right, n)).await.unwrap();
        }
        for (_, output, _) in &mut eyes {
            for n in 1..=3 {
                let (au, pose) = output.recv().await.expect("SHM encoder exited");
                assert_eq!(pose, Some(n));
                assert_eq!(is_vr_keyframe_au(VideoCodecType::KH265, &au), n == 1);
            }
        }
    }).await.expect("software SHM-to-HEVC pipeline stalled");
    stop.send_replace(true);
    for (_, output, _) in &mut eyes {
        while output.recv().await.is_some() {}
    }
}

#[tokio::test]
async fn read_exact_into_bytes_mut_handles_chunks_boundaries_and_eof() {
    use tokio::io::AsyncWriteExt;

    let (mut client, mut server) = tokio::io::duplex(32);
    let writer = tokio::spawn(async move {
        for chunk in [b"abc".as_slice(), b"defg".as_slice(), b"NEXT!".as_slice()] {
            server.write_all(chunk).await.unwrap();
            tokio::task::yield_now().await;
        }
    });

    let mut buf = BytesMut::with_capacity(11);
    buf.extend_from_slice(b"HDR:");
    read_exact_into_bytes_mut(&mut client, &mut buf, 7).await.unwrap();
    assert_eq!(&buf[..], b"HDR:abcdefg");

    let mut tail = BytesMut::with_capacity(5);
    read_exact_into_bytes_mut(&mut client, &mut tail, 5).await.unwrap();
    assert_eq!(&tail[..], b"NEXT!");

    writer.await.unwrap();

    // Unexpected EOF when fewer bytes than requested remain.
    let mut short = std::io::Cursor::new(b"xy".as_slice());
    let mut out = BytesMut::with_capacity(4);
    let err = read_exact_into_bytes_mut(&mut short, &mut out, 4)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[test]
fn build_bridge_packet_matches_snapshot_byte_for_byte() {
    let hub = VrTrackingHub::new();
    let now = Instant::now();
    let fresh = now - Duration::from_millis(50);
    let stale = now - Duration::from_millis(650);

    {
        let mut st = hub.state.write().unwrap();
        st.hmd = PoseSnapshot {
            active: true,
            timestamp_ns: 123_456_789,
            last_updated: Some(fresh),
            position: [0.2, 1.65, -0.3],
            orientation: [0.0, 0.38268343, 0.0, 0.92387953],
            linear_velocity: [0.1, 0.2, 0.3],
            linear_acceleration: [0.4, 0.5, 0.6],
            angular_velocity: [0.7, 0.8, 0.9],
            location_flags: 3,
        };
        st.hmd_adjustment = PoseAdjustment {
            x: 0.01,
            y: -0.02,
            z: 0.03,
            pitch: 1.5,
            yaw: -2.0,
            roll: 0.5,
        };
        st.left_ctrl_adjustment = PoseAdjustment {
            x: 0.02,
            y: 0.01,
            z: -0.01,
            pitch: -1.0,
            yaw: 2.0,
            roll: 0.0,
        };
        st.right_ctrl_adjustment = PoseAdjustment {
            x: -0.02,
            y: 0.03,
            z: 0.01,
            pitch: 0.5,
            yaw: -0.5,
            roll: 1.0,
        };
        st.tracking_origin = TrackingOriginLevel::EyeLevel;
        st.local_space_height = 1.5;
        st.space_calibration = SpaceCalibration {
            yaw_offset_rad: 0.7,
            pos_offset: [0.4, -0.1, 0.2],
            height_offset_m: 0.15,
        };
        st.left_controller_pose = PoseSnapshot {
            active: true,
            timestamp_ns: 111,
            last_updated: Some(fresh),
            position: [-0.2, 1.2, -0.4],
            orientation: [0.0, 0.0, 0.0, 1.0],
            linear_velocity: [1.0, 0.0, 0.0],
            linear_acceleration: [0.1, 0.0, 0.0],
            angular_velocity: [0.0, 1.0, 0.0],
            location_flags: 3,
        };
        st.left_controller = ControllerSnapshot {
            active: true,
            state_bitmask: 0x15,
            joystick_x: 0.4,
            joystick_y: -0.6,
            trigger: 0.8,
            grip: 0.3,
            battery_percent: 72,
            battery_active: Some(true),
        };
        st.right_controller_pose = PoseSnapshot {
            active: true,
            timestamp_ns: 222,
            last_updated: Some(stale),
            position: [0.3, 1.1, -0.5],
            orientation: [0.0, 0.0, 0.0, 1.0],
            linear_velocity: [0.0, 2.0, 0.0],
            linear_acceleration: [0.0, 0.2, 0.0],
            angular_velocity: [0.0, 0.0, 1.0],
            location_flags: 3,
        };
        st.right_controller = ControllerSnapshot {
            active: true,
            state_bitmask: 0xFF,
            joystick_x: 0.9,
            joystick_y: 0.9,
            trigger: 1.0,
            grip: 1.0,
            battery_percent: -1,
            battery_active: Some(false),
        };
        st.hmd_battery_percent = 85;
        st.eye.active = true;
        st.eye.left_gaze_2d = [0.42, 0.55];
        st.eye.right_gaze_2d = [0.58, 0.54];
        st.eye.left_gaze_dir = [0.1, -0.05, -0.99];
        st.eye.right_gaze_dir = [0.1, -0.05, -0.99];

        st.left_hand.active = true;
        st.left_hand.last_updated = Some(fresh);
        st.left_hand.aim_valid = true;
        st.left_hand.menu_pressed = true;
        st.left_hand.aim_pos = [-0.15, 1.3, -0.35];
        st.left_hand.aim_rot = [0.0, 0.0, 0.0, 1.0];
        st.left_hand.pinch_index = 0.75;
        st.left_hand.joints[0] = HandJointPose {
            valid: true,
            pos: [-0.1, 1.2, -0.3],
            rot: [0.0, 0.0, 0.0, 1.0],
            radius: 0.01,
        };
        st.left_hand.joints[5] = HandJointPose {
            valid: true,
            pos: [-0.12, 1.25, -0.32],
            rot: [0.0, 0.70710677, 0.0, 0.70710677],
            radius: 0.008,
        };

        st.right_hand.active = true;
        st.right_hand.last_updated = Some(stale);
        st.right_hand.aim_valid = true;
        st.right_hand.aim_pos = [0.15, 1.3, -0.35];
        st.right_hand.joints[0].valid = true;

        st.body_tracking.active = true;
        st.body_tracking.last_updated = Some(fresh);
        st.body_tracking.enabled_tracker_mask = 0xFD;
        st.body_tracking.joints[BODY_TRACKER_JOINTS[0]] = BodyJointSnapshot {
            valid: true,
            pos: [0.0, 1.0, 0.0],
            rot: [0.0, 0.0, 0.0, 1.0],
            lin_vel: [0.1, 0.0, 0.0],
            ang_vel: [0.0, 0.1, 0.0],
        };
        st.body_tracking.joints[BODY_TRACKER_JOINTS[2]] = BodyJointSnapshot {
            valid: true,
            pos: [-0.1, 0.1, 0.0],
            rot: [0.0, 0.0, 0.0, 1.0],
            lin_vel: [0.0, 0.2, 0.0],
            ang_vel: [0.0, 0.0, 0.2],
        };
        st.motion_trackers.roles[3] = Some(10);
        st.motion_trackers.roles[4] = Some(11);
        st.motion_trackers.poses.insert(
            10,
            BodyJointSnapshot {
                valid: true,
                pos: [0.1, 0.1, 0.05],
                rot: [0.0, 0.0, 0.0, 1.0],
                lin_vel: [0.0, 0.0, 0.3],
                ang_vel: [0.3, 0.0, 0.0],
            },
        );
        st.motion_trackers.updated.insert(10, fresh);
        st.motion_trackers.poses.insert(
            11,
            BodyJointSnapshot {
                valid: true,
                pos: [-0.1, 0.5, 0.05],
                rot: [0.0, 0.0, 0.0, 1.0],
                lin_vel: [0.0, 0.0, 0.0],
                ang_vel: [0.0, 0.0, 0.0],
            },
        );
        st.motion_trackers.updated.insert(11, stale);
    }

    let check_at = |t: Instant| {
        let snap = hub.snapshot_at(t);
        let model = hub.controller_model();
        let (mut left_pos, mut left_rot) = (
            snap.left_controller_pose.position,
            snap.left_controller_pose.orientation,
        );
        let (mut right_pos, mut right_rot) = (
            snap.right_controller_pose.position,
            snap.right_controller_pose.orientation,
        );
        crate::vr::controller_offset::apply(&model.offset(true), &mut left_pos, &mut left_rot);
        crate::vr::controller_offset::apply(&model.offset(false), &mut right_pos, &mut right_rot);
        let steamvr_gaze = snap.eye.steamvr_gaze_dir();
        let expected = BridgeTrackingPacket {
            magic: BRIDGE_MAGIC,
            version: BRIDGE_VERSION,
            timestamp_ns: snap.hmd.timestamp_ns,
            hmd_active: u32::from(snap.hmd.active),
            hmd_pos: snap.hmd.position,
            hmd_rot: snap.hmd.orientation,
            hmd_lin_vel: snap.hmd.linear_velocity,
            hmd_ang_vel: snap.hmd.angular_velocity,
            ipd: snap.ipd,
            refresh_rate: snap.refresh_rate.clamp(30.0, 144.0),
            eye_width: snap.render_eye_width.clamp(320, 8192) & !1,
            eye_height: snap.render_eye_height.clamp(320, 8192) & !1,
            dp_mode: snap.dp_mode,
            dp_rotation: snap.dp_rotation,
            enc_codec: snap.enc_codec,
            enc_bitrate_kbps: snap.enc_bitrate_kbps,
            enc_force_idr_seq: snap.enc_force_idr_seq,
            enc_aadt_mode: snap.enc_aadt_mode,
            dp_relink_seq: snap.dp_relink_seq,
            left_gaze: snap.eye.left_gaze_2d,
            right_gaze: snap.eye.right_gaze_2d,
            left_fov: [
                snap.left_fov.left,
                snap.left_fov.right,
                snap.left_fov.up,
                snap.left_fov.down,
            ],
            right_fov: [
                snap.right_fov.left,
                snap.right_fov.right,
                snap.right_fov.up,
                snap.right_fov.down,
            ],
            left_active: u32::from(snap.left_controller_pose.active),
            left_pos,
            left_rot,
            left_lin_vel: snap.left_controller_pose.linear_velocity,
            left_ang_vel: snap.left_controller_pose.angular_velocity,
            left_buttons: snap.left_controller.state_bitmask,
            left_joy_x: snap.left_controller.joystick_x,
            left_joy_y: snap.left_controller.joystick_y,
            left_trigger: snap.left_controller.trigger,
            left_grip: snap.left_controller.grip,
            right_active: u32::from(snap.right_controller_pose.active),
            right_pos,
            right_rot,
            right_lin_vel: snap.right_controller_pose.linear_velocity,
            right_ang_vel: snap.right_controller_pose.angular_velocity,
            right_buttons: snap.right_controller.state_bitmask,
            right_joy_x: snap.right_controller.joystick_x,
            right_joy_y: snap.right_controller.joystick_y,
            right_trigger: snap.right_controller.trigger,
            right_grip: snap.right_controller.grip,
            left_hand: BridgeHandData::from(&snap.left_hand),
            right_hand: BridgeHandData::from(&snap.right_hand),
            eye_to_head_valid: u32::from(snap.eye_to_head_valid),
            eye_to_head_pad: 0,
            left_eye_pos: snap.left_eye_pos,
            left_eye_rot: snap.left_eye_rot,
            right_eye_pos: snap.right_eye_pos,
            right_eye_rot: snap.right_eye_rot,
            tracking_origin: snap.tracking_origin as u32,
            local_space_height: snap.local_space_height,
            hmd_battery: battery_fraction(snap.hmd_battery_percent),
            left_battery: battery_fraction(snap.left_controller.battery_percent),
            right_battery: battery_fraction(snap.right_controller.battery_percent),
            left_lin_acc: snap.left_controller_pose.linear_acceleration,
            right_lin_acc: snap.right_controller_pose.linear_acceleration,
            gaze_valid: u32::from(steamvr_gaze.is_some()),
            gaze_dir: steamvr_gaze.unwrap_or([0.0, 0.0, -1.0]),
            body_trackers: std::array::from_fn(|slot| {
                let j_idx = BODY_TRACKER_JOINTS[slot];
                let enabled = (snap.body_tracking.enabled_tracker_mask & (1u32 << slot)) != 0;
                let mapped = snap.motion_trackers.roles[slot];
                let j = if let Some(id) = mapped {
                    snap.motion_trackers
                        .poses
                        .get(&id)
                        .copied()
                        .unwrap_or_default()
                } else {
                    snap.body_tracking.joints[j_idx]
                };
                let active = enabled && j.valid && (mapped.is_some() || snap.body_tracking.active);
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
        };
        let actual = hub.build_bridge_packet_at(t);
        let to_bytes = |p: &BridgeTrackingPacket| unsafe {
            std::slice::from_raw_parts(
                (p as *const BridgeTrackingPacket).cast::<u8>(),
                std::mem::size_of::<BridgeTrackingPacket>(),
            )
        };
        assert_eq!(to_bytes(&actual), to_bytes(&expected));
    };

    check_at(now);

    // Also verify stale body tracking expiry matches snapshot_at().
    hub.state.write().unwrap().body_tracking.last_updated = Some(stale);
    check_at(now);

    // And verify body_tracking with active=true, last_updated=None does NOT expire.
    hub.state.write().unwrap().body_tracking.last_updated = None;
    check_at(now);
}
