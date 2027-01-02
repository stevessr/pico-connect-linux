use rune::{El, col, row, text};
use rune_kit::{Kit, NumberField};

use pico_connect_linux::vr::session::VrFrameSource;

use crate::actions::VrChange;
use crate::state::Gui;
use crate::ui::{explained, group, info, item, item_block, muted, seg, select_owned, slider_item, switch};

use super::{Bitrate, Panel, show_wifi_cap};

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

const COLOR_MODES: [(&str, &str, &str); 4] = [
    ("default", "默认", "Default"),
    ("vivid", "鲜艳", "Vivid"),
    ("bright", "明亮", "Bright"),
    ("natural", "自然", "Natural"),
];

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

fn set_vr_total_mbps(s: &mut Gui, mbps: u32) {
    s.cfg.vr_bitrate_kbps = mbps.saturating_mul(1000).clamp(20_000, s.cfg.max_vr_bitrate_kbps());
    s.clamp_bitrate();
}

pub(super) fn vr_panels(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
    let c = &s.cfg;
    let live = info(k, s.t("实时生效", "Live"));
    // ---- VR ---------------------------------------------------------------------------
    use pico_connect_linux::headset::PeerProtocol;
    let protocol = if s.modern_protocol() { PeerProtocol::Modern } else { PeerProtocol::Connect10 };
    let warnings = pico_connect_linux::vr::aadt::unofficial_settings(
        protocol, (c.vr_width, c.vr_height), c.vr_fps, c.codec, c.vr_bitrate_kbps,
    );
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
            .children(warnings.iter().filter(|_| !c.dpvr_mode)
                .map(|(en, zh)| crate::ui::warning(k, s.t(zh, en).to_owned())))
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
                        if let Ok(fps) = id.parse::<u32>()
                            && REFRESH.contains(&fps) { s.cfg.vr_fps = fps; s.apply_vr(VrChange::RefreshRate); }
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
                    muted(k, s.t("Fixed-AADT（无眼动）", "Fixed-AADT (no eye tracking)"))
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
            if s.modern_protocol() {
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
                )
            } else {
                item(
                    k,
                    "Gamma",
                    muted(k, s.t("10.6.x 协议不支持", "Not supported by 10.6.x protocol")),
                )
            },
            if s.modern_protocol() {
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
                )
            } else {
                item(
                    k,
                    s.t("色彩", "Color"),
                    muted(k, s.t("10.6.x 协议不支持", "Not supported by 10.6.x protocol")),
                )
            },
        ],
    );

    vec![
        ("stream-vr", "VR", vr),
        ("stream-picture", s.t("VR 画质", "VR picture"), picture),
    ]
}

#[cfg(test)]
mod bitrate_ui_tests {
    use super::*;
    use super::super::mbps_to_kbps;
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
