use super::*;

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
        if snap.left_controller_pose.active {
            crate::vr::controller_offset::apply(&model.offset(true), &mut left_pos, &mut left_rot);
        }
        if snap.right_controller_pose.active {
            crate::vr::controller_offset::apply(&model.offset(false), &mut right_pos, &mut right_rot);
        }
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
