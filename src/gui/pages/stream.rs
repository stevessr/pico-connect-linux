use rune::{El, col, row, text};
use rune_kit::{Button, ButtonVariant, Kit, NumberField, TextInput};

mod bitrate;
pub(crate) use bitrate::Bitrate;

use pico_connect_linux::media::encoder::{CaptureSource, EncoderBackend};
use pico_connect_linux::media::gpu::{self, EncoderRouting, EncoderSelection};
use pico_connect_linux::proto::ps_rpc::package_config::PackageType;
use pico_connect_linux::proto::ps_rpc::pico_connect::DisplayType;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use pico_connect_linux::runtime::NetworkPriority;
use pico_connect_linux::vr::session::VrFrameSource;

use crate::actions::VrChange;
use crate::state::Gui;
use crate::ui::{group, item, item_block, muted, explained, seg, select, select_dynamic, select_owned, slider_item, switch, info};

/// Per-eye render presets: (preset id, zh label, en label, width, height).
pub const VR_PRESETS: [(&str, &str, &str, u32, u32); 10] = [
    ("smooth", "流畅", "Smooth", 1728, 1728),
    ("sd", "标清", "SD", 1920, 1920),
    ("p4u", "P4U", "P4U", 2160, 2160),
    ("hd", "高清", "HD", 2208, 2208),
    ("ultra", "超清", "Ultra", 2592, 2592),
    ("uhd", "极清", "UHD", 3120, 3120),
    ("uhdplus", "极清+", "UHD+", 3480, 3480),
    ("legend", "传奇", "Legend", 4320, 4320),
    ("legendplus", "传奇+", "Legend+", 5184, 5184),
    ("legendplus", "DP 最高", "DP Max", 5600, 5176),
];
const REFRESH: [u32; 3] = [72, 90, 120];

fn vr_bitrate_variants(base: u32, max: u32) -> impl Iterator<Item = u32> {
    // The first bucket starts at the protocol minimum instead of 0 Mbps.
    (base + 10..=max.min(base / 100 * 100 + 90)).step_by(10)
}

fn stereo_menu(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> El {
    use rune_kit::{Menu, MenuEntry, MenuItem, Placement, Select, SelectAppearance};
    let open = s.open == Some("vr-bitrate");
    let value = s.cfg.vr_bitrate_kbps;
    let trigger = Select::new::<&str>("vr-bitrate", &[])
        .appearance(SelectAppearance::Field)
        .width(300.0)
        .current_label(Some(format!("{} Mbps", value as f64 / 1000.0)))
        .open(open)
        .on_toggle(move |s: &mut Gui| {
            s.bitrate_submenu = None;
            s.open = (!open).then_some("vr-bitrate");
        })
        .build_trigger(k)
        .role("button")
        .has_popup(rune::HasPopup::Menu)
        .controls("vr-bitrate-menu");
    if !open { return trigger; }

    let close = |s: &mut Gui| {
        s.bitrate_submenu = None;
        s.open = None;
    };
    // Anchor the first column to the field's left edge so the second
    // column has room to open on the right, even at the window edge.
    let mut menu = Menu::new("vr-bitrate")
        .label(s.t("双眼总码率上限", "Total stereo bitrate limit"))
        .open(true)
        .placement(Placement::BottomStart)
        .min_width(144.0)
        .max_width(148.0)
        .on_close(close);
    let max = s.cfg.max_vr_bitrate_kbps() / 1000;
    let choose = move |m: u32| move |s: &mut Gui| {
        close(s);
        set_vr_total_mbps(s, m);
    };
    let option = |m: u32| {
        MenuItem::new(format!("{m} Mbps"))
            .key(format!("vr-bitrate-option-{m}"))
            .checked(value == m * 1000)
            .on_select(choose(m))
    };
    for base in std::iter::once(20).chain((100..=max).step_by(100)) {
        let mut row = option(base);
        let mut entries: Vec<_> = vr_bitrate_variants(base, max)
            .map(|m| MenuEntry::item(option(m)))
            .collect();
        if !entries.is_empty() {
            // Rune routes Enter on a parent into the submenu. Keep its exact
            // value available to keyboard users without repeating the number.
            entries.insert(0, MenuEntry::item(
                MenuItem::new(s.t("使用本档", "Use base rate"))
                    .key(format!("vr-bitrate-base-{base}"))
                    .on_select(choose(base)),
            ));
            row = row.submenu(entries, s.bitrate_submenu == Some(base))
                .submenu_min_width(138.0)
                .on_submenu(move |s: &mut Gui, expand| {
                    if expand { s.bitrate_submenu = Some(base); }
                    else if s.bitrate_submenu == Some(base) { s.bitrate_submenu = None; }
                });
        }
        menu = menu.item(row);
    }
    menu.build_overlay(k, layer);
    trigger
}

fn mbps_to_kbps(value: f64, min: u32, max: u32) -> u32 {
    ((value * 1000.0).round() as u32).clamp(min, max)
}

fn set_vr_total_mbps(s: &mut Gui, mbps: u32) {
    s.cfg.vr_bitrate_kbps = mbps.saturating_mul(1000).clamp(20_000, s.cfg.max_vr_bitrate_kbps());
    s.clamp_bitrate();
}

const COLOR_MODES: [(&str, &str, &str); 4] = [
    ("default", "默认", "Default"),
    ("vivid", "鲜艳", "Vivid"),
    ("bright", "明亮", "Bright"),
    ("natural", "自然", "Natural"),
];

fn audio_device_manager(s: &Gui, k: &Kit) -> El {
    use pico_connect_linux::media::audio::DeviceAction;
    let current = s.audio_status;
    let state = match (s.audio_pending, current) {
        (Some(DeviceAction::Install), _) => s.t("安装中…", "Installing…"),
        (Some(DeviceAction::Uninstall), _) => s.t("卸载中…", "Uninstalling…"),
        (Some(DeviceAction::Auto(_)), _) => s.t("保存中…", "Saving…"),
        (_, Some(d)) => match (d.speaker, d.mic) {
            (true, true) if d.busy => s.t("串流使用中", "In use"),
            (true, true) => s.t("已安装", "Installed"),
            (false, false) => s.t("未安装", "Not installed"),
            (true, false) => s.t("仅扬声器", "Speaker only"),
            (false, true) => s.t("仅麦克风", "Microphone only"),
        },
        (_, None) if s.audio_error.is_some() => s.t("检测失败", "Check failed"),
        _ => s.t("检测中…", "Checking…"),
    };
    let busy = s.audio_pending.is_some() || current.is_some_and(|d| d.busy) || s.demo;
    let automatic = current.is_some_and(|d| d.automatic);
    let actions = row().center_y().gap(8.0)
        .child(muted(k, state))
        .child(Button::new(s.t("安装", "Install"))
            .variant(ButtonVariant::Outline)
            .disabled(busy || current.is_none_or(|d| d.speaker && d.mic))
            .on_press(|s: &mut Gui| s.audio_devices(DeviceAction::Install))
            .build(k).key("audio-install"))
        .child(Button::new(s.t("卸载", "Uninstall"))
            .variant(ButtonVariant::Outline)
            .disabled(busy || current.is_none_or(|d| !d.speaker && !d.mic))
            .on_press(|s: &mut Gui| s.audio_devices(DeviceAction::Uninstall))
            .build(k).key("audio-uninstall"));
    let mut rows = col().w_full().child(explained(k, s.t("头显音频设备", "Headset audio devices"),
        s.t("停止串流后恢复系统播放，保留虚拟设备。手动卸载会关闭自动安装。", "Restore system playback when streaming stops. Keep devices installed. Uninstall disables automatic installation."), actions));
    if current.is_some() {
        rows = rows.child(item(k, s.t("串流时自动安装", "Auto-install on demand"),
            switch(k, automatic, move |s| s.audio_devices(DeviceAction::Auto(!automatic))).key("audio-auto")));
    }
    if let Some(error) = &s.audio_error {
        rows = rows.child(crate::ui::row_pad(muted(k, error.clone())));
    }
    rows
}

pub fn show_wifi_cap(s: &Gui) -> bool {
    !s.modern_protocol() || s.cfg.uses_fixed_aadt(s.peer_name())
        || (s.cfg.app_version_name.is_none() && s.peer_name().is_none())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamTab {
    Vr,
    Desktop,
    Shared,
}

type Panel = (&'static str, &'static str, El);

impl StreamTab {
    pub const ALL: [Self; 3] = [Self::Vr, Self::Desktop, Self::Shared];

    pub fn label(self, s: &Gui) -> &'static str {
        match self {
            Self::Vr => "VR",
            Self::Desktop => s.t("桌面", "Desktop"),
            Self::Shared => s.t("配置", "Configuration"),
        }
    }

    pub fn panels(self, s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
        match self {
            Self::Vr => vr_panels(s, k, layer),
            Self::Desktop => desktop_panels(s, k, layer),
            Self::Shared => shared_panels(s, k, layer),
        }
    }
}

pub fn view(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> crate::ui::PageContent {
    let actions = row()
        .gap(10.0)
        .child(Button::new(s.t("载入 P4U 推荐配置", "Load P4U baseline"))
            .variant(ButtonVariant::Outline)
            .on_press(|s: &mut Gui| s.request(crate::feedback::Action::Baseline))
            .build(k).key("load-profile"))
        .child(
            Button::new(s.t("同步画质到头显", "Send picture settings"))
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut Gui| s.push_config_with_toast())
                .build(k).key("push-picture"),
        );

    crate::ui::page(
        k,
        s.stream_tab.label(s),
        Some(actions),
        s.stream_tab.panels(s, k, layer),
    )
}

fn vr_panels(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
    let c = &s.cfg;
    let live = info(k, s.t("实时生效", "Live"));
    // ---- VR ---------------------------------------------------------------------------
    let presets = {
        let tile = |i: usize| {
            let (id, zh, en, w, h) = VR_PRESETS[i];
            let name = s.t(zh, en);
            let on = c.vr_width == w && c.vr_height == h;
            let res = if w == h {
                format!("{w}²")
            } else {
                format!("{w}×{h}")
            };
            col()
                .grow(1.0)
                .min_w(105.0)
                .gap(2.0)
                .px(12.0)
                .py(10.0)
                .radius(9.0)
                .border(1.0, if on { k.c.bg_accent } else { k.c.border_weak })
                .fill(if on {
                    k.c.bg_accent.alpha(0.12)
                } else {
                    k.c.layer_02
                })
                .hover_fill(if on {
                    k.c.bg_accent.alpha(0.16)
                } else {
                    k.c.hover
                })
                .child(text(name).font(k.ty.ui_medium).color(if on {
                    k.c.text_strong
                } else {
                    k.c.text_base
                }))
                .child(text(res).font(k.ty.small).color(k.c.text_muted))
                .on_press(move |s: &mut Gui| s.set_vr_resolution(w, h, Some(id)))
                .key(format!("preset-{i}"))
        };
        let custom = row()
            .gap(8.0)
            .center_y()
            .child(
                NumberField::new(&s.vr_w_field)
                    .label(s.t("单眼宽度", "Per-eye width"))
                    .on_edit(|s: &mut Gui| &mut s.vr_w_field)
                    .integer()
                    .range(320.0..=8192.0)
                    .step(16.0)
                    .suffix(" W")
                    .on_commit(|s: &mut Gui, v| {
                        if let Some(v) = v {
                            let h = s.cfg.vr_height;
                            s.set_vr_resolution(v as u32, h, None);
                        }
                    })
                    .build(k)
                    .w(110.0)
                    .key("vr-w"),
            )
            .child(text("×").color(k.c.text_faint))
            .child(
                NumberField::new(&s.vr_h_field)
                    .label(s.t("单眼高度", "Per-eye height"))
                    .on_edit(|s: &mut Gui| &mut s.vr_h_field)
                    .integer()
                    .range(320.0..=8192.0)
                    .step(16.0)
                    .suffix(" H")
                    .on_commit(|s: &mut Gui, v| {
                        if let Some(v) = v {
                            let w = s.cfg.vr_width;
                            s.set_vr_resolution(w, v as u32, None);
                        }
                    })
                    .build(k)
                    .w(110.0)
                    .key("vr-h"),
            );
        col()
            .w_full()
            .gap(8.0)
            .child(
                row()
                    .w_full()
                    .flex_wrap()
                    .gap(8.0)
                    .children((0..VR_PRESETS.len()).map(tile)),
            )
            .child(row().pt(4.0).child(custom))
    };
    let bitrate = stereo_menu(s, k, layer);
    let sources = [
        VrFrameSource::Auto,
        VrFrameSource::SteamVrOnly,
        VrFrameSource::TestScene,
    ];
    let wifi_label = s.t("无线 VR 初始总码率上限", "Wi-Fi VR initial total bitrate limit");
    let mut vr_rows = vec![
        explained(k, wifi_label, s.t("不能超过所选双眼总码率。建议从 120 Mbps 起步，USB 不使用此上限。", "Cannot exceed the selected stereo limit. Start at 120 Mbps; USB does not use this setting."),
            Bitrate::Wifi.control(s, k)),
    ];
    if !show_wifi_cap(s) { vr_rows.clear(); }
    let vr = group(
        k,
        "VR",
        Some(info(k, s.t("码率和画面来源需重启服务", "Restart for bitrate and frame source"))),
        { let mut rows = vec![
            item_block(k, s.t("单眼分辨率", "Per-eye resolution"), None, presets),
            item(
                k,
                s.t("刷新率", "Refresh rate"),
                select_owned(s, k, layer, "vr-refresh",
                    REFRESH.iter().map(|f| (f.to_string(), format!("{f} Hz"))).collect(),
                    &c.vr_fps.to_string(), |s, id| {
                        if let Ok(fps) = id.parse::<u32>() {
                            if REFRESH.contains(&fps) { s.cfg.vr_fps = fps; s.apply_vr(VrChange::RefreshRate); }
                        }
                    }),
            ),
            explained(k, s.t("双眼总码率上限", "Total stereo bitrate limit"), s.t("1200 Mbps 为实验性配置上限，非 Wi-Fi 实际吞吐保证。USB 会按链路速率自动保护（USB 2.0 起步 40 Mbps、上限 80 Mbps，USB 3.x 上限 300/600 Mbps）并在拥塞时降码率。", "1200 Mbps is experimental, not guaranteed Wi-Fi throughput. USB automatically protects bitrate by link speed (40→80 Mbps on USB 2.0, up to 300/600 Mbps on USB 3.x) with congestion backoff."), bitrate).key("vr-bitrate"),
            item(
                k,
                s.t("画面来源", "Frame source"),
                seg(
                    k,
                    &[
                        s.t("自动", "Auto"),
                        "SteamVR",
                        s.t("测试场景", "Test scene"),
                    ],
                    sources.iter().position(|x| *x == c.vr_frame_source),
                    move |s, i| s.cfg.vr_frame_source = sources[i],
                ),
            ),
        ]; rows.append(&mut vr_rows); rows },
    );

    // ---- Picture (live) ---------------------------------------------------------------
    let live_switch = |on: bool, f: fn(&mut Gui)| {
        switch(k, on, move |s| {
            f(s);
            s.push_config();
        })
    };
    let picture = group(
        k,
        s.t("画质", "Picture"),
        Some(live),
        vec![
            item(
                k,
                s.t("补帧", "Frame interpolation"),
                switch(k, c.asw_enabled, |s| {
                    s.cfg.asw_enabled = !s.cfg.asw_enabled;
                    s.set_half_frame_rate();
                    s.push_config();
                }),
            ),
            item(
                k,
                s.t("注视点串流", "Foveated streaming"),
                if c.uses_fixed_aadt(s.peer_name()) || !c.supports_eye_tracking(s.peer_name()) {
                    crate::ui::muted(k, s.t("Fixed-AADT（无眼动）", "Fixed-AADT (no eye tracking)"))
                } else {
                    switch(k, c.stream_live_gaze, |s| {
                        s.cfg.stream_live_gaze = !s.cfg.stream_live_gaze;
                        s.apply_stream_live_gaze();
                    })
                },
            ),
            item(
                k,
                s.t("超分辨率", "Super resolution"),
                live_switch(c.super_resolution, |s| {
                    s.cfg.super_resolution = !s.cfg.super_resolution
                }),
            ),
            explained(
                k,
                s.t("无线 VR 动态码率", "Adaptive Wi-Fi VR bitrate"), s.t(
                "拥塞时自动降码率，双眼传输稳定后逐步升至总码率上限。关闭后固定在起始码率。USB 独立使用链路速率上限与拥塞保护，不受此开关影响；DP-VR 不受影响。",
                "Back off on congestion, then increase toward the stereo limit while both eyes stream smoothly. Off fixes the starting rate. USB uses its own automatic link-speed cap and congestion protection independently of this toggle; DP-VR is unaffected.",
            ),
                live_switch(c.auto_bitrate, |s| {
                    s.cfg.auto_bitrate = !s.cfg.auto_bitrate;
                    if let Some(h) = &s.core.handle {
                        h.set_live_config(&s.cfg);
                    }
                }),
            ).key("adaptive-bitrate"),
            item(
                k,
                s.t("帧缓冲", "Frame buffer"),
                live_switch(c.frame_buffer, |s| s.cfg.frame_buffer = !s.cfg.frame_buffer),
            ),
            item(
                k,
                s.t("性能面板", "Performance overlay"),
                live_switch(c.performance_panel, |s| {
                    s.cfg.performance_panel = !s.cfg.performance_panel
                }),
            ),
            item(k, s.t("头显性能面板状态", "Headset overlay status"), muted(k, match s.st.peer_performance_panel { Some(true) => s.t("头显报告已打开", "Peer reports open"), Some(false) => s.t("头显报告已关闭", "Peer reports closed"), None => s.t("尚无头显状态回传", "Awaiting peer state") })),
            slider_item(
                k,
                s.t("VR 锐化", "VR sharpening"),
                "sharpen",
                c.sharpen_rate as f32,
                0.0..=100.0,
                1.0,
                format!("{}%", c.sharpen_rate),
                |s, v, done| {
                    s.cfg.sharpen_rate = v as u32;
                    if done {
                        s.push_config();
                    }
                },
            ),
            slider_item(
                k,
                "Gamma",
                "gamma",
                c.gamma,
                0.5..=1.5,
                0.05,
                format!("{:.2}", c.gamma),
                |s, v, done| {
                    s.cfg.gamma = (v * 20.0).round() / 20.0;
                    if done {
                        s.push_config();
                    }
                },
            ),
            item(
                k,
                s.t("色彩", "Color"),
                seg(
                    k,
                    &COLOR_MODES.map(|(_, zh, en)| s.t(zh, en)),
                    COLOR_MODES.iter().position(|m| m.0 == c.color_mode),
                    |s, i| {
                        s.cfg.color_mode = COLOR_MODES[i].0.to_owned();
                        s.push_config();
                    },
                ),
            ),
        ],
    );

    vec![
        ("stream-vr", "VR", vr),
        ("stream-picture", s.t("VR 画质", "VR picture"), picture),
    ]
}

fn desktop_panels(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
    let c = &s.cfg;
    let restart = info(k, s.t("重启服务后生效", "Applies on restart"));
    // ---- Desktop ----------------------------------------------------------------------
    let capture = [
        ("auto", CaptureSource::Auto, s.t("自动", "Auto")),
        ("x11", CaptureSource::X11, "X11"),
        (
            "screencopy",
            CaptureSource::Screencopy,
            s.t("Wayland 截屏", "Wayland screencopy"),
        ),
        ("pipewire", CaptureSource::PipeWire, "PipeWire"),
        ("test", CaptureSource::TestPattern, s.t("测试画面", "Test pattern")),
    ];
    let cap_id = capture
        .iter()
        .find(|x| x.1 == c.capture_source)
        .map_or("auto", |x| x.0);
    let desktop = group(
        k,
        s.t("桌面", "Desktop"),
        Some(restart),
        vec![
            item(
                k,
                s.t("采集方式", "Capture"),
                select(
                    s,
                    k,
                    layer,
                    "capture",
                    capture
                        .iter()
                        .map(|(id, _, l)| (*id, (*l).to_owned()))
                        .collect(),
                    cap_id,
                    move |s, v| {
                        if let Some(x) = capture.iter().find(|x| x.0 == v) {
                            s.cfg.capture_source = x.1;
                        }
                    },
                ),
            ),
            item(
                k,
                s.t("刷新率上限", "Refresh rate limit"),
                {
                    let mut options = vec![("0".to_owned(), s.t("自动（跟随屏幕）", "Auto (follow display)").to_owned())];
                    options.extend([30u32,45,60,72,90,120,144,165,180,200,240].into_iter().map(|f| (f.to_string(),format!("{f} Hz"))));
                    let current = c.desktop_fps.to_string();
                    if !options.iter().any(|(id,_)| id == &current) { options.push((current.clone(),format!("{} Hz",c.desktop_fps))); }
                    select_owned(s,k,layer,"desk-fps",options,&current,|s,id| {
                        if let Ok(fps)=id.parse::<u32>() { s.cfg.desktop_fps=if fps==0 {0} else {fps.clamp(30,pico_connect_linux::refresh_rate::MAX_DESKTOP_FPS)}; }
                    })
                },
            ),
            explained(k,s.t("动态分辨率（实验性）","Dynamic resolution (experimental)"), s.t("仅原生 Niri/NVENC，使用支持的同宽高比模式；不改变系统显示模式，重启生效。","Native Niri/NVENC only; supported same-aspect modes, unchanged OS mode. Restart to apply."),
                switch(k,c.desktop_dynamic_resolution,|s|s.cfg.desktop_dynamic_resolution=!s.cfg.desktop_dynamic_resolution)),
            explained(
                k, s.t("每屏默认目标", "Default per display"),
                s.t("TCP 实验性上限 1000 Mbps，实际吞吐取决于网络和编码器。USB 上限不变。", "Experimental TCP ceiling: 1000 Mbps. Actual throughput depends on the encoder and network. USB is unchanged."),
                Bitrate::Desktop.control(s, k),
            ),
        ],
    );

    let picture = group(
        k,
        s.t("画质", "Picture"),
        Some(info(k, s.t("实时生效", "Live"))),
        vec![
            slider_item(
                k,
                s.t("桌面锐化", "Desktop sharpening"),
                "dsharpen",
                c.desktop_sharpen_rate as f32,
                0.0..=100.0,
                1.0,
                format!("{}%", c.desktop_sharpen_rate),
                |s, v, done| {
                    s.cfg.desktop_sharpen_rate = v as u32;
                    if done {
                        s.push_config();
                    }
                },
            ),
        ],
    );
    vec![
        ("stream-desktop", s.t("桌面", "Desktop"), desktop),
        ("stream-desktop-budget", s.t("多屏码率", "Display budgets"), budget::panel(s, k)),
        ("stream-desktop-picture", s.t("桌面画质", "Desktop picture"), picture),
    ]
}

mod budget;
mod gamut;

fn qsv_color_rows(s: &Gui, k: &Kit) -> [El; 4] {
    let c = &s.cfg;
    let format_hint = if !s.modern_protocol() {
        s.t("当前 10.x 协议仅用 NV12。P010 偏好会保留，需现代协议及 HEVC。",
            "10.x uses NV12. P010 is saved for modern HEVC sessions.")
    } else if c.codec != VideoCodecType::KH265 {
        s.t("当前编码使用 NV12。P010 需切换到 HEVC，不会开启 HDR。",
            "NV12 with the current codec. P010 requires HEVC and stays SDR.")
    } else {
        s.t("原生 QSV 桌面。P010 为 10 位 SDR，不会开启 HDR。",
            "Native QSV desktop. P010 is 10-bit SDR, not HDR.")
    };
    [
        item(k, s.t("QSV 色彩矩阵", "QSV color matrix"),
            seg(k, &["BT.709", "BT.601"], Some(usize::from(c.qsv_color.bt601)),
                |s, i| s.cfg.qsv_color.bt601 = i == 1)).key("qsv-matrix"),
        gamut::preview(s, k),
        item(k, s.t("QSV 色彩范围", "QSV range"),
            seg(k, &[s.t("有限", "Limited"), s.t("全范围", "Full")],
                Some(usize::from(c.qsv_color.full_range)), |s, i| s.cfg.qsv_color.full_range = i == 1)).key("qsv-range"),
        explained(k, if !s.modern_protocol() {
            s.t("QSV 像素格式（10.x 固定 NV12）", "QSV format (10.x: NV12 only)")
        } else if c.codec == VideoCodecType::KH264 {
            s.t("QSV 像素格式（H.264 固定 NV12）", "QSV format (H.264: NV12 only)")
        } else {
            s.t("QSV 像素格式", "QSV pixel format")
        },
            format_hint,
            if s.modern_protocol() {
                seg(k, &["NV12 · 8 bit", "P010 · 10 bit"], Some(usize::from(c.qsv_color.p010)),
                    |s, i| s.cfg.qsv_color.p010 = i == 1)
            } else {
                muted(k, "NV12")
            }).key("qsv-format"),
    ]
}

fn selection_id(sel: Option<&EncoderSelection>) -> String {
    let Some(sel) = sel else {
        return "follow".to_owned();
    };
    let tag = match sel.backend {
        EncoderBackend::Auto => "auto",
        EncoderBackend::Nvenc => "nvenc",
        EncoderBackend::Qsv => "qsv",
        EncoderBackend::Vpl => "vpl",
        EncoderBackend::Vaapi => "vaapi",
        EncoderBackend::Vulkan => "vulkan",
        EncoderBackend::Svt => "svt",
        EncoderBackend::Software => "software",
    };
    match &sel.gpu {
        Some(gpu) if !gpu.is_empty() => format!("{tag}:{gpu}"),
        _ => tag.to_owned(),
    }
}

fn parse_selection_id(id: &str) -> Option<EncoderSelection> {
    if id == "follow" {
        return None;
    }
    let (tag, gpu) = match id.split_once(':') {
        Some((b, g)) if !g.is_empty() => (b, Some(g.to_owned())),
        _ => (id, None),
    };
    let backend = match tag {
        "auto" => EncoderBackend::Auto,
        "nvenc" => EncoderBackend::Nvenc,
        "qsv" => EncoderBackend::Qsv,
        "vpl" => EncoderBackend::Vpl,
        "vaapi" => EncoderBackend::Vaapi,
        "vulkan" => EncoderBackend::Vulkan,
        "svt" | "svt_hevc" | "svt-hevc" => EncoderBackend::Svt,
        "software" => EncoderBackend::Software,
        _ => return None,
    };
    Some(EncoderSelection::new(backend, gpu))
}

fn selection_label(s: &Gui, sel: &EncoderSelection) -> String {
    let backend = match sel.backend {
        EncoderBackend::Auto => s.t("自动", "Auto"),
        EncoderBackend::Nvenc => "NVIDIA NVENC",
        EncoderBackend::Qsv => "Intel QSV",
        EncoderBackend::Vpl => "Intel VPL (oneVPL)",
        EncoderBackend::Vaapi => "VA-API",
        EncoderBackend::Vulkan => "Vulkan Video",
        EncoderBackend::Svt => "Intel SVT",
        EncoderBackend::Software => s.t("软件编码", "Software"),
    };
    match &sel.gpu {
        Some(gpu) if !gpu.is_empty() => {
            format!("{backend} · {}", gpu.strip_prefix("0000:").unwrap_or(gpu))
        }
        _ => backend.to_owned(),
    }
}

fn encoder_choice_options(
    s: &Gui,
    follow_label: String,
    current: Option<&EncoderSelection>,
) -> Vec<(String, String)> {
    let mut opts = vec![
        ("follow".to_owned(), follow_label),
        ("auto".to_owned(), s.t("自动选择", "Auto").to_owned()),
    ];
    if let Some(devices) = &s.encoder_picker.devices {
        for dev in devices {
            for enc in &dev.encoders {
                let sel = EncoderSelection::new(enc.backend, dev.id.clone());
                let id = selection_id(Some(&sel));
                if !opts.iter().any(|(existing, _)| existing == &id) {
                    opts.push((id, selection_label(s, &sel)));
                }
            }
        }
    } else {
        for gpu in gpu::encoder_gpus() {
            for backend in [
                EncoderBackend::Nvenc,
                EncoderBackend::Qsv,
                EncoderBackend::Vpl,
                EncoderBackend::Vaapi,
                EncoderBackend::Vulkan,
            ] {
                if !gpu.supports(backend) {
                    continue;
                }
                let sel = EncoderSelection::new(backend, Some(gpu.id.clone()));
                let id = selection_id(Some(&sel));
                if !opts.iter().any(|(existing, _)| existing == &id) {
                    opts.push((id, selection_label(s, &sel)));
                }
            }
        }
        opts.push(("software".to_owned(), s.t("软件编码", "Software").to_owned()));
        opts.push(("svt".to_owned(), "Intel SVT".to_owned()));
    }
    if let Some(sel) = current {
        let id = selection_id(Some(sel));
        if !opts.iter().any(|(existing, _)| existing == &id) {
            opts.push((id, selection_label(s, sel)));
        }
    }
    opts
}

fn shared_panels(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
    let c = &s.cfg;
    let restart = info(k, s.t("重启服务后生效", "Applies on restart"));
    let modern = s.modern_protocol();
    let sdk1067 = c.protocol_profile(s.peer_name()) == pico_connect_linux::session::ProtocolProfile::Sdk1067;


    // ---- Encoding -------------------------------------------------------------------
    let mut enc_rows = vec![
        super::encoder_picker::control(s, k, layer),
        explained(
            k,
            s.t("HEVC 10-bit (P010)", "HEVC 10-bit (P010)"),
            s.t(
                "仅在现代协议且编码格式为 HEVC 时生效，提升渐变与暗部色深（保持 SDR）。重启生效。",
                "Active only on modern protocols with HEVC selected; improves gradients and dark detail (stays SDR). Restart to apply.",
            ),
            if !modern {
                muted(k, s.t("需现代协议", "Modern protocol required"))
            } else if c.codec != VideoCodecType::KH265 {
                muted(k, s.t("需切换到 HEVC", "Requires HEVC"))
            } else {
                switch(k, c.bit_depth_10, |s| {
                    s.cfg.bit_depth_10 = !s.cfg.bit_depth_10;
                    s.clamp_bitrate();
                })
                .key("hevc-10bit-switch")
            },
        )
        .key("hevc-10bit-row"),
    ];
    let uses_svt_hevc = (c.encoder_backend == EncoderBackend::Svt && c.codec == VideoCodecType::KH265)
        || c.vr_encoder
            .as_ref()
            .is_some_and(|e| e.backend == EncoderBackend::Svt && c.codec == VideoCodecType::KH265)
        || c.display_encoders
            .values()
            .any(|e| e.backend == EncoderBackend::Svt && c.codec == VideoCodecType::KH265);
    if uses_svt_hevc {
        enc_rows.push(crate::ui::row_pad(
            text(s.t(
                "⚠ 高内存警告：当前已选择 Intel SVT-HEVC，每路约占 2.3–3.3 GB 物理内存与 96 线程（双屏或双目 VR 约 4.6–6.6 GB）；SVT-AV1 仅约 47 MB。",
                "⚠ High memory warning: Intel SVT-HEVC uses ~2.3–3.3 GB RAM and 96 threads per stream (~4.6–6.6 GB for dual displays / stereo VR); SVT-AV1 uses ~47 MB.",
            ))
            .font(k.ty.ui)
            .color(k.c.danger.icon)
            .wrap(),
        ));
    }
    let show_routing = c.encoder_backend == EncoderBackend::Auto && c.encoder_gpu.is_none();
    let show_qsv = matches!(c.encoder_backend, EncoderBackend::Qsv | EncoderBackend::Vpl) || show_routing;
    if show_routing || c.encoder_backend == EncoderBackend::Nvenc {
        enc_rows.push(explained(k,
            s.t("NVENC 桌面 · 允许 Vulkan 转换", "NVENC desktop · Allow Vulkan conversion"),
            s.t("默认保留 DMA-BUF，已在共享内存的兼容 RGB 可直接上传。关闭则仅尝试共享内存 RGB，失败仍可用外部编码器。重启生效。",
                "Keep DMA-BUF; upload compatible shared-memory RGB directly. Off tries SHM RGB only, then external encoding. Restart to apply."),
            switch(k, c.nvenc_vulkan_fallback, |s| s.cfg.nvenc_vulkan_fallback = !s.cfg.nvenc_vulkan_fallback)
                .key("nvenc-vulkan-fallback")));
    }
    if show_qsv {
        enc_rows.extend(qsv_color_rows(s, k));
        enc_rows.push(
            explained(
                k,
                s.t("QSV 高效能旁路（VDENC）", "QSV high-efficiency bypass (VDENC)"),
                s.t(
                    "优先走 Intel 独立固定功能编码管线（VDENC），编码速度可快 2~3 倍且不占 3D/EU 算力；同时作用于桌面与 VR，硬件不支持或异常时自动回退标准管线。重启生效。",
                    "Prefer Intel's dedicated fixed-function VDENC pipeline (2-3x faster without using 3D/EU shaders) for desktop and VR. Automatically falls back to standard QSV if unsupported or on fault. Restart to apply.",
                ),
                switch(k, c.qsv_low_power, |s| s.cfg.qsv_low_power = !s.cfg.qsv_low_power)
                    .key("qsv-low-power"),
            ),
        );
    }
    if (matches!(c.encoder_backend, EncoderBackend::Qsv | EncoderBackend::Vpl)
        || (show_routing && c.encoder_routing == EncoderRouting::Nearest))
        && c.codec == VideoCodecType::KH265
    {
        enc_rows.push(crate::ui::row_pad(muted(k, s.t(
            "部分 Intel 显卡仍会输出 HEVC B 帧。若头显卡顿，请改用 H.264 (AVC)。",
            "Some Intel GPUs emit HEVC B-frames. If playback stalls, try H.264 (AVC).",
        ))));
    }
    if show_routing {
        enc_rows.push(
            explained(
                k,
                s.t("多显卡调度策略", "GPU routing policy"),
                s.t(
                    "全局统一使用上方 GPU；按屏就近则按物理接口自动分配（如直连独显口走 NVENC，内屏走 Intel QSV），VR 独立走渲染卡。",
                    "Global uses the GPU above for everything; Nearest routes each physical display to its connected DRM GPU while VR uses its render GPU.",
                ),
                seg(
                    k,
                    &[s.t("全局统一", "Global"), s.t("按屏就近（智能）", "Nearest GPU")],
                    Some(usize::from(c.encoder_routing == EncoderRouting::Nearest)),
                    |s, i| {
                        s.cfg.encoder_routing = if i == 1 {
                            EncoderRouting::Nearest
                        } else {
                            EncoderRouting::Global
                        };
                    },
                ),
            )
            .key("encoder-routing"),
        );
        let vr_follow = if c.encoder_routing == EncoderRouting::Nearest {
            s.t("跟随策略（独立走渲染卡 NVENC）", "Follow policy (auto render GPU)")
        } else {
            s.t("跟随全局", "Follow global")
        };
        let vr_current = selection_id(c.vr_encoder.as_ref());
        enc_rows.push(item(
            k,
            s.t("VR 编码显卡", "VR encoding GPU"),
            select_owned(
                s,
                k,
                layer,
                "vr-encoder",
                encoder_choice_options(s, vr_follow.to_owned(), c.vr_encoder.as_ref()),
                &vr_current,
                |s, id| {
                    s.cfg.vr_encoder = parse_selection_id(id);
                },
            ),
        ));

        let mut per_display_outputs: Vec<String> = s
            .displays_edit
            .iter()
            .filter(|d| d.display_type == DisplayType::KDisplayTypePhysical as i32)
            .map(|d| d.display_name.clone())
            .collect();
        for out in c.display_encoders.keys() {
            if !per_display_outputs.contains(out) {
                per_display_outputs.push(out.clone());
            }
        }
        for output_name in per_display_outputs {
            let connected = gpu::display_gpu(&output_name);
            let follow_label = match (c.encoder_routing, &connected) {
                (EncoderRouting::Nearest, Some(g)) => {
                    let backend = match g.preferred() {
                        EncoderBackend::Nvenc => "NVIDIA NVENC",
                        EncoderBackend::Qsv => "Intel QSV",
                        EncoderBackend::Vpl => "Intel VPL",
                        _ => "VA-API",
                    };
                    format!(
                        "{} ({backend})",
                        s.t("跟随就近", "Follow nearest")
                    )
                }
                (EncoderRouting::Nearest, None) => {
                    s.t("跟随策略（全局回退）", "Follow policy (global fallback)").to_owned()
                }
                (EncoderRouting::Global, _) => s.t("跟随全局", "Follow global").to_owned(),
            };
            let hint = match connected {
                Some(g) => format!(
                    "{} {}",
                    s.t("物理接口连接在", "Physically wired to"),
                    g.label
                ),
                None => s.t(
                    "未检测到直连 DRM 显卡接口，默认回退全局编码器",
                    "No direct DRM GPU connector detected; falls back to global encoder",
                )
                .to_owned(),
            };
            let selected_sel = c.display_encoders.get(&output_name);
            let current = selection_id(selected_sel);
            let opts = encoder_choice_options(s, follow_label, selected_sel);
            let out_key = output_name.clone();
            let title = format!("{} · {output_name}", s.t("屏幕编码卡", "Display GPU"));
            enc_rows.push(explained(
                k,
                &title,
                &hint,
                select_dynamic(
                    s,
                    k,
                    layer,
                    format!("display-encoder-{output_name}"),
                    opts,
                    &current,
                    move |s, id| {
                        if let Some(sel) = parse_selection_id(id) {
                            s.cfg.display_encoders.insert(out_key.clone(), sel);
                        } else {
                            s.cfg.display_encoders.remove(&out_key);
                        }
                    },
                ),
            ));
        }
    }
    let packet = select(
        s,
        k,
        layer,
        "packet",
        if modern {
            vec![("ext", "DynamicExtension".into()), ("dyn", "Dynamic".into()), ("raw", "Raw Annex-B".into())]
        } else if sdk1067 {
            vec![("dyn", "Dynamic · 48 B".into()), ("ext1067", s.t("DynamicExtension · 实验", "DynamicExtension · experimental").into()), ("raw", "Raw Annex-B".into())]
        } else {
            vec![("dyn", "Dynamic · 48 B".into()), ("raw", "Raw Annex-B".into())]
        },
        match c.headset_package_type(s.peer_name()) {
            PackageType::KDynamicExtension if sdk1067 => "ext1067",
            PackageType::KDynamicExtension => "ext",
            PackageType::KDynamic => "dyn",
            _ => "raw",
        },
        |s, v| {
            s.cfg.experimental_1067_dynamic_extension = v == "ext1067";
            s.cfg.package_type = match v {
                "ext" | "ext1067" => PackageType::KDynamicExtension,
                "dyn" => PackageType::KDynamic,
                _ => PackageType::KRaw,
            }
        },
    );
    let label = s.t("封装格式", "Packet format");
    enc_rows.push(if sdk1067 {
        explained(k, label, if c.experimental_1067_dynamic_extension && c.package_type == PackageType::KDynamicExtension {
            s.t("10.6.7 原生扩展封包实验模式：8-bit、基础 TLV。若头显拒绝或黑屏，停止串流并切回 Dynamic 48 B，再重启服务。",
                "10.6.7 experimental extension framing: 8-bit, basic TLVs. If rejected or black-screened, stop streaming, select Dynamic 48 B and restart.")
        } else {
            s.t("10.6.7 兼容模式：8-bit，默认 Dynamic 48 B。可显式选择实验性 DynamicExtension。",
                "10.6.7 compatibility: 8-bit, default Dynamic 48 B. Experimental DynamicExtension is available by explicit selection.")
        }, packet)
    } else { item(k, label, packet) });
    let encoding = group(k, s.t("编码", "Encoding"), Some(restart.clone()), enc_rows);

    // ---- Audio ------------------------------------------------------------------------
    let audio = group(
        k,
        s.t("音频", "Audio"),
        None,
        vec![
            item(
                k,
                s.t("电脑扬声器同时播放", "Also play on PC speakers"),
                switch(k, c.audio_keep_pc_output, |s| {
                    s.cfg.audio_keep_pc_output = !s.cfg.audio_keep_pc_output;
                    s.push_audio_routing();
                }),
            ),
            item(
                k,
                s.t("保留电脑麦克风", "Keep PC microphone"),
                switch(k, c.audio_keep_pc_mic, |s| {
                    s.cfg.audio_keep_pc_mic = !s.cfg.audio_keep_pc_mic;
                    s.push_audio_routing();
                }),
            ),
            audio_device_manager(s, k),
        ],
    );

    // ---- Host -------------------------------------------------------------------------
    let os = ["Windows", "macOS"];
    let host = group(
        k,
        s.t("主机", "Host"),
        Some(restart),
        vec![
            item(
                k,
                s.t("主机名称", "Host name"),
                TextInput::new(&s.host_name)
                    .label(s.t("主机名称", "Host name"))
                    .on_edit(|s: &mut Gui| &mut s.host_name)
                    .on_change(|s: &mut Gui, _| s.cfg.device_name = s.host_name.text.clone())
                    .width(Some(250.0))
                    .build(k)
                    .key("host-name"),
            ),
            item(
                k,
                s.t("系统类型", "Advertised OS"),
                seg(
                    k,
                    &os,
                    os.iter().position(|x| *x == c.device_os_type),
                    move |s, i| s.cfg.device_os_type = os[i].to_owned(),
                ),
            ),
            item(
                k,
                s.t("TCP 端口", "TCP port"),
                NumberField::new(&s.port_field)
                    .label(s.t("TCP 端口", "TCP port"))
                    .on_edit(|s: &mut Gui| &mut s.port_field)
                    .integer()
                    .range(0.0..=65535.0)
                    .placeholder(s.t("自动", "Auto"))
                    .on_change(|s: &mut Gui, v| s.bind_port = v.map_or(0, |v| v as u16))
                    .build(k)
                    .w(120.0)
                    .key("port"),
            ),
            item(
                k,
                s.t("网络优先策略", "Network priority"),
                seg(
                    k,
                    &[
                        s.t("有线优先 (LAN)", "Wired first (LAN)"),
                        s.t("无线优先", "Wireless first"),
                        s.t("仅限有线", "Wired only"),
                        s.t("仅限无线", "Wireless only"),
                    ],
                    Some(match c.network_priority {
                        NetworkPriority::WiredFirst => 0,
                        NetworkPriority::WirelessFirst => 1,
                        NetworkPriority::WiredOnly => 2,
                        NetworkPriority::WirelessOnly => 3,
                    }),
                    |s, i| {
                        let p = match i {
                            1 => NetworkPriority::WirelessFirst,
                            2 => NetworkPriority::WiredOnly,
                            3 => NetworkPriority::WirelessOnly,
                            _ => NetworkPriority::WiredFirst,
                        };
                        s.cfg.network_priority = p;
                        s.enable_usb = p != NetworkPriority::WirelessOnly;
                    },
                ),
            ),
            item(
                k,
                s.t("USB 连接", "USB connection"),
                switch(k, s.enable_usb, |s| {
                    s.enable_usb = !s.enable_usb;
                    if !s.enable_usb && s.cfg.network_priority != NetworkPriority::WiredFirst {
                        s.cfg.network_priority = NetworkPriority::WirelessOnly;
                    } else if s.cfg.network_priority == NetworkPriority::WirelessOnly {
                        s.cfg.network_priority = NetworkPriority::WiredFirst;
                    }
                }),
            ),
        ],
    );

    vec![
        ("stream-encoding", s.t("编码", "Encoding"), encoding),
        ("stream-audio", s.t("音频", "Audio"), audio),
        ("stream-host", s.t("主机", "Host"), host),
    ]
}

pub(crate) fn apply_profile(s: &mut Gui) {
    // Keep the user-selected protocol version; loading a tuning preset is independent.
    s.cfg.codec = VideoCodecType::KH265;
    s.cfg.bit_depth_10 = false;
    s.cfg.encoder_backend = EncoderBackend::Auto;
    s.cfg.encoder_gpu = None;
    s.cfg.encoder_routing = EncoderRouting::Global;
    s.cfg.display_encoders.clear();
    s.cfg.vr_encoder = None;
    s.cfg.package_type = PackageType::KDynamicExtension; // Automatically falls back on 10.6.6 / 10.6.7.
    s.cfg.experimental_1067_dynamic_extension = false;
    s.cfg.vr_width = pico_connect_linux::session::P4U_PER_EYE_RES;
    s.cfg.vr_height = pico_connect_linux::session::P4U_PER_EYE_RES;
    s.cfg.vr_resolution_preset = "p4u".into();
    s.cfg.vr_fps = 90;
    s.cfg.vr_bitrate_kbps = pico_connect_linux::session::P4U_TCP_DEFAULT_MAX_BITRATE_KBPS;
    s.cfg.p4u_tcp_max_bitrate_kbps = pico_connect_linux::session::P4U_TCP_DEFAULT_MAX_BITRATE_KBPS;
    s.cfg.dpvr_mode = false;
    s.cfg.asw_enabled = false;
    s.cfg.frame_buffer = false;
    s.cfg.stream_live_gaze = false;
    s.cfg.enable_eye_tracking = false;
    s.cfg.enable_face_tracking = false;
    s.cfg.enable_hand_tracking = true;
    s.cfg.desktop_fps = pico_connect_linux::refresh_rate::DEFAULT_DESKTOP_FPS;
    s.cfg.nvenc_vulkan_fallback = true;
    s.cfg.qsv_low_power = true;
    s.cfg.qsv_color = Default::default();
    s.cfg.desktop_bitrate_kbps = 30_000;
    s.cfg.desktop_budget = Default::default();
    s.clamp_bitrate();
    s.sync_fields();
}



#[cfg(test)]
mod bitrate_ui_tests {
    use super::*;
    use pico_connect_linux::session::MAX_DESKTOP_BITRATE_KBPS;

    #[test]
    fn high_vr_presets_use_nested_hundred_families() {
        let steps = |base, max| vr_bitrate_variants(base, max).collect::<Vec<_>>();
        assert_eq!(steps(20, 1200), [30, 40, 50, 60, 70, 80, 90]);
        assert_eq!(steps(900, 952), [910, 920, 930, 940, 950]);
        assert_eq!(steps(1000, 1200), [1010, 1020, 1030, 1040, 1050, 1060, 1070, 1080, 1090]);
        assert!(steps(1200, 1200).is_empty());
    }

    #[test]
    fn precise_input_and_lowered_stereo_limit_stay_in_sync() {
        assert_eq!(mbps_to_kbps(912.345, 20_000, 970_000), 912_345);
        assert_eq!(mbps_to_kbps(1001.0, 5_000, MAX_DESKTOP_BITRATE_KBPS), 1_000_000);
        assert_eq!(mbps_to_kbps(0.0, 5_000, MAX_DESKTOP_BITRATE_KBPS), 5_000);
        let mut gui = Gui::new(true);
        gui.cfg.vr_bitrate_kbps = 1_100_000;
        gui.cfg.p4u_tcp_max_bitrate_kbps = 1_050_000;
        set_vr_total_mbps(&mut gui, 970);
        assert_eq!(gui.cfg.p4u_tcp_max_bitrate_kbps, 970_000);
        assert_eq!(gui.wifi_vr_bitrate_field.value(), Some(970.0));
    }
}
