use super::*;

#[test]
fn desktop_budget_display_override_follows_connector_and_round_trips() {
    let mut rt = scene("stream");
    settle(&mut rt);
    rt.click("nav-Stream-Desktop");
    settle(&mut rt);
    rt.click("jump-stream-desktop-budget");
    settle(&mut rt);
    rt.click("desktop-budget-follow");
    settle(&mut rt);
    assert!(rt.state.cfg.desktop_budget.follow_vr);
    assert!(rt.find("desktop-budget-cap").is_none());
    rt.click("override-output:DP-2");
    settle(&mut rt);
    let [x, y, w, h] = rt.presented("target-output:DP-2").unwrap().0;
    rt.pointer_down(x + w * 0.3, y + h / 2.);
    rt.pointer_move(x + w * 0.5, y + h / 2.);
    rt.pointer_up(x + w * 0.5, y + h / 2.);
    settle(&mut rt);
    let selected = rt.state.cfg.desktop_budget.clone();
    assert_ne!(selected.targets["output:DP-2"], rt.state.cfg.desktop_bitrate_kbps);
    assert_eq!(selected.targets.len(), 1);
    let saved = serde_json::to_vec(&settings::Settings::capture(&rt.state)).unwrap();
    rt.state.displays_edit.reverse();
    settle(&mut rt);
    rt.click("override-output:DP-2");
    settle(&mut rt);
    assert!(rt.state.cfg.desktop_budget.targets.is_empty());
    serde_json::from_slice::<settings::Settings>(&saved).unwrap().apply(&mut rt.state);
    assert_eq!(rt.state.cfg.desktop_budget, selected);
    assert!(rt.state.pending_groups().contains(&"Desktop streaming"));
}

#[test]
fn streaming_sidebar_expands_and_finder_switches_tabs() {
    use rune::Key;
    let mut rt = scene("stream");
    settle(&mut rt);
    assert!(rt.find("stream-tabs").is_none());
    assert!(rt.find("nav-Stream-Shared").is_some());
    rt.click("nav-Overview");
    settle(&mut rt);
    assert!(rt.find("nav-Stream-Vr").is_none());
    rt.click("nav-Stream");
    settle(&mut rt);
    assert!(rt.find("stream-vr").is_some());
    assert!(rt.find("stream-desktop").is_none());
    assert!(rt.find("stream-encoding").is_none());

    for (index, section) in [(1, "stream-desktop"), (2, "stream-host"), (0, "stream-vr")] {
        let tab = pages::stream::StreamTab::ALL[index];
        rt.click(&format!("nav-Stream-{tab:?}"));
        settle(&mut rt);
        assert!(rt.find(section).is_some(), "{section}");
        let parent = rt.presented(&format!("nav-Stream-{tab:?}")).unwrap().0;
        let directory = rt.presented("index-Stream").unwrap().0;
        let next = ["nav-Stream-Desktop", "nav-Stream-Shared", "nav-DpVr"][index];
        let sibling = rt.presented(next).unwrap().0;
        assert!(directory[1] >= parent[1] + parent[3] - 0.5);
        assert!(directory[1] + directory[3] <= sibling[1] + 0.5);
        assert!(rt.find(&format!("jump-{section}")).is_some());
        assert_eq!(rt.find("stream-picture").is_some(), index == 0);
        assert_eq!(rt.find("stream-desktop-picture").is_some(), index == 1);
        assert_eq!(rt.find("stream-audio").is_some(), index == 2);
    }

    for (query, section) in [
        ("desktop sharpening", "stream-desktop-picture"),
        ("nvenc", "stream-encoding"),
        ("adaptive bitrate", "stream-picture"),
    ] {
        rt.click("find-settings");
        settle(&mut rt);
        press(&mut rt, Key::Text(query.into()));
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.last_jump, Some(section));
        assert!(rt.find(section).is_some());
    }
}

#[test]
fn bitrate_readout_edits_in_place_and_preserves_slider_and_limits() {
    use rune::Key;
    for (tab, key, initial, limit) in [
        ("Desktop", "desk-br", 100_000, 1_000_000),
        ("Vr", "p4u-wifi-cap", 135_000, 335_000),
    ] {
        let mut rt = scene("stream");
        rt.state.cfg.app_version_name = Some("10.6.7".to_owned());
        rt.state.cfg.vr_bitrate_kbps = 335_000;
        rt.state.cfg.desktop_bitrate_kbps = 100_000;
        rt.state.cfg.p4u_tcp_max_bitrate_kbps = 135_000;
        let current = |s: &Gui| if tab == "Vr" { s.cfg.p4u_tcp_max_bitrate_kbps } else { s.cfg.desktop_bitrate_kbps };
        let value = format!("{key}-value");
        let number = format!("{key}-number");
        settle(&mut rt);
        rt.click(&format!("nav-Stream-{tab}"));
        settle(&mut rt);
        rt.click(&format!("jump-stream-{}", tab.to_lowercase()));
        settle(&mut rt);
        assert_eq!(current(&rt.state), initial);
        assert!(rt.find(&number).is_none());
        assert_eq!(rt.elements().iter().filter(|e| e.text.as_deref() == Some(&format!("{} Mbps", initial / 1000))).count(), 1);
        let slot = element(&rt, &value).rect;
        rt.click(&value);
        settle(&mut rt);
        assert!(rt.find(&value).is_none());
        assert_eq!(element(&rt, &number).rect[2], slot[2]);
        assert!(rt.elements().iter().any(|e| e.focused && e.role == "spinbutton"));
        press(&mut rt, Key::Text("123.456".into()));
        press(&mut rt, Key::Enter);
        assert_eq!(current(&rt.state), 123_456);
        assert!(rt.find(&number).is_none());

        assert!(element(&rt, &value).focused);
        press(&mut rt, Key::Enter);
        assert!(rt.find(&number).is_some());
        press(&mut rt, Key::Text("70".into()));
        press(&mut rt, Key::Escape);
        assert_eq!(current(&rt.state), 123_456);
        assert!(rt.find(&number).is_none());

        rt.click(&value);
        settle(&mut rt);
        press(&mut rt, Key::Text("1100".into()));
        rt.update(|_, tx| tx.blur());
        settle(&mut rt);
        assert_eq!(current(&rt.state), limit);
        assert!(rt.find(&number).is_none());

        let [x, y, w, h] = element(&rt, key).rect;
        rt.pointer_down(x + w / 2., y + h / 2.);
        rt.pointer_move(x + w / 3., y + h / 2.);
        rt.pointer_up(x + w / 3., y + h / 2.);
        settle(&mut rt);
        let dragged = current(&rt.state);
        assert!(dragged > 20_000 && dragged < limit);
        assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some(&format!("{} Mbps", dragged / 1000))));
    }
}

#[test]
fn wifi_bitrate_at_stereo_floor_has_one_non_drifting_value() {
    let mut rt = scene("stream");
    rt.state.cfg.app_version_name = Some("10.6.7".into());
    rt.state.cfg.vr_bitrate_kbps = 20_000;
    rt.state.clamp_bitrate();
    settle(&mut rt);
    rt.click("jump-stream-vr");
    settle(&mut rt);
    assert!(rt.find("p4u-wifi-cap").is_none());
    rt.click("p4u-wifi-cap-value");
    settle(&mut rt);
    press(&mut rt, rune::Key::Text("55".into()));
    press(&mut rt, rune::Key::Enter);
    assert_eq!(rt.state.cfg.p4u_tcp_max_bitrate_kbps, 20_000);
    assert!(rt.find("p4u-wifi-cap-number").is_none());
    assert!(rt.find("p4u-wifi-cap-value").is_some());
}

#[test]
fn audio_device_manager_shows_contextual_controls() {
    use pico_connect_linux::media::audio::DeviceStatus;
    let mut rt = scene("stream");
    rt.state.stream_tab = pages::stream::StreamTab::Shared;
    for (speaker, mic, label) in [(false, false, "Not installed"), (true, false, "Speaker only"), (true, true, "Installed")] {
        rt.state.audio_status = Some(DeviceStatus { speaker, mic, automatic: true, busy: false });
        settle(&mut rt);
        rt.click("jump-stream-audio");
        settle(&mut rt);
        assert!(rt.find("audio-install").is_some() && rt.find("audio-uninstall").is_some());
        assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some(label)), "{label}");
        assert!(rt.find("audio-auto").is_some());
    }
}

#[test]
fn stereo_dropdown_accepts_nonpreset_and_changes_limit() {
    let mut rt = scene("stream");
    rt.state.cfg.vr_bitrate_kbps = 335_000;
    settle(&mut rt);
    rt.click("jump-stream-vr");
    settle(&mut rt);
    let rect = rt.elements().into_iter()
        .find(|e| e.label.as_deref().is_some_and(|hint| hint.contains("1200 Mbps is experimental")))
        .expect("stereo limit help marker").rect;
    rt.pointer_move(rect[0] + 6.0, rect[1] + 6.0);
    for _ in 0..20 { rt.frame(1.0 / 60.0); }
    assert!(rt.help_tooltip().is_some_and(|(text, _)| text.contains("1200 Mbps")));
    rt.click("vr-bitrate-trigger");
    settle(&mut rt);
    assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some("335 Mbps")));
    assert_eq!(rt.state.cfg.vr_bitrate_kbps, 335_000);
    assert!(rt.find("vr-bitrate-option-335").is_none());
    rt.click("vr-bitrate-option-500");
    assert_eq!(rt.state.cfg.vr_bitrate_kbps, 500_000);
}

#[test]
fn stereo_dropdown_opens_tens_to_the_right_without_committing_the_base() {
    let mut rt = scene("stream");
    rt.state.cfg.vr_bitrate_kbps = 1_100_000;
    rt.state.cfg.p4u_tcp_max_bitrate_kbps = 1_050_000;
    settle(&mut rt);
    rt.click("jump-stream-vr");
    settle(&mut rt);
    rt.click("vr-bitrate-trigger");
    settle(&mut rt);
    assert!(rt.find("vr-bitrate-variant-trigger").is_none());
    assert!(rt.find("vr-bitrate-option-970").is_none());
    let [x, y, w, h] = element(&rt, "vr-bitrate-option-900").rect;
    rt.pointer_move(x + w * 0.5, y + h * 0.5);
    for _ in 0..20 { rt.frame(1.0 / 60.0); }
    settle(&mut rt);
    let child = element(&rt, "vr-bitrate-option-970").rect;
    assert!(child[0] >= x + w - 1.0, "base {x} + {w}, child {child:?}");
    assert_eq!(rt.state.cfg.vr_bitrate_kbps, 1_100_000);
    assert_eq!(rt.state.cfg.p4u_tcp_max_bitrate_kbps, 1_050_000);
    rt.pointer_move(child[0] + 12.0, child[1] + child[3] * 0.5);
    for _ in 0..20 { rt.frame(1.0 / 60.0); }
    assert_eq!(rt.state.cfg.p4u_tcp_max_bitrate_kbps, 1_050_000);
    rt.click("vr-bitrate-option-970");
    settle(&mut rt);
    assert_eq!(rt.state.cfg.vr_bitrate_kbps, 970_000);
    assert_eq!(rt.state.cfg.p4u_tcp_max_bitrate_kbps, 970_000);
    assert!(rt.state.open.is_none());
    assert!(rt.find("vr-bitrate-variant-trigger").is_none());
}

#[test]
fn stereo_dropdown_keyboard_can_commit_base_or_step() {
    let mut rt = scene("stream");
    rt.state.lang = Lang::Zh;
    settle(&mut rt);
    rt.click("jump-stream-vr");
    settle(&mut rt);
    for target in [1_000_000, 1_010_000] {
        let old = rt.state.cfg.vr_bitrate_kbps;
        rt.click("vr-bitrate-trigger");
        settle(&mut rt);
        rt.update(|_, tx| tx.focus("vr-bitrate-option-1000", true));
        settle(&mut rt);
        press(&mut rt, rune::Key::Right);
        assert!(rt.find("vr-bitrate-option-1090").is_some());
        assert!(rt.find("vr-bitrate-option-990").is_none());
        assert_eq!(rt.state.cfg.vr_bitrate_kbps, old);
        press(&mut rt, rune::Key::Left);
        assert!(rt.find("vr-bitrate-option-1090").is_none());
        press(&mut rt, rune::Key::Right);
        press(&mut rt, rune::Key::Home);
        assert!(element(&rt, "vr-bitrate-base-1000").focused);
        if target == 1_010_000 {
            press(&mut rt, rune::Key::Down);
        }
        press(&mut rt, rune::Key::Enter);
        assert_eq!(rt.state.cfg.vr_bitrate_kbps, target);
        assert!(rt.state.open.is_none());
    }
}
