use super::*;

#[test]
fn ui_idle_poll_reduces_only_disconnected_quiet_status_rate() {
    let mut s = Gui::new(true);
    assert_eq!(poll_interval_ms(&s), 100);
    s.demo = false;
    assert_eq!(poll_interval_ms(&s), 500);
    s.settings_dirty_since = Some(0.0);
    assert_eq!(poll_interval_ms(&s), 100);
    s.settings_dirty_since = None;
    s.core.service_busy = true;
    assert_eq!(poll_interval_ms(&s), 100);
    s.core.service_busy = false;
    s.toast("warning", false);
    assert_eq!(poll_interval_ms(&s), 100);
    s.toast = None;
    demo::fill(&mut s);
    assert!(s.st.connected_peer.is_some());
    s.page = Page::Overview;
    s.vr.left_controller_pose.active = true;
    assert_eq!(poll_interval_ms(&s), 33);
    s.page = Page::Desktop;
    assert_eq!(poll_interval_ms(&s), 100);
}

#[test]
fn gui_tick_skips_redundant_redraw_when_state_revision_unchanged() {
    let mut s = Gui::new(false);
    assert!(s.tick(1.0));
    assert!(!s.tick(1.5));
    if let Ok(mut g) = s.core.status.write() {
        g.running = true;
        g.mark_changed();
    }
    assert!(s.tick(2.0));
    assert!(s.st.running);
    assert!(!s.tick(2.5));
    s.toast("hello", true);
    assert!(s.tick(2.5 + crate::state::TOAST_SECS + 0.1));
    assert!(s.toast.is_none());
}

#[test]
fn gui_tick_gates_captured_vr_snapshots_and_tray_hidden_polling() {
    use std::sync::atomic::Ordering;
    let mut s = Gui::new(false);
    // Keep Settings clean so the test never triggers autosave or disk writes.
    s.saved_settings = Some(settings::Settings::capture(&s));
    // Initial sync on Overview.
    assert!(s.tick(1.0));
    assert_eq!(s.vr.refresh_rate, 90.0);

    // Switch to Tuning: neither steamvr_frames_captured nor hub.snapshot() should trigger updates,
    // even when RuntimeState itself changes (`st_changed = true`).
    s.set_page(Page::Tuning);
    s.core.hub.steamvr_frames_captured.store(42, Ordering::Relaxed);
    s.core.hub.set_refresh_rate(120.0);
    assert!(!s.tick(2.0));
    assert_eq!(s.captured, 0);
    assert_eq!(s.vr.refresh_rate, 90.0);
    if let Ok(mut g) = s.core.status.write() {
        g.running = true;
        g.mark_changed();
    }
    assert!(s.tick(2.1));
    assert!(s.st.running);
    assert_eq!(s.vr.refresh_rate, 90.0);

    // Entering SteamVr immediately syncs captured; rapid ticks within 0.5 s are throttled.
    s.set_page(Page::SteamVr);
    assert_eq!(s.captured, 42);
    s.last_steamvr_poll = s.now;
    s.core.hub.steamvr_frames_captured.store(99, Ordering::Relaxed);
    assert!(!s.tick(2.3));
    assert_eq!(s.captured, 42);
    assert!(s.tick(2.7));
    assert_eq!(s.captured, 99);

    // Entering Overview syncs hub snapshot immediately.
    s.set_page(Page::Overview);
    assert_eq!(s.vr.refresh_rate, 120.0);

    // Hidden in tray: slow >= 1000 ms poll cadence and tick skips RuntimeState cloning.
    s.window_visible = false;
    assert!(poll_interval_ms(&s) >= 1000);
    if let Ok(mut g) = s.core.status.write() {
        g.running = false;
        g.mark_changed();
    }
    assert!(!s.tick(4.0));
    assert!(s.st.running);

    // Becoming visible again resumes polling and syncs RuntimeState.
    s.window_visible = true;
    assert!(s.tick(5.0));
    assert!(!s.st.running);
}

#[test]
fn overview_reports_the_active_encoder_not_an_installed_gpu_sensor() {
    use pico_connect_linux::{
        desktop::nvidia_budget::GpuSample,
        media::{encoder::EncoderBackend, gpu::DesktopEncoderDevice},
        runtime::DesktopEncoderStatus,
    };
    let mut rt = scene("overview");
    rt.state.st.connected_peers.values_mut().for_each(|p| p.vr_streaming = false);
    rt.state.st.host_gpu_telemetry = Some(GpuSample {
        sampled_at: std::time::Instant::now(), name: "Unrelated NVIDIA adapter".into(),
        gpu_percent: Some(10), memory_controller_percent: None, encoder_percent: Some(0),
        temperature_c: None, power_mw: None, vram_percent: None, desktop_budget_percent: 100,
    });
    rt.state.st.host_desktop_encoders = vec![DesktopEncoderStatus {
        output: "eDP-1".into(),
        device: DesktopEncoderDevice {
            backend: EncoderBackend::Qsv, pci_id: None, label: Some("Intel · renderD128".into()),
        },
    }];
    settle(&mut rt);
    let elements = rt.elements();
    assert!(elements.iter().any(|e| e.text.as_deref() == Some("Intel · renderD128 · Intel QSV")));
    assert!(!elements.iter().any(|e| e.text.as_deref() == Some("Unrelated NVIDIA adapter")));
}

#[test]
fn overview_shows_nvml_sensor_for_nvidia_vulkan_video() {
    use pico_connect_linux::{
        desktop::nvidia_budget::GpuSample,
        media::{encoder::EncoderBackend, gpu::DesktopEncoderDevice},
        runtime::DesktopEncoderStatus,
    };
    let mut rt = scene("overview");
    rt.state.st.connected_peers.values_mut().for_each(|p| p.vr_streaming = false);
    rt.state.st.host_gpu_telemetry = Some(GpuSample {
        sampled_at: std::time::Instant::now(),
        name: "NVIDIA GeForce RTX 4070 Laptop GPU".into(),
        gpu_percent: Some(42),
        memory_controller_percent: Some(12),
        encoder_percent: Some(67),
        temperature_c: Some(65),
        power_mw: Some(45_000),
        vram_percent: Some(25),
        desktop_budget_percent: 100,
    });
    rt.state.st.host_desktop_encoders = vec![DesktopEncoderStatus {
        output: "DP-1".into(),
        device: DesktopEncoderDevice {
            backend: EncoderBackend::Vulkan,
            pci_id: None,
            label: Some("NVIDIA GeForce RTX 4070 Laptop GPU".into()),
        },
    }];
    settle(&mut rt);
    let elements = rt.elements();
    assert!(elements.iter().any(|e| e.text.as_deref() == Some("NVIDIA GeForce RTX 4070 Laptop GPU · Vulkan Video")));
    assert!(elements.iter().any(|e| e.text.as_deref() == Some("NVIDIA GeForce RTX 4070 Laptop GPU")));
    assert!(elements.iter().any(|e| e.text.as_deref() == Some("67%")));
}

#[test]
fn overview_tracks_each_hand_independently_and_reverts_to_fixed_view() {
    let mut rt = scene("overview");
    settle(&mut rt);
    rt.click("jump-overview-tracking");
    settle(&mut rt);
    for side in ["left", "right"] {
        let card = element(&rt, &format!("live-controller-{side}")).rect;
        let model = element(&rt, &format!("live-model-{side}")).rect;
        assert!(model[0] >= card[0] && model[0] + model[2] <= card[0] + card[2]);
        assert!(model[1] >= 0. && model[1] + model[3] <= 600.);
    }
    rt.state.vr.left_controller_pose.active = false;
    settle(&mut rt);
    assert!(rt.find("live-model-left").is_none());
    assert!(rt.find("fixed-model-left").is_some());
    assert!(rt.find("live-model-right").is_some());
    rt.state.vr.right_controller_pose.orientation = [f32::NAN; 4];
    settle(&mut rt);
    assert!(rt.find("live-model-right").is_none());
    assert!(rt.find("fixed-model-right").is_some());
    rt.state.vr.right_controller_pose.orientation = [0., 0., 0., 2.];
    settle(&mut rt);
    assert!(rt.find("live-model-right").is_some());
    rt.state.st.connected_peer = None;
    settle(&mut rt);
    assert!(rt.find("live-model-right").is_none());
    assert!(rt.find("fixed-model-right").is_some());
}

#[test]
fn pending_changes_ignore_live_settings_and_survive_autosave_but_not_revert() {
    let mut rt = scene("stream");
    let s = &mut rt.state;
    s.cfg.cursor_policy = Some(pico_connect_linux::desktop::input::CursorPolicy::Always);
    s.cfg.auto_bitrate = !s.cfg.auto_bitrate;
    s.cfg.desktop_touch = !s.cfg.desktop_touch;
    s.cfg.desktop_input_tuning.get_or_insert_with(Default::default).stick_flick_limits_ms = [300, 400];
    s.cfg.back_button_key = Some(42);
    assert!(s.pending_groups().is_empty());
    let port = s.bind_port;
    s.bind_port = 0;
    s.cfg.bit_depth_10 = !s.cfg.bit_depth_10;
    s.saved_settings = Some(settings::Settings::capture(s));
    assert_eq!(s.pending_groups(), ["Host & network", "Encoding & packets"]);
    s.bind_port = port;
    s.cfg.bit_depth_10 = !s.cfg.bit_depth_10;
    assert!(s.pending_groups().is_empty());
}

#[test]
fn coexisting_services_render_as_two_endpoints() {
    let mut rt = scene("overview");
    let mut peer = rt.state.st.discovered_peers[0].clone();
    peer.addr.set_port(42929);
    peer.method = "mdns";
    rt.state.st.wifi_links.insert(peer.addr);
    rt.state.st.add_discovered_peer(peer);
    settle(&mut rt);
    assert!(rt.find("peer-192.168.1.42:54321").is_some());
    assert!(rt.find("peer-192.168.1.42:42929").is_some());
}

#[test]
fn overview_adapts_hero_and_telemetry_for_wired_lan() {
    use pico_connect_linux::{
        proto::ps_rpc::pico_connect::{DesktopStreamingHmdEvent, UpdateStreamingStatisticsEvent},
        runtime::HostTcpLinkTelemetry,
        transport::lan::LanLinkInfo,
    };
    let mut rt = scene("overview");
    rt.state.lang = crate::state::Lang::En;
    let peer = rt.state.st.connected_peer.as_mut().unwrap();
    peer.is_usb = false;
    peer.lan_link = Some(LanLinkInfo {
        interface: "enp0s20f0u3".into(),
        local_addr: "192.168.1.195:36346".parse().unwrap(),
        speed_mbps: Some(2500),
        duplex: Some("full".into()),
    });
    let now = std::time::Instant::now();
    rt.state.st.host_tcp_link = Some(HostTcpLinkTelemetry {
        sampled_at: now,
        rtt_us: 280,
        unsent_bytes: 0,
        retrans: 0,
    });
    rt.state.st.link_telemetry = Some((
        now,
        DesktopStreamingHmdEvent {
            wireless_channel: "149".into(),
            wireless_rssi: "-55 dBm".into(),
            usb_type: "USB 3.0".into(),
            ..Default::default()
        },
    ));
    rt.state.st.host_stream_telemetry = Some((
        now,
        UpdateStreamingStatisticsEvent {
            use_wire_network_flag: true,
            power_cable_plug_flag: true,
            ..Default::default()
        },
    ));
    settle(&mut rt);
    let elements = rt.elements();
    let texts: Vec<&str> = elements
        .iter()
        .filter_map(|e| e.text.as_deref())
        .collect();
    assert!(texts.contains(&"Ethernet"), "{texts:?}");
    assert!(!texts.contains(&"Wi-Fi"), "{texts:?}");
    assert!(texts.contains(&"Wired Ethernet (LAN)"), "{texts:?}");
    assert!(texts.contains(&"enp0s20f0u3"), "{texts:?}");
    assert!(texts.contains(&"2.5 Gbps · Full duplex"), "{texts:?}");
    assert!(texts.contains(&"0.28 ms"), "{texts:?}");
    assert!(texts.contains(&"0.0 KiB"), "{texts:?}");
    assert!(texts.contains(&"Wired"), "{texts:?}");
    assert!(!texts.contains(&"Wi-Fi channel"), "{texts:?}");
    assert!(!texts.contains(&"Wi-Fi signal"), "{texts:?}");
    assert!(!texts.contains(&"USB type"), "{texts:?}");
    assert!(!texts.contains(&"USB speed"), "{texts:?}");
}

#[test]
fn overview_hides_wifi_rows_for_usb_peer() {
    use pico_connect_linux::proto::ps_rpc::pico_connect::DesktopStreamingHmdEvent;
    let mut rt = scene("overview");
    rt.state.lang = crate::state::Lang::En;
    let peer = rt.state.st.connected_peer.as_mut().unwrap();
    peer.is_usb = true;
    peer.lan_link = None;
    rt.state.st.link_telemetry = Some((
        std::time::Instant::now(),
        DesktopStreamingHmdEvent {
            wireless_channel: "149".into(),
            usb_type: "USB 3.2".into(),
            usb_speed: "5 Gbps".into(),
            ..Default::default()
        },
    ));
    settle(&mut rt);
    let elements = rt.elements();
    let texts: Vec<&str> = elements
        .iter()
        .filter_map(|e| e.text.as_deref())
        .collect();
    assert!(texts.contains(&"USB"), "{texts:?}");
    assert!(texts.contains(&"USB type"), "{texts:?}");
    assert!(texts.contains(&"USB 3.2"), "{texts:?}");
    assert!(texts.contains(&"5 Gbps"), "{texts:?}");
    assert!(!texts.contains(&"Wi-Fi channel"), "{texts:?}");
}

#[test]
fn service_actions_and_profile_replacement_require_explicit_confirmation() {
    let mut rt = scene("stream");
    settle(&mut rt);
    let before = settings::Settings::capture(&rt.state);
    rt.click("load-profile");
    settle(&mut rt);
    assert!(element(&rt, "confirm-cancel").focused);
    press(&mut rt, rune::Key::Enter);
    assert!(rt.state.confirm.is_none());
    assert!(settings::Settings::capture(&rt.state) == before);
    rt.click("service");
    settle(&mut rt);
    assert!(rt.state.running());
    press(&mut rt, rune::Key::Escape);
    assert!(rt.state.confirm.is_none());
    assert!(rt.state.st.connected_peer.is_some());
    rt.click("load-profile");
    settle(&mut rt);
    rt.click("confirm-action");
    settle(&mut rt);
    assert!(!rt.state.pending_groups().is_empty());
    rt.click("restart");
    settle(&mut rt);
    assert!(rt.find("pending-groups").is_some());
    assert!(rt.state.st.connected_peer.is_some());
    rt.click("confirm-action");
    settle(&mut rt);
    assert!(rt.state.running() && rt.state.core.handle.is_none());
    assert!(rt.state.st.connected_peer.is_none());
    assert!(rt.state.pending_groups().is_empty());
}

#[test]
fn restart_cancel_button_prevents_a_delayed_service_start() {
    let mut rt = scene("stream");
    rt.state.core.service_busy = true;
    settle(&mut rt);
    rt.click("restart");
    settle(&mut rt);
    rt.click("confirm-action");
    settle(&mut rt);
    assert!(rt.find("restart").is_none() && rt.find("service").is_none());
    assert!(!rt.state.running());
    rt.click("cancel-start");
    rt.state.core.service_busy = false;
    rt.state.tick(1.0);
    settle(&mut rt);
    assert!(rt.find("service").is_some() && !rt.state.running());
    assert!(rt.state.pending_start.is_none());
}

#[test]
fn offline_requests_explain_what_is_missing_and_do_not_claim_success() {
    let mut rt = scene("waiting");
    settle(&mut rt);
    rt.click("nav-Stream");
    settle(&mut rt);
    rt.click("push-picture");
    settle(&mut rt);
    let toast = rt.state.toast.as_ref().unwrap();
    assert!(!toast.ok && toast.msg.contains("headset"));
    rt.click("dismiss-toast");
    assert!(rt.state.toast.is_none());
    rt.state.stop_service();
    rt.state.test_haptic(false);
    let toast = rt.state.toast.as_ref().unwrap();
    assert!(!toast.ok && toast.msg.contains("service"));
}

#[test]
fn log_filter_freezes_a_snapshot_and_copies_only_matches() {
    let mut rt = scene("logs");
    let clipboard = rune::clipboard::memory();
    rt.use_clipboard(&clipboard);
    settle(&mut rt);
    rt.update(|s, tx| {
        assert!(on_key(
            s,
            &KeyEvent {
                key: rune::Key::Command('f'),
                mods: Default::default()
            },
            tx
        ));
    });
    settle(&mut rt);
    press(&mut rt, rune::Key::Text("vR".into()));
    assert_eq!(element(&rt, "log-count").text.as_deref(), Some("2 / 7"));
    rt.click("log-pause");
    std::sync::Arc::make_mut(&mut rt.state.st.logs).push_back("VR: subsequent line".to_owned());
    settle(&mut rt);
    rt.click("log-copy");
    settle(&mut rt);
    let contents = clipboard.text().unwrap();
    assert_eq!(contents.lines().count(), 2);
    assert!(contents.lines().all(|l| l.contains("VR")));
    assert!(rt.state.toast.as_ref().is_some_and(|t| t.ok));
    rt.click("log-pause");
    settle(&mut rt);
    assert_eq!(element(&rt, "log-count").text.as_deref(), Some("3 / 8"));
    clipboard.fail_writes(Some("test failure"));
    rt.click("log-copy");
    settle(&mut rt);
    assert!(rt.state.toast.as_ref().is_some_and(|t| !t.ok));
    rt.click("log-filter");
    press(&mut rt, rune::Key::Text("no-such-message".into()));
    assert!(rt.find("log-empty").is_some());
}
