use super::*;

#[test]
fn selecting_10_6_hides_dpvr_and_leaves_its_settings_intact() {
    use pico_connect_linux::session::DEFAULT_APP_VERSION;

    let mut rt = scene("dpvr");
    settle(&mut rt);
    for version in ["10.6.6", "10.6.7"] {
        assert!(rt.find("nav-DpVr").is_some());
        rt.click("jump-dp-panel");
        settle(&mut rt);
        rt.click("global-protocol-version-trigger");
        settle(&mut rt);
        rt.click(&format!("global-protocol-version-option-{version}"));
        settle(&mut rt);
        assert_eq!(rt.state.cfg.app_version_name.as_deref(), Some(version));
        assert!(rt.find("nav-DpVr").is_none());
        assert_eq!(rt.state.page, Page::Stream);
        assert!(rt.state.last_jump.is_none());
        assert!(rt.state.cfg.dpvr_mode);

        rt.click("global-protocol-version-trigger");
        settle(&mut rt);
        rt.click(&format!(
            "global-protocol-version-option-{DEFAULT_APP_VERSION}"
        ));
        settle(&mut rt);
        assert!(rt.find("nav-DpVr").is_some());
        rt.click("nav-DpVr");
        settle(&mut rt);
        assert_eq!(rt.state.page, Page::DpVr);
    }
}

#[test]
fn auto_detected_10_6_hides_dpvr_from_navigation_and_search() {
    use rune::Key;
    let mut rt = scene("dpvr");
    settle(&mut rt);
    rt.click("find-settings");
    settle(&mut rt);
    press(&mut rt, Key::Text("DP-VR".into()));
    assert!(rt.find("find-result-0").is_some());
    rt.update(|s, _| {
        s.st.connected_peer.as_mut().unwrap().hmd_name = "PICO 4 Ultra".into();
        s.tick(1.0);
    });
    settle(&mut rt);
    assert_eq!(rt.state.page, Page::Stream);
    assert!(rt.find("nav-DpVr").is_none());
    assert!(rt.find("find-empty").is_some());
    press(&mut rt, Key::Command('3'));
    assert!(rt.state.finder.open);
    assert_eq!(rt.state.page, Page::Stream);
}

#[test]
fn service_version_detected_10_6_hides_dpvr_in_auto_mode() {
    let mut rt = scene("dpvr");
    settle(&mut rt);
    assert!(rt.find("nav-DpVr").is_some());
    rt.update(|s, _| {
        let peer = s.st.connected_peer.as_mut().unwrap();
        peer.hmd_name = "PICO 4".into();
        peer.protocol_version = "10.6.6".into();
        s.tick(1.0);
    });
    settle(&mut rt);
    assert_eq!(rt.state.effective_protocol_version(), "10.6.6");
    assert!(!rt.state.modern_protocol());
    assert!(rt.find("nav-DpVr").is_none());
    assert_eq!(rt.state.page, Page::Stream);
}

#[test]
fn finder_accepts_typing_immediately_and_jumps_to_a_control_on_another_page() {
    use rune::Key;
    let mut rt = scene("overview");
    settle(&mut rt);
    rt.click("find-settings");
    settle(&mut rt);
    press(&mut rt, Key::Text("光标".into()));
    assert!(rt.find("find-result-0").is_some());
    assert!(rt.find("find-result-1").is_none());
    press(&mut rt, Key::Enter);
    assert_eq!(rt.state.page, Page::Desktop);
    assert_eq!(rt.state.last_jump, Some("desktop-mouse"));
    let r = rt.presented("cursor-policy").unwrap().0;
    assert!(r[1] >= 0.0 && r[1] + r[3] < 600.0, "{r:?}");
    assert!(!rt.state.finder.open);
}

#[test]
fn finder_filters_by_capability_and_supports_escape_and_arrow_keys() {
    use rune::Key;
    let mut rt = scene("p4u");
    settle(&mut rt);
    rt.click("find-settings");
    settle(&mut rt);
    press(&mut rt, Key::Text("edge crossing".into()));
    assert!(rt.find("find-empty").is_some());
    press(&mut rt, Key::Enter);
    assert!(rt.state.finder.open);
    press(&mut rt, Key::Escape);
    assert!(!rt.state.finder.open);
    assert_eq!(rt.state.page, Page::Desktop);
    rt.click("find-settings");
    settle(&mut rt);
    press(&mut rt, Key::Text("BITRATE".into()));
    // Wrap to desktop bitrate, then move back to adaptive VR bitrate.
    press(&mut rt, Key::Up);
    press(&mut rt, Key::Up);
    press(&mut rt, Key::Enter);
    assert_eq!(rt.state.page, Page::Stream);
    assert_eq!(rt.state.last_jump, Some("stream-picture"));
    let r = rt.presented("adaptive-bitrate").unwrap().0;
    assert!(r[1] >= 0.0 && r[1] + r[3] < 600.0, "{r:?}");
    rt.click("find-settings");
    settle(&mut rt);
    press(&mut rt, Key::Command('8'));
    assert_eq!(rt.state.page, Page::Logs);
    assert!(!rt.state.finder.open);
}

#[test]
fn virtual_display_section_has_its_own_jump_and_compact_controls() {
    let mut rt = scene("p4u");
    settle(&mut rt);
    rt.click("jump-desktop-virtual");
    settle(&mut rt);
    let panel = element(&rt, "desktop-virtual").rect;
    assert!((panel[1] - SECTION_INSET).abs() < 2.0, "{panel:?}");
    for key in ["virtual-preset-1920-1080", "new-virtual-display", "p4u-vdisp-max-trigger"] {
        let rect = element(&rt, key).rect;
        assert!(rect[1] >= panel[1] && rect[1] + rect[3] <= panel[1] + panel[3], "{key}");
    }
    assert!(rt.find("virtual-width").is_none());
    if pico_connect_linux::desktop::backend::primary().name() == "niri" {
        rt.click("virtual-options");
        settle(&mut rt);
        assert!(rt.find("virtual-width").is_some());
        assert!(rt.find("virtual-height").is_some());
        rt.click("virtual-options");
        settle(&mut rt);
        assert!(rt.find("virtual-width").is_none());
    }
}

#[test]
fn display_rates_are_per_output_and_keep_fractional_hertz() {
    let mut rt = scene("p4u");
    settle(&mut rt);
    for label in ["DP-2   2560×1440 · 165 Hz", "HDMI-A-1   1920×1080 · 59.94 Hz", "virtual-1   1920×1080 · 90 Hz"] {
        assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some(label)), "{label}");
    }
}

#[test]
fn compact_pages_expose_labeled_fields_and_keep_actions_inside_the_window() {
    let mut rt = scene("desktop");
    for page in Page::ALL {
        rt.state.page = page;
        settle(&mut rt);
        for e in rt
            .elements()
            .into_iter()
            .filter(|e| e.focusable && !e.exiting)
        {
            if matches!(
                e.role,
                "switch" | "combobox" | "slider" | "textbox" | "spinbutton"
            ) {
                assert!(e.label.is_some_and(|l| !l.is_empty()), "{}", e.path);
            }
            assert!(
                e.rect[0] >= 0.0 && e.rect[0] + e.rect[2] <= 900.5,
                "{}: {:?}",
                e.path,
                e.rect
            );
        }
    }
}

#[test]
fn compact_index_reaches_last_section_and_changes_with_page() {
    let mut rt = scene("tracking");
    for height in [COMPACT_HEIGHT, 730.0, 650.0, 600.0] {
        rt.set_viewport((900.0, height), 1.0);
        settle(&mut rt);
        let index = rt.presented("index-Tracking").unwrap().0;
        let link = rt.presented("jump-tracking-body").unwrap().0;
        assert!(
            link[1] + link[3] <= index[1] + index[3],
            "{height}: {index:?} {link:?}"
        );
    }
    rt.click("jump-tracking-body");
    settle(&mut rt);
    assert!(rt.presented("tracking-body").unwrap().0[1] < 600.0);
    rt.click("nav-Stream");
    settle(&mut rt);
    assert!(rt.find("jump-tracking-body").is_none());
    rt.click("jump-stream-picture");
    settle(&mut rt);
    // Picture is now the last VR section; scrolling stops at the page bottom.
    let picture = rt.presented("stream-picture").unwrap().0;
    let expected = SECTION_INSET.max(600.0 - 40.0 - picture[3]);
    assert!((picture[1] - expected).abs() < 2.0, "{picture:?}");
    rt.click("nav-Logs");
    settle(&mut rt);
    assert!(rt.find("jump-stream-picture").is_none());
    assert!(rt.find("index-Logs").is_none());
}

#[test]
fn gui_switches_newly_localized_labels_between_zh_and_en() {
    use rune::Key;
    let has = |rt: &Runtime<Gui>, needle: &str| {
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref() == Some(needle))
    };
    let has_prefix = |rt: &Runtime<Gui>, prefix: &str| {
        rt.elements()
            .iter()
            .any(|e| e.text.as_deref().is_some_and(|t| t.starts_with(prefix)))
    };

    // Overview: HMD / IPD
    let mut rt = scene("overview");
    rt.state.lang = Lang::Zh;
    settle(&mut rt);
    assert!(has(&rt, "头显"));
    assert!(has(&rt, "瞳距"));
    rt.state.lang = Lang::En;
    settle(&mut rt);
    assert!(has(&rt, "HMD"));
    assert!(has(&rt, "IPD"));

    // Protocol selector options
    rt.click("global-protocol-version-trigger");
    settle(&mut rt);
    assert!(has(&rt, "10.6.6 · Legacy"));
    assert!(has(&rt, "20.6.7.8 · Modern"));
    rt.state.lang = Lang::Zh;
    settle(&mut rt);
    assert!(has(&rt, "10.6.6 · 旧版"));
    assert!(has(&rt, "20.6.7.8 · 新版"));
    press(&mut rt, Key::Escape);

    // SteamVR log tabs
    rt.state.page = Page::SteamVr;
    rt.state.lang = Lang::Zh;
    settle(&mut rt);
    for tab in ["启动输出", "VR 服务", "合成器", "监视器", "VR 启动", "Steam 控制台"] {
        assert!(has(&rt, tab), "missing zh SteamVR tab: {tab}");
    }
    rt.state.lang = Lang::En;
    settle(&mut rt);
    for tab in ["Launcher", "VR Server", "Compositor", "Monitor", "VR Startup", "Steam Console"] {
        assert!(has(&rt, tab), "missing en SteamVR tab: {tab}");
    }

    // Streaming VR presets & Desktop capture options
    rt.state.page = Page::Stream;
    rt.state.stream_tab = pages::stream::StreamTab::Vr;
    rt.state.lang = Lang::Zh;
    settle(&mut rt);
    assert!(has(&rt, "流畅"));
    assert!(has(&rt, "DP 最高"));
    rt.state.lang = Lang::En;
    settle(&mut rt);
    assert!(has(&rt, "Smooth"));
    assert!(has(&rt, "DP Max"));

    // Tracking body card summary
    rt.state.page = Page::Tracking;
    rt.state.lang = Lang::Zh;
    settle(&mut rt);
    assert!(has_prefix(&rt, "关节 "));
    rt.state.lang = Lang::En;
    settle(&mut rt);
    assert!(has_prefix(&rt, "joints "));

    // Finder alias for restart tools
    rt.click("find-settings");
    settle(&mut rt);
    press(&mut rt, Key::Text("重启 Steam".into()));
    assert!(rt.find("find-result-0").is_some());
    press(&mut rt, Key::Escape);
    rt.click("find-settings");
    settle(&mut rt);
    press(&mut rt, Key::Text("restart steam".into()));
    assert!(rt.find("find-result-0").is_some());
}

#[test]
fn tuning_page_switches_presets_toggles_and_is_searchable() {
    use pico_connect_linux::media::encoder::{
        CrossGpuDmabufMode, CudaSchedMode, NvencQualityMode, PerformanceTuning, TcpBusyPollMode,
        VrPerfProfile,
    };
    use rune::Key;

    let mut rt = scene("tuning");
    settle(&mut rt);
    assert_eq!(rt.state.page, Page::Tuning);
    assert_eq!(rt.state.cfg.tuning, PerformanceTuning::balanced());

    rt.click("tuning-preset-perf");
    settle(&mut rt);
    assert_eq!(rt.state.cfg.tuning, PerformanceTuning::performance());
    assert_eq!(rt.state.cfg.tuning.cross_gpu_dmabuf, CrossGpuDmabufMode::Vulkan);
    assert!(rt.state.cfg.tuning.vkraw_async);
    assert_eq!(rt.state.cfg.tuning.nvenc_quality, NvencQualityMode::Speed);
    assert_eq!(rt.state.cfg.tuning.vr_perf_profile, VrPerfProfile::Latency);
    assert_eq!(rt.state.cfg.tuning.tcp_busy_poll, TcpBusyPollMode::Aggressive);
    assert!(rt.state.cfg.tuning.pin_pcores);
    assert!(rt.state.cfg.tuning.rt_priority);
    assert!(rt.state.cfg.tuning.precise_frame_wait);

    rt.click("tuning-preset-power");
    settle(&mut rt);
    assert_eq!(rt.state.cfg.tuning, PerformanceTuning::power_saving());
    assert_eq!(rt.state.cfg.tuning.cross_gpu_dmabuf, CrossGpuDmabufMode::AdaPtx);
    assert!(!rt.state.cfg.tuning.vkraw_async);
    assert_eq!(rt.state.cfg.tuning.nvenc_quality, NvencQualityMode::Speed);
    assert_eq!(rt.state.cfg.tuning.vr_perf_profile, VrPerfProfile::Balanced);
    assert_eq!(rt.state.cfg.tuning.tcp_busy_poll, TcpBusyPollMode::Off);
    assert!(!rt.state.cfg.tuning.pin_pcores);
    assert!(!rt.state.cfg.tuning.rt_priority);
    assert!(!rt.state.cfg.tuning.precise_frame_wait);

    rt.update(|_, tx| tx.scroll_center("tuning-io-streams"));
    settle(&mut rt);
    rt.click("tuning-io-streams");
    settle(&mut rt);
    assert!(!rt.state.cfg.tuning.nvenc_io_streams);
    assert_eq!(rt.state.cfg.tuning.matched_preset(), None);

    for (key, check) in [
        ("tuning-intra-refresh", (|t: &PerformanceTuning| !t.intra_refresh) as fn(&PerformanceTuning) -> bool),
        ("tuning-ext-capture", |t| !t.desktop_ext_capture),
        ("tuning-partial-damage", |t| !t.desktop_partial_damage),
        ("tuning-damage-tracking", |t| !t.desktop_damage_tracking),
        ("tuning-precise-wait", |t| t.precise_frame_wait),
        ("tuning-intel-tiled", |t| !t.intel_tiled_dmabuf),
        ("tuning-vaapi-low-power", |t| !t.vaapi_low_power),
        ("tuning-pin-pcores", |t| t.pin_pcores),
        ("tuning-rt-priority", |t| t.rt_priority),
        ("tuning-low-buffer", |t| !t.desktop_low_buffer),
    ] {
        rt.update(|_, tx| tx.scroll_center(key));
        settle(&mut rt);
        rt.click(key);
        settle(&mut rt);
        assert!(check(&rt.state.cfg.tuning), "toggle {key} did not flip expected field");
    }

    rt.update(|_, tx| tx.scroll_center("tuning-reset"));
    settle(&mut rt);
    rt.click("tuning-reset");
    settle(&mut rt);
    assert_eq!(rt.state.cfg.tuning, PerformanceTuning::balanced());
    assert_eq!(rt.state.cfg.tuning.cuda_sched, CudaSchedMode::Blocking);

    // Accessible via Command+7 inside the finder shortcut path and searchable via Command+K
    rt.state.page = Page::Overview;
    settle(&mut rt);
    rt.click("find-settings");
    settle(&mut rt);
    press(&mut rt, Key::Command('7'));
    assert_eq!(rt.state.page, Page::Tuning);
    assert!(!rt.state.finder.open);

    for query in ["Ada PTX", "SteamVR", "SO_BUSY_POLL", "P-Core", "timerfd", "GDR"] {
        rt.click("find-settings");
        settle(&mut rt);
        press(&mut rt, Key::Text(query.into()));
        assert!(rt.find("find-result-0").is_some(), "expected search result for {query:?}");
        press(&mut rt, Key::Escape);
        settle(&mut rt);
    }
}
