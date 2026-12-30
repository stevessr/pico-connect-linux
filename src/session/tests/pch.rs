use super::*;

/// A Wi-Fi session with `name` as the connected headset.
fn wifi_session(name: &str, cfg: ServerConfig) -> PeerSession {
    let (ctrl, _) = tokio::sync::mpsc::channel(1);
    let (video, _) = tokio::sync::mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "test".into(), false);
    let mut s = PeerSession::new(cfg, tx, crate::vr::session::VrTrackingHub::new());
    s.hmd_device_info = Some(DeviceInfo {
        device_name: name.into(),
        ..Default::default()
    });
    s
}

fn everything_on() -> ServerConfig {
    ServerConfig {
        pch_enabled: true,
        pch_edge_capture: true,
        desktop_clipboard: true,
        dpvr_mode: true,
        bit_depth_10: true,
        stream_live_gaze: true,
        enable_eye_tracking: true,
        enable_face_tracking: true,
        codec: VideoCodecType::KAv1,
        ..ServerConfig::default()
    }
}

#[test]
fn pch_confirm_wait_counts_from_the_request() {
    let now = tokio::time::Instant::now();
    let deadline = now + PCH_CONFIRM_TIMEOUT - Duration::from_millis(300);
    assert_eq!(pch_confirm_wait(deadline, now), Duration::from_millis(300));
    assert_eq!(
        pch_confirm_wait(now, now + Duration::from_secs(1)),
        PCH_CONFIRM_TIMEOUT
    );
}

#[tokio::test]
async fn pch_timeout_releases_capture_without_a_headset_reply() {
    let mut s = wifi_session("swan", everything_on());
    let (tx, mut commands) = broadcast::channel(4);
    s.tracking_cmd_tx = Some(tx);
    s.remote_switch_channel = Some(7);
    s.app_connected = true;
    let (ctrl, _packets) = mpsc::channel(8);
    let (video, _frames) = mpsc::channel(1);
    s.sender = PeerSender::new(ctrl, video, "test".into(), false);
    let display = DisplayInfo {
        display_id: "1".into(),
        ..Default::default()
    };
    let map = PeerSession::pch_window_map(&display);
    s.displays = vec![display];
    s.pch_window_maps.insert(map.display_id.clone(), map);
    s.apply_tracking_cmd(TrackingControlCmd::SetPchActive {
        active: true,
        show_cursor: false,
    })
    .await
    .unwrap();
    assert!(s.pending_pch_activation.is_some());
    assert!(s.pch_activated_at.is_none());
    let (_peer, rx) = mpsc::channel(1);
    tokio::select! {
        _ = s.run(rx, false) => panic!("session stopped before releasing capture"),
        result = tokio::time::timeout(PCH_CONFIRM_TIMEOUT * 2, commands.recv()) => {
            assert!(matches!(result.unwrap().unwrap(), TrackingControlCmd::ReleasePchCapture { .. }));
        }
    }
}

#[tokio::test]
async fn pch_maps_and_handover_follow_monitor_sharing() {
    use crate::proto::ps_rpc::pico_connect::DisplayType;

    let mut s = wifi_session("swan", everything_on());
    s.app_connected = true;
    s.remote_switch_channel = Some(7);
    s.displays = ["1", "2"]
        .into_iter()
        .map(|id| DisplayInfo {
            display_id: id.into(),
            display_type: DisplayType::KDisplayTypePhysical as i32,
            ..Default::default()
        })
        .collect();
    let (ctrl, mut packets) = mpsc::channel(8);
    let (video, _frames) = mpsc::channel(1);
    s.sender = PeerSender::new(ctrl, video, "test".into(), false);
    let (tx, mut releases) = broadcast::channel(4);
    s.tracking_cmd_tx = Some(tx);

    fn event(packets: &mut mpsc::Receiver<TransportPacket>, kind: &str) -> EventMessage {
        let packet = packets.try_recv().unwrap();
        assert_eq!(packet.channel, 7);
        let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
        assert_eq!(event.event_type, kind.as_bytes());
        event
    }

    s.publish_display_layout().await.unwrap();
    event(&mut packets, event_types::UPDATE_DISPLAY_LAYOUT);
    event(&mut packets, event_types::PCH_WINDOW_MAP);
    event(&mut packets, event_types::PCH_WINDOW_MAP);

    let handover = || TrackingControlCmd::SetPchRequest {
        active: true,
        display_id: 2,
        pos_x: 1.0,
        pos_y: 0.5,
    };
    s.vdisp_mgr.set_shared_physical_for_test(vec!["1".into()]);
    // Reject a crossing queued ahead of the notification that removes the window.
    s.apply_tracking_cmd(handover()).await.unwrap();
    assert!(matches!(
        releases.try_recv().unwrap(),
        TrackingControlCmd::ReleasePchCapture { .. }
    ));
    assert!(packets.try_recv().is_err());

    s.publish_display_layout().await.unwrap();
    let layout = event(&mut packets, event_types::UPDATE_DISPLAY_LAYOUT);
    let layout = UpdateDisplayLayoutEvent::decode(layout.contents.as_slice()).unwrap();
    assert_eq!(layout.display_info.len(), 1);
    assert_eq!(layout.display_info[0].display_id, "1");
    let map = event(&mut packets, event_types::PCH_WINDOW_MAP);
    let map = PchWindowMapEvent::decode(map.contents.as_slice()).unwrap();
    assert_eq!(map.display_id, "2");
    assert!(map.delete);
    assert!(packets.try_recv().is_err());

    s.apply_tracking_cmd(TrackingControlCmd::SetPchRequest {
        active: false,
        display_id: 2,
        pos_x: 1.0,
        pos_y: 0.5,
    })
    .await
    .unwrap();
    let request = event(&mut packets, event_types::PCH_REQUEST);
    let request = PchRequestEvent::decode(request.contents.as_slice()).unwrap();
    assert!(!request.active);
    assert_eq!(request.cursor_screen_object_id, 1);
    event(&mut packets, event_types::INPUT_DEVICE_EVENT);

    s.vdisp_mgr
        .set_shared_physical_for_test(vec!["1".into(), "2".into()]);
    // A newly authorized screen cannot receive a handover until its map has been sent.
    s.apply_tracking_cmd(handover()).await.unwrap();
    assert!(matches!(
        releases.try_recv().unwrap(),
        TrackingControlCmd::ReleasePchCapture { .. }
    ));
    assert!(packets.try_recv().is_err());

    s.publish_display_layout().await.unwrap();
    let layout = event(&mut packets, event_types::UPDATE_DISPLAY_LAYOUT);
    let layout = UpdateDisplayLayoutEvent::decode(layout.contents.as_slice()).unwrap();
    assert_eq!(layout.display_info.len(), 2);
    let map = event(&mut packets, event_types::PCH_WINDOW_MAP);
    let map = PchWindowMapEvent::decode(map.contents.as_slice()).unwrap();
    assert_eq!(map.display_id, "2");
    assert!(!map.delete);
    s.apply_tracking_cmd(handover()).await.unwrap();
    let request = event(&mut packets, event_types::PCH_REQUEST);
    let request = PchRequestEvent::decode(request.contents.as_slice()).unwrap();
    assert!(request.active);
    assert_eq!(request.cursor_screen_object_id, 2);
}

#[tokio::test]
async fn pch_handover_works_before_the_headset_opens_the_desktop() {
    for (cmd, expected) in [
        (
            TrackingControlCmd::SetPchRequest {
                active: true,
                display_id: 2,
                pos_x: 1.0,
                pos_y: 0.5,
            },
            2,
        ),
        (
            TrackingControlCmd::SetPchActive {
                active: true,
                show_cursor: false,
            },
            1,
        ),
    ] {
        let mut s = wifi_session("swan", everything_on());
        s.app_connected = true;
        s.remote_switch_channel = Some(7);
        // Neither displays nor window maps are known yet.
        s.displays.clear();
        let (ctrl, mut packets) = mpsc::channel(8);
        let (video, _frames) = mpsc::channel(1);
        s.sender = PeerSender::new(ctrl, video, "test".into(), false);

        s.apply_tracking_cmd(cmd).await.unwrap();
        let packet = packets.try_recv().unwrap();
        let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
        assert_eq!(event.event_type, event_types::PCH_REQUEST.as_bytes());
        let request = PchRequestEvent::decode(event.contents.as_slice()).unwrap();
        assert!(request.active);
        assert_eq!(request.cursor_screen_object_id, expected);
    }
}

#[tokio::test]
async fn pch_returns_to_the_pc_when_the_active_target_is_unshared() {
    use crate::proto::ps_rpc::pico_connect::DisplayType;

    let mut s = wifi_session("swan", everything_on());
    s.app_connected = true;
    s.remote_switch_channel = Some(7);
    s.displays = ["1", "2", "3"]
        .into_iter()
        .map(|id| DisplayInfo {
            display_id: id.into(),
            display_type: DisplayType::KDisplayTypePhysical as i32,
            ..Default::default()
        })
        .collect();
    let status = Arc::new(RwLock::new(RuntimeState::default()));
    s.status = Some(Arc::clone(&status));
    let (ctrl, mut packets) = mpsc::channel(32);
    let (video, _frames) = mpsc::channel(1);
    s.sender = PeerSender::new(ctrl, video, "test".into(), false);
    let (tx, mut releases) = broadcast::channel(4);
    s.tracking_cmd_tx = Some(tx);
    s.publish_display_layout().await.unwrap();

    s.apply_tracking_cmd(TrackingControlCmd::SetPchRequest {
        active: true,
        display_id: 2,
        pos_x: 1.0,
        pos_y: 0.5,
    })
    .await
    .unwrap();
    let ack = make_event_message(
        event_types::PCH_ACTIVE,
        &PchActiveEvent {
            active: true,
            show_cursor: false,
        },
    );
    s.handle_switch_channel(7, Bytes::from(ack.encode_to_vec()))
        .await
        .unwrap();
    assert!(status.read().unwrap().pch_active);

    // Losing another display leaves the handover alone.
    s.vdisp_mgr
        .set_shared_physical_for_test(vec!["1".into(), "2".into()]);
    s.publish_display_layout().await.unwrap();
    assert!(releases.try_recv().is_err());
    assert!(status.read().unwrap().pch_active);

    while packets.try_recv().is_ok() {}
    s.vdisp_mgr.set_shared_physical_for_test(vec!["1".into()]);
    s.publish_display_layout().await.unwrap();
    assert!(matches!(
        releases.try_recv().unwrap(),
        TrackingControlCmd::ReleasePchCapture { .. }
    ));
    assert!(!s.pch_requested_by_pc);
    assert!(!status.read().unwrap().pch_active);
    // Nothing was awaiting confirmation, so the next crossing is not held back.
    assert!(s.pch_retry_after.is_none());
    let mut reset = None;
    while let Ok(packet) = packets.try_recv() {
        let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
        if event.event_type == event_types::PCH_REQUEST.as_bytes() {
            reset = Some(PchRequestEvent::decode(event.contents.as_slice()).unwrap());
        }
    }
    let reset = reset.expect("the headset is told to give the cursor back");
    assert!(!reset.active);
    assert_eq!(reset.cursor_screen_object_id, 1);
}

#[tokio::test]
async fn pch_reset_before_display_detection_uses_the_legacy_display_id() {
    let mut s = wifi_session("swan", everything_on());
    s.app_connected = true;
    s.remote_switch_channel = Some(7);
    let (ctrl, mut packets) = mpsc::channel(4);
    let (video, _frames) = mpsc::channel(1);
    s.sender = PeerSender::new(ctrl, video, "test".into(), false);

    let ack = make_event_message(
        event_types::PCH_ACTIVE,
        &PchActiveEvent {
            active: true,
            show_cursor: false,
        },
    );
    s.handle_switch_channel(7, Bytes::from(ack.encode_to_vec()))
        .await
        .unwrap();

    let packet = packets.try_recv().unwrap();
    let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
    assert_eq!(event.event_type, event_types::PCH_REQUEST.as_bytes());
    let reset = PchRequestEvent::decode(event.contents.as_slice()).unwrap();
    assert!(!reset.active);
    assert_eq!(reset.cursor_screen_object_id, 1);
    assert!(packets.try_recv().is_err());
}

#[tokio::test]
async fn pch_rejects_a_late_ack_after_its_target_is_unshared() {
    use crate::proto::ps_rpc::pico_connect::DisplayType;

    for publish_before_ack in [true, false] {
        let mut s = wifi_session("swan", everything_on());
        s.app_connected = true;
        s.remote_switch_channel = Some(7);
        s.displays = ["1", "2"]
            .into_iter()
            .map(|id| DisplayInfo {
                display_id: id.into(),
                display_type: DisplayType::KDisplayTypePhysical as i32,
                ..Default::default()
            })
            .collect();
        let status = Arc::new(RwLock::new(RuntimeState::default()));
        s.status = Some(Arc::clone(&status));
        let (ctrl, mut packets) = mpsc::channel(8);
        let (video, _frames) = mpsc::channel(1);
        s.sender = PeerSender::new(ctrl, video, "test".into(), false);
        let (tx, mut releases) = broadcast::channel(4);
        s.tracking_cmd_tx = Some(tx);

        s.publish_display_layout().await.unwrap();
        while packets.try_recv().is_ok() {}
        let handover = |display_id| TrackingControlCmd::SetPchRequest {
            active: true,
            display_id,
            pos_x: 1.0,
            pos_y: 0.5,
        };
        let check_release = |commands: &mut broadcast::Receiver<TrackingControlCmd>| {
            assert!(matches!(
                commands.try_recv().unwrap(),
                TrackingControlCmd::ReleasePchCapture { .. }
            ));
        };
        s.apply_tracking_cmd(handover(2)).await.unwrap();
        assert_eq!(s.pending_pch_activation.as_ref().unwrap().display_id, 2);
        assert!(packets.try_recv().is_ok());

        // A second edge cannot replace a request that still awaits confirmation.
        s.apply_tracking_cmd(handover(1)).await.unwrap();
        assert_eq!(s.pending_pch_activation.as_ref().unwrap().display_id, 2);
        assert!(packets.try_recv().is_err());

        s.vdisp_mgr.set_shared_physical_for_test(vec!["1".into()]);
        if publish_before_ack {
            s.publish_display_layout().await.unwrap();
            assert!(s.pending_pch_activation.is_none());
            check_release(&mut releases);

            // A different edge is hit before the old request's ACK arrives.
            s.apply_tracking_cmd(handover(1)).await.unwrap();
            assert!(s.pending_pch_activation.is_none());
            check_release(&mut releases);
        }

        let ack = make_event_message(
            event_types::PCH_ACTIVE,
            &PchActiveEvent {
                active: true,
                show_cursor: false,
            },
        );
        let ack = Bytes::from(ack.encode_to_vec());
        s.handle_switch_channel(7, ack.clone()).await.unwrap();

        if !publish_before_ack {
            check_release(&mut releases);
        }
        assert!(releases.try_recv().is_err());
        assert!(s.pending_pch_activation.is_none());
        assert!(s.pch_activated_at.is_none());
        assert!(!s.pch_requested_by_pc);
        assert!(!status.read().unwrap().pch_active);
        let mut reset = false;
        while let Ok(packet) = packets.try_recv() {
            let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
            assert_ne!(event.event_type, event_types::PCH_ACTIVE.as_bytes());
            if event.event_type == event_types::PCH_REQUEST.as_bytes() {
                let request = PchRequestEvent::decode(event.contents.as_slice()).unwrap();
                assert!(!request.active);
                reset = true;
            }
        }
        assert!(reset);

        // Receiving one late ACK does not let a duplicate confirm the next handover.
        s.apply_tracking_cmd(handover(1)).await.unwrap();
        assert!(packets.try_recv().is_err());
        check_release(&mut releases);

        // Show the handover works again after the retry window.
        s.pch_retry_after = Some(tokio::time::Instant::now());
        s.apply_tracking_cmd(handover(1)).await.unwrap();
        let packet = packets.try_recv().unwrap();
        let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
        assert_eq!(event.event_type, event_types::PCH_REQUEST.as_bytes());
        let request = PchRequestEvent::decode(event.contents.as_slice()).unwrap();
        assert!(request.active);
        assert_eq!(request.cursor_screen_object_id, 1);

        s.handle_switch_channel(7, ack.clone()).await.unwrap();
        let activated_at = s.pch_activated_at.unwrap();
        assert!(status.read().unwrap().pch_active);

        // An ACK retry gets the same confirmation without restarting the handover.
        s.handle_switch_channel(7, ack).await.unwrap();
        assert_eq!(s.pch_activated_at, Some(activated_at));
        for _ in 0..2 {
            let packet = packets.try_recv().unwrap();
            let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
            assert_eq!(event.event_type, event_types::PCH_ACTIVE.as_bytes());
            assert!(
                PchActiveEvent::decode(event.contents.as_slice())
                    .unwrap()
                    .active
            );
        }
        assert!(packets.try_recv().is_err());
    }
}

#[tokio::test]
async fn connect10_releases_pch_instead_of_awaiting_confirmation() {
    let mut s = wifi_session("PICO 4 Ultra", everything_on());
    s.app_connected = true;
    let (tx, mut commands) = broadcast::channel(4);
    s.tracking_cmd_tx = Some(tx);
    s.apply_tracking_cmd(TrackingControlCmd::SetPchRequest {
        active: true,
        display_id: 1,
        pos_x: 0.5,
        pos_y: 0.5,
    })
    .await
    .unwrap();
    assert!(s.pending_pch_activation.is_none());
    assert!(!s.pch_requested_by_pc);
    assert!(matches!(
        commands.try_recv().unwrap(),
        TrackingControlCmd::ReleasePchCapture { .. }
    ));
}

#[tokio::test]
async fn stock_legacy_peer_stays_restricted_without_mod_caps() {
    let mut cfg = everything_on();
    cfg.app_version_name = Some("10.6.6".into());
    let mut s = wifi_session("PICO 4 Ultra", cfg);
    s.peer_connected = true;
    s.app_connected = true;
    s.remote_switch_channel = Some(7);
    s.sync_controller_model();
    assert!(s.uses_legacy_protocol());
    assert!(!s.clipboard_supported());
    assert!(!s.pch_supported());
    assert!(!s.clipboard_connected());
    assert!(!s.cfg.desktop_clipboard);
    assert!(!s.cfg.pch_enabled);
}

#[tokio::test]
async fn modded_legacy_peer_unlocks_clipboard_and_pch_via_dynamic_command() {
    let mut cfg = everything_on();
    cfg.app_version_name = Some("10.6.6".into());
    let (ctrl, mut packets) = mpsc::channel(16);
    let (video, _frames) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "test".into(), false);
    let status = Arc::new(RwLock::new(RuntimeState::default()));
    let (clip_tx, clip_rx) = watch::channel(true);
    let mut s = PeerSession::with_runtime(
        cfg,
        tx,
        crate::vr::session::VrTrackingHub::new(),
        Some(Arc::clone(&status)),
        None,
        None,
        None,
    )
    .with_clipboard(clip_rx);
    s.hmd_device_info = Some(DeviceInfo {
        device_name: "PICO 4 Ultra".into(),
        ..Default::default()
    });
    s.peer_connected = true;
    s.app_connected = true;
    s.remote_switch_channel = Some(7);
    s.sync_controller_model();
    assert!(!s.clipboard_connected());
    assert!(!s.pch_supported());

    let display = DisplayInfo {
        display_id: "1".into(),
        ..Default::default()
    };
    let map = PeerSession::pch_window_map(&display);
    s.displays = vec![display];
    s.pch_window_maps.insert(map.display_id.clone(), map);

    // Headset announces mod bridge capabilities.
    let caps_ev = DynamicCommandEvent {
        command: r#"{"mod":"caps","v":1,"clipboard":true,"pch":true,"kbd":true,"maxDisplays":9}"#
            .into(),
    };
    s.dispatch_switch_event(
        event_types::DYNAMIC_COMMAND,
        &make_event_message(event_types::DYNAMIC_COMMAND, &caps_ev),
        None,
        1,
    )
    .await
    .unwrap();

    assert!(s.uses_legacy_protocol());
    assert!(s.clipboard_supported());
    assert!(s.pch_supported());
    assert!(s.clipboard_connected());
    assert!(s.cfg.desktop_clipboard);
    assert!(s.cfg.pch_enabled);
    {
        let st = status.read().unwrap();
        let peer = st.connected_peer.as_ref().unwrap();
        assert!(peer.mod_clipboard && peer.mod_pch);
        assert!(peer.supports_pch());
        assert!(peer.supports_clipboard());
    }

    // Should have sent mod pch_enable=true over DynamicCommandEvent.
    let pkt = packets.try_recv().unwrap();
    let msg = EventMessage::decode(pkt.payload.as_ref()).unwrap();
    assert_eq!(msg.event_type, event_types::DYNAMIC_COMMAND.as_bytes());
    let dc = DynamicCommandEvent::decode(msg.contents.as_slice()).unwrap();
    let v: serde_json::Value = serde_json::from_str(&dc.command).unwrap();
    assert_eq!(v["mod"], "pch_enable");
    assert_eq!(v["enable"], true);

    // Incoming clipboard event via DynamicCommandEvent queues onto bridge.
    let clip_cmd = DynamicCommandEvent {
        command: r#"{"mod":"clip","idx":1,"mime":"text/plain","text":"hello from hmd"}"#.into(),
    };
    s.dispatch_switch_event(
        event_types::DYNAMIC_COMMAND,
        &make_event_message(event_types::DYNAMIC_COMMAND, &clip_cmd),
        None,
        1,
    )
    .await
    .unwrap();
    assert!(s.clipboard.as_ref().unwrap().has_pending());

    // PCH handover sends mod pch_req and confirms on mod pch_ack without bouncing PCH_ACTIVE.
    s.apply_tracking_cmd(TrackingControlCmd::SetPchRequest {
        active: true,
        display_id: 1,
        pos_x: 0.99,
        pos_y: 0.5,
    })
    .await
    .unwrap();
    let pkt = packets.try_recv().unwrap();
    let msg = EventMessage::decode(pkt.payload.as_ref()).unwrap();
    assert_eq!(msg.event_type, event_types::DYNAMIC_COMMAND.as_bytes());
    let dc = DynamicCommandEvent::decode(msg.contents.as_slice()).unwrap();
    let v: serde_json::Value = serde_json::from_str(&dc.command).unwrap();
    assert_eq!(v["mod"], "pch_req");
    assert_eq!(v["active"], true);

    let ack_cmd = DynamicCommandEvent {
        command: r#"{"mod":"pch_ack","active":true}"#.into(),
    };
    s.dispatch_switch_event(
        event_types::DYNAMIC_COMMAND,
        &make_event_message(event_types::DYNAMIC_COMMAND, &ack_cmd),
        None,
        1,
    )
    .await
    .unwrap();
    assert!(s.pending_pch_activation.is_none());
    assert!(s.pch_activated_at.is_some());
    assert!(status.read().unwrap().pch_active);
    assert!(packets.try_recv().is_err(), "must not bounce PCH_ACTIVE on modded 10.6.6");

    // Cleanly keep clip_tx alive until end of test.
    let _ = clip_tx;
}
