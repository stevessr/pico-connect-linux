use super::*;

#[tokio::test]
async fn coexisting_clients_discover_together_but_control_each_role_exclusively() {
    use tokio::io::AsyncReadExt;
    async fn exchange(
        session: &mut PeerSession,
        client: &mut tokio::net::TcpStream,
        msg: EventMessage,
        expected: &str,
    ) -> Vec<u8> {
        session
            .handle_switch_channel(1, msg.encode_to_vec().into())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            assert_eq!(client.read_u8().await.unwrap(), 1);
            let n = client.read_u32().await.unwrap();
            assert!(n < 65536);
            let mut buf = vec![0; n as usize];
            client.read_exact(&mut buf).await.unwrap();
            let reply = EventMessage::decode(buf.as_slice()).unwrap();
            assert_eq!(reply.event_type, expected.as_bytes());
            reply.contents
        })
        .await
        .unwrap()
    }

    let (mut a, mut ac, _ar) = loopback_stereo().await;
    let (mut b, mut bc, _br) = loopback_stereo().await;
    let st = Arc::new(RwLock::new(RuntimeState::default()));
    let hub = VrTrackingHub::new();
    for s in [&mut a, &mut b] {
        s.status = Some(st.clone());
        s.vr_hub = hub.clone();
        assert!(!s.try_control(Control::Desktop));
        assert!(!s.try_control(Control::SteamVr));
    }

    // Both raw switch channels get a successful discovery reply before
    // either client connects. No host capture, real input or driver launch.
    let discover = make_event_message(
        event_types::APPLY_CONNECT_PERMISSION_REQ,
        &ApplyConnectPermissionRequest::default(),
    );
    let (ra, rb) = tokio::join!(
        exchange(
            &mut a,
            &mut ac,
            discover.clone(),
            event_types::APPLY_CONNECT_PERMISSION_RESP
        ),
        exchange(
            &mut b,
            &mut bc,
            discover,
            event_types::APPLY_CONNECT_PERMISSION_RESP
        ),
    );
    for bytes in [ra, rb] {
        let reply = ApplyConnectPermissionResponse::decode(bytes.as_slice()).unwrap();
        assert_eq!(reply.result.unwrap().result_code, 0);
    }
    assert!(st.read().unwrap().connected_peers.is_empty());
    for (s, client) in [(&mut a, &mut ac), (&mut b, &mut bc)] {
        let msg = make_event_message(
            event_types::CONNECT_TO_EXTERNAL_DEVICE_REQ,
            &ConnectToExternalDeviceRequest::default(),
        );
        let bytes =
            exchange(s, client, msg, event_types::CONNECT_TO_EXTERNAL_DEVICE_RESP).await;
        let resp = ConnectToExternalDeviceResponse::decode(bytes.as_slice()).unwrap();
        assert_eq!(resp.result.unwrap().result_code, 0);
    }
    assert!(a.try_control(Control::Desktop));
    a.active_desktop.insert(
        "1".into(),
        ActiveStreamGroup {
            desktop_encoder: None,
            stop_tx: watch::channel(false).0,
            channels: vec![],
        },
    );
    a.update_connected_status();
    assert!(b.try_control(Control::SteamVr));
    assert!(b.tracking_focus());
    assert!(!a.tracking_focus());
    assert!(a.try_control(Control::Desktop)); // another window, same client
    {
        let st = st.read().unwrap();
        assert_eq!(st.connected_peers.len(), 2);
        assert_eq!(st.desktop_peer().unwrap().session_id, a.session_id);
        assert_eq!(st.connected_peer.as_ref().unwrap().session_id, b.session_id);
    }

    let msg = make_event_message(
        event_types::START_DISPLAY_STREAMING_REQ,
        &StartDisplayStreamingRequest {
            request_id: "window".into(),
            ..Default::default()
        },
    );
    let bytes = exchange(
        &mut b,
        &mut bc,
        msg,
        event_types::START_DISPLAY_STREAMING_RESP,
    )
    .await;
    let reply = StartDisplayStreamingResponse::decode(bytes.as_slice()).unwrap();
    assert_eq!(reply.request_id, "window");
    assert_ne!(reply.result.unwrap().result_code, 0);
    let msg = make_event_message(
        event_types::STOP_STEAMVR_DRIVER_REQ,
        &StopSteamVrDriverRequest {
            request_id: "driver".into(),
            ..Default::default()
        },
    );
    let bytes = exchange(&mut a, &mut ac, msg, event_types::STOP_STEAMVR_DRIVER_RESP).await;
    let reply = StopSteamVrDriverResponse::decode(bytes.as_slice()).unwrap();
    assert_eq!(reply.request_id, "driver");
    assert_ne!(reply.result.unwrap().result_code, 0);
    assert!(!a.try_control(Control::SteamVr));
    assert!(!b.try_control(Control::Desktop));

    b.app_connected = false;
    b.clear_connected_status();
    assert!(a.tracking_focus());
    assert!(a.try_control(Control::SteamVr));
    assert_eq!(st.read().unwrap().desktop_slot.available_permits(), 0);
    a.stop_desktop_video_only(None);
    a.release_idle_desktop();
    assert_eq!(st.read().unwrap().desktop_slot.available_permits(), 1);
    assert_eq!(st.read().unwrap().vr_slot.available_permits(), 0);
    a.release_vr_control();
    assert_eq!(st.read().unwrap().vr_slot.available_permits(), 1);
}

#[tokio::test]
async fn audio_routes_track_active_video_without_losing_negotiated_channels() {
    let (mut session, _client, _rx) = loopback_stereo().await;
    let (speaker_route, speaker) = watch::channel(None);
    let (mic_route, mic) = watch::channel(None);
    let info = AudioStream {
        stream_id: vec![1],
        connection_config: Some(ConnectionConfig {channel: 8, ..Default::default()}),
        ..Default::default()
    };
    session.active_audio = Some(ActiveAudio {speaker_route, mic_route, channels: [3,4]});
    session.active_audio_streams.push(info.clone());
    session.audio_tx_channels.insert(vec![1], Arc::new(AtomicU8::new(0)));
    let group = || ActiveStreamGroup {
        desktop_encoder: None, stop_tx: watch::channel(false).0, channels: vec![],
    };
    session.active_desktop.insert("a".into(), group());
    session.active_desktop.insert("b".into(), group());
    session.sync_audio_activity();
    assert!(speaker.borrow().is_none() && mic.borrow().is_some());
    session.bind_speaker_channel(&info);
    assert!(speaker.borrow().is_some());
    session.stop_desktop_video_only(Some(&["a".into()]));
    assert!(speaker.borrow().is_some());
    session.set_audio_paused(true);
    assert!(speaker.borrow().is_none());
    session.set_audio_paused(false);
    assert!(speaker.borrow().is_some());
    session.stop_desktop_video_only(None);
    assert!(speaker.borrow().is_none() && mic.borrow().is_none());
    assert_eq!(session.active_audio_streams[0].stream_id, vec![1]);
    session.apply_tracking_cmd(TrackingControlCmd::SetAudioRouting {
        keep_pc_output: true, keep_pc_mic: true,
    }).await.unwrap();
    session.active_desktop.insert("a".into(), group());
    session.sync_audio_activity();
    assert_eq!((*speaker.borrow(), *mic.borrow()), (Some(true), Some(true)));
    assert_eq!(session.active_audio.as_ref().unwrap().channels, [3, 4]);
    session.apply_tracking_cmd(TrackingControlCmd::SetAudioRouting {
        keep_pc_output: false, keep_pc_mic: false,
    }).await.unwrap();
    session.sync_audio_activity();
    assert_eq!((*speaker.borrow(), *mic.borrow()), (Some(true), Some(true)));
    assert!(speaker.borrow().is_some() && mic.borrow().is_some());
    session.active_vr = Some(group());
    session.stop_desktop_video_only(None);
    assert!(speaker.borrow().is_some());
    session.stop_vr_streaming_keep_audio(true);
    assert!(speaker.borrow().is_none() && mic.borrow().is_none());
    session.stop_audio_streams();
    assert!(speaker.has_changed().is_err() && mic.has_changed().is_err());
}

#[tokio::test]
async fn desktop_switch_pose_requires_active_stream_and_tracking_focus() {
    use crate::proto::ps_rpc::{DevicePose, DeviceType, Quaternion, SideType};
    let (mut session, _client, _rx) = loopback_stereo().await;
    session.app_connected = true;
    let msg = make_event_message("ps_rpc.DevicePoseEvent", &DevicePoseEvent {
        pose_arr: vec![DevicePose {
            device_type: DeviceType::KDeviceTypeHandController as i32,
            hand_side: Some(SideType::KSideRight as i32),
            active: true,
            rotation: Some(Quaternion { y: 0.6, w: 0.8, ..Default::default() }),
            ..Default::default()
        }],
        ..Default::default()
    });
    let packet = || msg.encode_to_vec().into();
    session.handle_switch_channel(1, packet()).await.unwrap();
    assert!(!session.vr_hub.snapshot().right_controller_pose.active);
    session.active_desktop.insert("1".into(), ActiveStreamGroup {
        desktop_encoder: None,
        stop_tx: watch::channel(false).0,
        channels: vec![],
    });
    session.vr_hub.claim(session.session_id + 1);
    session.handle_switch_channel(1, packet()).await.unwrap();
    assert!(!session.vr_hub.snapshot().right_controller_pose.active);
    session.vr_hub.claim(session.session_id);
    session.handle_switch_channel(1, packet()).await.unwrap();
    let snap = session.vr_hub.snapshot();
    assert!(!snap.left_controller_pose.active);
    assert!(snap.right_controller_pose.active);
    assert_eq!(snap.right_controller_pose.orientation, [0., 0.6, 0., 0.8]);
}

#[tokio::test]
async fn headset_keyboard_on_v10_switch_is_scoped_to_active_desktops() {
    use crate::desktop::input::{decode_reports, emulated_input};
    use std::io::Read;

    // Synthetic switch frames: keyboard events encoded using the original 10.6.6
    // headset and 10.6.7 PC descriptors, not a round trip through our own schema.
    const SHIFT: &[u8] = b"\x12\x10InputDeviceEvent\x1a\x06\x08\x04\x10\x36\x18\x01";
    const A_DOWN: &[u8] = b"\x12\x10InputDeviceEvent\x1a\x06\x08\x04\x10\x1e\x18\x01";
    const A_UP: &[u8] = b"\x12\x10InputDeviceEvent\x1a\x04\x08\x04\x10\x1e";

    for version in ["10.6.6", "10.6.7"] {
        let (mut session, _client, _rx) = loopback_stereo().await;
        let (input, mut capture) = emulated_input();
        session.input = input;
        let status = Arc::new(RwLock::new(RuntimeState::default()));
        session.status = Some(status.clone());
        session.cfg.app_version_name = Some(version.into());
        session.cfg.pch_enabled = true;
        session.cfg.restrict_protocol_features(None);
        assert!(!session.cfg.pch_enabled);
        session.app_connected = true;
        session.handle_switch_channel(1, A_DOWN.into()).await.unwrap();
        assert!(session.keyboard_sources.is_empty());
        for id in ["1", "2"] {
            session.active_desktop.insert(
                id.into(),
                ActiveStreamGroup {
                    desktop_encoder: None,
                    stop_tx: watch::channel(false).0,
                    channels: vec![],
                },
            );
        }
        session.handle_switch_channel(1, SHIFT.into()).await.unwrap();
        session.stop_desktop_video_only(Some(&["1".into()]));
        session.handle_switch_channel(1, A_DOWN.into()).await.unwrap();
        session.handle_switch_channel(1, A_UP.into()).await.unwrap();
        session.stop_desktop_video_only(None);
        session.handle_switch_channel(1, SHIFT.into()).await.unwrap();
        assert!(session.keyboard_sources.is_empty());
        drop(session);

        let state = status.read().unwrap();
        let mut messages = state
            .logs
            .iter()
            .filter(|s| s.contains("HMD InputDeviceEvent:"));
        assert!(messages
            .next()
            .unwrap()
            .ends_with("HMD InputDeviceEvent: kInputDeviceKeyboardUInput"));
        assert!(messages.next().is_none());
        let mut buf = Vec::new();
        capture.read_to_end(&mut buf).unwrap();
        let keys: Vec<_> = decode_reports(&buf).filter(|e| e.0 == 1).collect();
        assert_eq!(
            keys,
            [(1, 54, 1), (1, 30, 1), (1, 30, 0), (1, 54, 0)],
            "{version}"
        );
    }
}

#[tokio::test]
async fn stick_flick_live_calibration_consumes_target_and_rebinds_without_reopening_input() {
    use crate::desktop::input::{emulated_input, decode_reports, STICK_FIRST};
    use std::io::Read;
    let (mut session, _client, _rx) = loopback_stereo().await;
    let (input, mut capture) = emulated_input();
    session.input = input;
    session.active_desktop.insert("1".into(), ActiveStreamGroup {
        desktop_encoder: None, stop_tx: watch::channel(false).0, channels: vec![],
    });
    let cal = FlickCalibration::new(0);
    let mut tuning = DesktopInputTuning { stick_flick: [true; 2], ..Default::default() };
    let (tx, rx) = watch::channel((Some(tuning.clone()), None, Some(cal.clone())));
    session = session.with_desktop_input(rx);
    for (index, hand) in [SideType::KSideLeft, SideType::KSideRight, SideType::KSideLeft].into_iter().enumerate() {
        if index == 2 {
            assert_eq!(cal.measured_ms(), Some([300, 400]));
            tuning.stick_flick_limits_ms = cal.suggested_ms().unwrap();
            assert_eq!(tuning.stick_flick_limits_ms, [325, 425]);
            tuning.set_binding(0, STICK_FIRST + 3, &[30]);
            tx.send_replace((Some(tuning.clone()), None, None));
            let rx = session.desktop_input_rx.as_mut().unwrap();
            rx.changed().await.unwrap();
            let settings = rx.borrow_and_update().clone();
            session.apply_desktop_input(settings);
        }
        let (peak, end) = if index == 1 { (200, 450) } else { (300, 700) };
        for (ms, joystick_x) in [(0, 0.), (peak, 0.91), (end, 0.)] {
            let ev = ControllerButtonEvent {
                active: true, hand_side: hand as i32, timestamp_ms: 1 + index as i64 * 1000 + ms,
                joystick_x, ..Default::default()
            };
            let packet = EventMessage { contents: ev.encode_to_vec(), ..Default::default() };
            session.dispatch_switch_event(event_types::CONTROLLER_BUTTON, &packet, None, 1).await.unwrap();
        }
    }
    drop(session);
    let mut buf = Vec::new();
    capture.read_to_end(&mut buf).unwrap();
    let keys: Vec<_> = decode_reports(&buf).filter(|e| e.0 == 1).collect();
    assert_eq!(keys, [(1, 106, 1), (1, 106, 0), (1, 30, 1), (1, 30, 0)]);
}

#[tokio::test]
async fn modern_p4u_keeps_swapped_joystick_axes() {
    use crate::desktop::input::{decode_reports, emulated_input};
    use std::io::Read;
    const EV_REL: u16 = 0x02;

    for (name, expect_rel_code) in [("PICO 4 Ultra", 8u16), ("swan", 6u16)] {
        let (mut session, _client, _rx) = loopback_stereo().await;
        session.cfg.protocol = crate::headset::ProtocolMode::Modern;
        session.cfg.app_version_name = Some("20.6.7.8".into());
        session.hmd_device_info = Some(DeviceInfo {
            device_name: name.into(),
            ..Default::default()
        });
        assert!(!session.uses_legacy_protocol());
        let (input, mut capture) = emulated_input();
        session.input = input;
        session.active_desktop.insert("1".into(), ActiveStreamGroup {
            desktop_encoder: None, stop_tx: watch::channel(false).0, channels: vec![],
        });
        let ev = ControllerButtonEvent {
            active: true,
            hand_side: SideType::KSideRight as i32,
            joystick_x: 1.0,
            joystick_y: 0.0,
            ..Default::default()
        };
        let packet = EventMessage { contents: ev.encode_to_vec(), ..Default::default() };
        session.dispatch_switch_event(event_types::CONTROLLER_BUTTON, &packet, None, 1).await.unwrap();
        // Advance scrolling so the joystick scroller emits a relative wheel event.
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(60)).await;
            session.input.tick_joystick_scroll();
        }
        drop(session);
        let mut buf = Vec::new();
        capture.read_to_end(&mut buf).unwrap();
        assert!(
            decode_reports(&buf).any(|(t, code, val)| t == EV_REL && code == expect_rel_code && val != 0),
            "expected EV_REL code {expect_rel_code} for {name}"
        );
    }
}

#[tokio::test]
async fn cursor_policy_updates_the_connected_session_without_restarting_input() {
    let (mut session, _client, _rx) = loopback_stereo().await;
    for policy in [CursorPolicy::OnInput, CursorPolicy::Always] {
        session.apply_tracking_cmd(TrackingControlCmd::SetCursorPolicy(policy)).await.unwrap();
        assert_eq!(session.cfg.cursor_policy, Some(policy));
        assert_eq!(session.input.cursor_policy(), policy);
        assert!(session.cfg.desktop_input_tuning.is_none());
    }
}

#[tokio::test]
async fn stereo_drop_drives_encoder_and_switch_off_restores_initial_rate() {
    let (mut session, _client, _rx) = loopback_stereo().await;
    let hub = Arc::clone(&session.vr_hub);
    // No await: the single-threaded writer cannot drain the right eye.
    for _ in 0..4 {
        assert!(session.sender.try_send_video_frame(8, Bytes::from_static(b"eye"), false));
    }
    assert!(!session.sender.try_send_video_frame(8, Bytes::from_static(b"eye"), false));
    session.adapt_vr_bitrate();
    let snap = hub.snapshot();
    assert_eq!((snap.enc_codec, snap.enc_bitrate_kbps, snap.enc_force_idr_seq), (2, 45_000, 0));
    session.set_auto_bitrate(false);
    assert_eq!(hub.snapshot().enc_bitrate_kbps, 60_000);
    assert!(!session.cfg.auto_bitrate);
    session.set_auto_bitrate(true);
    session.adapt_vr_bitrate();
    assert_eq!(hub.snapshot().enc_bitrate_kbps, 60_000);
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "real-time TCP backpressure and recovery; run on an unloaded host"]
async fn stereo_loopback_backs_off_and_recovers_after_receiver_stall() {
    let (mut session, mut client, _rx) = loopback_stereo().await;
    socket2::SockRef::from(&client).set_recv_buffer_size(128 * 1024).unwrap();
    // Stop consuming bytes long enough to block the socket, then let
    // TCP drain at full speed. No mocked queue state or TCP_INFO.
    let reader = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        tokio::io::copy(&mut client, &mut tokio::io::sink()).await.unwrap()
    });
    let mut frames = tokio::time::interval(Duration::from_millis(10));
    frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let start = Instant::now();
    let mut sampled = start;
    let mut rate = 60_000;
    let mut low = rate;
    let mut recovered = false;
    let mut frame = 0;
    while start.elapsed() < Duration::from_secs(8) {
        frames.tick().await;
        // Synthetic 100 fps eyes follow the actual per-eye encoder target.
        let payload = Bytes::from(vec![0; rate as usize * 10 / 8]);
        for ch in [7, 8] {
            session.sender.try_send_video_frame(ch, payload.clone(), frame % 20 == 0);
        }
        frame += 1;
        if sampled.elapsed() < crate::transport::tcp::TCP_INFO_POLL_INTERVAL {
            continue;
        }
        sampled = Instant::now();
        session.adapt_vr_bitrate();
        rate = session.vr_hub.snapshot().enc_bitrate_kbps;
        eprintln!("{:?}: {rate} kbps/eye", start.elapsed());
        low = low.min(rate);
        if start.elapsed() > Duration::from_secs(1) && rate > low {
            recovered = true;
            break;
        }
    }
    reader.abort();
    assert!(low < 60_000, "the stalled socket must drive a backoff");
    assert!(recovered, "fresh stereo writes must allow a probe");
}
