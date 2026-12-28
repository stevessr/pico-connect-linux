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

#[cfg(test)]
mod peer_version_tests {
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
        // Clipboard sharing is opt-in; explicitly enable it to test legacy gating.
        assert!(!cfg.desktop_clipboard);
        cfg.desktop_clipboard = true;
        let json: serde_json::Value = serde_json::from_str(&cfg.connection_config_json_for(true, Some("swan"))).unwrap();
        assert_eq!(json["game"]["dpMode"], 0);
        assert_eq!(json["game"]["bitDepth"], 8);
        assert_eq!(json["connect"]["autoKmReverseControl"], false);
        assert_eq!(json["desktop"]["clipboard"], false);
        assert!(cfg.dpvr_mode && cfg.bit_depth_10 && cfg.pch_enabled && cfg.stream_live_gaze && cfg.desktop_clipboard);
        let mut runtime = cfg.clone();
        runtime.restrict_protocol_features(Some("swan"));
        assert!(!runtime.desktop_clipboard && !runtime.dpvr_mode && !runtime.bit_depth_10 && !runtime.pch_enabled && !runtime.pch_edge_capture && !runtime.stream_live_gaze);
        cfg.app_version_name = Some(DEFAULT_APP_VERSION.into());
        let json: serde_json::Value = serde_json::from_str(&cfg.connection_config_json_for(true, Some("swan"))).unwrap();
        assert_eq!(json["connect"]["autoKmReverseControl"], true);
        assert_eq!(json["desktop"]["clipboard"], true);
        assert_ne!(json["game"]["dpMode"], 0);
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
        let json = r#"{"desktop":{"sharpenRate":0.5,"clipboard":true}}"#;
        for enabled in [false, true] {
            tx.send_replace(enabled);
            let v: serde_json::Value =
                serde_json::from_str(&s.sanitize_config_json(json.into())).unwrap();
            assert_eq!(v["desktop"]["clipboard"], enabled);
            assert_eq!(v["desktop"]["sharpenRate"], 0.5);
        }
        s.cfg.app_version_name = Some("10.6.6".into());
        let v: serde_json::Value =
            serde_json::from_str(&s.sanitize_config_json(json.into())).unwrap();
        assert_eq!(v["desktop"]["clipboard"], false);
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

#[cfg(test)]
mod refresh_cap_tests {
    use super::*;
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

    pub(super) async fn loopback_stereo() -> (PeerSession, tokio::net::TcpStream, mpsc::Receiver<TransportPacket>) {
        use tokio::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, addr) = listener.accept().await.unwrap();
        let (sender, rx) = crate::transport::tcp::spawn_tcp_transport(stream, addr);
        let hub = VrTrackingHub::new();
        let mut session = PeerSession::new(ServerConfig::default(), sender, hub.clone());
        hub.claim(session.session_id);
        hub.set_stream_encoder(2, 60_000);
        session.vr_abr = Some(VrBitrate {
            control: AdaptiveBitrate::stereo(60_000, 100_000),
            initial: 60_000,
            channels: [Arc::new(AtomicU8::new(7)), Arc::new(AtomicU8::new(8))],
            bound: [0; 2],
        });
        session.adapt_vr_bitrate();
        (session, client, rx)
    }

    fn desktop_ack(s: &PeerSession) -> SetStreamingSessionParamResponse {
        let plan = s.pending_desktop.as_ref().unwrap();
        let mut sp = plan.proposal.clone();
        for (i, stream) in sp.video_streams.iter_mut().enumerate() {
            let cc = stream.connection_config.as_mut().unwrap();
            cc.direction = Direction::KReceive as i32;
            cc.channel = s.video_tx_channels.get(&stream.stream_id)
                .map_or(20 + i as u32, |(ch, _)| ch.load(Ordering::Relaxed) as u32);
        }
        for (i, stream) in sp.audio_streams.iter_mut().enumerate() {
            if let Some(cc) = &mut stream.connection_config {
                cc.channel = 50 + i as u32;
                cc.direction = if cc.direction == Direction::KSend as i32 {
                    Direction::KReceive as i32
                } else { Direction::KSend as i32 };
            }
        }
        sp.audio_streams.retain(|a| a.connection_config.is_some());
        sp.event_streams[0].connection_config.as_mut().unwrap().channel = 60;
        SetStreamingSessionParamResponse {
            request_id: plan.request_id.clone(),
            result: ok_result(),
            session_param: Some(sp),
            content_type: StreamingContentType::KStreamingContentDesktop as i32,
        }
    }

    async fn deliver_ack(s: &mut PeerSession, ack: &SetStreamingSessionParamResponse) {
        let kind = event_types::SET_STREAMING_SESSION_PARAM_RESP;
        s.dispatch_switch_event(kind, &make_event_message(kind, ack), None, 1).await.unwrap();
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

    async fn start_burst(s: &mut PeerSession) {
        s.cfg.app_version_name = Some("10.6.6".into());
        s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
        s.cfg.encoder_backend = EncoderBackend::Software;
        s.cfg.codec = VideoCodecType::KH264;
        s.cfg.package_type = PackageType::KDynamic;
        s.remote_switch_channel = Some(1);
        s.app_connected = true;
        s.active_audio_streams.push(Default::default());
        let kind = event_types::START_DISPLAY_STREAMING_REQ;
        for (id, w, h, fps, rate) in [
            ("3", 1728., 1080., 60, 9216), ("1", 900., 1440., 30, 3200), ("2", 1728., 1080., 30, 4608),
        ] {
            if id == "1" { tokio::time::sleep(Duration::from_millis(300)).await; }
            s.displays.push(DisplayInfo {
                display_id: id.into(), display_name: format!("DP-{id}"), connected: true,
                display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
            });
            let start = StartDisplayStreamingRequest {
                request_id: id.into(),
                streaming_params: vec![DisplayStreamingParam {
                    display_id: id.into(), bitrate_kbps: rate, frame_rate: fps,
                    resolution: Some(Resolution { width: w, height: h, scale: 1.0 }),
                    ..Default::default()
                }],
            };
            s.handle_pico_connect_event(make_event_message(kind, &start), None, 1).await.unwrap();
        }
        assert_eq!(s.pending_desktop.as_ref().unwrap().queued.len(), 2);
        assert!(s.active_desktop.is_empty());
    }

    fn compact_reply(s: &PeerSession, channel: u32) -> SetStreamingSessionParamResponse {
        let mut ack = desktop_ack(s);
        ack.request_id.clear();
        ack.content_type = 0;
        ack.result = None;
        let sp = ack.session_param.as_mut().unwrap();
        sp.session_id.clear();
        sp.video_streams.retain(|v| !s.video_tx_channels.contains_key(&v.stream_id));
        assert_eq!(sp.video_streams.len(), 1);
        let cc = sp.video_streams[0].connection_config.as_mut().unwrap();
        cc.direction = 0;
        cc.channel = channel;
        sp.event_streams.clear();
        ack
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
    #[ignore = "requires ffmpeg with libx264 and local TCP loopback"]
    async fn desktop_restart_preserves_wire_sequence_with_software_capture_start_burst() {
        use crate::media::dynamic_packet::PicoDynamicHeader;
        use crate::media::encoder::annexb_is_keyframe;
        use tokio::io::AsyncReadExt;
        let (mut s, mut client, _rx) = loopback_stereo().await;
        start_burst(&mut s).await;
        for (id, channel) in [("3", 90), ("1", 91), ("2", 92)] {
            assert_eq!(s.pending_desktop.as_ref().unwrap().videos[0].display_id, id);
            let ack = compact_reply(&s, channel);
            deliver_ack(&mut s, &ack).await;
            assert!(s.active_desktop.contains_key(id));
        }
        assert!(s.pending_desktop.is_none());
        let format = s.cfg.media_package(None);
        let mut ids = Vec::new();
        let mut seen = std::collections::HashSet::new();
        tokio::time::timeout(Duration::from_secs(12), async {
            while seen.len() < 3 || ids.len() < 3 {
                let channel = client.read_u8().await.unwrap();
                let mut bytes = vec![0; client.read_u32().await.unwrap() as usize];
                client.read_exact(&mut bytes).await.unwrap();
                if channel == 1 {
                    let em = EventMessage::decode(bytes.as_slice()).unwrap();
                    if em.event_type == event_types::START_DISPLAY_STREAMING_RESP.as_bytes() {
                        let r = StartDisplayStreamingResponse::decode(em.contents.as_slice()).unwrap();
                        assert_eq!(r.result.unwrap().result_code, 0);
                        assert_eq!(r.streaming_params[0].display_id, r.request_id);
                        ids.push(r.request_id);
                    }
                } else if seen.insert(channel) {
                    assert!((90..=92).contains(&channel));
                    let (_, au) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                    assert_eq!(annexb_is_keyframe(VideoCodecType::KH264, au), Some(true));
                }
            }
        }).await.unwrap();
        assert_eq!(ids, ["3", "1", "2"]);
        s.stop_desktop_streaming();
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with libx264 and local TCP loopback"]
    async fn desktop_restart_preserves_wire_sequence_with_software_capture_1080p60_motion() {
        use crate::media::dynamic_packet::PicoDynamicHeader;
        use crate::media::encoder::CaptureSource;
        use crate::transport::tcp::DesktopEncoderObservation;
        use tokio::io::AsyncReadExt;
        let (mut session, mut client, _rx) = loopback_stereo().await;
        session.cfg.app_version_name = Some("10.6.7".into());
        session.cfg.capture_source = CaptureSource::TestPattern;
        session.cfg.encoder_backend = EncoderBackend::Software;
        session.cfg.codec = VideoCodecType::KH264;
        session.cfg.package_type = PackageType::KDynamic;
        let id = b"test-output".to_vec();
        let format = session.cfg.media_package(None);
        let original = DesktopEncoderObservation::new(format);
        session.desktop_video_streams.insert("test".into(), VideoStream {
            stream_id: id.clone(),
            connection_config: Some(ConnectionConfig { channel: 5, ..Default::default() }),
            video_codec_config: Some(VideoCodecConfig::default()),
            ..Default::default()
        });
        session.active_desktop.insert("test".into(), ActiveStreamGroup {
            stop_tx: watch::channel(false).0, channels: vec![5], desktop_encoder: Some(original),
        });
        session.video_tx_channels.insert(id.clone(), (Arc::new(AtomicU8::new(9)), mpsc::channel(1).0));
        assert_eq!(session.restart_active_desktop_stream("test", 1920, 1080, 60, 20_000), Some(true));
        let mut frames = Vec::new();
        let mut samples = Vec::new();
        let mut prev = 0;
        const COUNT: usize = 120;
        tokio::time::timeout(Duration::from_secs(20), async {
            for _ in 0..COUNT {
                assert_eq!(client.read_u8().await.unwrap(), 9);
                let mut bytes = vec![0; client.read_u32().await.unwrap() as usize];
                client.read_exact(&mut bytes).await.unwrap();
                samples.push(std::time::Instant::now());
                let (head, au) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                assert!(head.frame_index > prev);
                prev = head.frame_index;
                frames.extend_from_slice(au);
            }
        }).await.unwrap();
        session.stop_desktop_streaming();
        // FFmpeg -re may emit an initial half-second burst. Report steady
        // intervals separately; hosted runner timing is not a hardware SLA.
        let mut gaps: Vec<_> = samples[40..].windows(2).map(|t| (t[1] - t[0]).as_micros()).collect();
        gaps.sort_unstable();
        eprintln!("1080p60 TCP: received {COUNT}, span {:?}, post-warmup p50/p95/max gaps (us): {}/{}/{}",
            samples[COUNT-1]-samples[0], gaps[gaps.len()/2], gaps[gaps.len()*95/100], gaps.last().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motion.h264");
        std::fs::write(&path, frames).unwrap();
        let decode = std::process::Command::new("ffmpeg")
            .args(["-v","error","-xerror","-i"]).arg(path)
            .args(["-fps_mode","passthrough","-f","framecrc","-"]).output().unwrap();
        assert!(decode.status.success(), "{}", String::from_utf8_lossy(&decode.stderr));
        let report = String::from_utf8(decode.stdout).unwrap();
        assert!(report.contains("1920x1080"));
        assert_eq!(report.lines().filter(|l| l.starts_with("0,")).count(), COUNT);
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with libx264 and local TCP loopback"]
    async fn desktop_restart_preserves_wire_sequence_with_software_capture() {
        use crate::media::dynamic_packet::PicoDynamicHeader;
        use crate::media::encoder::{CaptureSource, annexb_is_keyframe};
        use crate::transport::tcp::DesktopEncoderObservation;
        use tokio::io::AsyncReadExt;
        let (mut session, mut client, _rx) = loopback_stereo().await;
        session.cfg.app_version_name = Some("10.6.7".into());
        session.cfg.capture_source = CaptureSource::TestPattern;
        session.cfg.encoder_backend = EncoderBackend::Software;
        session.cfg.codec = VideoCodecType::KH264;
        session.cfg.package_type = PackageType::KDynamic;
        let id = b"test-output".to_vec();
        let format = session.cfg.media_package(None);
        let original = DesktopEncoderObservation::new(format);
        session.desktop_video_streams.insert("test".into(), VideoStream {
            stream_id: id.clone(),
            connection_config: Some(ConnectionConfig { channel: 5, ..Default::default() }),
            video_codec_config: Some(VideoCodecConfig::default()),
            ..Default::default()
        });
        session.active_desktop.insert("test".into(), ActiveStreamGroup {
            stop_tx: watch::channel(false).0, channels: vec![5], desktop_encoder: Some(original),
        });
        session.video_tx_channels.insert(id.clone(), (Arc::new(AtomicU8::new(9)), mpsc::channel(1).0));
        let mut previous = 0;
        for rate in [4_000, 6_000, 5_000] {
            assert_eq!(session.restart_active_desktop_stream("test", 320, 240, 15, rate), Some(true));
            assert_eq!(session.desktop_video_streams["test"].stream_id, id);
            let read = async {
                for _ in 0..3 {
                    let channel = client.read_u8().await.unwrap();
                    assert_eq!(channel, 9);
                    let len = client.read_u32().await.unwrap() as usize;
                    let mut bytes = vec![0; len];
                    client.read_exact(&mut bytes).await.unwrap();
                    let (header, au) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                    assert!(header.frame_index > previous);
                    previous = header.frame_index;
                    if annexb_is_keyframe(VideoCodecType::KH264, au) == Some(true) {
                        return;
                    }
                }
                panic!("no fresh IDR");
            };
            tokio::time::timeout(Duration::from_secs(5), read).await.unwrap();
        }
        // Exercise the real switch entry point while libx264 continues sending
        // on the old channel. Neither a pending nor a negative ACK may stop it.
        session.remote_switch_channel = Some(1);
        session.app_connected = true;
        session.active_audio_streams.push(Default::default());
        session.displays.push(DisplayInfo {
            display_id: "test".into(), display_name: "DP-1".into(), connected: true,
            display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
        });
        session.desktop_demands.insert("test".into(), 5_000);
        session.adaptive_resolutions.insert("test".into(),
            crate::desktop::dynamic_resolution::AdaptiveResolution::new((320,240), Instant::now()));
        let req = StartDisplayStreamingRequest {
            request_id: "replace".into(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "test".into(), bitrate_kbps: 6_000, frame_rate: 15, ..Default::default()
            }],
        };
        let kind = event_types::START_DISPLAY_STREAMING_REQ;
        session.dispatch_switch_event(kind, &make_event_message(kind, &req), None, 1).await.unwrap();
        let mut reject = desktop_ack(&session);
        reject.result = err_result(-1, "rejected");
        for reject_now in [false, true] {
            if reject_now { deliver_ack(&mut session, &reject).await; }
            let read = async {
                let mut frames = 0;
                while frames < 3 {
                    let channel = client.read_u8().await.unwrap();
                    let len = client.read_u32().await.unwrap() as usize;
                    let mut bytes = vec![0; len];
                    client.read_exact(&mut bytes).await.unwrap();
                    if channel == 1 { continue; }
                    assert_eq!(channel, 9);
                    let (header, _) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                    assert!(header.frame_index > previous);
                    previous = header.frame_index;
                    frames += 1;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), read).await.unwrap();
            assert_eq!(session.desktop_video_streams["test"].stream_id, id);
        }
        session.stop_desktop_video_only(None);
    }

    #[tokio::test]
    async fn qsv_desktop_depth_tracks_protocol_without_changing_vr() {
        let (mut session, _client, _rx) = loopback_stereo().await;
        session.cfg.encoder_backend = EncoderBackend::Qsv;
        session.cfg.codec = VideoCodecType::KH265;
        session.cfg.qsv_color.p010 = true;
        session.cfg.qsv_color.full_range = true;
        for (version, ten) in [("10.6.6", false), ("10.6.7", false), ("20.6.7", true)] {
            session.cfg.app_version_name = Some(version.into());
            let enc = session.desktop_encoder_config(900, 1440, 60, 4000);
            assert_eq!(enc.bit_depth_10, ten);
            assert!(enc.qsv_color.full_range);
            assert_eq!(session.cfg.effective_bit_depth(), 8);
        }
        session.cfg.capture_source = CaptureSource::PipeWire;
        assert!(!session.desktop_qsv_10bit());
    }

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

    #[test]
    fn experimental_vr_bitrate_ceiling_is_1200_mbps() {
        let mut cfg = ServerConfig::default();
        for codec in [VideoCodecType::KH264, VideoCodecType::KH265, VideoCodecType::KAv1] {
            cfg.codec = codec;
            assert_eq!(cfg.max_vr_bitrate_kbps(), 1_200_000);
        }
        assert_eq!(cfg.p4u_tcp_max_bitrate_kbps, 120_000);
    }


    fn display(id: &str, khz: i32) -> DisplayInfo {
        DisplayInfo {
            display_id: id.into(),
            refresh_rate_khz: khz,
            ..Default::default()
        }
    }

    #[test]
    fn reported_refresh_rate_follows_the_desktop_frame_rate() {
        let out = cap_refresh_rates(
            &[display("1", 240_000), display("2", 60_000), display("3", 0)],
            90,
        );
        let rates: Vec<i32> = out.iter().map(|d| d.refresh_rate_khz).collect();
        assert_eq!(rates, [90_000, 60_000, 90_000]);
        assert_eq!(out[0].display_id, "1");

        let auto = cap_refresh_rates(
            &[
                display("1", 240_000),
                display("2", 120_006),
                display("3", 60_002),
                display("4", 0),
            ],
            0,
        );
        let auto_rates: Vec<i32> = auto.iter().map(|d| d.refresh_rate_khz).collect();
        assert_eq!(auto_rates, [240_000, 120_006, 60_002, 60_000]);
    }

    #[test]
    fn padded_input_compensation_is_default_and_independent_of_render_geometry() {
        use std::ffi::OsStr;
        assert!(desktop_coded_input(None));
        assert!(desktop_coded_input(Some(OsStr::new("1"))));
        assert!(!desktop_coded_input(Some(OsStr::new("0"))));
        let geometry = DesktopStreamGeometry::new(1200, 16, true, desktop_coded_input(None));
        assert_eq!(geometry.render_width, 1200);
        assert_eq!(geometry.coded_width, 1216);
        assert_eq!(geometry.input_pad, 16);
        assert_eq!(DesktopStreamGeometry::new(2560, 0, true, desktop_coded_input(None)).input_pad, 0);
    }

    #[test]
    fn native_portrait_geometry_keeps_all_pixels_and_black_padding() {
        for requested in [1200., 1216.] {
            assert_eq!(fit_desktop_content(requested, 1920., 1200, 1920), (1200, 1920));
        }
        assert_eq!(fit_desktop_content(600., 960., 1200, 1920), (600, 960));
        assert_eq!(fit_desktop_content(2560., 1600., 2560, 1600), (2560, 1600));
        let pad = nvenc_hevc_pad_right(1200, VideoCodecType::KH265, EncoderBackend::Nvenc);
        assert_eq!(DesktopStreamGeometry::new(1200, pad, true, false), DesktopStreamGeometry {
            coded_width: 1216, render_width: 1200, pad_right: 16, input_pad: 0,
        });
        assert_eq!(DesktopStreamGeometry::new(1200, pad, true, true).input_pad, 16);
        assert_eq!(DesktopStreamGeometry::new(1200, pad, false, false), DesktopStreamGeometry {
            coded_width: 1216, render_width: 1216, pad_right: 16, input_pad: 16,
        });
        assert_eq!(DesktopStreamGeometry::new(2560, 0, true, false), DesktopStreamGeometry {
            coded_width: 2560, render_width: 2560, pad_right: 0, input_pad: 0,
        });
    }

    #[test]
    fn nvenc_hevc_pads_non_32_aligned_portrait_width_to_32() {
        assert_eq!(
            nvenc_hevc_pad_right(1200, VideoCodecType::KH265, EncoderBackend::Nvenc),
            16
        );
        assert_eq!(
            nvenc_hevc_pad_right(1080, VideoCodecType::KH265, EncoderBackend::Nvenc),
            8
        );
        assert_eq!(
            nvenc_hevc_pad_right(1920, VideoCodecType::KH265, EncoderBackend::Nvenc),
            0
        );
        assert_eq!(
            nvenc_hevc_pad_right(1200, VideoCodecType::KH264, EncoderBackend::Nvenc),
            0
        );
        assert_eq!(
            nvenc_hevc_pad_right(1200, VideoCodecType::KH265, EncoderBackend::Vaapi),
            0
        );
    }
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
        let (mut session, _client, _rx) = refresh_cap_tests::loopback_stereo().await;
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
