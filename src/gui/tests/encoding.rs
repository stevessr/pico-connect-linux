use super::*;

#[test]
fn qsv_legacy_format_is_static_and_preserves_modern_preference() {
    let mut rt = scene("stream-qsv");
    rt.state.cfg.qsv_color.p010 = true;
    rt.state.cfg.codec = pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType::KH265;
    settle(&mut rt);
    for version in ["10.6.6", "10.6.7", "20.6.7.8"] {
        rt.click("global-protocol-version-trigger");
        settle(&mut rt);
        rt.click(&format!("global-protocol-version-option-{version}"));
        settle(&mut rt);
        assert!(rt.state.cfg.qsv_color.p010);
        let format: Vec<_> = rt.elements().into_iter()
            .filter(|e| !e.exiting && e.path.contains("/qsv-format/")).collect();
        if version.starts_with("10.") {
            assert!(format.iter().any(|e| e.text.as_deref() == Some("NV12")));
            assert!(!format.iter().any(|e| e.focusable || e.text.as_deref() == Some("P010 · 10 bit")));
        } else {
            assert!(format.iter().any(|e| e.text.as_deref() == Some("P010 · 10 bit")));
            let [x, y, w, h] = rt.presented("qsv-format").unwrap().0;
            rt.pointer_down(x + w - 135.0, y + h / 2.0);
            rt.pointer_up(x + w - 135.0, y + h / 2.0);
            settle(&mut rt);
            assert!(!rt.state.cfg.qsv_color.p010);
        }
    }
}

#[test]
fn qsv_color_follows_encoder_picker_and_not_desktop_capture() {
    use pico_connect_linux::media::encoder::EncoderBackend;
    let mut rt = scene("stream-qsv");
    settle(&mut rt);
    let mut bottom = 0.0;
    for key in ["encoder-picker-trigger", "qsv-matrix", "qsv-matrix-preview", "qsv-range", "qsv-format"] {
        let rect = rt.presented(key).unwrap().0;
        assert!(rect[1] >= bottom - 0.5, "{key}");
        bottom = rect[1] + rect[3];
    }
    let [x, y, w, h] = rt.presented("qsv-matrix").unwrap().0;
    let (x, y) = (x + w - 46.0, y + h / 2.0);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    settle(&mut rt);
    assert!(rt.state.cfg.qsv_color.bt601);
    assert!(rt.elements().iter().any(|e| e.text.as_deref().is_some_and(|v| v.starts_with("BT.601 gives"))));
    rt.state.cfg.qsv_color.full_range = true;
    rt.state.cfg.encoder_backend = EncoderBackend::Nvenc;
    settle(&mut rt);
    assert!(rt.find("qsv-matrix").is_none());
    rt.state.cfg.encoder_backend = EncoderBackend::Auto;
    settle(&mut rt);
    assert!(rt.find("qsv-range").is_some());
    assert!(rt.state.cfg.qsv_color.full_range);
    rt.click("nav-Stream-Desktop");
    settle(&mut rt);
    assert!(rt.find("stream-desktop").is_some());
    assert!(rt.find("qsv-format").is_none());
}

#[test]
fn benchmark_navigation_does_not_change_encoder() {
    let mut rt = scene("stream-benchmark");
    let saved = settings::Settings::capture(&rt.state);
    settle(&mut rt);
    assert!(rt.find("bench-table").is_some());
    assert!(rt.find("bench-list").is_some());
    assert!(rt.find("bench-run-1").is_some());
    assert!(rt.find("bench-all").is_some());
    assert!(rt.find("bench-stop").is_none());
    let texts: Vec<_> = rt.elements().into_iter().filter_map(|e| e.text).collect();
    for expected in [
        "Hardware / Pipeline",
        "H.264 (AVC)",
        "HEVC",
        "HEVC 10-bit",
        "Current routes",
        "Intel QSV · VDENC",
        "Intel QSV · Standard",
        "VA-API",
    ] {
        assert!(texts.iter().any(|t| t == expected), "missing {expected}");
    }
    rt.click("bench-back");
    settle(&mut rt);
    rt.click("encoder-benchmark");
    settle(&mut rt);
    assert!(rt.find("bench-list").is_some());
    press(&mut rt, rune::Key::Escape);
    assert!(rt.state.open.is_none());
    assert!(settings::Settings::capture(&rt.state) == saved);
}

#[test]
fn nvenc_vulkan_fallback_is_persisted_and_requests_restart() {
    let mut rt = scene("stream");
    settle(&mut rt);
    rt.click("nav-Stream-Shared");
    settle(&mut rt);
    assert!(rt.state.cfg.nvenc_vulkan_fallback);
    rt.click("nvenc-vulkan-fallback");
    settle(&mut rt);
    assert!(!rt.state.cfg.nvenc_vulkan_fallback);
    assert_eq!(rt.state.pending_groups(), ["Encoding & packets"]);
    let saved = settings::Settings::capture(&rt.state);
    rt.state.cfg.nvenc_vulkan_fallback = true;
    saved.apply(&mut rt.state);
    assert!(!rt.state.cfg.nvenc_vulkan_fallback);
}

#[test]
fn qsv_low_power_is_persisted_and_requests_restart() {
    use pico_connect_linux::media::encoder::EncoderBackend;
    let mut rt = scene("stream-qsv");
    rt.state.service_settings = Some(settings::Settings::capture(&rt.state));
    settle(&mut rt);
    assert!(rt.state.cfg.qsv_low_power);
    assert!(rt.state.pending_groups().is_empty());
    rt.click("qsv-low-power");
    settle(&mut rt);
    assert!(!rt.state.cfg.qsv_low_power);
    assert_eq!(rt.state.pending_groups(), ["Encoding & packets"]);
    let saved = settings::Settings::capture(&rt.state);
    rt.state.cfg.qsv_low_power = true;
    saved.apply(&mut rt.state);
    assert!(!rt.state.cfg.qsv_low_power);
    rt.state.cfg.encoder_backend = EncoderBackend::Nvenc;
    settle(&mut rt);
    assert!(rt.find("qsv-low-power").is_none());
}

#[test]
fn encoder_picker_only_offers_tested_formats_and_preserves_auto() {
    use pico_connect_linux::media::encoder::EncoderBackend;
    use pico_connect_linux::media::encoder_probe::{DeviceChoices, EncoderChoice, Format};
    let mut rt = scene("stream");
    rt.state.encoder_picker.devices = Some(vec![DeviceChoices {
        desktop_vulkan: None,
        id: Some("intel".into()),
        label: "Intel UHD".into(),
        encoders: vec![EncoderChoice {
            backend: EncoderBackend::Qsv,
            formats: vec![Format::ALL[0]],
        }],
    }]);
    settle(&mut rt);
    rt.click("nav-Stream-Shared");
    settle(&mut rt);
    rt.click("encoder-picker-trigger");
    settle(&mut rt);
    assert!(rt.find("desktop-vulkan-intel").is_none());
    assert!(rt.find("encode-intel-Qsv-1").is_none());
    assert!(rt.find("encode-intel-Qsv-3").is_none());
    assert!(rt.find("encode-intel-Vaapi-0").is_none());
    assert!(rt.find("encode-default-Auto-0").is_some());
    rt.click("encode-intel-Qsv-0");
    settle(&mut rt);
    assert!(rt.state.open.is_none());
    assert_eq!(rt.state.cfg.encoder_backend, EncoderBackend::Qsv);
    assert_eq!(rt.state.cfg.encoder_gpu.as_deref(), Some("intel"));
    assert_eq!(rt.state.cfg.codec, Format::ALL[0].codec);
    assert_eq!(rt.state.pending_groups(), ["Encoding & packets"]);
    let saved = settings::Settings::capture(&rt.state);
    rt.click("encoder-picker-trigger");
    settle(&mut rt);
    press(&mut rt, rune::Key::Escape);
    assert!(settings::Settings::capture(&rt.state) == saved);
    rt.click("encoder-picker-trigger");
    settle(&mut rt);
    rt.click("encode-default-Auto-0");
    settle(&mut rt);
    assert_eq!(rt.state.cfg.encoder_backend, EncoderBackend::Auto);
    assert!(rt.state.cfg.encoder_gpu.is_none());
    saved.apply(&mut rt.state);
    assert_eq!(rt.state.cfg.encoder_gpu, saved.encoder_gpu);
    assert_eq!(rt.state.cfg.encoder_backend, EncoderBackend::Qsv);
}

#[test]
fn encoder_picker_filters_headset_limits_and_keeps_full_rows_in_bounds() {
    use pico_connect_linux::media::encoder::EncoderBackend;
    use pico_connect_linux::media::encoder_probe::{DeviceChoices, EncoderChoice, Format};
    let mut rt = scene("stream");
    rt.state.lang = Lang::Zh;
    rt.state.cfg.app_version_name = Some(pico_connect_linux::session::DEFAULT_APP_VERSION.into());
    rt.state.encoder_picker.devices = Some(vec![DeviceChoices {
        desktop_vulkan: Some(true),
        id: Some("gpu".into()),
        label: "GeForce RTX 4070 Max-Q / Mobile · NVIDIA · renderD129 · 01:00.0".into(),
        encoders: vec![EncoderChoice {
            backend: EncoderBackend::Nvenc,
            formats: Format::ALL.to_vec(),
        }],
    }]);
    settle(&mut rt);
    rt.click("nav-Stream-Shared");
    settle(&mut rt);
    rt.click("encoder-picker-trigger");
    settle(&mut rt);
    for lang in [Lang::Zh, Lang::En] {
        for width in [480., 900.] {
            rt.update(|s, _| s.lang = lang);
            rt.set_viewport((width, 600.), 1.);
            settle(&mut rt);
            let card = rt.presented("encoder-device-gpu").unwrap().0;
            let caption = rt.presented("desktop-vulkan-gpu").unwrap().0;
            let button = rt.presented("encode-gpu-Nvenc-0").unwrap().0;
            assert!(caption[0] >= card[0] + 12.);
            assert!(caption[0] + caption[2] <= card[0] + card[2] - 12.);
            assert!(caption[1] >= button[1] + button[3] + 8.);
            assert!(caption[3] > 0. && caption[1] + caption[3] <= card[1] + card[3] - 8.);
        }
    }
    let list = rt.presented("encoder-list").unwrap().0;
    assert!(list[2] > 600.0 && list[3] > 240.0, "{list:?}");
    for index in [0, 1, 3] {
        let r = rt.presented(&format!("encode-gpu-Nvenc-{index}")).unwrap().0;
        assert!(r[0] >= list[0] && r[0] + r[2] <= list[0] + list[2], "{r:?}");
    }
    assert!(rt.find("encode-gpu-Nvenc-2").is_none());
    rt.update(|s, _| {
        s.cfg.app_version_name = Some("10.6.6".into());
        s.st.connected_peer.as_mut().unwrap().hmd_name = "PICO 4".into();
    });
    settle(&mut rt);
    assert!(rt.find("encode-default-Auto-3").is_none());
    assert!(rt.find("encode-gpu-Nvenc-3").is_none());
    rt.click("encode-gpu-Nvenc-1");
    assert!(!rt.state.cfg.bit_depth_10);
    assert_eq!(rt.state.cfg.encoder_backend, EncoderBackend::Nvenc);
    settle(&mut rt);
    assert!(rt.find("hevc-10bit-switch").is_none());
    rt.update(|s, _| s.cfg.app_version_name = None);
    settle(&mut rt);
    rt.click("hevc-10bit-switch");
    assert!(rt.state.cfg.bit_depth_10);
}

#[test]
fn nearest_routing_and_per_display_vr_overrides_update_config_and_persist() {
    use pico_connect_linux::media::encoder::EncoderBackend;
    use pico_connect_linux::media::encoder_probe::{DeviceChoices, EncoderChoice, Format};
    use pico_connect_linux::media::gpu::EncoderRouting;
    use pico_connect_linux::proto::ps_rpc::pico_connect::DisplayType;

    let mut rt = scene("stream-qsv");
    rt.state.encoder_picker.devices = Some(vec![
        DeviceChoices {
            desktop_vulkan: Some(true),
            id: Some("0000:01:00.0".into()),
            label: "NVIDIA RTX 4070".into(),
            encoders: vec![EncoderChoice {
                backend: EncoderBackend::Nvenc,
                formats: vec![Format::ALL[1]],
            }],
        },
        DeviceChoices {
            desktop_vulkan: None,
            id: Some("0000:00:02.0".into()),
            label: "Intel UHD".into(),
            encoders: vec![EncoderChoice {
                backend: EncoderBackend::Qsv,
                formats: vec![Format::ALL[1]],
            }],
        },
    ]);
    let mut d = rt.state.st.displays.clone();
    for display in &mut d {
        if display.display_name.starts_with("DP-2") {
            display.display_type = DisplayType::KDisplayTypePhysical as i32;
        }
    }
    let r = rt.state.st.displays_revision;
    rt.state.set_displays(d, r);

    // Non-Auto specific GPUs (NVENC, VA-API, Software) hide both QSV and multi-GPU routing.
    for backend in [
        EncoderBackend::Nvenc,
        EncoderBackend::Vaapi,
        EncoderBackend::Software,
    ] {
        rt.state.cfg.encoder_backend = backend;
        rt.state.cfg.encoder_gpu = None;
        settle(&mut rt);
        assert!(rt.find("qsv-matrix").is_none(), "{backend:?} should hide qsv-matrix");
        assert!(rt.find("encoder-routing").is_none(), "{backend:?} should hide encoder-routing");
        assert!(rt.find("vr-encoder-trigger").is_none(), "{backend:?} should hide vr-encoder");
        assert!(
            rt.find("display-encoder-DP-2-trigger").is_none(),
            "{backend:?} should hide display-encoder-DP-2"
        );
    }

    // Intel QSV shows QSV options while still hiding multi-GPU routing controls.
    rt.state.cfg.encoder_backend = EncoderBackend::Qsv;
    rt.state.cfg.encoder_gpu = Some("0000:00:02.0".into());
    settle(&mut rt);
    assert!(rt.find("qsv-matrix").is_some());
    assert!(rt.find("encoder-routing").is_none());
    assert!(rt.find("vr-encoder-trigger").is_none());
    assert!(rt.find("display-encoder-DP-2-trigger").is_none());

    // Switching to Auto shows both QSV options and multi-GPU routing controls.
    rt.state.cfg.encoder_backend = EncoderBackend::Auto;
    rt.state.cfg.encoder_gpu = None;
    settle(&mut rt);
    assert!(rt.find("qsv-matrix").is_some());
    assert!(rt.find("encoder-routing").is_some());
    assert!(rt.find("vr-encoder-trigger").is_some());
    assert!(rt.find("display-encoder-DP-2-trigger").is_some());

    // Switching to Nearest GPU persists and marks pending restart.
    // (The scene sets app_version_name after the base capture, so Protocol stays pending as well.)
    rt.update(|_, tx| tx.scroll_center("encoder-routing/segment1"));
    settle(&mut rt);
    rt.click("encoder-routing/segment1");
    settle(&mut rt);
    assert_eq!(rt.state.cfg.encoder_routing, EncoderRouting::Nearest);
    assert!(rt.find("qsv-matrix").is_some());
    assert_eq!(rt.state.pending_groups(), ["Protocol", "Encoding & packets"]);

    // Select an independent VR GPU override (reveal the row; it sits below the fold).
    rt.update(|_, tx| tx.scroll_center("vr-encoder-trigger"));
    settle(&mut rt);
    rt.click("vr-encoder-trigger");
    settle(&mut rt);
    rt.click("vr-encoder-option-nvenc:0000:01:00.0");
    settle(&mut rt);
    assert_eq!(
        rt.state.cfg.vr_encoder.as_ref().map(|e| (e.backend, e.gpu.as_deref())),
        Some((EncoderBackend::Nvenc, Some("0000:01:00.0")))
    );

    // Select a per-display override for a physical display.
    rt.update(|_, tx| tx.scroll_center("display-encoder-DP-2-trigger"));
    settle(&mut rt);
    rt.click("display-encoder-DP-2-trigger");
    settle(&mut rt);
    rt.click("display-encoder-DP-2-option-qsv:0000:00:02.0");
    settle(&mut rt);
    assert_eq!(
        rt.state
            .cfg
            .display_encoders
            .get("DP-2")
            .map(|e| (e.backend, e.gpu.as_deref())),
        Some((EncoderBackend::Qsv, Some("0000:00:02.0")))
    );

    // Round-trip through Settings capture & apply.
    let saved = settings::Settings::capture(&rt.state);
    rt.state.cfg.encoder_routing = EncoderRouting::Global;
    rt.state.cfg.vr_encoder = None;
    rt.state.cfg.display_encoders.clear();
    saved.apply(&mut rt.state);
    assert_eq!(rt.state.cfg.encoder_routing, EncoderRouting::Nearest);
    assert_eq!(
        rt.state.cfg.vr_encoder.as_ref().map(|e| e.backend),
        Some(EncoderBackend::Nvenc)
    );
    assert_eq!(
        rt.state.cfg.display_encoders.get("DP-2").map(|e| e.backend),
        Some(EncoderBackend::Qsv)
    );

    // Pinning a specific GPU (NVENC) in the picker clears stale routing overrides
    // and hides routing & QSV controls. The per-display selector scrolled
    // the main picker out of view; reveal it before clicking.
    rt.update(|_, tx| tx.scroll_center("encoder-picker-trigger"));
    settle(&mut rt);
    rt.click("encoder-picker-trigger");
    settle(&mut rt);
    rt.click("encode-0000:01:00.0-Nvenc-1");
    settle(&mut rt);
    assert_eq!(rt.state.cfg.encoder_backend, EncoderBackend::Nvenc);
    assert_eq!(rt.state.cfg.encoder_routing, EncoderRouting::Global);
    assert!(rt.state.cfg.vr_encoder.is_none());
    assert!(rt.state.cfg.display_encoders.is_empty());
    assert!(rt.find("qsv-matrix").is_none());
    assert!(rt.find("encoder-routing").is_none());
    assert!(rt.find("vr-encoder-trigger").is_none());
    assert!(rt.find("display-encoder-DP-2-trigger").is_none());
}
