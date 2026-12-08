//! PICO 4 Ultra / legacy 10.6.6 tuning. All editable values are backed by ServerConfig.
use rune::{El, row};
use rune_kit::{Button, ButtonVariant, Kit, TextInput};

use pico_connect_linux::desktop::input::DesktopInputTuning;
use pico_connect_linux::headset::HeadsetModel;
use pico_connect_linux::media::encoder::EncoderBackend;
use pico_connect_linux::proto::ps_rpc::package_config::PackageType;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use pico_connect_linux::session::{P4U_PER_EYE_RES, P4U_TCP_DEFAULT_MAX_BITRATE_KBPS};

use crate::state::Gui;
use crate::ui::{group, item, muted, page, row_pad, seg, select, select_owned, slider, switch, tag};

fn optional_text(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// An explicit opt-in profile; no automatic override of another headset's saved settings.
fn apply_profile(s: &mut Gui) {
    // Keep the user-selected protocol version; loading a tuning preset is independent.
    s.cfg.codec = VideoCodecType::KH265;
    s.cfg.bit_depth_10 = false;
    s.cfg.encoder_backend = EncoderBackend::Auto;
    s.cfg.package_type = PackageType::KDynamicExtension; // Automatically falls back on 10.6.6.
    s.cfg.vr_width = P4U_PER_EYE_RES;
    s.cfg.vr_height = P4U_PER_EYE_RES;
    s.cfg.vr_resolution_preset = "p4u".into();
    s.cfg.vr_fps = 90;
    s.cfg.vr_bitrate_kbps = P4U_TCP_DEFAULT_MAX_BITRATE_KBPS;
    s.cfg.p4u_tcp_max_bitrate_kbps = P4U_TCP_DEFAULT_MAX_BITRATE_KBPS;
    s.cfg.dpvr_mode = false;
    s.cfg.asw_enabled = false;
    s.cfg.frame_buffer = false;
    s.cfg.stream_live_gaze = false;
    s.cfg.enable_eye_tracking = false;
    s.cfg.enable_face_tracking = false;
    s.cfg.enable_hand_tracking = true;
    s.cfg.desktop_fps = 90;
    s.cfg.desktop_bitrate_kbps = 30_000;
    s.clamp_bitrate();
    s.sync_fields();
}

pub fn view(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &s.cfg;
    let p4u = s.st.connected_peer.as_ref().is_some_and(|p| p.hmd_model == HeadsetModel::Pico4Ultra);
    let status = if p4u {
        s.t("已识别 PICO 4 Ultra", "PICO 4 Ultra detected")
    } else {
        s.t("未连接 PICO 4 Ultra；设置可预先配置", "PICO 4 Ultra not connected; configure ahead of time")
    };
    let restart = || tag(k, s.t("重启服务后生效", "Applies on service restart"));
    let protocol = protocol_selector(s, k, layer);
    let device_status = group(k, s.t("设备状态", "Device status"), None, vec![row_pad(muted(k, status))]);
    let fps = [72, 90, 120];
    let mut video_rows = vec![
        item(k, s.t("P4U 单眼面板", "P4U per-eye panel"), muted(k, "2160 × 2160")),
        item(k, s.t("无线 VR 初始总码率上限", "Wi-Fi VR initial total bitrate limit"),
            slider(k, "p4u-wifi-cap", (c.p4u_tcp_max_bitrate_kbps / 1000) as f32, 20.0..=1200.0, 5.0,
                format!("{} Mbps", c.p4u_tcp_max_bitrate_kbps / 1000),
                |s, v, _| s.cfg.p4u_tcp_max_bitrate_kbps = v as u32 * 1000)),
        row_pad(muted(k, s.t("推荐从 120 Mbps 起步；1200 Mbps 为实验性上限，实际吞吐受 Wi-Fi 与编码器限制。USB 不使用此上限。", "Start at 120 Mbps; 1200 Mbps is experimental and actual throughput depends on Wi-Fi and the encoder. USB is not capped by this setting."))),
        item(k, s.t("VR 刷新率", "VR refresh rate"), seg(k, &["72 Hz", "90 Hz", "120 Hz"], fps.iter().position(|v| *v == c.vr_fps), move |s, i| s.cfg.vr_fps = fps[i])),
        item(k, s.t("桌面帧率上限", "Desktop FPS cap"), slider(k, "p4u-desktop-fps", c.desktop_fps as f32, 30.0..=120.0, 1.0, format!("{} fps", c.desktop_fps), |s, v, _| s.cfg.desktop_fps = v as u32)),
        item(k, s.t("桌面码率", "Desktop bitrate"), slider(k, "p4u-desktop-br", (c.desktop_bitrate_kbps / 1000) as f32, 5.0..=100.0, 1.0, format!("{} Mbps", c.desktop_bitrate_kbps / 1000), |s, v, _| s.cfg.desktop_bitrate_kbps = v as u32 * 1000)),
        item(k, s.t("自动同步头显刷新率（ADB）", "Sync headset refresh via ADB"), switch(k, c.auto_headset_refresh, |s| s.cfg.auto_headset_refresh = !s.cfg.auto_headset_refresh)),
    ];
    if s.modern_protocol() && !p4u && (c.app_version_name.is_some() || s.peer_name().is_some()) { drop(video_rows.drain(1..3)); }
    let video = group(k, s.t("P4U 串流参数", "P4U streaming"), Some(restart()), video_rows);
    let mut primary_options = vec![("auto".to_owned(), s.t("自动（系统主屏）", "Auto (system primary)").to_owned())];
    for d in &s.displays_edit {
        let id = format!("output:{}", d.display_name);
        if !primary_options.iter().any(|(key, _)| key == &id) {
            let label = if let Some(res) = &d.current_resolution {
                format!("{} · {}×{}", d.display_name, res.width as u32, res.height as u32)
            } else { d.display_name.clone() };
            primary_options.push((id, label));
        }
    }
    let primary_current = c.primary_display.as_ref().map_or_else(|| "auto".to_owned(), |name| format!("output:{name}"));
    if let Some(name) = &c.primary_display {
        if !primary_options.iter().any(|(id, _)| id == &primary_current) {
            primary_options.push((primary_current.clone(), format!("{} · {}", name, s.t("未检测到", "Not detected"))));
        }
    }
    let desktop = group(k, s.t("多屏与触控", "Multiple displays & touch"), Some(restart()), vec![
        item(k, s.t("虚拟显示器数量上限", "Maximum virtual displays"),
            slider(k, "p4u-vdisp-max", c.max_virtual_displays as f32, 1.0..=31.0, 1.0, format!("{}", c.max_virtual_displays), |s, v, _| s.cfg.max_virtual_displays = v as usize)),
        row_pad(muted(k, s.t("这是服务端上限，头显应用与合成器实际支持的数量可能更低。", "Server-side limit; headset and compositor limits may be lower."))),
        item(k, s.t("主显示器", "Primary output"),
            select_owned(s, k, layer, "p4u-primary-output", primary_options, &primary_current, |s, id| {
                s.cfg.primary_display = id.strip_prefix("output:").map(str::to_owned);
                s.sync_fields();
            })),
        row_pad(Button::new(s.t("刷新显示器列表", "Refresh outputs")).variant(ButtonVariant::Outline).on_press(|s: &mut Gui| s.rescan_displays()).build(k)),
        item(k, s.t("Niri 原生触摸", "Niri native touch"), seg(k, &[s.t("自动", "Auto"), s.t("鼠标", "Mouse"), s.t("触摸", "Touch")],
            Some(match c.touch_enabled { None => 0, Some(false) => 1, Some(true) => 2 }), |s, i| s.cfg.touch_enabled = match i { 1 => Some(false), 2 => Some(true), _ => None })),
        item(k, s.t("原生触摸输出（空为主屏）", "Native touch output (empty = primary)"),
            TextInput::new(&s.native_touch_output).on_edit(|s: &mut Gui| &mut s.native_touch_output)
                .on_change(|s: &mut Gui, _| s.cfg.touch_output = optional_text(&s.native_touch_output.text))
                .width(Some(250.0)).build(k).key("p4u-touch-output")),
        item(k, s.t("KDE 多屏触摸模式", "KDE multi-output touch"), switch(k, c.desktop_touch, |s| s.cfg.desktop_touch = !s.cfg.desktop_touch)),
        item(k, s.t("实验性 Niri 反向键鼠共享", "Experimental Niri reverse input"), if s.modern_protocol() { switch(k, c.experimental_niri_pch, |s| s.cfg.experimental_niri_pch = !s.cfg.experimental_niri_pch) } else { muted(k, s.t("仅 20.6.x 已验证", "Verified on 20.6.x only")) }),
        row_pad(muted(k, s.t("Niri 与 KDE 的触摸实现独立；现有竖屏编码黑边补偿始终保留。", "Niri and KDE touch modes are independent; portrait stream padding compensation remains active."))),
    ]);
    let keys = [("none", None, s.t("禁用", "Disabled")), ("esc", Some(1), "Esc"), ("backspace", Some(14), "Backspace"), ("enter", Some(28), "Enter"), ("tab", Some(15), "Tab"), ("back", Some(158), "Back")];
    let key_id = keys.iter().find(|v| v.1 == c.back_button_key).map_or("custom", |v| v.0);
    let mut options: Vec<(&'static str, String)> = keys.iter().map(|v| (v.0, v.2.to_owned())).collect();
    if key_id == "custom" { options.push(("custom", format!("evdev {}", c.back_button_key.unwrap_or_default()))); }
    let mut input = vec![
        item(k, s.t("返回键映射", "Controller Back key"), select(s, k, layer, "p4u-back-key", options, key_id, |s, id| {
            if id != "custom" { if let Ok(key) = pico_connect_linux::desktop::input::parse_back_button_key(id) { s.cfg.back_button_key = key; } }
        })),
        item(k, s.t("GUI 覆盖输入参数", "Override input tuning in GUI"), switch(k, c.desktop_input_tuning.is_some(), |s| {
            s.cfg.desktop_input_tuning = if s.cfg.desktop_input_tuning.is_some() { None } else { Some(DesktopInputTuning::default()) };
        })),
    ];
    if let Some(t) = &c.desktop_input_tuning {
        input.extend([
            item(k, s.t("摇杆滚动", "Stick scrolling"), switch(k, t.scroll_enabled, |s| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.scroll_enabled = !t.scroll_enabled; } })),
            item(k, s.t("滚动速度", "Scroll speed"), slider(k, "p4u-scroll-speed", t.scroll_speed as f32, 0.1..=5.0, 0.1, format!("{:.1}×", t.scroll_speed), |s, v, _| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.scroll_speed = v as f64; } })),
            item(k, s.t("长推加速上限", "Held-stick acceleration"), slider(k, "p4u-scroll-accel", t.scroll_acceleration as f32, 1.0..=10.0, 0.5, format!("{:.1}×", t.scroll_acceleration), |s, v, _| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.scroll_acceleration = v as f64; } })),
            item(k, s.t("反转纵向滚动", "Invert vertical scrolling"), switch(k, t.invert_scroll_y, |s| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.invert_scroll_y = !t.invert_scroll_y; } })),
            item(k, s.t("摇杆轴映射", "Stick axes"), seg(k, &[s.t("自动", "Auto"), s.t("正常", "Normal"), s.t("交换", "Swapped")], Some(match t.swap_axes { None => 0, Some(false) => 1, Some(true) => 2 }), |s, i| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.swap_axes = match i { 1 => Some(false), 2 => Some(true), _ => None }; } })),
            item(k, s.t("长按右键阈值", "Long press for right click"), slider(k, "p4u-long-press", t.long_press_ms as f32, 100.0..=2000.0, 50.0, format!("{} ms", t.long_press_ms), |s, v, _| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.long_press_ms = v as u64; } })),
        ]);
    } else {
        input.push(row_pad(muted(k, s.t("关闭时保留 PICO_JOYSTICK_* / PICO_LONG_PRESS_MS 环境配置。", "When off, PICO_JOYSTICK_* / PICO_LONG_PRESS_MS environment settings remain in effect."))));
    }
    let input = group(k, s.t("手柄与鼠标", "Controller & mouse"), Some(restart()), input);
    let actions = row().gap(10.0)
        .child(Button::new(s.t("载入 P4U 推荐配置", "Load P4U baseline")).variant(ButtonVariant::Outline).on_press(apply_profile).build(k))
        .child(Button::new(s.t("应用并重启服务", "Apply and restart")).variant(ButtonVariant::Submit).on_press(|s: &mut Gui| s.restart_service()).build(k));
    page(k, "PICO 4 Ultra", Some(actions), vec![protocol, device_status, video, desktop, super::desktop::display_manager(s, k, false), input])
}

pub fn protocol_selector(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> El {
    let version = s.cfg.reported_app_version(s.peer_name());
    let current = s.cfg.app_version_name.as_deref().unwrap_or("auto");
    let mut options = vec![
        ("auto".to_owned(), s.t("自动识别", "Auto detect").to_owned()),
        ("10.6.6".to_owned(), "10.6.6 · Legacy (APK)".into()),
        ("10.6.7".to_owned(), "10.6.7 · Legacy (conservative)".into()),
        ("20.6.7.8".to_owned(), "20.6.7.8 · Modern (Windows)".into()),
    ];
    if !options.iter().any(|(id, _)| id == current) {
        options.push((current.to_owned(), format!("{current} · {}", s.t("自定义", "Custom"))));
    }
    let modern = s.modern_protocol();
    let features = if modern {
        s.t("DynamicExtension / MultiMotion / PCH / 光标样式 / 扩展媒体协议", "DynamicExtension / MultiMotion / PCH / cursor style / extended media")
    } else {
        s.t("Dynamic 48 B / MotionEvent / MultipleTouchEvent / 键盘及电量回传", "Dynamic 48 B / MotionEvent / MultipleTouchEvent / keyboard and battery")
    };
    group(k, s.t("协议版本", "Protocol version"), Some(tag(k, s.t("重启服务后生效", "Applies on restart"))), vec![
        item(k, s.t("版本选择", "Version"), select_owned(s, k, layer, "protocol-version", options, current, |s, id| s.select_protocol_version(id))),
        item(k, s.t("当前配置目标", "Configured target"), muted(k, version.to_owned())),
        item(k, s.t("当前连接实际协议", "Active session protocol"), muted(k, s.st.connected_peer.as_ref().map_or("—", |p| p.protocol_version.as_str()).to_owned())),
        row_pad(muted(k, features)),
        row_pad(muted(k, if current == "10.6.7" { s.t("10.6.7 暂用 10.6.6 兼容基线，待独立二进制核验。", "10.6.7 uses the conservative 10.6.6 baseline pending binary verification.") } else if current == "auto" && s.peer_name().is_none() { s.t("未连接头显，暂按默认版本预览；连接后自动刷新。", "No headset connected; previewing the default, updated on connection.") } else { s.t("协议能力与实际硬件能力独立；版本切换不会清空其他配置。", "Protocol and hardware capabilities are separate; switching preserves other settings.") })),
    ])
}
