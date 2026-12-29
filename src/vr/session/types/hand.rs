use std::time::{Duration, Instant};

use serde::Serialize;

use crate::proto::ps_rpc::HandJointLocations;
use crate::vr::steamvr_bridge::BridgeHandData;

use super::{SpaceCalibration, sanitize_finite, sanitize_quat, sanitize_unit01};

pub const HAND_JOINT_COUNT: usize = 26;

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

pub(in crate::vr::session) fn build_bridge_hand(
    hand: &HandSnapshot,
    now: Instant,
    eff_cal: &SpaceCalibration,
    apply_cal: bool,
    q_yaw: [f32; 4],
) -> BridgeHandData {
    if !hand.active {
        return BridgeHandData::default();
    }
    if !hand.is_active_at(now) {
        return BridgeHandData {
            aim_pos: hand.aim_pos,
            aim_rot: hand.aim_rot,
            ..BridgeHandData::default()
        };
    }
    let mut aim_pos = hand.aim_pos;
    let mut aim_rot = hand.aim_rot;
    if hand.aim_valid && apply_cal {
        eff_cal.apply_with_yaw_quat(q_yaw, &mut aim_pos, Some(&mut aim_rot), None);
    }
    let mut out = BridgeHandData {
        active: 1,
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
            if apply_cal {
                eff_cal.apply_with_yaw_quat(q_yaw, &mut pos, Some(&mut rot), None);
            }
            out.joint_valid_mask |= 1u32 << i;
            out.joint_pos[i] = pos;
            out.joint_rot[i] = rot;
        }
    }
    out
}
