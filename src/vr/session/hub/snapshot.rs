use std::time::Instant;

use super::super::types::{
    BODY_TRACKER_JOINTS, CapturePoseSample, ControllerSnapshot, PoseAdjustment, PoseSnapshot,
    VrTrackingState, build_bridge_hand, now_ms,
};
use super::{PoseArrival, VrTrackingHub};
use crate::vr::steamvr_bridge::{
    BRIDGE_MAGIC, BRIDGE_VERSION, BridgeBodyTrackerData, BridgeTrackingPacket, battery_fraction,
};

impl VrTrackingHub {
    pub fn snapshot(&self) -> VrTrackingState {
        self.snapshot_at(Instant::now())
    }

    pub(crate) fn snapshot_at(&self, now: Instant) -> VrTrackingState {
        let mut snap = self.state.read().unwrap().clone();
        finalize_snapshot(&mut snap, now);
        snap
    }

    /// Fill `out` with a finalized snapshot while reusing its heap buffers (`Vec` / `String`
    /// capacities) to avoid per-broadcast allocations on the IPC push path.
    pub(super) fn snapshot_into_at(&self, now: Instant, out: &mut VrTrackingState) {
        {
            let src = self.state.read().unwrap();
            copy_tracking_state(out, &src);
        }
        finalize_snapshot(out, now);
    }
}

fn copy_tracking_state(dst: &mut VrTrackingState, src: &VrTrackingState) {
    let VrTrackingState {
        hmd,
        left_controller_pose,
        right_controller_pose,
        left_controller,
        right_controller,
        left_fov,
        right_fov,
        eye_to_head_valid,
        left_eye_pos,
        left_eye_rot,
        right_eye_pos,
        right_eye_rot,
        ipd,
        refresh_rate,
        render_eye_width,
        render_eye_height,
        dp_mode,
        dp_rotation,
        enc_codec,
        enc_bitrate_kbps,
        enc_force_idr_seq,
        enc_aadt_mode,
        dp_relink_seq,
        hmd_battery_percent,
        clock_offset_us,
        face,
        eye,
        hand_tracking_active,
        left_hand,
        right_hand,
        body_tracking,
        motion_trackers,
        tracking_origin,
        local_space_height,
        hmd_adjustment,
        left_ctrl_adjustment,
        right_ctrl_adjustment,
        space_calibration,
    } = src;
    dst.hmd = *hmd;
    dst.left_controller_pose = *left_controller_pose;
    dst.right_controller_pose = *right_controller_pose;
    dst.left_controller = *left_controller;
    dst.right_controller = *right_controller;
    dst.left_fov = *left_fov;
    dst.right_fov = *right_fov;
    dst.eye_to_head_valid = *eye_to_head_valid;
    dst.left_eye_pos = *left_eye_pos;
    dst.left_eye_rot = *left_eye_rot;
    dst.right_eye_pos = *right_eye_pos;
    dst.right_eye_rot = *right_eye_rot;
    dst.ipd = *ipd;
    dst.refresh_rate = *refresh_rate;
    dst.render_eye_width = *render_eye_width;
    dst.render_eye_height = *render_eye_height;
    dst.dp_mode = *dp_mode;
    dst.dp_rotation = *dp_rotation;
    dst.enc_codec = *enc_codec;
    dst.enc_bitrate_kbps = *enc_bitrate_kbps;
    dst.enc_force_idr_seq = *enc_force_idr_seq;
    dst.enc_aadt_mode = *enc_aadt_mode;
    dst.dp_relink_seq = *dp_relink_seq;
    dst.hmd_battery_percent = *hmd_battery_percent;
    dst.clock_offset_us = *clock_offset_us;
    dst.face.copy_from(face);
    dst.eye = *eye;
    dst.hand_tracking_active = *hand_tracking_active;
    dst.left_hand = left_hand.clone();
    dst.right_hand = right_hand.clone();
    dst.body_tracking.active = body_tracking.active;
    dst.body_tracking.calibrated = body_tracking.calibrated;
    dst.body_tracking.motion_tracker_mode = body_tracking.motion_tracker_mode;
    dst.body_tracking.tracking_state_code = body_tracking.tracking_state_code;
    dst.body_tracking.tracking_status_code = body_tracking.tracking_status_code;
    dst.body_tracking
        .connected_tracker_ids
        .clone_from(&body_tracking.connected_tracker_ids);
    dst.body_tracking
        .connected_tracker_sns
        .clone_from(&body_tracking.connected_tracker_sns);
    dst.body_tracking.enabled_tracker_mask = body_tracking.enabled_tracker_mask;
    dst.body_tracking.last_updated = body_tracking.last_updated;
    dst.body_tracking.joints = body_tracking.joints;
    dst.motion_trackers.roles = motion_trackers.roles;
    dst.motion_trackers
        .connected
        .clone_from(&motion_trackers.connected);
    dst.motion_trackers.poses.clone_from(&motion_trackers.poses);
    dst.motion_trackers
        .updated
        .clone_from(&motion_trackers.updated);
    dst.tracking_origin = *tracking_origin;
    dst.local_space_height = *local_space_height;
    dst.hmd_adjustment = *hmd_adjustment;
    dst.left_ctrl_adjustment = *left_ctrl_adjustment;
    dst.right_ctrl_adjustment = *right_ctrl_adjustment;
    dst.space_calibration = *space_calibration;
}

fn finalize_snapshot(snap: &mut VrTrackingState, now: Instant) {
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
}

impl VrTrackingHub {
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
                // The official driver's controller origin (render models and bindings expect it).
                crate::vr::controller_offset::apply_compiled(
                    model.compiled_offset(is_left),
                    &mut pos,
                    &mut rot,
                );
            }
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
            body_trackers: {
                let any_role = st.motion_trackers.roles.iter().any(Option::is_some);
                if !body_active && !body_expired && !any_role {
                    std::array::from_fn(|slot| BridgeBodyTrackerData {
                        active: 0,
                        joint_type: BODY_TRACKER_JOINTS[slot] as u32,
                        pos: [0.0; 3],
                        rot: [0.0, 0.0, 0.0, 1.0],
                        lin_vel: [0.0; 3],
                        ang_vel: [0.0; 3],
                        pad: 0,
                    })
                } else {
                    std::array::from_fn(|slot| {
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
                    })
                }
            },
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
        }
    }

    #[cfg(test)]
    pub(in crate::vr::session) fn record_pose_arrival(&self, pose_ts_ns: i64) {
        self.record_pose_arrival_at(pose_ts_ns, Instant::now());
    }

    pub(in crate::vr::session) fn record_pose_arrival_at(&self, pose_ts_ns: i64, now: Instant) {
        if pose_ts_ns <= 0 {
            return;
        }
        let arrival = PoseArrival {
            pose_ts_ns,
            wall_ms: now_ms(),
            monotonic: now,
        };
        if let Ok(mut q) = self.pose_arrivals.lock() {
            if let Some(last) = q.back() {
                if last.pose_ts_ns == pose_ts_ns {
                    return;
                }
                if last.pose_ts_ns < pose_ts_ns {
                    if q.len() >= 256 {
                        q.pop_front();
                    }
                    q.push_back(arrival);
                    return;
                }
            } else {
                q.push_back(arrival);
                return;
            }
            let mut idx = q.len();
            while idx > 0 && q[idx - 1].pose_ts_ns > pose_ts_ns {
                idx -= 1;
            }
            if idx > 0 && q[idx - 1].pose_ts_ns == pose_ts_ns {
                return;
            }
            if q.len() >= 256 {
                if idx == 0 {
                    return;
                }
                q.pop_front();
                idx -= 1;
            }
            q.insert(idx, arrival);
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
            let mut best: Option<PoseArrival> = None;
            for a in q.iter().rev() {
                if a.pose_ts_ns == pose_ts_ns {
                    return Some(*a);
                }
                if a.pose_ts_ns < pose_ts_ns
                    && pose_ts_ns.saturating_sub(a.pose_ts_ns) <= 25_000_000
                    && best.is_none_or(|b| a.pose_ts_ns > b.pose_ts_ns)
                {
                    best = Some(*a);
                }
            }
            best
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
}
