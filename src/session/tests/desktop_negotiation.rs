use super::*;

#[cfg(test)]
#[test]
fn desktop_peer_limits_handle_millihertz_and_budget_floor() {
    assert_eq!(desktop_peer_fps(90, 30), 30);
    assert_eq!(desktop_peer_fps(90, 60_000), 60);
    assert_eq!(desktop_peer_fps(60, 90), 60);
    assert_eq!(desktop_peer_fps(60, 0), 60);
    assert_eq!(desktop_peer_bitrate(80_000, 9_216), 9_216);
    assert_eq!(desktop_peer_bitrate(20_000, 3_200), 4_000);
    assert_eq!(desktop_peer_bitrate(20_000, 0), 20_000);
}

#[cfg(test)]
#[test]
fn desktop_rate_follows_output_with_optional_cap() {
    assert_eq!(desktop_stream_fps(59_997, 30, 0), 60);
    assert_eq!(desktop_stream_fps(165_002, 30, 0), 165);
    assert_eq!(desktop_stream_fps(165_002, 30, 60), 60);
    assert_eq!(desktop_stream_fps(0, 30_000, 0), 30);
    assert_eq!(desktop_stream_fps(0, 0, 0), 60);
}

#[test]
fn desktop_tcp_can_reach_one_gigabit_but_usb_stays_capped() {
    assert_eq!(desktop_target_kbps(1_000_000, 0, false, false, false), 1_000_000);
    assert_eq!(desktop_target_kbps(1_000_000, 30_000, false, true, false), 1_000_000);
    assert_eq!(desktop_target_kbps(1_000_000, 30_000, false, false, false), 1_000_000);
    assert_eq!(desktop_target_kbps(912_345, i32::MAX, false, false, true), 912_345);
    assert_eq!(desktop_target_kbps(u32::MAX, 0, false, false, false), 1_000_000);
    assert_eq!(desktop_target_kbps(30_000, i32::MAX, false, true, false), 80_000);
    assert_eq!(desktop_target_kbps(30_000, i32::MAX, false, false, false), 60_000);
    assert_eq!(desktop_target_kbps(1_000_000, 1_000_000, true, false, false), 20_000);
}

#[test]
fn wifi_initial_is_bounded_by_the_selected_stereo_limit() {
    let mut cfg = ServerConfig {
        vr_bitrate_kbps: 970_000,
        p4u_tcp_max_bitrate_kbps: 1_100_000,
        ..Default::default()
    };
    assert_eq!(cfg.wireless_vr_initial_max_kbps(), 970_000);
    assert_eq!(cfg.wireless_vr_initial_kbps(), 970_000);
    cfg.p4u_tcp_max_bitrate_kbps = 912_345;
    assert_eq!(cfg.wireless_vr_initial_kbps(), 912_345);
    assert_eq!(cfg.vr_eye_rates(true, None), (456_172, 485_000));
    assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::SuperSpeed)), (75_000, 150_000));
}

#[test]
fn vr_bitrate_startup_cap_is_specific_to_fixed_aadt_tcp() {
    let mut cfg = ServerConfig::default();
    assert!(cfg.auto_bitrate);
    assert_eq!(cfg.vr_eye_rates(true, None), (60_000, 100_000));
    assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::SuperSpeed)), (75_000, 100_000));
    assert_eq!(cfg.vr_eye_rates(false, None), (100_000, 100_000));
    cfg.vr_bitrate_kbps = 70_000;
    assert_eq!(cfg.vr_eye_rates(true, None), (35_000, 35_000));
    cfg.vr_bitrate_kbps = u32::MAX;
    assert_eq!(cfg.vr_eye_rates(true, None), (60_000, 600_000));
}

#[test]
fn usb_vr_bitrate_protection_caps_by_link_speed_and_headset() {
    let mut cfg = ServerConfig {
        vr_bitrate_kbps: 1_000_000,
        p4u_tcp_max_bitrate_kbps: 100_000,
        ..Default::default()
    };
    assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::HighSpeed)), (20_000, 40_000));
    assert_eq!(cfg.vr_eye_rates(false, Some(UsbLinkSpeed::HighSpeed)), (20_000, 40_000));
    assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::Unknown)), (20_000, 40_000));
    assert_eq!(cfg.vr_eye_rates(false, Some(UsbLinkSpeed::Unknown)), (20_000, 40_000));
    assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::SuperSpeed)), (75_000, 150_000));
    assert_eq!(cfg.vr_eye_rates(false, Some(UsbLinkSpeed::SuperSpeed)), (300_000, 300_000));
    // Lower user bitrate stays respected without applying the Wi-Fi initial limit.
    cfg.vr_bitrate_kbps = 30_000;
    cfg.p4u_tcp_max_bitrate_kbps = 20_000;
    assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::HighSpeed)), (15_000, 15_000));
    assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::SuperSpeed)), (15_000, 15_000));
}

#[tokio::test]
async fn desktop_budget_ack_rejects_partial_stale_duplicate_and_late_replies() {
    let (mut s, _client, _rx) = loopback_stereo().await;
    s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
    s.remote_switch_channel = Some(1);
    let param = DisplayStreamingParam { display_id: "1".into(), ..Default::default() };
    let roles = s.channel_roles.len();
    for case in 0..8 {
        s.start_desktop_streaming(std::slice::from_ref(&param)).await.unwrap();
        let mut ack = desktop_ack(&s);
        assert!(s.active_desktop.is_empty() && s.desktop_demands.is_empty());
        assert!(s.start_desktop_streaming(std::slice::from_ref(&param)).await.is_err());
        let sp = ack.session_param.as_mut().unwrap();
        match case {
            0 => ack.result = err_result(-1, "rejected"),
            1 => sp.video_streams.clear(),
            2 => sp.session_id.clear(),
            3 => sp.video_streams[0].connection_config.as_mut().unwrap().direction = Direction::KSend as i32,
            4 => sp.video_streams[0].connection_config.as_mut().unwrap().channel = 60,
            5 => s.pending_desktop.as_mut().unwrap().deadline = tokio::time::Instant::now(),
            6 => s.stop_desktop_video_only(None),
            _ => {
                ack.request_id.clear();
                deliver_ack(&mut s, &ack).await;
                assert!(s.pending_desktop.is_some());
                s.stop_desktop_streaming();
            }
        }
        deliver_ack(&mut s, &ack).await;
        assert!(s.pending_desktop.is_none() && s.active_desktop.is_empty());
        assert_eq!(s.channel_roles.len(), roles);
    }
}

#[tokio::test]
async fn desktop_budget_usb_ack_keeps_the_peer_ceiling() {
    let (ctrl, mut requests) = mpsc::channel(10);
    let (video, _rx) = mpsc::channel(2);
    let sender = PeerSender::new(ctrl, video, "usb".into(), true);
    let mut s = PeerSession::new(ServerConfig::default(), sender, VrTrackingHub::new());
    s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
    s.remote_switch_channel = Some(1);
    s.active_audio_streams.push(Default::default());
    s.app_connected = true;
    let kind = event_types::START_DISPLAY_STREAMING_REQ;
    let req = StartDisplayStreamingRequest {
        request_id: "usb".into(),
        streaming_params: vec![DisplayStreamingParam {
            display_id: "1".into(), bitrate_kbps: 12_000, ..Default::default()
        }],
    };
    s.dispatch_switch_event(kind, &make_event_message(kind, &req), None, 1).await.unwrap();
    let packet = requests.recv().await.unwrap();
    let em = EventMessage::decode(packet.payload).unwrap();
    let sent = SetStreamingSessionParamRequest::decode(em.contents.as_slice()).unwrap();
    assert_eq!(sent.session_param.unwrap().connection_type, ConnectionType::KConnectionUsb as i32);
    let ack = desktop_ack(&s);
    assert_eq!(ack.request_id, sent.request_id);
    assert!(s.desktop_demands.is_empty());
    deliver_ack(&mut s, &ack).await;
    assert_eq!(s.desktop_demands["1"], 12_000);
    s.stop_desktop_streaming();
}

#[tokio::test]
async fn desktop_budget_partial_ack_reserves_existing_remote_routes() {
    let (mut s, _client, _rx) = loopback_stereo().await;
    s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
    s.remote_switch_channel = Some(1);
    s.remote_pdc_channel = Some(2);
    for id in ["1", "2"] {
        s.displays.push(DisplayInfo {
            display_id: id.into(), display_name: format!("DP-{id}"), connected: true,
            display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
        });
    }
    // Use live routing entries without opening the host audio devices.
    for (id, direction) in [(1, Direction::KSend), (2, Direction::KReceive)] {
        s.active_audio_streams.push(AudioStream {
            stream_id: vec![id], connection_config: Some(ConnectionConfig {
                direction: direction as i32, ..Default::default()
            }), ..Default::default()
        });
    }
    let speaker = Arc::new(AtomicU8::new(0));
    s.audio_tx_channels.insert(vec![1], speaker.clone());
    let param = |id: &str| DisplayStreamingParam { display_id: id.into(), ..Default::default() };
    s.start_desktop_streaming(&[param("1")]).await.unwrap();
    let first = desktop_ack(&s);
    deliver_ack(&mut s, &first).await;
    let old = s.active_desktop["1"].stop_tx.subscribe();
    let id = s.desktop_video_streams["1"].stream_id.clone();
    s.video_tx_channels.insert(b"eye".to_vec(), (Arc::new(AtomicU8::new(70)), mpsc::channel(1).0));
    s.vr_event_channel = Some(60);
    for (channel, event) in [
        (1, None), (2, None), (20, None), (50, None), (51, None), (60, None),
        (70, None), (60, Some(61)), (21, None), (21, Some(60)),
    ] {
        s.start_desktop_streaming(&[param("2")]).await.unwrap();
        let mut ack = desktop_ack(&s);
        let sp = ack.session_param.as_mut().unwrap();
        sp.audio_streams.clear();
        if let Some(event) = event {
            sp.event_streams[0].connection_config.as_mut().unwrap().channel = event;
        } else {
            sp.event_streams.clear();
        }
        sp.video_streams.iter_mut().find(|v| v.stream_id != id).unwrap()
            .connection_config.as_mut().unwrap().channel = channel;
        deliver_ack(&mut s, &ack).await;
        assert!(s.pending_desktop.is_none());
        assert_eq!(s.active_desktop.contains_key("2"), channel == 21);
        assert_eq!(s.desktop_video_streams["1"].stream_id, id);
        assert!(!*old.borrow());
        assert_eq!(speaker.load(Ordering::Relaxed), 50);
        assert_eq!(s.remote_mic_channel, Some((vec![2], 51)));
        assert_eq!(s.remote_event_channel, Some(60));
        assert_eq!(s.vr_event_channel, Some(60));
    }
    s.stop_desktop_streaming();
}

#[tokio::test]
async fn desktop_budget_two_three_two_and_failed_replacement() {
    let (mut session, _client, _rx) = loopback_stereo().await;
    session.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
    session.cfg.encoder_backend = EncoderBackend::Software;
    session.cfg.codec = VideoCodecType::KH264;
    session.cfg.desktop_budget.independent_kbps = 36_000;
    session.remote_switch_channel = Some(1);
    session.active_audio_streams.push(Default::default()); // no audio device
    let param = |id: &str| DisplayStreamingParam {
        display_id: id.into(), bitrate_kbps: 2_000_000, frame_rate: 15,
        resolution: Some(Resolution { width: 320., height: 240., scale: 1. }), ..Default::default()
    };
    for (id, name, rate) in [("1", "DP-1", 36_000), ("2", "eDP-1", 18_000), ("3", "HDMI-A-1", 9_000)] {
        session.displays.push(DisplayInfo {
            display_id: id.into(), display_name: name.into(), connected: true,
            display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
        });
        session.cfg.desktop_budget.targets.insert(format!("output:{name}"), rate);
    }
    let rates = |s: &PeerSession| s.desktop_video_streams.iter()
        .map(|(id, vs)| (id.clone(), vs.video_codec_config.as_ref().unwrap().bitrate_kbps as u32))
        .collect::<Rates>();
    let applied = session.start_desktop_streaming(&[param("1"), param("2")]).await.unwrap();
    assert_eq!(applied.iter().map(|p| p.bitrate_kbps).collect::<Vec<_>>(), [24_000, 12_000]);
    let ack = desktop_ack(&session);
    deliver_ack(&mut session, &ack).await;
    let initial = rates(&session);
    let old = session.active_desktop["1"].stop_tx.subscribe();
    session.start_desktop_streaming(&[param("1")]).await.unwrap();
    let mut rejected = desktop_ack(&session);
    rejected.result = err_result(-1, "rejected");
    deliver_ack(&mut session, &rejected).await;
    assert!(!*old.borrow());
    assert_eq!(rates(&session), initial);
    assert!(session.start_desktop_streaming(&[param("missing")]).await.is_err());
    let id = session.desktop_video_streams["1"].stream_id.clone();
    let applied = session.change_desktop_streaming_params(&[param("3"), param("1")]).await.unwrap();
    assert_eq!(rates(&session), initial);
    deliver_ack(&mut session, &ack).await;
    assert_eq!(rates(&session), initial);
    let next = desktop_ack(&session);
    deliver_ack(&mut session, &next).await;
    deliver_ack(&mut session, &next).await;
    assert!(*old.borrow());
    session.desktop_worker_failed(old);
    let three = rates(&session);
    assert_eq!(three.values().sum::<u32>(), 36_000);
    assert_eq!(applied[0].bitrate_kbps as u32, three["3"]);
    assert_eq!(applied[1].bitrate_kbps as u32, three["1"]);
    assert_eq!(session.desktop_video_streams["1"].stream_id, id);
    assert!(session.start_desktop_streaming(&[param("2"), param("2")]).await.is_err());
    assert_eq!(rates(&session), three);
    let mut screens = session.displays.clone();
    screens.retain(|d| d.display_id != "3");
    session.reconcile_desktop_outputs(&screens);
    assert_eq!(rates(&session), initial);
    // A channel reservation failure must not evict a working display.
    for channel in 1..=240 {
        session.channel_roles.entry(channel).or_insert(ChannelRole::VrEventStream);
    }
    assert!(session.start_desktop_streaming(&[param("1")]).await.is_err());
    assert_eq!(rates(&session), initial);
    assert_eq!(session.desktop_video_streams["1"].stream_id, id);
    assert_eq!(session.active_desktop.len(), 2);
    let (worker_tx, worker_rx) = watch::channel(false);
    let group = session.active_desktop.get_mut("2").unwrap();
    group.stop_tx.send_replace(true);
    group.stop_tx = worker_tx;
    // Isolate the injected failure from real encoder exits. The default
    // test image can lack FFmpeg; that must not choose which display fails.
    let mut injected_workers = budget::Workers::default();
    injected_workers.launch(worker_rx, || tokio::spawn(async {}));
    let failed = tokio::time::timeout(Duration::from_secs(2), injected_workers.failed())
        .await.unwrap().unwrap();
    assert!(session.active_desktop["2"].stop_tx.subscribe().same_channel(&failed));
    session.desktop_worker_failed(failed);
    assert_eq!(rates(&session)["1"], 36_000);
    assert!(!session.desktop_demands.contains_key("2"));
    session.stop_desktop_video_only(None);
    assert!(session.desktop_demands.is_empty());
}

#[tokio::test]
async fn desktop_undef_correlated_ack_then_overlapping_starts_and_live_change() {
    let (mut s, _client, _rx) = loopback_stereo().await;
    s.cfg.app_version_name = Some("10.6.7".into());
    s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
    s.remote_switch_channel = Some(1);
    s.app_connected = true;
    s.cfg.audio_keep_pc_output = true;
    s.cfg.audio_keep_pc_mic = true;
    let param = |id: &str, fps| DisplayStreamingParam {
        display_id: id.to_owned(), frame_rate: fps, bitrate_kbps: 4608,
        resolution: Some(Resolution { width: 1728., height: 1080., scale: 1.0 }),
        ..Default::default()
    };
    let kind = event_types::START_DISPLAY_STREAMING_REQ;
    for id in ["3", "1", "2"] {
        s.displays.push(DisplayInfo {
            display_id: id.into(), display_name: format!("DP-{id}"), connected: true,
            display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
        });
        let req = StartDisplayStreamingRequest {
            request_id: id.into(), streaming_params: vec![param(id, if id == "3" { 60 } else { 30 })],
        };
        s.handle_pico_connect_event(make_event_message(kind, &req), None, 1).await.unwrap();
        if id == "3" {
            tokio::time::sleep(Duration::from_millis(474)).await;
            let mut ack = desktop_ack(&s);
            ack.content_type = 0;
            ack.result = None;
            let sp = ack.session_param.as_ref().unwrap();
            assert_eq!(sp.description, b"desktop");
            assert_eq!((sp.video_streams.len(), sp.audio_streams.len(), sp.event_streams.len()), (1, 2, 1));
            deliver_ack(&mut s, &ack).await;
            assert!(s.active_desktop.contains_key("3"));
        }
    }
    assert_eq!(s.pending_desktop.as_ref().unwrap().queued.len(), 1);
    let stream = s.desktop_video_streams["3"].stream_id.clone();
    tokio::time::sleep(Duration::from_millis(58)).await;
    let req = ChangeDisplayStreamingParamRequest {
        request_id: "change".into(), streaming_params: vec![param("3", 30)],
    };
    s.handle_pico_connect_event(make_event_message(event_types::CHANGE_DISPLAY_STREAMING_PARAM_REQ, &req), None, 1).await.unwrap();
    assert_eq!(s.desktop_video_streams["3"].video_codec_config.as_ref().unwrap().fps, 30);
    for (id, channel) in [("1", 91), ("2", 92)] {
        let mut ack = desktop_ack(&s);
        ack.content_type = 0;
        ack.result = None;
        let sp = ack.session_param.as_mut().unwrap();
        sp.video_streams.retain(|v| !s.video_tx_channels.contains_key(&v.stream_id));
        sp.video_streams[0].connection_config.as_mut().unwrap().channel = channel;
        deliver_ack(&mut s, &ack).await;
        assert!(s.active_desktop.contains_key(id));
    }
    assert_eq!(s.desktop_video_streams["3"].stream_id, stream);
    assert_eq!(s.active_desktop.len(), 3);
    s.stop_desktop_streaming();
}

#[tokio::test]
async fn desktop_undef_correlated_ack_works_over_usb() {
    let make_usb_session = || {
        let (ctrl, requests) = mpsc::channel(10);
        let (video, _rx) = mpsc::channel(2);
        let sender = PeerSender::new(ctrl, video, "usb".into(), true);
        let mut s = PeerSession::new(ServerConfig::default(), sender, VrTrackingHub::new());
        s.cfg.app_version_name = Some("10.6.7".into());
        s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
        s.remote_switch_channel = Some(1);
        s.app_connected = true;
        s.cfg.audio_keep_pc_output = true;
        s.cfg.audio_keep_pc_mic = true;
        s.active_audio_streams.push(Default::default());
        s.displays.push(DisplayInfo {
            display_id: "2".into(),
            display_name: "eDP-1".into(),
            connected: true,
            display_type: DisplayType::KDisplayTypePhysical as i32,
            ..Default::default()
        });
        (s, requests)
    };
    let req = StartDisplayStreamingRequest {
        request_id: "usb-2".into(),
        streaming_params: vec![DisplayStreamingParam {
            display_id: "2".into(),
            frame_rate: 60,
            bitrate_kbps: 9216,
            resolution: Some(Resolution { width: 1728., height: 1080., scale: 1.0 }),
            ..Default::default()
        }],
    };
    let kind = event_types::START_DISPLAY_STREAMING_REQ;

    let (mut s, _requests) = make_usb_session();
    s.handle_pico_connect_event(make_event_message(kind, &req), None, 1).await.unwrap();
    let mut ack = desktop_ack(&s);
    ack.content_type = 0;
    ack.result = None;
    deliver_ack(&mut s, &ack).await;
    assert!(s.pending_desktop.is_none());
    assert!(s.active_desktop.contains_key("2"));
    assert!(s.desktop_demands.contains_key("2"));
    s.stop_desktop_streaming();

    // A negative result must still be rejected even when correlated over USB.
    let (mut s, _requests) = make_usb_session();
    s.handle_pico_connect_event(make_event_message(kind, &req), None, 1).await.unwrap();
    let mut rejected = desktop_ack(&s);
    rejected.content_type = 0;
    rejected.result = err_result(-1, "rejected");
    deliver_ack(&mut s, &rejected).await;
    assert!(s.pending_desktop.is_none());
    assert!(!s.active_desktop.contains_key("2"));
}

#[tokio::test]
async fn desktop_burst_unknown_negative_cancel_and_late_ack_never_launch() {
    for cancel in [false, true] {
        let (mut s, _client, _rx) = loopback_stereo().await;
        start_burst(&mut s).await;
        let ack = compact_reply(&s, 90);
        let mut stale = ack.clone();
        stale.request_id = b"unknown".to_vec();
        deliver_ack(&mut s, &stale).await;
        let mut stale = ack.clone();
        stale.session_param.as_mut().unwrap().video_streams[0].stream_id = b"stale".to_vec();
        deliver_ack(&mut s, &stale).await;
        assert_eq!(s.pending_desktop.as_ref().unwrap().queued.len(), 2);
        if cancel {
            s.stop_desktop_streaming();
        } else {
            let mut rejected = ack.clone();
            rejected.result = err_result(-1, "no");
            deliver_ack(&mut s, &rejected).await;
        }
        let mut late = ack;
        late.session_param.as_mut().unwrap().event_streams.push(EventStream {
            stream_id: vec![1], connection_config: Some(ConnectionConfig { channel: 90, ..Default::default() }),
        });
        deliver_ack(&mut s, &late).await;
        assert_eq!(s.remote_event_channel, None);
        assert!(s.pending_desktop.is_none() && s.active_desktop.is_empty() && s.desktop_demands.is_empty());
    }
}

#[tokio::test]
async fn reconcile_keeps_pending_desktop_when_no_output_removed() {
    let (mut session, _client, _rx) = loopback_stereo().await;
    session.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
    session.remote_switch_channel = Some(1);
    session.app_connected = true;
    session.cfg.audio_keep_pc_output = true;
    session.cfg.audio_keep_pc_mic = true;
    session.displays = vec![
        DisplayInfo {
            display_id: "1".into(),
            display_name: "eDP-1".into(),
            connected: true,
            display_type: DisplayType::KDisplayTypePhysical as i32,
            ..Default::default()
        },
        DisplayInfo {
            display_id: "1002".into(),
            display_name: "Virtual-1".into(),
            connected: true,
            origin_x: 4609.0,
            refresh_rate_khz: 60_000,
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            ..Default::default()
        },
    ];
    let param = |id: &str| DisplayStreamingParam {
        display_id: id.into(),
        frame_rate: 60,
        bitrate_kbps: 20_000,
        resolution: Some(Resolution {
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
        }),
        ..Default::default()
    };

    // Start physical "1" first so it is active.
    session.start_desktop_streaming(&[param("1")]).await.unwrap();
    let ack1 = desktop_ack(&session);
    deliver_ack(&mut session, &ack1).await;
    assert!(session.active_desktop.contains_key("1"));

    // Start newly added virtual "1002" so pending_desktop is in flight.
    session.start_desktop_streaming(&[param("1002")]).await.unwrap();
    assert!(session.pending_desktop.is_some());

    // Reconcile with "1" and "1002" still connected (updated origin/refresh) plus unrelated "5".
    let updated = vec![
        session.displays[0].clone(),
        DisplayInfo {
            display_id: "1002".into(),
            display_name: "Virtual-1".into(),
            connected: true,
            origin_x: 2907.0,
            refresh_rate_khz: 59_963,
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            ..Default::default()
        },
        DisplayInfo {
            display_id: "5".into(),
            display_name: "Virtual-2".into(),
            connected: true,
            display_type: DisplayType::KDisplayTypePhysical as i32,
            ..Default::default()
        },
    ];
    session.reconcile_desktop_outputs(&updated);
    assert!(session.pending_desktop.is_some());

    // Delivering the ACK now succeeds and activates "1002".
    let ack2 = desktop_ack(&session);
    deliver_ack(&mut session, &ack2).await;
    assert!(session.active_desktop.contains_key("1002"));

    // Removing "1002" while a new pending_desktop for "1002" is in flight cancels it.
    session.start_desktop_streaming(&[param("1002")]).await.unwrap();
    assert!(session.pending_desktop.is_some());
    let without_virtual = vec![session.displays[0].clone()];
    session.reconcile_desktop_outputs(&without_virtual);
    assert!(session.pending_desktop.is_none());
    session.stop_desktop_video_only(None);
}

#[tokio::test]
async fn target_fps_after_mode_change_upgrades_and_honors_cap() {
    let (mut session, _client, _rx) = loopback_stereo().await;
    session.displays.push(DisplayInfo {
        display_id: "1002".into(),
        display_name: "Virtual-1".into(),
        connected: true,
        refresh_rate_khz: 90_000,
        display_type: DisplayType::KDisplayTypePicoVirtual as i32,
        ..Default::default()
    });
    session.cfg.desktop_fps = 0;
    assert_eq!(session.target_fps_after_mode_change("1002", 60), 90);

    session.cfg.desktop_fps = 75;
    assert_eq!(session.target_fps_after_mode_change("1002", 60), 75);
}
