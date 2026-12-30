use super::*;

#[test]
fn experimental_vr_bitrate_ceiling_is_1200_mbps() {
    let mut cfg = ServerConfig::default();
    for codec in [VideoCodecType::KH264, VideoCodecType::KH265, VideoCodecType::KAv1] {
        cfg.codec = codec;
        assert_eq!(cfg.max_vr_bitrate_kbps(), 1_200_000);
    }
    assert_eq!(cfg.p4u_tcp_max_bitrate_kbps, 120_000);
}

#[cfg(test)]
mod foveated_warp_tests {
    use super::{calc_et_aadt_dim, calc_fixed_aadt_dim, headset_uses_fixed_aadt_only};

    fn fwd_c1(u: f32) -> f32 {
        if u < 0.25 {
            2.0 * u * u
        } else if u <= 0.75 {
            1.5 * (u - 0.25) + 0.125
        } else {
            let t = 1.0 - u;
            1.0 - 2.0 * t * t
        }
    }

    fn inv_c1(v: f32) -> f32 {
        if v <= 0.125 {
            (v * 0.5).max(0.0).sqrt()
        } else if v <= 0.875 {
            (v - 0.125) * (2.0 / 3.0) + 0.25
        } else {
            1.0 - ((1.0 - v) * 0.5).max(0.0).sqrt()
        }
    }

    fn fwd_c2(u: f32) -> f32 {
        let a = (2.0f32 / 11.0) / (0.325 * 0.325);
        if u < 0.325 {
            a * u * u
        } else if u <= 0.675 {
            (u - 0.325) * (20.0 / 11.0) + (2.0 / 11.0)
        } else {
            let t = 1.0 - u;
            1.0 - a * t * t
        }
    }

    fn inv_c2(v: f32) -> f32 {
        let y_lo = 2.0f32 / 11.0;
        let y_hi = 9.0f32 / 11.0;
        let inv_a = 0.325f32 * 0.325 * 5.5;
        if v <= y_lo {
            (v * inv_a).max(0.0).sqrt()
        } else if v <= y_hi {
            (v - y_lo) * 0.55 + 0.325
        } else {
            1.0 - ((1.0 - v) * inv_a).max(0.0).sqrt()
        }
    }

    #[test]
    fn pico_4_ultra_uses_fixed_aadt_only() {
        assert!(headset_uses_fixed_aadt_only("10.6.6"));
        assert!(!headset_uses_fixed_aadt_only(crate::session::DEFAULT_APP_VERSION));
        assert!(!headset_uses_fixed_aadt_only(""));
        assert!(!headset_uses_fixed_aadt_only("10.4.5"));
    }

    #[test]
    fn fixed_aadt_dimensions_match_10_6_6_alignment() {
        assert_eq!(calc_fixed_aadt_dim(2160, false), 1472);
        assert_eq!(calc_fixed_aadt_dim(2208, false), 1472);
        assert_eq!(calc_fixed_aadt_dim(2592, false), 1728);
        assert_eq!(calc_fixed_aadt_dim(3120, true), 1728);
        assert_eq!(calc_fixed_aadt_dim(3480, true), 1920);
        assert_eq!(calc_fixed_aadt_dim(3840, true), 2112);

        // Modern ET-AADT dimensions remain unchanged
        assert_eq!(calc_et_aadt_dim(2592, false), 1280);
        assert_eq!(calc_et_aadt_dim(3840, true), 1600);
    }

    #[test]
    fn fixed_aadt_curves_invert_cleanly() {
        for i in 0..=1000 {
            let u = i as f32 / 1000.0;
            let rt1 = inv_c1(fwd_c1(u));
            assert!(
                (rt1 - u).abs() < 1e-5,
                "Curve 1 round-trip mismatch at u={u}: got {rt1}"
            );
            let rt2 = inv_c2(fwd_c2(u));
            assert!(
                (rt2 - u).abs() < 1e-5,
                "Curve 2 round-trip mismatch at u={u}: got {rt2}"
            );
        }
    }
}

#[cfg(test)]
mod dpvr_switch_tests {
    use super::*;
    use crate::vr::session::{DP_STATUS_NO_LEASE, DP_STATUS_NO_VR_MODE, DP_STATUS_SCANOUT};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn announces_once_the_output_is_leased_and_settled() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        assert_eq!(
            sw.step(t0, Some((DP_STATUS_NO_LEASE, 0)), false),
            DpvrAction::None
        );
        assert_eq!(
            sw.step(t0 + ms(200), Some((DP_STATUS_SCANOUT, 1)), false),
            DpvrAction::None
        );
        assert_eq!(
            sw.step(t0 + ms(600), Some((DP_STATUS_NO_VR_MODE, 1)), false),
            DpvrAction::Announce
        );
    }

    #[test]
    fn announces_without_waiting_when_no_driver_reports() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        assert_eq!(sw.step(t0 + ms(400), None, false), DpvrAction::None);
        assert_eq!(sw.step(t0 + ms(500), None, false), DpvrAction::Announce);
    }

    #[test]
    fn waits_up_to_the_timeout_for_the_lease() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        let waiting = Some((DP_STATUS_NO_LEASE, 0));
        assert_eq!(sw.step(t0 + ms(5000), waiting, false), DpvrAction::None);
        assert_eq!(sw.step(t0 + ms(9900), waiting, false), DpvrAction::None);
        assert_eq!(
            sw.step(t0 + ms(10_000), waiting, false),
            DpvrAction::Announce
        );
    }

    #[test]
    fn restarts_a_running_output_only_together_with_the_switch() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        let up = Some((DP_STATUS_SCANOUT, 5));
        assert_eq!(
            sw.step(t0 + ms(500), up, false),
            DpvrAction::RelinkAndAnnounce
        );
        let mut t = t0 + ms(500);
        while t < t0 + Duration::from_secs(30) {
            t += ms(100);
            assert_eq!(sw.step(t, up, false), DpvrAction::None);
        }
    }

    #[test]
    fn re_announces_while_the_connector_lacks_the_vr_mode() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        let stale = Some((DP_STATUS_NO_VR_MODE, 0));
        assert_eq!(sw.step(t0 + ms(500), stale, false), DpvrAction::Announce);
        let mut t = t0 + ms(500);
        let mut actions = Vec::new();
        while t < t0 + Duration::from_secs(30) {
            t += ms(100);
            let a = sw.step(t, stale, false);
            if a != DpvrAction::None {
                actions.push(a);
            }
        }
        // Withdraw + announce, at most twice; no relink without a picture.
        assert_eq!(
            actions,
            [
                DpvrAction::Withdraw,
                DpvrAction::Announce,
                DpvrAction::Withdraw,
                DpvrAction::Announce
            ]
        );
    }

    #[test]
    fn manual_reconnect_relinks_or_re_announces() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        assert_eq!(
            sw.step(t0 + ms(500), Some((DP_STATUS_SCANOUT, 1)), false),
            DpvrAction::RelinkAndAnnounce
        );
        assert_eq!(
            sw.step(t0 + ms(800), Some((DP_STATUS_SCANOUT, 1)), true),
            DpvrAction::Relink
        );
        assert_eq!(
            sw.step(t0 + ms(900), Some((DP_STATUS_NO_VR_MODE, 1)), true),
            DpvrAction::Withdraw
        );
        assert_eq!(
            sw.step(t0 + ms(2500), Some((DP_STATUS_NO_VR_MODE, 1)), false),
            DpvrAction::Announce
        );
    }
}

#[cfg(test)]
mod encoder_routing_tests {
    use super::*;

    fn test_displays() -> Vec<DisplayInfo> {
        vec![
            DisplayInfo {
                display_id: "1".into(),
                display_name: "eDP-1".into(),
                display_type: DisplayType::KDisplayTypePhysical as i32,
                refresh_rate_khz: 165_000,
                ..Default::default()
            },
            DisplayInfo {
                display_id: "2".into(),
                display_name: "HDMI-A-1".into(),
                display_type: DisplayType::KDisplayTypePhysical as i32,
                refresh_rate_khz: 120_000,
                ..Default::default()
            },
            DisplayInfo {
                display_id: "virtual-1".into(),
                display_name: "virtual-1".into(),
                display_type: DisplayType::KDisplayTypePicoVirtual as i32,
                refresh_rate_khz: 90_000,
                ..Default::default()
            },
        ]
    }

    #[test]
    fn nearest_routing_and_manual_overrides_follow_precedence() {
        let mut cfg = ServerConfig::default();
        cfg.encoder_backend = EncoderBackend::Qsv;
        cfg.encoder_gpu = Some("/dev/dri/renderD128".into());
        cfg.encoder_routing = EncoderRouting::Nearest;
        cfg.display_encoders.insert(
            "DP-1".into(),
            EncoderSelection::new(EncoderBackend::Vaapi, Some("/dev/dri/renderD128".into())),
        );

        let fake_nearest = |out: &str| match out {
            "HDMI-A-1" | "DP-1" => Some(EncoderSelection::new(EncoderBackend::Nvenc, None)),
            "eDP-1" => Some(EncoderSelection::new(
                EncoderBackend::Qsv,
                Some("/dev/dri/renderD128".into()),
            )),
            _ => None,
        };

        // Explicit manual override wins over Nearest policy.
        let (b_dp1, _) = resolve_display_encoder_with(&cfg, Some("DP-1"), fake_nearest);
        assert_eq!(b_dp1, EncoderBackend::Vaapi);

        // Nearest policy picks NVENC for HDMI-A-1 and QSV for eDP-1.
        let (b_hdmi, g_hdmi) = resolve_display_encoder_with(&cfg, Some("HDMI-A-1"), fake_nearest);
        assert_eq!((b_hdmi, g_hdmi.as_deref()), (EncoderBackend::Nvenc, None));
        let (b_edp, g_edp) = resolve_display_encoder_with(&cfg, Some("eDP-1"), fake_nearest);
        assert_eq!(b_edp, EncoderBackend::Qsv);
        assert!(g_edp.is_some());

        // Virtual / unmatched displays fall back to global config.
        let (b_virt, _) = resolve_display_encoder_with(&cfg, None, fake_nearest);
        assert_eq!(b_virt, EncoderBackend::Qsv);
    }

    #[tokio::test]
    async fn mixed_gpu_displays_and_independent_vr_resolve_independently() {
        let (mut session, _client, _rx) = loopback_stereo().await;
        session.displays = test_displays();
        session.cfg.app_version_name = Some("20.6.7".into());
        session.cfg.codec = VideoCodecType::KH265;
        session.cfg.qsv_color.p010 = true;
        session.cfg.encoder_backend = EncoderBackend::Qsv;
        session.cfg.encoder_gpu = Some("/dev/dri/renderD128".into());
        session.cfg.encoder_routing = EncoderRouting::Nearest;
        session.cfg.display_encoders.insert(
            "HDMI-A-1".into(),
            EncoderSelection::new(EncoderBackend::Nvenc, None),
        );
        session.cfg.display_encoders.insert(
            "eDP-1".into(),
            EncoderSelection::new(
                EncoderBackend::Qsv,
                Some("/dev/dri/renderD128".into()),
            ),
        );

        let edp_cfg = session.desktop_encoder_config_for(
            1728,
            1080,
            165,
            30_000,
            EncoderBackend::Qsv,
            Some("/dev/dri/renderD128".into()),
        );
        assert_eq!(edp_cfg.backend, EncoderBackend::Qsv);
        assert!(edp_cfg.bit_depth_10);

        let hdmi_cfg = session.desktop_encoder_config_for(
            1920,
            1080,
            120,
            30_000,
            EncoderBackend::Nvenc,
            None,
        );
        assert_eq!(hdmi_cfg.backend, EncoderBackend::Nvenc);
        assert!(!hdmi_cfg.bit_depth_10);

        // VR resolves independently in Nearest mode (Auto / Nvenc, even while global fallback is QSV).
        let (vr_b, vr_d) = session.resolve_vr_encoder();
        assert_eq!((vr_b, vr_d), (EncoderBackend::Auto, None));

        // Explicit VR override also isolates VR from desktop/global.
        session.cfg.vr_encoder = Some(EncoderSelection::new(EncoderBackend::Nvenc, None));
        assert_eq!(session.resolve_vr_encoder(), (EncoderBackend::Nvenc, None));
    }
}

#[tokio::test]
async fn decode_scratch_reuses_buffers_across_high_rate_events() {
    use crate::proto::ps_rpc::{
        HandJointLocation, HandJointLocations, MotionTrackerSpaceLocation,
    };
    let (mut session, _client, _rx) = loopback_stereo().await;
    session.app_connected = true;
    session.active_desktop.insert(
        "1".into(),
        ActiveStreamGroup {
            stop_tx: watch::channel(false).0,
            channels: Vec::new(),
            desktop_encoder: None,
        },
    );
    session.active_vr = Some(ActiveStreamGroup {
        stop_tx: watch::channel(false).0,
        channels: Vec::new(),
        desktop_encoder: None,
    });
    session.cfg.enable_face_tracking = true;
    session.cfg.enable_body_tracking = true;
    session.hmd_device_info = Some(DeviceInfo {
        device_name: "PICO 4 Pro".into(),
        ..Default::default()
    });

    // Warm up and verify motion_event scratch reuse (EventMessage itself is borrowed zero-copy).
    let motion_wire = |x: f32, disp: &str| {
        let ev = MotionEvent {
            display_id: disp.into(),
            normalized_x: x,
            normalized_y: 0.5,
            action_event: 7,
            ..Default::default()
        };
        Bytes::from(make_event_message(event_types::MOTION_EVENT, &ev).encode_to_vec())
    };
    session.handle_switch_channel(1, motion_wire(0.1, "display-01")).await.unwrap();
    let motion_disp_ptr = session.decode_scratch.motion_event.display_id.as_ptr();
    session.handle_switch_channel(1, motion_wire(0.2, "display-02")).await.unwrap();
    assert_eq!(session.decode_scratch.motion_event.display_id.as_ptr(), motion_disp_ptr);

    // Warm up and verify VR face/hand/body/motion-tracker scratch reuse.
    let face_msg = |jaw: f32| {
        make_event_message(
            event_types::FACIAL_SIMULATION_DATA,
            &FacialSimulationDataEvent {
                is_active: true,
                face_expression_weight: vec![jaw; 52],
                lip_expression_data: vec![jaw; 20],
                ..Default::default()
            },
        )
    };
    session.dispatch_vr_event_message(&face_msg(0.25));
    let face_w_ptr = session.decode_scratch.vr_face.face_expression_weight.as_ptr();
    let face_l_ptr = session.decode_scratch.vr_face.lip_expression_data.as_ptr();
    session.dispatch_vr_event_message(&face_msg(0.75));
    assert_eq!(session.decode_scratch.vr_face.face_expression_weight.as_ptr(), face_w_ptr);
    assert_eq!(session.decode_scratch.vr_face.lip_expression_data.as_ptr(), face_l_ptr);
    assert!((session.vr_hub.snapshot().face.weight(7) - 0.75).abs() < 1e-6);

    let hand_msg = |z: f32| {
        make_event_message(
            event_types::HAND_TRACKING_DATA,
            &HandJointLocationsEvent {
                hand_joints: vec![HandJointLocations {
                    side_type: SideType::KSideLeft as i32,
                    is_active: true,
                    joint_locations: vec![HandJointLocation {
                        location_flags: 3,
                        pose: Some(crate::proto::ps_rpc::Pose {
                            position: Some(crate::proto::ps_rpc::Vector { x: 0.1, y: 0.2, z }),
                            orientation: Some(crate::proto::ps_rpc::Quaternion { x: 0.0, y: 0.0, z: 0.0, w: 1.0 }),
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            },
        )
    };
    session.dispatch_vr_event_message(&hand_msg(0.3));
    let hand_ptr = session.decode_scratch.vr_hand.hand_joints.as_ptr();
    session.dispatch_vr_event_message(&hand_msg(0.6));
    assert_eq!(session.decode_scratch.vr_hand.hand_joints.as_ptr(), hand_ptr);
    assert!((session.vr_hub.snapshot().left_hand.joints[0].pos[2] - 0.6).abs() < 1e-6);

    let body_msg = |y: f32| {
        make_event_message(
            event_types::BODY_JOINT_LOCATIONS,
            &BodyJointLocationsEvent {
                is_active: true,
                joint_locations: vec![crate::proto::ps_rpc::BodyJointLocation {
                    location_flags: 3,
                    pose: Some(crate::proto::ps_rpc::Pose {
                        position: Some(crate::proto::ps_rpc::Vector { x: 0.0, y, z: 0.0 }),
                        orientation: Some(crate::proto::ps_rpc::Quaternion { x: 0.0, y: 0.0, z: 0.0, w: 1.0 }),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
    };
    session.dispatch_vr_event_message(&body_msg(1.0));
    let body_ptr = session.decode_scratch.vr_body.joint_locations.as_ptr();
    session.dispatch_vr_event_message(&body_msg(1.2));
    assert_eq!(session.decode_scratch.vr_body.joint_locations.as_ptr(), body_ptr);
    assert!((session.vr_hub.snapshot().body_tracking.joints[0].pos[1] - 1.2).abs() < 1e-6);

    let mt_msg = |id: u32, x: f32| {
        make_event_message(
            event_types::LOCATE_MOTION_TRACKER_DATA,
            &crate::proto::ps_rpc::LocateMotionTrackerData {
                timestamp_ns: 1,
                tracker_locations: vec![MotionTrackerSpaceLocation {
                    tracker_id: id,
                    location_flags: 3,
                    pose: Some(crate::proto::ps_rpc::Pose {
                        position: Some(crate::proto::ps_rpc::Vector { x, y: 0.5, z: -0.5 }),
                        orientation: Some(crate::proto::ps_rpc::Quaternion { x: 0.0, y: 0.0, z: 0.0, w: 1.0 }),
                    }),
                    ..Default::default()
                }],
            },
        )
    };
    session.dispatch_vr_event_message(&mt_msg(7, 0.25));
    let mt_ptr = session.decode_scratch.vr_motion_tracker.tracker_locations.as_ptr();
    session.dispatch_vr_event_message(&mt_msg(7, 0.5));
    assert_eq!(session.decode_scratch.vr_motion_tracker.tracker_locations.as_ptr(), mt_ptr);
    let tracker_pose = session.vr_hub.snapshot().motion_trackers.poses[&7];
    assert!((tracker_pose.pos[0] - 0.5).abs() < 1e-6);

    // VIEW_LOCATIONS reuses its scratch Vec<DevicePose>.
    let view_msg = |x: f32| {
        make_event_message(
            event_types::VIEW_LOCATIONS,
            &ViewLocationsEvent {
                timestamp_ns: 1,
                pose_arr: vec![crate::proto::ps_rpc::DevicePose {
                    position: Some(crate::proto::ps_rpc::Vector { x, y: 1.5, z: 0.0 }),
                    rotation: Some(crate::proto::ps_rpc::Quaternion {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    }),
                    ..Default::default()
                }],
            },
        )
    };
    session.dispatch_vr_event_message(&view_msg(0.1));
    let view_ptr = session.decode_scratch.vr_view_locations.pose_arr.as_ptr();
    session.dispatch_vr_event_message(&view_msg(0.2));
    assert_eq!(
        session.decode_scratch.vr_view_locations.pose_arr.as_ptr(),
        view_ptr
    );

    // Motion tracker UI telemetry is throttled locally without locking RuntimeState.
    let status = Arc::new(RwLock::new(RuntimeState::default()));
    {
        let mut st = status.write().unwrap();
        st.connected_peer = Some(ConnectedPeerInfo {
            session_id: session.session_id,
            hmd_name: "PICO 4 Pro".into(),
            hmd_model: crate::headset::HeadsetModel::from_device_name("PICO 4 Pro"),
            protocol_version: "20.6.7".into(),
            protocol: crate::headset::PeerProtocol::Modern,
            mod_clipboard: false,
            mod_pch: false,
            hmd_os: "Android".into(),
            peer_addr: "127.0.0.1:0".into(),
            is_usb: false,
            lan_link: None,
            desktop_streaming: false,
            vr_streaming: true,
        });
    }
    session.status = Some(Arc::clone(&status));
    let rev_before = status.read().unwrap().state_revision;
    session.dispatch_vr_event_message(&mt_msg(7, 0.75));
    assert!(session.last_motion_tracker_ui_at.is_some());
    let rev_after_first = status.read().unwrap().state_revision;
    assert_eq!(rev_after_first, rev_before.wrapping_add(1));

    session.dispatch_vr_event_message(&mt_msg(7, 0.9));
    assert_eq!(status.read().unwrap().state_revision, rev_after_first);
    let tracker_pose = session.vr_hub.snapshot().motion_trackers.poses[&7];
    assert!((tracker_pose.pos[0] - 0.9).abs() < 1e-6);
}

#[test]
fn only_relative_mouse_move_is_droppable() {
    use crate::proto::ps_rpc::Vector;

    let base_rel = InputDeviceEvent {
        r#type: InputDeviceType::KInputDeviceMouse as i32,
        keycode: 100,
        down: false,
        relative: Some(Vector { x: 4.0, y: -3.0, z: 0.0 }),
        absolute: None,
    };
    assert!(is_droppable_relative_mouse_move(&base_rel));

    // down == true is never droppable
    let mut down = base_rel.clone();
    down.down = true;
    assert!(!is_droppable_relative_mouse_move(&down));

    // absolute present is never droppable
    let mut with_abs = base_rel.clone();
    with_abs.absolute = Some(Vector { x: 0.5, y: 0.5, z: 0.0 });
    assert!(!is_droppable_relative_mouse_move(&with_abs));

    // missing relative is never droppable
    let mut no_rel = base_rel.clone();
    no_rel.relative = None;
    assert!(!is_droppable_relative_mouse_move(&no_rel));

    // mouse button / scroll (keycode != 100) are never droppable
    for keycode in [0, 1, 2, 3, 4, 101] {
        let mut ev = base_rel.clone();
        ev.keycode = keycode;
        assert!(!is_droppable_relative_mouse_move(&ev), "keycode={keycode}");
    }

    // keyboard / input reset types are never droppable
    for ty in [
        InputDeviceType::KInputDeviceNone as i32,
        2,
        3,
        4,
        5,
    ] {
        let mut ev = base_rel.clone();
        ev.r#type = ty;
        assert!(!is_droppable_relative_mouse_move(&ev), "type={ty}");
    }
}
