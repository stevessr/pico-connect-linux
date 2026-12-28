use std::time::{Duration, Instant};

use serde::Serialize;

use crate::proto::ps_rpc::BodyJointLocationsEvent;

use super::{sanitize_f32, sanitize_quat};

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
    pub(in crate::vr::session) updated: std::collections::BTreeMap<u32, Instant>,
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
