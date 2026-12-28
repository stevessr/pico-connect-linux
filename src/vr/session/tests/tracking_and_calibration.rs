use super::*;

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
