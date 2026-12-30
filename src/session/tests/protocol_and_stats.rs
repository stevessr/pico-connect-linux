use super::*;

#[cfg(test)]
mod headset_version_tests {
    use super::*;

    #[test]
    fn automatic_version_is_per_peer_and_explicit_version_wins() {
        let mut cfg = ServerConfig::default();
        assert_eq!(cfg.app_info(Some("PICO 4 Ultra")).app_version_name, "10.6.6");
        assert_eq!(cfg.app_info(Some("PICO 4")).app_version_name, DEFAULT_APP_VERSION);
        assert_eq!(cfg.app_info(None).app_version_name, DEFAULT_APP_VERSION);
        assert_eq!(cfg.media_package(Some("PICO 4 Ultra")).kind, PackageType::KDynamic);
        assert_eq!(cfg.media_package(None).kind, PackageType::KDynamicExtension);
        cfg.package_type = PackageType::KRaw;
        assert_eq!(cfg.media_package(Some("PICO 4 Ultra")).kind, PackageType::KRaw);
        cfg.app_version_name = Some(DEFAULT_APP_VERSION.to_owned());
        assert_eq!(cfg.app_info(Some("PICO 4 Ultra")).app_version_name, DEFAULT_APP_VERSION);
        assert!(cfg.protocol_profile(Some("PICO 4 Ultra")).modern());
        assert!(cfg.uses_fixed_aadt(Some("PICO 4 Ultra"))); // hardware independent of version
        cfg.package_type = PackageType::KDynamicExtension;
        cfg.app_version_name = Some("10.6.7".into());
        assert_eq!(cfg.media_package(Some("PICO Space Pro")).kind, PackageType::KDynamic);
        assert!(cfg.media_package(Some("PICO Space Pro")).legacy_dynamic);
        assert!(!cfg.protocol_profile(Some("PICO Space Pro")).modern());
        assert_eq!(cfg.protocol_profile(Some("PICO Space Pro")), ProtocolProfile::Sdk1067);
        assert!(cfg.protocol_profile(Some("PICO Space Pro")).sdk_dynamic_extension());
        assert!(!ProtocolProfile::from_version("10.6.6").sdk_dynamic_extension());
    }

    #[test]
    fn sdk_1067_extension_is_explicit_and_never_enabled_for_1066() {
        let mut cfg = ServerConfig::default();
        cfg.app_version_name = Some("10.6.7".into());
        assert_eq!(cfg.headset_package_type(None), PackageType::KDynamic);
        cfg.experimental_1067_dynamic_extension = true;
        assert!(cfg.uses_experimental_1067_extension(None));
        let format = cfg.media_package(None);
        assert_eq!(format.kind, PackageType::KDynamicExtension);
        assert!(format.legacy_dynamic); // still applies all 10.x media capability restrictions
        cfg.package_type = PackageType::KRaw;
        assert!(!cfg.uses_experimental_1067_extension(None));
        assert_eq!(cfg.media_package(None).kind, PackageType::KRaw);
        cfg.package_type = PackageType::KDynamic;
        assert_eq!(cfg.media_package(None).kind, PackageType::KDynamic);
        cfg.package_type = PackageType::KDynamicExtension;
        cfg.app_version_name = Some("10.6.6".into());
        assert_eq!(cfg.media_package(None).kind, PackageType::KDynamic);
        cfg.app_version_name = Some("10.6.7.1".into());
        assert!(cfg.uses_experimental_1067_extension(None));
        cfg.app_version_name = Some(DEFAULT_APP_VERSION.into());
        assert!(!cfg.uses_experimental_1067_extension(None));
        assert_eq!(cfg.media_package(None).kind, PackageType::KDynamicExtension);
    }

}

#[test]
fn render_size_device_name_cache_only_changes_on_normalized_identity() {
    let mut cached = None;
    for raw in [None, Some(" PICO 4 Ultra\t"), Some("pico 4 ultra"), Some("A9210"), Some("A9210 "), Some("ßA"), Some("ßa"), None] {
        let previous = cached.clone();
        let expected = raw.map(|s| s.trim().to_ascii_lowercase());
        assert_eq!(update_render_size_device_name(&mut cached, raw), expected != previous);
        assert_eq!(cached, expected);
    }
}

#[test]
fn sdk_1067_video_codec_config_omits_modern_wire_tags() {
    let codec = VideoCodecConfig {
        video_codec_type: VideoCodecType::KH265 as i32,
        width: 1920,
        height: 1080,
        bitrate_kbps: 30_000,
        fps: 90,
        slice_enabled: false,
        gop: 90,
        bit_depth: VideoBitDepth::K10Bit as i32,
    };
    let expected = VideoCodecConfig {
        gop: 0, bit_depth: 0, ..codec.clone()
    }.encode_to_vec();
    for version in ["10.6.6", "10.6.7", "10.6.7.1"] {
        let legacy = ProtocolProfile::from_version(version).wire_video_codec_config(codec.clone());
        assert_eq!(legacy.encode_to_vec(), expected);
        assert_eq!(legacy.gop, 0);
        assert_eq!(legacy.bit_depth, 0);
    }
    let modern = ProtocolProfile::Modern20.wire_video_codec_config(codec.clone());
    assert_eq!(modern, codec);
    assert_ne!(modern.encode_to_vec(), expected);
    assert_eq!(codec.gop, 90);
}

#[test]
fn legacy_profile_gates_wire_features_without_erasing_saved_settings() {
    let mut cfg = ServerConfig::default();
    cfg.app_version_name = Some("10.6.7".into());
    cfg.dpvr_mode = true;
    cfg.bit_depth_10 = true;
    cfg.pch_enabled = true;
    cfg.pch_edge_capture = true;
    cfg.stream_live_gaze = true;
    cfg.gamma = 1.2;
    cfg.color_mode = "vivid".into();
    // Clipboard sharing is opt-in; explicitly enable it to test legacy gating.
    assert!(!cfg.desktop_clipboard);
    cfg.desktop_clipboard = true;
    let json: serde_json::Value = serde_json::from_str(&cfg.connection_config_json_for(true, Some("swan"))).unwrap();
    assert_eq!(json["game"]["dpMode"], 0);
    assert_eq!(json["game"]["bitDepth"], 8);
    assert_eq!(json["game"]["bright"], 1);
    assert_eq!(json["game"]["saturation"], 1.0);
    assert_eq!(json["game"]["contrast"], 1);
    assert_eq!(json["game"]["gamma"], 1.0);
    assert_eq!(json["game"]["colorMode"], "default");
    assert_eq!(json["connect"]["autoKmReverseControl"], false);
    assert_eq!(json["desktop"]["clipboard"], false);
    assert!(cfg.dpvr_mode && cfg.bit_depth_10 && cfg.pch_enabled && cfg.stream_live_gaze && cfg.desktop_clipboard);
    assert_eq!(cfg.gamma, 1.2);
    assert_eq!(cfg.color_mode, "vivid");
    let mut runtime = cfg.clone();
    runtime.restrict_protocol_features(Some("swan"));
    assert!(!runtime.desktop_clipboard && !runtime.dpvr_mode && !runtime.bit_depth_10 && !runtime.pch_enabled && !runtime.pch_edge_capture && !runtime.stream_live_gaze);
    cfg.app_version_name = Some(DEFAULT_APP_VERSION.into());
    let json: serde_json::Value = serde_json::from_str(&cfg.connection_config_json_for(true, Some("swan"))).unwrap();
    assert_eq!(json["connect"]["autoKmReverseControl"], true);
    assert_eq!(json["desktop"]["clipboard"], true);
    assert_ne!(json["game"]["dpMode"], 0);
    assert_eq!(json["game"]["gamma"], 1.0);
    assert_eq!(json["game"]["saturation"], 1.2);
    assert_eq!(json["game"]["colorMode"], "default");
    cfg.dpvr_mode = false;
    let json: serde_json::Value = serde_json::from_str(&cfg.connection_config_json_for(true, Some("swan"))).unwrap();
    assert!((json["game"]["gamma"].as_f64().unwrap() - 0.9 * (1.2_f32 as f64)).abs() < 1e-6);
    assert_eq!(json["game"]["saturation"], 1.2);
    assert_eq!(json["game"]["colorMode"], "vivid");
}

#[test]
fn full_config_push_carries_the_live_clipboard_switch() {
    let (tx, rx) = watch::channel(false);
    let (ctrl, _) = mpsc::channel(1);
    let (video, _) = mpsc::channel(1);
    let sender = PeerSender::new(ctrl, video, "test".into(), false);
    let mut s = PeerSession::new(ServerConfig::default(), sender, VrTrackingHub::new())
        .with_clipboard(rx);
    s.hmd_device_info = Some(DeviceInfo {
        device_name: "swan".into(),
        ..Default::default()
    });
    let json = r#"{"game":{"bright":2,"saturation":1.2,"contrast":1.5,"gamma":0.9,"colorMode":"vivid"},"desktop":{"sharpenRate":0.5,"clipboard":true}}"#;
    for enabled in [false, true] {
        tx.send_replace(enabled);
        let v: serde_json::Value =
            serde_json::from_str(&s.sanitize_config_json(json.into())).unwrap();
        assert_eq!(v["desktop"]["clipboard"], enabled);
        assert_eq!(v["desktop"]["sharpenRate"], 0.5);
        assert_eq!(v["game"]["gamma"], 0.9);
        assert_eq!(v["game"]["colorMode"], "vivid");
    }
    s.cfg.app_version_name = Some("10.6.6".into());
    let v: serde_json::Value =
        serde_json::from_str(&s.sanitize_config_json(json.into())).unwrap();
    assert_eq!(v["desktop"]["clipboard"], false);
    assert_eq!(v["game"]["bright"], 1);
    assert_eq!(v["game"]["saturation"], 1.0);
    assert_eq!(v["game"]["contrast"], 1);
    assert_eq!(v["game"]["gamma"], 1.0);
    assert_eq!(v["game"]["colorMode"], "default");
}

#[test]
fn headset_capability_mappings_match_hardware() {
    assert!(!device_supports_eye_tracking(Some("PICO 4 Ultra")));
    assert!(!device_supports_eye_tracking(Some(" A9210 ")));
    assert!(!device_supports_eye_tracking(Some("p4u")));
    assert!(!device_supports_eye_tracking(Some("PICO 4")));
    assert!(!device_supports_eye_tracking(Some("A8110")));
    assert!(!device_supports_eye_tracking(Some("PICO Neo 3")));
    assert!(!device_supports_eye_tracking(Some("PICO Neo 3 Link")));
    assert!(!device_supports_eye_tracking(Some("A7H10")));
    assert!(device_supports_eye_tracking(Some("PICO 4 Pro")));
    assert!(device_supports_eye_tracking(Some("PICO 4 Enterprise")));
    assert!(device_supports_eye_tracking(Some("PICO Neo 3 Pro Eye")));
    assert!(device_supports_eye_tracking(Some("PICO Space Pro")));
    assert!(device_supports_eye_tracking(None));
    assert!(!device_supports_face_tracking(Some("PICO 4 Ultra")));
    assert!(!device_supports_face_tracking(Some("PICO Neo 3 Pro Eye")));
    assert!(device_supports_face_tracking(Some("PICO 4 Enterprise")));
    assert!(device_supports_face_tracking(None));

    assert!(!device_supports_av1(Some("PICO Neo 3")));
    assert!(!device_supports_av1(Some("PICO 4")));
    assert!(!device_supports_av1(Some("PICO 4 Pro")));
    assert!(!device_supports_av1(Some("PICO 4 Enterprise")));
    assert!(device_supports_av1(Some("PICO 4 Ultra")));
    assert!(device_supports_av1(Some("A9210")));
    assert!(device_supports_av1(Some("PICO Space Pro")));
    assert!(device_supports_av1(None));

    let mut cfg = ServerConfig::default();
    cfg.codec = VideoCodecType::KAv1;
    assert_eq!(cfg.effective_codec_for(Some("PICO 4 Pro")), VideoCodecType::KH265);
    assert_eq!(cfg.effective_codec_for(Some("PICO 4 Ultra")), VideoCodecType::KAv1);
}

#[cfg(test)]
#[test]
fn display_membership_and_connection_changes_are_distinct() {
    let d = |id: &str, connected| DisplayInfo { display_id: id.into(), connected, ..Default::default() };
    let old = vec![d("2", true), d("1003", true), d("4", true)];
    let new = vec![d("1004", true), d("2", true), d("4", false)];
    let (removed, added, changed) = display_change_sets(&old, &new);
    assert_eq!(removed.iter().map(|d| d.display_id.as_str()).collect::<Vec<_>>(), vec!["1003"]);
    assert_eq!(added.iter().map(|d| d.display_id.as_str()).collect::<Vec<_>>(), vec!["1004"]);
    assert_eq!(changed.iter().map(|d| (d.display_id.as_str(), d.connected)).collect::<Vec<_>>(), vec![("4", false)]);
    let (removed, added, changed) = display_change_sets(&new, &new);
    assert!(removed.is_empty() && added.is_empty() && changed.is_empty());
}

#[cfg(test)]
#[test]
fn sdk_1067_statistics_use_negotiated_coded_size_and_codec() {
    let mut report = crate::proto::ps_rpc::pico_connect::VideoStreamStatisticData {
        frame_rate: 83, bitrate_kbps: 29100, ..Default::default()
    };
    apply_stream_codec_statistics(&mut report, None);
    assert_eq!((report.width, report.height, report.video_codec_type), (0, 0, 0));
    apply_stream_codec_statistics(&mut report, Some(&VideoCodecConfig {
        width: 1216, height: 1920, video_codec_type: VideoCodecType::KH265 as i32, fps: 90,
        ..Default::default()
    }));
    assert_eq!((report.width, report.height), (1216, 1920));
    assert_eq!(report.video_codec_type, VideoCodecType::KH265 as i32);
    assert_eq!((report.frame_rate, report.bitrate_kbps), (83, 29100));
    assert_eq!(report.total_delay, 0);
}

#[cfg(test)]
#[test]
fn uevent_power_supply_filter_matches_subsystem_tokens() {
    assert!(uevent_is_power_supply(
        b"change@/devices/platform/AC/power_supply/AC\0ACTION=change\0SUBSYSTEM=power_supply\0POWER_SUPPLY_ONLINE=1\0"
    ));
    assert!(!uevent_is_power_supply(
        b"add@/devices/pci0000:00/usb1\0ACTION=add\0SUBSYSTEM=usb\0"
    ));
    assert!(!uevent_is_power_supply(
        b"change@/foo\0SUBSYSTEM=power_supply_extra\0"
    ));
}

#[cfg(test)]
#[test]
fn measured_video_rate_is_delta_not_configured_target() {
    assert_eq!(sampled_video_rate(100,1000,190,15_001_000,1.0),(90,120000));
    assert_eq!(sampled_video_rate(100,1000,100,1000,1.0),(0,0));
    assert_eq!(sampled_video_rate(100,1000,1,1,1.0),(0,0));
}

#[cfg(test)]
#[test]
fn ac_power_classification_distinguishes_mains_battery_and_peripherals() {
    let e = |kind: &str, scope: &str, online: Option<bool>| PowerSupplyEntry {
        kind: kind.into(),
        scope: scope.into(),
        online,
    };
    // Desktop PC with no system battery (only a wireless mouse battery)
    assert!(classify_ac_power(&[e("Battery", "Device", Some(true))]));
    assert!(classify_ac_power(&[]));
    // Laptop on AC power
    assert!(classify_ac_power(&[
        e("Mains", "", Some(true)),
        e("Battery", "System", None),
        e("Battery", "Device", Some(true)),
    ]));
    // Laptop on battery power
    assert!(!classify_ac_power(&[
        e("Mains", "", Some(false)),
        e("Battery", "System", None),
        e("Battery", "Device", Some(true)),
    ]));
}

#[cfg(test)]
#[tokio::test]
async fn publishes_measured_vr_stats_on_remote_control_channel() {
    let (ctrl, mut rx) = mpsc::channel(1);
    let (video, _video_rx) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "test".into(), false);
    let mut session = PeerSession::new(ServerConfig::default(), tx.clone(), VrTrackingHub::new());
    session.cfg.app_version_name = Some("10.6.6".into());
    session.app_connected = true;
    session.remote_switch_channel = Some(7);
    session.active_vr = Some(ActiveStreamGroup {
        stop_tx: watch::channel(false).0,
        channels: vec![3],
        desktop_encoder: None,
    });
    let id = b"left_eye".to_vec();
    session.vr_video_stream_ids.push(id.clone());
    session
        .video_tx_channels
        .insert(id.clone(), (Arc::new(AtomicU8::new(3)), mpsc::channel(1).0));
    session.video_sample = Some((
        Instant::now() - Duration::from_secs(1),
        HashMap::from([(id, (3, 0, 0))]),
    ));
    assert!(tx.try_send_video(3, Bytes::from(vec![0; 1000])));
    assert!(!tx.try_send_video(3, Bytes::from(vec![0; 1000])));
    session.publish_stream_statistics().unwrap();
    let packet = rx.try_recv().unwrap();
    assert_eq!(packet.channel, 7);
    let event = crate::proto::ps_rpc::EventMessage::decode(packet.payload).unwrap();
    assert_eq!(
        event.event_type,
        event_types::UPDATE_STREAMING_STATISTICS.as_bytes()
    );
    let stats = UpdateStreamingStatisticsEvent::decode(event.contents.as_slice()).unwrap();
    let stream = &stats.video_stream_stats[0];
    assert_eq!(stream.description, b"VR eye 1");
    assert_eq!((stream.frame_rate, stream.bitrate_kbps), (1, 8));
}

/// Fields of official PICO Connect 20.6.7.8, without per-stream data.
#[cfg(test)]
#[tokio::test]
async fn modern_headsets_get_the_official_fields_while_vr_streams() {
    let (ctrl, mut rx) = mpsc::channel(1);
    let (video, _video_rx) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "test".into(), true);
    let mut session = PeerSession::new(ServerConfig::default(), tx, VrTrackingHub::new());
    session.cfg.auto_bitrate = true;
    session.cfg.asw_enabled = true;
    session.app_connected = true;
    session.remote_switch_channel = Some(7);
    session.publish_stream_statistics().unwrap();
    assert!(rx.try_recv().is_err(), "nothing without a VR stream");

    session.active_vr = Some(ActiveStreamGroup {
        stop_tx: watch::channel(false).0,
        channels: vec![],
        desktop_encoder: None,
    });
    session.publish_stream_statistics().unwrap();
    let packet = rx.try_recv().unwrap();
    let event = crate::proto::ps_rpc::EventMessage::decode(packet.payload).unwrap();
    let stats = UpdateStreamingStatisticsEvent::decode(event.contents.as_slice()).unwrap();
    assert!(stats.timestamp_ms > 0 && stats.use_wire_network_flag);
    assert!(stats.video_stream_stats.is_empty());
    assert!(!stats.auto_bitrate && !stats.enable_interpolated_frame);
}

#[cfg(test)]
#[test]
fn usb_protocol_tracks_handshake_model_and_respects_overrides() {
    let (ctrl, _) = mpsc::channel(1);
    let (video, _) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "usb".into(), true);
    let mut s = PeerSession::new(ServerConfig::default(), tx, VrTrackingHub::new())
        .with_rpc_first_dial(true);
    assert!(!s.uses_legacy_protocol());
    for (name, expected_legacy) in [
        ("A9210", true),
        ("PICO 4 Ultra", true),
        ("swan", false),
        ("unknown", false),
    ] {
        s.hmd_device_info = Some(DeviceInfo {
            device_name: name.into(),
            ..Default::default()
        });
        s.cfg.app_version_name = None;
        assert_eq!(s.uses_legacy_protocol(), expected_legacy, "{name}");
        assert_eq!(
            s.cfg.media_package(Some(name)).legacy_dynamic,
            expected_legacy,
            "{name}"
        );
        s.cfg.app_version_name = Some(DEFAULT_APP_VERSION.into());
        assert!(!s.uses_legacy_protocol(), "{name} override modern");
        s.cfg.app_version_name = Some("10.6.6".into());
        assert!(s.uses_legacy_protocol(), "{name} override 10.6.6");
    }
}

#[cfg(test)]
#[test]
fn protocol_mode_and_service_version_adapt_consistently() {
    use crate::headset::ProtocolMode;
    let mut cfg = ServerConfig::default();
    cfg.protocol = ProtocolMode::Connect10;
    cfg.dpvr_mode = true;
    cfg.bit_depth_10 = true;
    cfg.desktop_clipboard = true;
    cfg.pch_enabled = true;
    cfg.gamma = 1.2;
    cfg.color_mode = "vivid".into();
    assert_eq!(cfg.reported_app_version(Some("unknown")), "10.6.7");
    assert_eq!(cfg.protocol_profile(Some("unknown")), ProtocolProfile::Sdk1067);
    assert_eq!(cfg.headset_package_type(Some("unknown")), PackageType::KDynamic);
    let json: serde_json::Value = serde_json::from_str(&cfg.default_config_json_for(Some("unknown"))).unwrap();
    assert_eq!(json["game"]["dpMode"], 0);
    assert_eq!(json["game"]["bitDepth"], 8);
    assert_eq!(json["game"]["gamma"], 1.0);
    assert_eq!(json["game"]["saturation"], 1.0);
    assert_eq!(json["game"]["colorMode"], "default");
    assert_eq!(json["desktop"]["clipboard"], false);
    assert_eq!(json["connect"]["autoKmReverseControl"], false);

    cfg.protocol = ProtocolMode::Modern;
    assert_eq!(cfg.reported_app_version(Some("PICO 4 Ultra")), DEFAULT_APP_VERSION);
    assert_eq!(cfg.reported_app_version_for_service(Some("PICO 4 Ultra"), Some("2.2.4.4")), DEFAULT_APP_VERSION);
    assert_eq!(cfg.reported_app_version_for_service(Some("swan"), Some("2.5.7.5")), "20.7.5.1");

    // Auto mode adapts PICO 4 on 10.6.6 (service_version 2.2.4.4) and 20.7.5 headsets (2.5.7.5).
    cfg.protocol = ProtocolMode::Auto;
    assert_eq!(cfg.reported_app_version_for_service(Some("PICO 4"), Some("2.2.4.4")), "10.6.6");
    assert_eq!(cfg.reported_app_version_for_service(Some("swan"), Some("2.5.7.5")), "20.7.5.1");
    assert_eq!(cfg.reported_app_version_for_service(Some("PICO 4 Ultra"), None), "10.6.6");
    // Model-pinned PICO 4 Ultra stays on 10.6.6 under Auto even if a peer reports 2.5.6.7.
    assert_eq!(cfg.reported_app_version_for_service(Some("PICO 4 Ultra"), Some("2.5.6.7")), "10.6.6");

    let (ctrl, _) = mpsc::channel(1);
    let (video, _) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "test".into(), false);
    let mut s = PeerSession::new(cfg, tx, VrTrackingHub::new());
    s.hmd_device_info = Some(DeviceInfo { device_name: "PICO 4".into(), ..Default::default() });
    s.hmd_service_version = Some("2.2.4.4".into());
    s.sync_controller_model();
    assert_eq!(s.session_app_version(), "10.6.6");
    assert!(s.uses_legacy_protocol());
    assert!(s.hmd_uses_fixed_aadt_only());
    assert!(!s.cfg.dpvr_mode && !s.cfg.bit_depth_10 && !s.cfg.desktop_clipboard && !s.cfg.pch_enabled);
    assert_eq!(s.session_wire_cfg().headset_package_type(s.peer_name()), PackageType::KDynamic);
    assert!(s.session_wire_cfg().media_package(s.peer_name()).legacy_dynamic);
    let wire_codec = s.session_protocol_profile().wire_video_codec_config(VideoCodecConfig {
        video_codec_type: VideoCodecType::KH265 as i32,
        gop: 90,
        bit_depth: VideoBitDepth::K10Bit as i32,
        ..Default::default()
    });
    assert_eq!((wire_codec.gop, wire_codec.bit_depth), (0, 0));
    let conn_json: serde_json::Value = serde_json::from_str(
        &s.session_wire_cfg().connection_config_json_for(false, s.peer_name()),
    ).unwrap();
    assert_eq!(conn_json["game"]["gamma"], 1.0);
    assert_eq!(conn_json["game"]["colorMode"], "default");
    assert_eq!(conn_json["desktop"]["clipboard"], false);
    assert!(s.cfg.app_version_name.is_none());

    // Compact desktop ACK works for legacy 10.6.7 as well as 10.6.6, not Modern20.
    s.cfg.app_version_name = Some("10.6.7".into());
    s.hmd_service_version = None;
    let plan = PendingDesktop {
        queued: Default::default(),
        request_id: b"req-1".to_vec(),
        proposal: SessionParam { session_id: b"sess-1".to_vec(), ..Default::default() },
        deadline: tokio::time::Instant::now() + Duration::from_secs(5),
        demands: Default::default(),
        rates: Default::default(),
        streams: Vec::new(),
        videos: vec![PendingDesktopStream {
            display_id: "1".into(),
            stream_id: b"vid-1".to_vec(),
            vch: 2,
            tx_ch: Arc::new(AtomicU8::new(2)),
            kf_tx: mpsc::channel(1).0,
            enc_cfg: VideoEncoderConfig::default(),
            pad_right: 0,
            input_pad: 0,
            kf_rx: mpsc::channel(1).1,
        }],
        audio: None,
        event_ch: None,
        changes: Vec::new(),
    };
    let ack = SetStreamingSessionParamResponse {
        session_param: Some(SessionParam {
            video_streams: vec![VideoStream { stream_id: b"vid-1".to_vec(), ..Default::default() }],
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(plan.compact_ack(&s, &ack));
    s.cfg.app_version_name = Some(DEFAULT_APP_VERSION.into());
    assert!(!plan.compact_ack(&s, &ack));
}

#[cfg(test)]
#[test]
fn modern_desktop_ack_accepts_correlated_omitted_result() {
    let (ctrl, _) = mpsc::channel(1);
    let (video, _) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "test".into(), false);
    let mut s = PeerSession::new(ServerConfig::default(), tx, VrTrackingHub::new());
    s.cfg.app_version_name = Some(DEFAULT_APP_VERSION.into());
    let plan = PendingDesktop {
        queued: Default::default(),
        request_id: b"req-modern-1".to_vec(),
        proposal: SessionParam {
            session_id: b"sess-modern-1".to_vec(),
            video_streams: vec![VideoStream { stream_id: b"vid-1".to_vec(), ..Default::default() }],
            ..Default::default()
        },
        deadline: tokio::time::Instant::now() + Duration::from_secs(5),
        demands: Default::default(),
        rates: Default::default(),
        streams: Vec::new(),
        videos: vec![PendingDesktopStream {
            display_id: "3".into(),
            stream_id: b"vid-1".to_vec(),
            vch: 2,
            tx_ch: Arc::new(AtomicU8::new(0)),
            kf_tx: mpsc::channel(1).0,
            enc_cfg: VideoEncoderConfig::default(),
            pad_right: 0,
            input_pad: 0,
            kf_rx: mpsc::channel(1).1,
        }],
        audio: None,
        event_ch: None,
        changes: Vec::new(),
    };
    let ok_ack = SetStreamingSessionParamResponse {
        request_id: b"req-modern-1".to_vec(),
        content_type: StreamingContentType::KStreamingContentDesktop as i32,
        result: None,
        session_param: Some(SessionParam {
            session_id: b"sess-modern-1".to_vec(),
            description: b"desktop".to_vec(),
            video_streams: vec![VideoStream {
                stream_id: b"vid-1".to_vec(),
                connection_config: Some(ConnectionConfig {
                    direction: Direction::KReceive as i32,
                    channel: 5,
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let channels = plan.channels(&s, &ok_ack, false).expect("correlated omitted result should pass");
    assert_eq!(channels.get(&b"vid-1".to_vec()), Some(&5));

    let mut neg_ack = ok_ack.clone();
    neg_ack.result = Some(crate::proto::ps_rpc::Result {
        result_code: -1,
        ..Default::default()
    });
    assert!(plan.channels(&s, &neg_ack, false).is_err());

    let mut bad_req = ok_ack;
    bad_req.request_id = b"wrong-req".to_vec();
    assert!(plan.channels(&s, &bad_req, false).is_err());
}

#[cfg(test)]
#[test]
fn protocol_profile_for_service_matches_reported_version_and_channel_table() {
    use crate::headset::ProtocolMode;

    let modes = [ProtocolMode::Auto, ProtocolMode::Modern, ProtocolMode::Connect10];
    let overrides: [Option<&str>; 4] = [None, Some("10.6.6"), Some("10.6.7"), Some("20.7.5.1")];
    let peers: [Option<&str>; 5] = [None, Some("swan"), Some("PICO 4 Ultra"), Some("A9210"), Some("PICO 4")];
    let services: [Option<&str>; 6] = [
        None,
        Some("2.2.4.4"),
        Some("2.5.6.7"),
        Some("2.5.7.5"),
        Some("2.5.9.1"),
        Some("invalid"),
    ];

    for protocol in modes {
        for app_ver in overrides {
            let mut cfg = ServerConfig::default();
            cfg.protocol = protocol;
            cfg.app_version_name = app_ver.map(str::to_owned);
            for peer in peers {
                for svc in services {
                    let expected = ProtocolProfile::from_version(
                        &cfg.reported_app_version_for_service(peer, svc),
                    );
                    assert_eq!(
                        cfg.protocol_profile_for_service(peer, svc),
                        expected,
                        "mismatch for protocol={protocol:?} override={app_ver:?} peer={peer:?} svc={svc:?}"
                    );
                }
            }
        }
    }

    // Direct mutations of hmd_device_info / hmd_service_version reflect immediately without stale caching.
    let (ctrl, _) = mpsc::channel(1);
    let (video, _) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "test".into(), false);
    let mut s = PeerSession::new(ServerConfig::default(), tx, VrTrackingHub::new());
    assert!(!s.uses_legacy_protocol());
    s.hmd_service_version = Some("2.2.4.4".into());
    assert!(s.uses_legacy_protocol());
    s.hmd_service_version = Some("2.5.6.7".into());
    assert!(!s.uses_legacy_protocol());
    s.hmd_device_info = Some(DeviceInfo { device_name: "PICO 4 Ultra".into(), ..Default::default() });
    assert!(s.uses_legacy_protocol());

    // Flat 256-entry ChannelRoleTable behaves identically for insert/replace/get/remove/len.
    let mut table = ChannelRoleTable::new();
    assert_eq!(table.len(), 0);
    assert!(!table.contains_key(&7));
    assert!(table.insert(7, ChannelRole::AudioSpeaker).is_none());
    assert_eq!(table.len(), 1);
    assert!(table.contains_key(&7));
    assert!(matches!(table.get(&7), Some(ChannelRole::AudioSpeaker)));
    assert!(table.insert(7, ChannelRole::VrEventStream).is_some());
    assert_eq!(table.len(), 1);
    assert!(matches!(table.get(&7), Some(ChannelRole::VrEventStream)));
    assert!(table.remove(&7).is_some());
    assert_eq!(table.len(), 0);
    assert!(table.remove(&7).is_none());
    assert!(table.get(&7).is_none());
}
