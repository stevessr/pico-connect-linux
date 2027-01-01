use rune::{Drag, El, Phase, Tx, col, el, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit, NumberField};
use pico_connect_linux::desktop::input::{CursorPolicy, DesktopInputTuning};

use pico_connect_linux::desktop::pch_portal::PchEdge;

use crate::state::Gui;
use crate::ui::{Pipe, Tone, explained, info, group, item, mono, muted, page, pill, row_pad, seg, select, select_owned, slider_item, switch};

const EDGES: [PchEdge; 5] = [
    PchEdge::All,
    PchEdge::Right,
    PchEdge::Left,
    PchEdge::Top,
    PchEdge::Bottom,
];
const PREVIEW_W: f32 = 560.0;
const PREVIEW_H: f32 = 170.0;

pub fn view(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> crate::ui::PageContent {
    let c = &s.cfg;
    let is_niri = pico_connect_linux::desktop::backend::primary().name() == "niri";
    let desktop_type = pico_connect_linux::desktop::backend::session_name();
    let environment = group(k, s.t("桌面环境", "Desktop environment"), None, vec![item(k, s.t("检测到的会话", "Detected session"), muted(k, desktop_type))]);
    let restart = || info(k, s.t("重启服务后生效", "Applies on restart"));
    // ---- Edge crossing -----------------------------------------------------------------
    let on = s.cfg.pch_edge_capture;
    let state = if !on {
        pill(k, s.t("未启用", "Off"), Tone::Idle)
    } else if !s.running() {
        pill(
            k,
            s.t("服务启动后生效", "Starts with the service"),
            Tone::Idle,
        )
    } else if s.st.pch_active {
        pill(k, s.t("光标在头显中", "Cursor in headset"), Tone::Good)
    } else if s.edge_armed {
        pill(k, s.t("已就绪", "Armed"), Tone::Busy)
    } else {
        pill(k, s.t("未就绪", "Not armed"), Tone::Bad)
    };
    let edge_labels = [
        s.t("全部", "All"),
        s.t("右", "Right"),
        s.t("左", "Left"),
        s.t("上", "Top"),
        s.t("下", "Bottom"),
    ];
    let mut status = row().w_full().center_y().child(state).child(spacer());
    if on && s.running() && s.edge_armed {
        status = status.child(
            Button::new(s.t("释放光标", "Release cursor"))
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut Gui| s.release_cursor())
                .build(k),
        );
    }
    let mut edge_rows = vec![
        item(
            k,
            s.t("边缘穿越", "Edge crossing"),
            switch(k, on, |s| {
                let on = !s.cfg.pch_edge_capture;
                s.set_edge_capture(on)
            }),
        ),
        item(
            k,
            s.t("触发边缘", "Trigger edge"),
            seg(
                k,
                &edge_labels,
                EDGES.iter().position(|e| *e == s.cfg.pch_edge),
                |s, i| s.set_edge(EDGES[i]),
            ),
        ),
        row_pad(status),
    ];
    if is_niri && s.supports_pch() {
        let hint = if !c.experimental_niri_pch {
            Some(s.t(
                "Niri 不支持标准 InputCapture Portal，请同时开启下方「实验性 Niri 反向键鼠共享」。",
                "Niri does not expose InputCapture Portal; also enable \"Experimental Niri reverse input\" below.",
            ))
        } else if !on {
            Some(s.t(
                "已启用实验性 Niri 反向键鼠共享，请同时开启上方「边缘穿越」才会启动（Ctrl+Alt+Esc 释放；退化为 evdev 时按 Ctrl+Alt+P 切换）。",
                "Experimental Niri reverse input is enabled; turn on \"Edge crossing\" above to arm it (Ctrl+Alt+Esc releases; Ctrl+Alt+P toggles evdev fallback).",
            ))
        } else if !c.pch_enabled {
            Some(s.t(
                "请先开启桌面键鼠共享总开关（PCH），边缘穿越才会生效。",
                "Enable PC-to-headset mouse/keyboard sharing (PCH) for edge crossing to activate.",
            ))
        } else {
            None
        };
        if let Some(msg) = hint {
            edge_rows.push(row_pad(info(k, msg)));
        }
    }
    if on && s.running() && !s.st.pch_portal_status.is_empty() {
        edge_rows.push(row_pad(mono(k, s.st.pch_portal_status.clone())));
    }
    let edge = group(
        k,
        s.t("边缘穿越", "Edge crossing"),
        Some(crate::ui::tag(k, "Ctrl+Alt+Esc")),
        edge_rows,
    );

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
    if let Some(name) = &c.primary_display
        && !primary_options.iter().any(|(id, _)| id == &primary_current) {
            primary_options.push((primary_current.clone(), format!("{} · {}", name, s.t("未检测到", "Not detected"))));
        }
    let mut touch_options = vec![
        ("adaptive".to_owned(), s.t("按屏幕自适应", "Adapt to target display").to_owned()),
        ("primary".to_owned(), s.t("主显示器 / 环境变量", "Primary / environment").to_owned()),
    ];
    touch_options.extend(primary_options.iter().filter(|(id,_)| id.starts_with("output:")).cloned());
    let touch_current = match c.touch_output.as_deref() {
        Some(v) if v.eq_ignore_ascii_case("auto") => "adaptive".to_owned(),
        Some(v) if !v.trim().is_empty() => format!("output:{v}"),
        _ => "primary".to_owned(),
    };
    if !touch_options.iter().any(|(id,_)| id == &touch_current) {
        touch_options.push((touch_current.clone(), format!("{} · {}", c.touch_output.as_deref().unwrap_or_default(), s.t("未检测到", "Not detected"))));
    }
    let mut settings_rows = vec![
        item(k, s.t("主显示器", "Primary output"),
            select_owned(s, k, layer, "p4u-primary-output", primary_options, &primary_current, |s, id| {
                s.cfg.primary_display = id.strip_prefix("output:").map(str::to_owned);
                s.sync_fields();
            })),
        item(k, s.t("Niri 原生触摸", "Niri native touch"), seg(k, &[s.t("自动", "Auto"), s.t("鼠标", "Mouse"), s.t("触摸", "Touch")],
            Some(match c.touch_enabled { None => 0, Some(false) => 1, Some(true) => 2 }), |s, i| s.cfg.touch_enabled = match i { 1 => Some(false), 2 => Some(true), _ => None })),
        explained(k, s.t("原生触摸输出", "Native touch output"), s.t("自适应：Niri 单屏使用原生触摸，多屏按目标屏幕使用指针；指定输出需与 Niri 的 touch map-to-output 一致。", "Adaptive: native touch on one Niri output, target-aware pointer on multiple outputs; fixed output must match Niri touch map-to-output."),
            select_owned(s, k, layer, "p4u-touch-output", touch_options, &touch_current, |s, id| {
                s.cfg.touch_output = if id == "adaptive" { Some("auto".into()) }
                    else { id.strip_prefix("output:").map(str::to_owned) };
                // Selecting an output is an explicit opt-in, unless the user
                // has explicitly disabled native touch.
                if id != "primary" && s.cfg.touch_enabled.is_none() { s.cfg.touch_enabled = Some(true); }
            })),
    ];
    if !is_niri { settings_rows.truncate(1); }
    else if s.supports_pch() {
        settings_rows.push(explained(
            k,
            s.t("实验性 Niri 反向键鼠共享", "Experimental Niri reverse input"),
            s.t(
                "需同时开启上方「边缘穿越」，切换立即生效。优先使用 Wayland 原生边缘捕获（自动随虚拟屏变化重建），连续锁定失败时退化为 evdev（Ctrl+Alt+P 切换）。",
                "Requires \"Edge crossing\" above and applies immediately. Uses Wayland native edge capture (rebuilt when outputs change), falling back to evdev (Ctrl+Alt+P) after repeated lock timeouts.",
            ),
            switch(k, c.experimental_niri_pch, |s| s.set_experimental_niri_pch(!s.cfg.experimental_niri_pch)),
        ));
    }
    let settings = group(k, s.t("多屏与触控", "Multiple displays & touch"), Some(restart()), settings_rows);
    let keys = [("none", None, s.t("禁用", "Disabled")), ("esc", Some(1), "Esc"), ("backspace", Some(14), "Backspace"), ("enter", Some(28), "Enter"), ("tab", Some(15), "Tab"), ("back", Some(158), "Back")];
    let key_id = keys.iter().find(|v| v.1 == c.back_button_key).map_or("custom", |v| v.0);
    let mut options: Vec<(&'static str, String)> = keys.iter().map(|v| (v.0, v.2.to_owned())).collect();
    if key_id == "custom" { options.push(("custom", format!("evdev {}", c.back_button_key.unwrap_or_default()))); }
    let keyboard_note = s.t(
        "头显请求屏幕键盘：KWin 使用系统输入法，niri / wlroots 使用已安装的 wvkbd。未安装时保持普通键盘透传。",
        "Headset screen-keyboard requests use KWin input method or installed wvkbd on niri/wlroots. Normal keyboard passthrough remains available without an OSK.",
    );
    let ms = c.desktop_input_tuning.as_ref().map_or_else(|| DesktopInputTuning::default().long_press_ms, |t| t.long_press_ms);
    let mouse = group(k, s.t("鼠标", "Mouse"), None, vec![
        cursor_policy_row(s, k),
        slider_item(k, s.t("长按右键阈值", "Long press for right click"), "p4u-long-press",
            ms as f32, 100.0..=2000.0, 1.0, format!("{ms} ms"), |s, v, _| {
                s.cfg.desktop_input_tuning.get_or_insert_with(Default::default).long_press_ms = v as u64;
            }),
        explained(k, s.t("测量长按", "Measure duration"),
            s.t("按住按钮，松开后设置为实测时间（100–2000 ms）。移出取消。测量将开启 GUI 输入配置。",
                "Hold, then release to set 100–2000 ms and enable GUI input tuning. Drag outside to cancel."),
            measure_button(s, k)),
    ]);
    let mut input = vec![
        item(k, s.t("系统返回键映射", "System Back key"), select(s, k, layer, "p4u-back-key", options, key_id, |s, id| {
            if id != "custom" && let Ok(key) = pico_connect_linux::desktop::input::parse_back_button_key(id) { s.cfg.back_button_key = key; }
        })),
        explained(k, s.t("GUI 覆盖输入参数", "Override input tuning in GUI"), s.t("关闭时保留 PICO_JOYSTICK_* / PICO_LONG_PRESS_MS 环境配置。改键会自动开启覆盖。","Off uses PICO_JOYSTICK_* / PICO_LONG_PRESS_MS. Editing a binding enables overrides."), switch(k, c.desktop_input_tuning.is_some(), |s| {
            s.cfg.desktop_input_tuning = if s.cfg.desktop_input_tuning.is_some() { None } else { Some(DesktopInputTuning::default()) };
        })),
    ];
    // Controller map is shown even with environment defaults; choosing a
    // binding enables the saved GUI override.
    input.extend(super::controllers::rows(s, k, layer));
    let mut tuning = vec![];
    if let Some(t) = &c.desktop_input_tuning {
        if t.stick_flick.contains(&true) {
            for (stage, (label, key)) in [
                (s.t("拨出时限（中位 → 90%）", "Outward (center → 90%)"), "flick-out-ms"),
                (s.t("回中时限（90% → 中位）", "Return (90% → center)"), "flick-back-ms"),
            ].into_iter().enumerate() {
                let ms = t.stick_flick_limits_ms[stage];
                tuning.push(slider_item(k, label, key, ms as f32, 40.0..=1500.0, 5.0, format!("{ms} ms"),
                    move |s,v,_| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.stick_flick_limits_ms[stage] = v as u64; } }));
            }
            for (side, enabled) in t.stick_flick.into_iter().enumerate() {
                if !enabled || s.flick_calibration.as_ref().is_some_and(|c| c.side != side) { continue; }
                let action = if s.flick_calibration.is_some() { s.t("取消测量", "Cancel") } else { s.t("拨一下测时间", "Measure one flick") };
                let name = if side == 0 { s.t("左摇杆", "Left stick") } else { s.t("右摇杆", "Right stick") };
                tuning.push(explained(k, name, s.t("10 秒内拨至 90% 再回中。两段实测各加 25 ms（40–1500 ms），双手共用。任一段超时恢复普通滚动。", "Flick within 10 s. Both hands use each measured stage +25 ms (40–1500 ms). Either timeout resumes scrolling."),
                    Button::new(action).variant(ButtonVariant::Outline).on_press(move |s: &mut Gui| s.calibrate_flick(side))
                        .build(k).key(if side == 0 { "measure-left" } else { "measure-right" })));
            }
            tuning.push(explained(k, s.t("快速拨动旧轴兼容", "Legacy flick axes"), s.t("默认 +X 向右，+Y 向上。仅旧式 −Y 向右、−X 向上时开启，不影响滚动。", "Default +X right, +Y up. Enable only for −Y right, −X up. Independent of scrolling."),
                switch(k, t.stick_flick_legacy_axes, |s| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.stick_flick_legacy_axes = !t.stick_flick_legacy_axes; } }).key("legacy-flick-axes")));
        }
        tuning.push(item(k, s.t("左右手柄共用响应参数", "Share stick response"),
            switch(k, !t.split_sticks, |s| {
                if let Some(t) = &mut s.cfg.desktop_input_tuning {
                    t.split_sticks = !t.split_sticks;
                    if t.split_sticks { let _ = t.profile_mut(0); }
                }
            }).key("share-response")));
        if t.split_sticks {
            tuning.push(item(k, s.t("调整手柄", "Adjust controller"),
                seg(k, &[s.t("左手柄", "Left"), s.t("右手柄", "Right")], Some(s.stick_side),
                    |s, i| s.stick_side = i).key("stick-side")));
        }
        let side = s.stick_side;
        let t = t.profile(side);
        tuning.extend([
            slider_item(k, s.t("摇杆死区", "Stick deadzone"), "p4u-stick-deadzone",t.stick_deadzone as f32,0.0..=0.8,0.05,format!("{:.0}%",t.stick_deadzone*100.0),move |s,v,_| {if let Some(t)=&mut s.cfg.desktop_input_tuning {t.profile_mut(side).stick_deadzone=v as f64;}}),
            super::curve::editor(s, k, t, side),
            slider_item(k, s.t("滚动速度", "Scroll speed"), "p4u-scroll-speed", t.scroll_speed as f32, 0.1..=5.0, 0.1, format!("{:.1}×", t.scroll_speed), move |s, v, _| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.profile_mut(side).scroll_speed = v as f64; } }),
            slider_item(k, s.t("长推加速上限", "Held-stick acceleration"), "p4u-scroll-accel", t.scroll_acceleration as f32, 1.0..=10.0, 0.5, format!("{:.1}×", t.scroll_acceleration), move |s, v, _| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.profile_mut(side).scroll_acceleration = v as f64; } }),
            item(k, s.t("反转纵向滚动", "Invert vertical scrolling"), switch(k, t.invert_scroll_y, move |s| { if let Some(t) = &mut s.cfg.desktop_input_tuning { let p = t.profile_mut(side); p.invert_scroll_y = !p.invert_scroll_y; } })),
            item(k, s.t("摇杆轴映射", "Stick axes"), seg(k, &[s.t("自动", "Auto"), s.t("正常", "Normal"), s.t("交换", "Swapped")], Some(match t.swap_axes { None => 0, Some(false) => 1, Some(true) => 2 }), move |s, i| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.profile_mut(side).swap_axes = match i { 1 => Some(false), 2 => Some(true), _ => None }; } })),
        ]);
    }
    let input_hint = format!("{}\n{keyboard_note}", s.t("改键实时生效。", "Bindings apply live."));
    let input = group(k, s.t("手柄", "Controllers"), Some(info(k, &input_hint)), input);
    let displays = display_manager(s, k);
    let virtual_title = s.t("虚拟显示器", "Virtual displays");

    // ---- Touch pad ---------------------------------------------------------------------
    let pad = col()
        .w_full()
        .h(150.0)
        .radius(10.0)
        .center()
        .gap(6.0)
        .border(
            1.0,
            if s.pad_active {
                k.c.bg_accent
            } else {
                k.c.border_base
            },
        )
        .border_dash(if s.pad_active { 0.0 } else { 5.0 }, 4.0)
        .fill(if s.pad_active {
            k.c.bg_accent.alpha(0.10)
        } else {
            k.c.layer_02
        })
        .child(
            text(
                if s.pad_active {
                    s.t(
                        "拖动移动光标  轻点单击  右键菜单  滚轮滚动",
                        "Drag to move   Tap to click   Right-click   Scroll",
                    )
                } else {
                    s.t("点击接管头显光标", "Click to control the headset cursor")
                }
                .to_owned(),
            )
            .font(k.ty.ui)
            .color(if s.pad_active {
                k.c.text_base
            } else {
                k.c.text_muted
            }),
        )
        .on_drag(|s: &mut Gui, d: &mut Drag, _: &mut Tx| match d.phase {
            Phase::Down => s.pad_last = (0.0, 0.0),
            Phase::Move => {
                if s.pad_active {
                    let (lx, ly) = s.pad_last;
                    s.pad_move(d.dx - lx, d.dy - ly);
                    s.pad_last = (d.dx, d.dy);
                }
            }
            Phase::Up => {
                let moved = d.dx.abs() + d.dy.abs() > 3.0;
                if !s.pad_active {
                    s.set_pad_active(true);
                } else if !moved {
                    s.pad_click(0);
                }
            }
        })
        .on_secondary_press(|s: &mut Gui, _, _: &mut Tx| {
            if s.pad_active {
                s.pad_click(1)
            }
        })
        .on_middle_press(|s: &mut Gui, _| {
            if s.pad_active {
                s.pad_click(2)
            }
        })
        .on_wheel(|s: &mut Gui, e, _| {
            if s.pad_active {
                s.pad_scroll(e.dy);
            }
            s.pad_active
        })
        .key("pad");
    let pad_toggle = Button::new(if s.pad_active {
        s.t("释放 (Esc)", "Release (Esc)")
    } else {
        s.t("接管", "Activate")
    })
    .variant(if s.pad_active {
        ButtonVariant::Outline
    } else {
        ButtonVariant::Ghost
    })
    .on_press(|s: &mut Gui| {
        let a = !s.pad_active;
        s.set_pad_active(a)
    })
    .build(k);
    let touch = group(
        k,
        s.t("触控板", "Touch pad"),
        None,
        vec![
            col()
                .w_full()
                .padding(16.0)
                .gap(12.0)
                .child(pad)
                .child(row().w_full().child(spacer()).child(pad_toggle)),
        ],
    );

    let mut sections = vec![
        ("desktop-environment", s.t("桌面环境", "Desktop environment"), environment),
        ("desktop-displays", s.t("显示器管理", "Display management"), displays),
        ("desktop-virtual", virtual_title, virtual_displays(s, k, layer, virtual_title)),
        ("desktop-touch", s.t("多屏与触控", "Displays & touch"), settings),
        ("desktop-mouse", s.t("鼠标", "Mouse"), mouse),
        ("desktop-input", s.t("手柄", "Controllers"), input),
    ];
    if !tuning.is_empty() {
        let label = s.t("摇杆与滚动", "Stick & scrolling");
        sections.push(("desktop-stick", label, group(k, label, Some(info(k, s.t("实时生效", "Applies live"))), tuning)));
    }
    if s.supports_pch() {
        sections.push(("desktop-edge", s.t("边缘穿越", "Edge crossing"), edge));
        sections.push(("desktop-pad", s.t("触控板", "Touch pad"), touch));
    }
    page(
        k,
        s.t("桌面与键鼠", "Desktop & Input"),
        None,
        sections,
    )
}

fn cursor_policy_row(s: &Gui, k: &Kit) -> El {
    let policy = s.cfg.cursor_policy
        .or_else(CursorPolicy::platform_override)
        .unwrap_or_else(|| CursorPolicy::for_touch_mode(s.cfg.desktop_touch));
    let title = s.t("光标策略", "Cursor policy");
    let selector = seg(
        k,
        &[s.t("始终跟随", "Always follow"), s.t("仅操控时", "On input")],
        Some(usize::from(policy == CursorPolicy::OnInput)),
        |s, index| {
            let policy = if index == 0 { CursorPolicy::Always } else { CursorPolicy::OnInput };
            s.cfg.cursor_policy = Some(policy);
            if let Some(handle) = &s.core.handle {
                handle.set_cursor_policy(policy);
            }
        },
    ).key("cursor-policy").label(title);
    let hint = match policy {
        CursorPolicy::Always => s.t("射线悬停时，电脑光标也会跟随。", "The PC cursor follows the ray even while hovering."),
        CursorPolicy::OnInput => s.t("仅在点击、拖动或滚动时移动电脑光标。", "Move the PC cursor only on click, drag or scroll."),
    };
    let label = row().center_y().gap(8.0)
        .child(text(title).font(k.ty.ui).color(k.c.text_base))
        .child(info(k, &format!("{} · {hint}", s.t("实时生效", "Live"))));
    row_pad(row().w_full().center_y().gap(12.0)
        .child(label).child(spacer())
        .child(selector))
}

// Despite the protocol field name, refresh_rate_khz contains millihertz.
fn refresh_label(millihertz: i32) -> String {
    if millihertz <= 0 { return "— Hz".into(); }
    let hz = format!("{:.3}", millihertz as f64 / 1000.0);
    format!("{} Hz", hz.trim_end_matches('0').trim_end_matches('.'))
}

/// Unified physical and virtual display management.
fn display_manager(s: &Gui, k: &Kit) -> El {
    let mut disp_rows = vec![
        item(
            k,
            s.t(
                "触屏输入（扳机 / 捏合按触摸处理）",
                "Touch input (trigger / pinch act as touch)",
            ),
            switch(k, s.cfg.desktop_touch, |s| {
                s.cfg.desktop_touch = !s.cfg.desktop_touch;
                s.push_touch_input();
            }),
        ),
        item(
            k,
            s.t("同步系统显示布局", "Sync system display layout"),
            switch(k, s.cfg.sync_layout_to_os, |s| {
                s.cfg.sync_layout_to_os = !s.cfg.sync_layout_to_os;
                s.push_sync_layout_to_os();
            }),
        ),
    ];
    if s.supports_clipboard() {
        disp_rows.insert(
            0,
            item(
                k,
                s.t("剪贴板双向共享", "Bidirectional clipboard sharing"),
                switch(k, s.cfg.desktop_clipboard, |s| {
                    s.cfg.desktop_clipboard = !s.cfg.desktop_clipboard;
                    if let Some(h) = &s.core.handle {
                        h.set_desktop_clipboard(s.cfg.desktop_clipboard);
                    }
                    s.push_config();
                })
                .key("desktop-clipboard-switch"),
            ),
        );
    }
    if s.supports_pch() {
        disp_rows.insert(
            0,
            item(
                k,
                s.t("键鼠共享", "Keyboard & mouse sharing"),
                switch(k, s.cfg.pch_enabled, |s| {
                    s.cfg.pch_enabled = !s.cfg.pch_enabled;
                    s.push_pch_enabled();
                }),
            ),
        );
    }
    disp_rows.push(row().w_full().padding(16.0).justify_center().child(layout_preview(s, k)));
    for (i, d) in s.displays_edit.iter().enumerate() {
        let (w, h) = d
            .current_resolution
            .as_ref()
            .map_or((1920, 1080), |r| (r.width as u32, r.height as u32));
        let virt = d.display_type
            == pico_connect_linux::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePicoVirtual
                as i32
            || d.display_id.starts_with("virtual-");
        let Some((fx, fy)) = s.origin_fields.get(i) else {
            continue;
        };
        let field = |f: &rune_kit::NumberFieldState, x: bool| {
            NumberField::new(f)
                .label(format!("{} · {}", d.display_name, if x { "X" } else { "Y" }))
                .on_edit(move |s: &mut Gui| {
                    let p = &mut s.origin_fields[i];
                    if x { &mut p.0 } else { &mut p.1 }
                })
                .integer()
                .step(10.0)
                .prefix(if x { "X " } else { "Y " })
                .on_change(move |s: &mut Gui, v| {
                    if let (Some(v), Some(d)) = (v, s.displays_edit.get_mut(i)) {
                        if x {
                            d.origin_x = v as f32
                        } else {
                            d.origin_y = v as f32
                        }
                    }
                })
                .build(k)
                .w(104.0)
                .key(format!("origin-{i}-{x}"))
        };
        let mut r = row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(crate::ui::dot(
                if virt { k.c.bg_accent } else { k.c.text_faint },
                7.0,
            ))
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        text(d.display_name.clone())
                            .w_full().wrap()
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base),
                    )
                    .child(muted(k, format!("{}   {w}×{h} · {}", d.display_id, refresh_label(d.refresh_rate_khz))).w_full().wrap()),
            )
            .child(field(fx, true))
            .child(field(fy, false));
        if virt {
            let id = d.display_id.clone();
            r = r.child(
                Button::new(s.t("关闭", "Close"))
                    .variant(ButtonVariant::Ghost)
                    .on_press(move |s: &mut Gui| s.close_virtual_display(id.clone()))
                    .build(k),
            );
        }
        disp_rows.push(row_pad(r).key(format!("display-{}", d.display_id)));
    }
    disp_rows.push(row_pad(
        row()
            .w_full()
            .flex_wrap()
            .gap(8.0)
            .child(
                Button::new(s.t("同步到头显", "Send to headset"))
                    .variant(ButtonVariant::Submit)
                    .on_press(|s: &mut Gui| s.sync_layout_to_hmd())
                    .build(k),
            )
            .child(
                Button::new(s.t("应用到桌面", "Apply to desktop"))
                    .variant(ButtonVariant::Outline)
                    .on_press(|s: &mut Gui| s.apply_layout_to_os())
                    .build(k),
            )
            .child(
                Button::new(s.t("重新检测", "Rescan"))
                    .variant(ButtonVariant::Ghost)
                    .on_press(|s: &mut Gui| s.rescan_displays())
                    .build(k),
            )
            .child(
                Button::new(s.t("选择共享的显示器", "Choose shared monitors"))
                    .variant(ButtonVariant::Ghost)
                    .on_press(|s: &mut Gui| s.reselect_monitors())
                    .build(k),
            ),
    ));
    group(k, s.t("显示器管理", "Display management"), None, disp_rows)
}

const VIRTUAL_PRESET_GROUPS: [(&str, &str, &[(u32, u32)]); 5] = [
    ("16:9", "16:9", &[(1920, 1080), (2560, 1440)]),
    ("16:10", "16:10", &[(1920, 1200), (2560, 1600)]),
    ("21:9", "21:9", &[(2560, 1080), (3440, 1440), (3840, 1600)]),
    ("1:1", "1:1", &[(2160, 2160)]),
    ("竖屏", "Portrait", &[(1200, 1920)]),
];

fn virtual_displays(s: &Gui, k: &Kit, layer: &mut Vec<El>, title: &str) -> El {
    let niri = pico_connect_linux::desktop::backend::primary().name() == "niri";
    let fps = s.cfg.virtual_display_fps.clamp(60, 165);
    let presets = col().w_full().gap(6.0).children(
        VIRTUAL_PRESET_GROUPS.into_iter().map(|(zh, en, sizes)| {
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(muted(k, s.t(zh, en)).w(58.0))
                .child(row().grow(1.0).min_w(0.0).flex_wrap().gap(8.0).children(
                    sizes.iter().copied().map(|(w, h)| {
                        Button::new(format!("{w}×{h}"))
                            .variant(ButtonVariant::Outline)
                            .on_press(move |s: &mut Gui| s.create_virtual_display_with_mode(w, h, fps))
                            .build(k)
                            .key(format!("virtual-preset-{w}-{h}"))
                    }),
                ))
        }),
    );
    let mut disp_rows = vec![row_pad(
        col().w_full().gap(8.0)
            .child(muted(k, format!("{} · {fps} Hz", s.t("快速创建", "Quick create"))))
            .child(presets),
    )];
    if niri && !s.niri_virtuals.is_empty() {
        let disabled: Vec<String> = s
            .niri_virtuals
            .iter()
            .filter_map(|(name, active)| active.is_none().then(|| name.clone()))
            .collect();
        if !disabled.is_empty() {
            let btns = row().w_full().flex_wrap().gap(8.0).children(
                disabled.into_iter().map(|name| {
                    let label = format!("{} · {}", name, s.t("启用", "Enable"));
                    let key = format!("enable-existing-{name}");
                    Button::new(label)
                        .variant(ButtonVariant::Outline)
                        .on_press(move |s: &mut Gui| s.enable_existing_virtual_display(name.clone()))
                        .build(k)
                        .key(key)
                }),
            );
            disp_rows.push(row_pad(
                col()
                    .w_full()
                    .gap(8.0)
                    .child(muted(
                        k,
                        s.t(
                            "系统已有未启用的虚拟屏（点击可直接启用）",
                            "Existing disabled virtual outputs (click to enable)",
                        ),
                    ))
                    .child(btns),
            ));
        }
    }
    let mut custom = row().w_full().center_y().flex_wrap().gap(8.0);
    if niri {
        let toggle = if s.virtual_options_open {
            s.t("收起设置", "Hide settings")
        } else {
            s.t("自定义", "Customize")
        };
        custom = custom.child(
            Button::new(toggle)
                .variant(ButtonVariant::Ghost)
                .on_press(|s: &mut Gui| s.virtual_options_open = !s.virtual_options_open)
                .build(k).key("virtual-options"),
        );
    }
    custom = custom
        .child(muted(k, format!("{}×{} · {} Hz", s.virtual_width, s.virtual_height, s.virtual_fps)))
        .child(spacer())
        .child(Button::new(s.t("新建虚拟显示器", "New virtual display"))
            .variant(ButtonVariant::Submit)
            .on_press(|s: &mut Gui| s.create_virtual_display())
            .build(k).key("new-virtual-display"));
    disp_rows.push(row_pad(custom));
    if niri && s.virtual_options_open {
        disp_rows.push(slider_item(k, s.t("宽度", "Width"), "virtual-width", s.virtual_width as f32, 320.0..=4096.0, 2.0, format!("{} px", s.virtual_width), |s,v,_| s.virtual_width = v as u32));
        disp_rows.push(slider_item(k, s.t("高度", "Height"), "virtual-height", s.virtual_height as f32, 240.0..=4096.0, 2.0, format!("{} px", s.virtual_height), |s,v,_| s.virtual_height = v as u32));
        let current=s.virtual_fps.to_string();
        let mut rates:Vec<(String,String)>=[60,72,75,80,90,100,120].into_iter().map(|n|(n.to_string(),format!("{n} Hz"))).collect();
        if !rates.iter().any(|(id,_)|id==&current){rates.push((current.clone(),format!("{current} Hz")));}
        disp_rows.push(item(k,s.t("自定义刷新率","Custom refresh rate"),select_owned(s,k,layer,"virtual-refresh",rates,&current,|s,id|{
            if let Ok(hz)=id.parse::<u32>(){s.virtual_fps=hz.clamp(60,165);}
        })));
    }
    // Only niri-controlled virtual DRM outputs support live resizing in the current backend.
    if niri {
        let virtuals: Vec<_> = s.displays_edit.iter().filter(|d| d.connected && d.display_name.starts_with("Virtual-") && d.display_type == pico_connect_linux::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePicoVirtual as i32).collect();
        if let Some(target) = virtuals.iter().copied().find(|d| Some(d.display_id.as_str()) == s.resize_target.as_deref()).or_else(|| virtuals.first().copied()) {
            let choices = virtuals.iter().map(|d| (d.display_id.clone(), format!("{} · {}", d.display_name, d.display_id))).collect();
            disp_rows.push(item(k, s.t("调整虚拟显示器", "Resize virtual display"), select_owned(s, k, layer, "resize-virtual-target", choices, &target.display_id, |s,id| s.resize_target = Some(id.to_owned()))));
            let mut modes: Vec<(String,String)> = target.resolution_list.iter().filter(|r| r.width.is_finite() && r.height.is_finite() && r.width >= 320.0 && r.width <= 4096.0 && r.height >= 240.0 && r.height <= 4096.0).map(|r| {
                let label = format!("{}×{}", r.width as u32, r.height as u32);
                (label.clone(), label)
            }).collect();
            for (_, _, sizes) in VIRTUAL_PRESET_GROUPS {
                for &(w, h) in sizes {
                    let label = format!("{w}×{h}");
                    if !modes.iter().any(|(id, _)| id == &label) {
                        modes.push((label.clone(), label));
                    }
                }
            }
            let mut seen = std::collections::HashSet::new();
            modes.retain(|(id,_)| seen.insert(id.clone()));
            let current = target.current_resolution.as_ref().map(|r| format!("{}×{}", r.width as u32, r.height as u32)).unwrap_or_default();
            let target_id = target.display_id.clone();
            let refresh_target = target_id.clone();
            disp_rows.push(item(k, s.t("分辨率（选择后应用）", "Resolution (apply on selection)"), select_owned(s,k,layer,"resize-virtual-mode",modes,&current,move |s,id| {
                if let Some((w,h)) = id.split_once('×') && let (Ok(w),Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) {
                    s.resize_virtual_display(target_id.clone(),w,h);
                }
            })));
            if let Some(r) = target.current_resolution {
                let (w,h) = (r.width as u32,r.height as u32);
                let current_hz = ((target.refresh_rate_khz+500)/1000).max(1).to_string();
                let mut rates: Vec<(String,String)> = [60,72,75,80,90,100,120].into_iter().map(|n|(n.to_string(),format!("{n} Hz"))).collect();
                if !rates.iter().any(|(id,_)| id == &current_hz) { rates.push((current_hz.clone(), format!("{current_hz} Hz"))); }
                disp_rows.push(item(k,s.t("已有虚拟屏刷新率", "Existing virtual refresh rate"),select_owned(s,k,layer,"resize-virtual-refresh",rates,&current_hz,move |s,id| {
                    if let Ok(hz) = id.parse::<u32>() { s.resize_virtual_display_mode(refresh_target.clone(),w,h,Some(hz)); }
                })));
            }
        }
    }
    if let Some((msg, ok)) = &s.st.display_resize_result {
        disp_rows.push(row_pad(muted(k, format!("{}: {msg}", if *ok { s.t("已应用", "Applied") } else { s.t("失败", "Failed") }))));
    }
    let mut default_fps_options: Vec<(String, String)> = [60u32, 72, 75, 80, 90, 100, 120]
        .into_iter()
        .map(|n| (n.to_string(), format!("{n} Hz")))
        .collect();
    let default_fps_current = s.cfg.virtual_display_fps.clamp(60, 165).to_string();
    if !default_fps_options.iter().any(|(id, _)| id == &default_fps_current) {
        default_fps_options.push((default_fps_current.clone(), format!("{default_fps_current} Hz")));
    }
    disp_rows.push(explained(
        k,
        s.t("默认虚拟屏刷新率", "Default virtual refresh rate"),
        s.t(
            "用于快速创建以及头显端请求新建的虚拟屏（修改后重启服务以应用到头显请求）。",
            "Used for quick create and headset-requested virtual displays (restart service to apply to headset requests).",
        ),
        select_owned(s, k, layer, "p4u-vdisp-fps", default_fps_options, &default_fps_current, |s, id| {
            if let Ok(hz) = id.parse::<u32>() {
                s.cfg.virtual_display_fps = hz.clamp(60, 165);
                s.virtual_fps = s.cfg.virtual_display_fps;
            }
        }),
    ));
    let mut count_options: Vec<(String,String)> = [1usize,2,3,4,5,6,8,10,12,16,24,31]
        .into_iter().map(|n| (n.to_string(), n.to_string())).collect();
    let count_current = s.cfg.max_virtual_displays.to_string();
    if !count_options.iter().any(|(id,_)| id == &count_current) {
        count_options.push((count_current.clone(), count_current.clone()));
    }
    disp_rows.push(explained(k, s.t("虚拟显示器数量上限", "Maximum virtual displays"), s.t("重启服务后生效。这是服务端上限，头显应用与合成器实际支持的数量可能更低。", "Restart the service to apply. Server-side limit; headset and compositor limits may be lower."),
            select_owned(s, k, layer, "p4u-vdisp-max", count_options, &count_current, |s, id| {
                if let Ok(n) = id.parse::<usize>() { s.cfg.max_virtual_displays = n.clamp(1,31); }
            })));
    if niri {
        disp_rows.push(explained(
            k,
            s.t("重启 VKMS 连接器", "Restart VKMS connectors"),
            s.t(
                "更新便携版后用于重建 VKMS ConfigFS 连接器并重新应用权限与 EDID 名称（仅一次提权；会暂时断开现有虚拟屏）。",
                "Rebuild VKMS ConfigFS connectors and reapply permissions & EDID names after updating the portable build (single privilege prompt; temporarily disconnects virtual displays).",
            ),
            Button::new(s.t("重启 VKMS", "Restart VKMS"))
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut Gui| s.restart_vkms())
                .build(k)
                .key("restart-vkms"),
        ));
    }
    group(k, title, None, disp_rows)
}

/// Scaled map of the desktop with the headset space to its right.
fn layout_preview(s: &Gui, k: &Kit) -> El {
    let size = |d: &pico_connect_linux::proto::ps_rpc::pico_connect::DisplayInfo| {
        d.current_resolution
            .as_ref()
            .map_or((1920.0, 1080.0), |r| (r.width, r.height))
    };
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (0.0f32, 0.0f32, 1920.0f32, 1080.0f32);
    for d in &s.displays_edit {
        let (w, h) = size(d);
        min_x = min_x.min(d.origin_x);
        min_y = min_y.min(d.origin_y);
        max_x = max_x.max(d.origin_x + w);
        max_y = max_y.max(d.origin_y + h);
    }
    let (hmd_x, hmd_w, hmd_h) = (max_x + 120.0, 1600.0, 1080.0);
    let span_x = (hmd_x + hmd_w - min_x).max(1.0);
    let span_y = (max_y - min_y).max(hmd_h);
    let scale = ((PREVIEW_W - 32.0) / span_x).min((PREVIEW_H - 28.0) / span_y);
    let ox = (PREVIEW_W - span_x * scale) / 2.0;
    let oy = (PREVIEW_H - span_y * scale) / 2.0;

    let mut canvas = el()
        .size(PREVIEW_W, PREVIEW_H)
        .radius(10.0)
        .fill(k.c.layer_02);
    for d in &s.displays_edit {
        let (w, h) = size(d);
        let virt = d.display_type
            == pico_connect_linux::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePicoVirtual
                as i32
            || d.display_id.starts_with("virtual-");
        canvas = canvas.child(
            col()
                .absolute(
                    ox + (d.origin_x - min_x) * scale,
                    oy + (d.origin_y - min_y) * scale,
                )
                .size((w * scale).max(24.0), (h * scale).max(18.0))
                .radius(5.0)
                .center()
                .fill(if virt {
                    k.c.bg_accent.alpha(0.22)
                } else {
                    k.c.layer_04
                })
                .border(
                    1.0,
                    if virt {
                        k.c.bg_accent
                    } else {
                        k.c.border_strong
                    },
                )
                .child(
                    text(d.display_name.clone())
                        .font(k.ty.text_xsmall_medium)
                        .color(k.c.text_base),
                )
                .pipe(|tile| {
                    let rate = refresh_label(d.refresh_rate_khz);
                    let tile = tile.help(format!("{} · {rate}", d.display_name));
                    if w * scale >= 74.0 && h * scale >= 40.0 {
                        tile.child(muted(k, rate))
                    } else { tile }
                })
                .key(format!("pv-{}", d.display_id)),
        );
    }
    canvas.child(
        col()
            .absolute(ox + (hmd_x - min_x) * scale, oy)
            .size((hmd_w * scale).max(40.0), (hmd_h * scale).max(24.0))
            .radius(5.0)
            .center()
            .border(1.0, k.c.bg_accent)
            .border_dash(4.0, 3.0)
            .fill(k.c.bg_accent.alpha(0.08))
            .child(
                text(s.t("头显", "Headset").to_owned())
                    .font(k.ty.text_xsmall_medium)
                    .color(k.c.text_accent),
            )
            .key("pv-hmd"),
    )
}

pub fn on_key(s: &mut Gui, ev: &rune::KeyEvent) -> bool {
    if s.pad_active && ev.key == rune::Key::Escape {
        s.set_pad_active(false);
        return true;
    }
    false
}

fn finish_measure(s: &mut Gui, key: Option<rune::Key>) {
    if let Some((start, source)) = &s.measure_press && *source == key {
        let ms = start.elapsed().as_millis();
        s.measure_press = None;
        if ms >= 100 {
            s.cfg.desktop_input_tuning.get_or_insert_with(Default::default).long_press_ms = ms.min(2000) as u64;
        }
    }
}

fn measure_button(s: &Gui, k: &Kit) -> El {
    let label = if s.measure_press.is_some() { s.t("松开设置", "Release to set") }
                else { s.t("按住测量", "Hold to measure") };
    col().w(156.).h(38.).center().radius(8.).border(1., k.c.border_base)
        .child(text(label).font(k.ty.ui_medium).color(k.c.text_accent))
        .key("measure-press").touch_drags_at_once().focus_on_press().role("button").focusable(true).label(label)
        .on_window_focus(|s: &mut Gui, focused, _| { if !focused { s.measure_press = None; } })
        .on_focus_change(|s: &mut Gui, focused, _| { if !focused { s.measure_press = None; } })
        .on_drag(|s: &mut Gui, d: &mut Drag, _: &mut Tx| {
            if matches!(s.measure_press, Some((_, Some(_)))) { return; }
            if d.cancelled() || !(0.0..=d.w).contains(&d.x) || !(0.0..=d.h).contains(&d.y) {
                s.measure_press = None;
                return;
            }
            match d.phase {
                Phase::Down => { s.measure_press.get_or_insert_with(|| (std::time::Instant::now(), None)); }
                Phase::Move => (),
                Phase::Up => finish_measure(s, None),
            }
        })
        .on_key(|s: &mut Gui, ev, tx| {
            if tx.key_repeat() {
                return matches!(ev.key, rune::Key::Enter | rune::Key::Escape) || ev.key == rune::Key::Text(" ".into());
            }
            if ev.key == rune::Key::Escape { return s.measure_press.take().is_some(); }
            if ev.key != rune::Key::Enter && ev.key != rune::Key::Text(" ".into()) { return false; }
            s.measure_press.get_or_insert_with(|| (std::time::Instant::now(), Some(ev.key.clone())));
            true
        })
        .on_key_up_handler(rune::KeyHandler::new(|s: &mut Gui, ev, _| {
            if !s.measure_press.as_ref().is_some_and(|(_,key)| key.as_ref() == Some(&ev.key)) { return false; }
            finish_measure(s, Some(ev.key.clone()));
            true
        }))
}
