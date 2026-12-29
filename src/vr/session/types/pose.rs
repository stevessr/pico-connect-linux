use std::time::{Duration, Instant};

use serde::Serialize;

use crate::proto::ps_rpc::pico_connect::DevicePoseAdjustment;
use crate::proto::ps_rpc::{DevicePose, DeviceType, SideType};

use super::{euler_deg_to_quat, quat_mul, quat_rotate_vec, sanitize_f32, sanitize_quat};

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

#[derive(Debug, Clone, Copy, Serialize, Default)]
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
    pub(in crate::vr::session) fn from_proto_at(p: &DevicePose, now: Instant) -> Self {
        let pos = p.position.as_ref();
        let rot = p.rotation.as_ref();
        let lin = p.linear.as_ref().and_then(|m| m.velocity.as_ref());
        let ang = p.angular.as_ref().and_then(|m| m.velocity.as_ref());
        let lin_acc = p.linear.as_ref().and_then(|m| m.acceleration.as_ref());
        Self {
            active: p.active,
            timestamp_ns: p.timestamp_ns,
            last_updated: p.active.then_some(now),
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
        Self::from_proto_at(p, Instant::now())
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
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
pub(in crate::vr::session) fn battery_reading(active: bool, percent: i32) -> i32 {
    if active && (0..=100).contains(&percent) {
        percent
    } else {
        -1
    }
}

impl ControllerSnapshot {
    pub(in crate::vr::session) fn update_battery(&mut self, active: bool, percent: i32) {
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

#[derive(Debug, Clone, Copy, Serialize, Default)]
pub struct FovSnapshot {
    pub left: f32,
    pub right: f32,
    pub up: f32,
    pub down: f32,
}
