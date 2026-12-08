use rune::{Drag, El, Phase, Tx, col, el, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit, NumberField};
use pico_connect_linux::desktop::input::{DesktopInputTuning, BUTTON_NATIVE, CONTROLLER_BUTTON_MASKS};

use pico_connect_linux::desktop::pch_portal::PchEdge;

use crate::state::Gui;
use crate::ui::{Tone, group, item, mono, muted, page, pill, row_pad, seg, select, select_owned, slider, switch, tag};

const EDGES: [PchEdge; 5] = [
    PchEdge::All,
    PchEdge::Right,
    PchEdge::Left,
    PchEdge::Top,
    PchEdge::Bottom,
];
const PREVIEW_W: f32 = 560.0;
const PREVIEW_H: f32 = 170.0;

pub fn view(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &s.cfg;
    let desktop_type = pico_connect_linux::desktop::backend::session_name();
    let environment = group(k, s.t("桌面环境", "Desktop environment"), None, vec![item(k, s.t("检测到的会话", "Detected session"), muted(k, desktop_type))]);
    let restart = || tag(k, s.t("重启服务后生效", "Applies on restart"));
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
    if let Some(name) = &c.primary_display {
        if !primary_options.iter().any(|(id, _)| id == &primary_current) {
            primary_options.push((primary_current.clone(), format!("{} · {}", name, s.t("未检测到", "Not detected"))));
        }
    }
    let mut count_options: Vec<(String,String)> = [1usize,2,3,4,5,6,8,10,12,16,24,31]
        .into_iter().map(|n| (n.to_string(), n.to_string())).collect();
    let count_current = c.max_virtual_displays.to_string();
    if !count_options.iter().any(|(id,_)| id == &count_current) {
        count_options.push((count_current.clone(), count_current.clone()));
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
        item(k, s.t("虚拟显示器数量上限", "Maximum virtual displays"),
            select_owned(s, k, layer, "p4u-vdisp-max", count_options, &count_current, |s, id| {
                if let Ok(n) = id.parse::<usize>() { s.cfg.max_virtual_displays = n.clamp(1,31); }
            })),
        row_pad(muted(k, s.t("这是服务端上限，头显应用与合成器实际支持的数量可能更低。", "Server-side limit; headset and compositor limits may be lower."))),
        item(k, s.t("主显示器", "Primary output"),
            select_owned(s, k, layer, "p4u-primary-output", primary_options, &primary_current, |s, id| {
                s.cfg.primary_display = id.strip_prefix("output:").map(str::to_owned);
                s.sync_fields();
            })),
        item(k, s.t("Niri 原生触摸", "Niri native touch"), seg(k, &[s.t("自动", "Auto"), s.t("鼠标", "Mouse"), s.t("触摸", "Touch")],
            Some(match c.touch_enabled { None => 0, Some(false) => 1, Some(true) => 2 }), |s, i| s.cfg.touch_enabled = match i { 1 => Some(false), 2 => Some(true), _ => None })),
        item(k, s.t("原生触摸输出", "Native touch output"),
            select_owned(s, k, layer, "p4u-touch-output", touch_options, &touch_current, |s, id| {
                s.cfg.touch_output = if id == "adaptive" { Some("auto".into()) }
                    else { id.strip_prefix("output:").map(str::to_owned) };
                // Selecting an output is an explicit opt-in, unless the user
                // has explicitly disabled native touch.
                if id != "primary" && s.cfg.touch_enabled.is_none() { s.cfg.touch_enabled = Some(true); }
            })),
        row_pad(muted(k, s.t("自适应：Niri 单屏使用原生触摸，多屏按目标屏幕使用指针；指定输出需与 Niri 的 touch map-to-output 一致。", "Adaptive: native touch on one Niri output, target-aware pointer on multiple outputs; fixed output must match Niri touch map-to-output."))),
    ];
    if pico_connect_linux::desktop::backend::primary().name() != "niri" { settings_rows.truncate(3); }
    else if s.modern_protocol() { settings_rows.push(item(k, s.t("实验性 Niri 反向键鼠共享", "Experimental Niri reverse input"), switch(k, c.experimental_niri_pch, |s| s.cfg.experimental_niri_pch = !s.cfg.experimental_niri_pch))); }
    let settings = group(k, s.t("多屏与触控", "Multiple displays & touch"), Some(restart()), settings_rows);
    let keys = [("none", None, s.t("禁用", "Disabled")), ("esc", Some(1), "Esc"), ("backspace", Some(14), "Backspace"), ("enter", Some(28), "Enter"), ("tab", Some(15), "Tab"), ("back", Some(158), "Back")];
    let key_id = keys.iter().find(|v| v.1 == c.back_button_key).map_or("custom", |v| v.0);
    let mut options: Vec<(&'static str, String)> = keys.iter().map(|v| (v.0, v.2.to_owned())).collect();
    if key_id == "custom" { options.push(("custom", format!("evdev {}", c.back_button_key.unwrap_or_default()))); }
    let mut input = vec![
        item(k, s.t("系统返回键映射", "System Back key"), select(s, k, layer, "p4u-back-key", options, key_id, |s, id| {
            if id != "custom" { if let Ok(key) = pico_connect_linux::desktop::input::parse_back_button_key(id) { s.cfg.back_button_key = key; } }
        })),
        item(k, s.t("GUI 覆盖输入参数", "Override input tuning in GUI"), switch(k, c.desktop_input_tuning.is_some(), |s| {
            s.cfg.desktop_input_tuning = if s.cfg.desktop_input_tuning.is_some() { None } else { Some(DesktopInputTuning::default()) };
        })),
    ];
    // Controller map is shown even with environment defaults; choosing a
    // binding enables the saved GUI override.
    let fallback = DesktopInputTuning::default();
    let t = c.desktop_input_tuning.as_ref().unwrap_or(&fallback);
    input.push(row_pad(row().w_full().gap(12.0).items_start()
        .child(controller_map(s,k,layer,t,true))
        .child(controller_map(s,k,layer,t,false))));
    input.push(row_pad(muted(k,s.t("系统保留键只有头显实际转发时才能映射；默认保留原始行为。", "System-reserved buttons can only be mapped if forwarded by the headset; Native preserves original behavior."))));
    if let Some(t) = &c.desktop_input_tuning {
        input.extend([
            item(k, s.t("摇杆滚动", "Stick scrolling"), switch(k, t.scroll_enabled, |s| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.scroll_enabled = !t.scroll_enabled; } })),
            item(k, s.t("左摇杆滚动", "Left stick scrolling"), switch(k,t.left_stick_enabled,|s| {if let Some(t)=&mut s.cfg.desktop_input_tuning {t.left_stick_enabled=!t.left_stick_enabled;}})),
            item(k, s.t("右摇杆滚动", "Right stick scrolling"), switch(k,t.right_stick_enabled,|s| {if let Some(t)=&mut s.cfg.desktop_input_tuning {t.right_stick_enabled=!t.right_stick_enabled;}})),
            item(k, s.t("摇杆死区", "Stick deadzone"), slider(k,"p4u-stick-deadzone",t.stick_deadzone as f32,0.0..=0.8,0.05,format!("{:.0}%",t.stick_deadzone*100.0),|s,v,_| {if let Some(t)=&mut s.cfg.desktop_input_tuning {t.stick_deadzone=v as f64;}})),
            item(k, s.t("响应曲线", "Response curve"), slider(k,"p4u-stick-curve",t.stick_curve as f32,0.5..=3.0,0.1,format!("{:.1}",t.stick_curve),|s,v,_| {if let Some(t)=&mut s.cfg.desktop_input_tuning {t.stick_curve=v as f64;}})),
            item(k, s.t("滚动速度", "Scroll speed"), slider(k, "p4u-scroll-speed", t.scroll_speed as f32, 0.1..=5.0, 0.1, format!("{:.1}×", t.scroll_speed), |s, v, _| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.scroll_speed = v as f64; } })),
            item(k, s.t("长推加速上限", "Held-stick acceleration"), slider(k, "p4u-scroll-accel", t.scroll_acceleration as f32, 1.0..=10.0, 0.5, format!("{:.1}×", t.scroll_acceleration), |s, v, _| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.scroll_acceleration = v as f64; } })),
            item(k, s.t("反转纵向滚动", "Invert vertical scrolling"), switch(k, t.invert_scroll_y, |s| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.invert_scroll_y = !t.invert_scroll_y; } })),
            item(k, s.t("摇杆轴映射", "Stick axes"), seg(k, &[s.t("自动", "Auto"), s.t("正常", "Normal"), s.t("交换", "Swapped")], Some(match t.swap_axes { None => 0, Some(false) => 1, Some(true) => 2 }), |s, i| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.swap_axes = match i { 1 => Some(false), 2 => Some(true), _ => None }; } })),
            item(k, s.t("长按右键阈值", "Long press for right click"), slider(k, "p4u-long-press", t.long_press_ms as f32, 100.0..=2000.0, 50.0, format!("{} ms", t.long_press_ms), |s, v, _| { if let Some(t) = &mut s.cfg.desktop_input_tuning { t.long_press_ms = v as u64; } })),
        ]);
    } else {
        input.push(row_pad(muted(k, s.t("关闭时保留 PICO_JOYSTICK_* / PICO_LONG_PRESS_MS 环境配置。", "When off, PICO_JOYSTICK_* / PICO_LONG_PRESS_MS environment settings remain in effect."))));
    }
    input.push(row_pad(muted(k, s.t("头显请求屏幕键盘：KWin 使用系统输入法，niri / wlroots 使用已安装的 wvkbd。未安装时保持普通键盘透传。", "Headset screen-keyboard requests use KWin input method or installed wvkbd on niri/wlroots. Normal keyboard passthrough remains available without an OSK."))));
    let input = group(k, s.t("手柄与鼠标", "Controller & mouse"), Some(restart()), input);
    let displays = display_manager(s, k, layer);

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

    page(
        k,
        s.t("桌面与键鼠", "Desktop & Input"),
        Some(Button::new(s.t("应用并重启服务", "Apply and restart")).variant(ButtonVariant::Submit).on_press(|s: &mut Gui| s.restart_service()).build(k)),
        if s.modern_protocol() { vec![environment, displays, settings, input, edge, touch] } else { vec![environment, displays, settings, input] },
    )
}

/// Unified physical and virtual display management.
pub fn display_manager(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> El {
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
    if s.modern_protocol() { disp_rows.insert(0, item(k, s.t("键鼠共享", "Keyboard & mouse sharing"), switch(k, s.cfg.pch_enabled, |s| { s.cfg.pch_enabled = !s.cfg.pch_enabled; s.push_pch_enabled(); }))); }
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
                    .gap(2.0)
                    .child(
                        text(d.display_name.clone())
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base),
                    )
                    .child(muted(k, format!("{}   {w}×{h}", d.display_id))),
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
            )
            .child(spacer())
            .child(
                Button::new(s.t("新建虚拟显示器", "New virtual display"))
                    .variant(ButtonVariant::Outline)
                    .on_press(|s: &mut Gui| s.create_virtual_display())
                    .build(k),
            ),
    ));
    {
        let fps = if s.cfg.desktop_fps == 0 { 60 } else { s.cfg.desktop_fps.clamp(30, 120) };
        disp_rows.push(row_pad(muted(k, format!("{} · {fps} Hz", s.t("快速创建虚拟显示器", "Quick-create virtual displays")))));
        disp_rows.push(row_pad(
            row().gap(8.0)
                .child(Button::new("1920×1080").variant(ButtonVariant::Outline).on_press(move |s: &mut Gui| s.create_virtual_display_with_mode(1920, 1080, fps)).build(k))
                .child(Button::new("1200×1920").variant(ButtonVariant::Outline).on_press(move |s: &mut Gui| s.create_virtual_display_with_mode(1200, 1920, fps)).build(k))
                .child(Button::new("2560×1440").variant(ButtonVariant::Outline).on_press(move |s: &mut Gui| s.create_virtual_display_with_mode(2560, 1440, fps)).build(k))
                .child(Button::new("2160×2160").variant(ButtonVariant::Outline).on_press(move |s: &mut Gui| s.create_virtual_display_with_mode(2160, 2160, fps)).build(k)),
        ));
    }
    if pico_connect_linux::desktop::backend::primary().name() == "niri" {
        disp_rows.push(item(k, s.t("自定义虚拟屏宽度", "Custom virtual width"), slider(k, "virtual-width", s.virtual_width as f32, 320.0..=4096.0, 2.0, format!("{} px", s.virtual_width), |s,v,_| s.virtual_width = v as u32)));
        disp_rows.push(item(k, s.t("自定义虚拟屏高度", "Custom virtual height"), slider(k, "virtual-height", s.virtual_height as f32, 240.0..=4096.0, 2.0, format!("{} px", s.virtual_height), |s,v,_| s.virtual_height = v as u32)));
        let current=s.virtual_fps.to_string();
        let mut rates:Vec<(String,String)>=[60,72,75,80,90,100,120].into_iter().map(|n|(n.to_string(),format!("{n} Hz"))).collect();
        if !rates.iter().any(|(id,_)|id==&current){rates.push((current.clone(),format!("{current} Hz")));}
        disp_rows.push(item(k,s.t("独立刷新率","Virtual refresh rate"),select_owned(s,k,layer,"virtual-refresh",rates,&current,|s,id|{
            if let Ok(hz)=id.parse::<u32>(){s.virtual_fps=hz.clamp(60,120);}
        })));
        disp_rows.push(row_pad(Button::new(s.t("创建自定义虚拟屏", "Create custom virtual display")).variant(ButtonVariant::Outline).on_press(|s: &mut Gui| s.create_virtual_display()).build(k)));
    }
    // Only niri-controlled virtual DRM outputs support live resizing in the current backend.
    if pico_connect_linux::desktop::backend::primary().name() == "niri" {
        let virtuals: Vec<_> = s.displays_edit.iter().filter(|d| d.connected && d.display_name.starts_with("Virtual-") && d.display_type == pico_connect_linux::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePicoVirtual as i32).collect();
        if let Some(target) = virtuals.iter().copied().find(|d| Some(d.display_id.as_str()) == s.resize_target.as_deref()).or_else(|| virtuals.first().copied()) {
            let choices = virtuals.iter().map(|d| (d.display_id.clone(), format!("{} · {}", d.display_name, d.display_id))).collect();
            disp_rows.push(item(k, s.t("调整虚拟显示器", "Resize virtual display"), select_owned(s, k, layer, "resize-virtual-target", choices, &target.display_id, |s,id| s.resize_target = Some(id.to_owned()))));
            let mut modes: Vec<(String,String)> = target.resolution_list.iter().filter(|r| r.width.is_finite() && r.height.is_finite() && r.width >= 320.0 && r.width <= 4096.0 && r.height >= 240.0 && r.height <= 4096.0).map(|r| {
                let label = format!("{}×{}", r.width as u32, r.height as u32);
                (label.clone(), label)
            }).collect();
            for (w,h) in [(1920,1080),(1200,1920),(2560,1440),(2160,2160)] { let label = format!("{w}×{h}"); if !modes.iter().any(|(id,_)| id == &label) { modes.push((label.clone(),label)); } }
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
    group(k, s.t("显示器管理", "Display management"), None, disp_rows)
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
    let span_y = (max_y.max(hmd_h) - min_y).max(1.0);
    let scale = ((PREVIEW_W - 32.0) / span_x).min((PREVIEW_H - 28.0) / span_y);
    let (ox, oy) = (16.0, 14.0);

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


// Original vector outlines, laid out from the PICO controller front/side
// reference (no external image assets). Icon view and overlay coordinates
// share the same 240 x 240 logical canvas so scaling stays consistent.
static CONTROLLER_LEFT_FRONT: rune::Icon = rune::Icon {
    name: "pc-controller-left-front-v2", view: 240.0,
    body: r#"<path d="M61 64C59 33 80 8 112 8C146 8 173 32 173 64C173 94 156 112 132 121C123 125 120 130 121 143L123 188C124 211 116 225 101 225C86 225 78 214 74 192C66 151 61 104 61 64Z" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round" fill="none"/><path d="M132 121C123 124 116 133 118 143L127 143C130 143 127 137 128 131" stroke="currentColor" stroke-width="1.4" fill="none" stroke-linejoin="round"/>"#,
};
static CONTROLLER_RIGHT_FRONT: rune::Icon = rune::Icon {
    name: "pc-controller-right-front-v2", view: 240.0,
    body: r#"<path d="M179 64C181 33 160 8 128 8C94 8 67 32 67 64C67 94 84 112 108 121C117 125 120 130 119 143L117 188C116 211 124 225 139 225C154 225 162 214 166 192C174 151 179 104 179 64Z" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round" fill="none"/><path d="M108 121C117 124 124 133 122 143L113 143C110 143 113 137 112 131" stroke="currentColor" stroke-width="1.4" fill="none" stroke-linejoin="round"/>"#,
};
static CONTROLLER_SIDE: rune::Icon = rune::Icon {
    name: "pc-controller-side-v2", view: 100.0,
    body: r#"<path d="M74 5C86 2 94 17 94 32C94 54 73 70 51 88C39 98 26 99 18 88C12 79 18 66 28 55L45 36C49 31 44 24 45 19C51 13 64 11 74 5Z" stroke="currentColor" stroke-width="1.4" fill="none" stroke-linejoin="round"/><path d="M74 5C61 18 56 35 58 48M28 55C33 62 29 69 23 77M78 24L87 25M74 37L83 38" stroke="currentColor" stroke-width="1.2" fill="none" stroke-linecap="round"/><path d="M45 19L38 23Q37 29 43 32M50 47Q57 44 61 51L58 59Q53 62 48 56Z" stroke="currentColor" stroke-width="1.2" fill="none"/>"#,
};

/// Front layout follows the physical left controller and its mirrored right
/// controller. Trigger/grip are shown in a separate side-view inset rather
/// than as imaginary buttons on top of the front face.
fn controller_illustration(s:&Gui,k:&Kit,left:bool,pressed:u32,jx:f32,jy:f32)->El {
    let mirror=|x:f32| if left {x} else {240.0-x};
    let active=|slot:usize| pressed & CONTROLLER_BUTTON_MASKS[slot]!=0;
    let button=|x:f32,y:f32,r:f32,label:&str,on:bool| {
        col().absolute(x-r,y-r).size(r*2.0,r*2.0).radius(r)
            .border(1.2,if on {k.c.bg_accent} else {k.c.border_strong})
            .fill(if on {k.c.bg_accent.alpha(0.3)} else {k.c.layer_02})
            .center().child(text(label.to_owned()).font(k.ty.text_xsmall_medium).color(if on {k.c.text_accent} else {k.c.text_strong}))
    };
    let side_x=if left {151.0} else {3.0};
    let face=if left {&CONTROLLER_LEFT_FRONT} else {&CONTROLLER_RIGHT_FRONT};
    let stick_x=mirror(101.0);
    let stick_y=43.0;
    // Raw axes are visualized directly; the existing firmware axis mapping
    // is applied by the input backend, not guessed in the illustration.
    let axis=|v:f32| if v.is_finite() {v.clamp(-1.0,1.0)} else {0.0};
    let sx=axis(jx);let sy=axis(jy);
    let mag=(sx*sx+sy*sy).sqrt().max(1.0);
    let mut canvas=el().size(240.0,240.0).radius(10.0).fill(k.c.layer_02)
        .child(el().absolute(0.0,0.0).size(240.0,240.0).child(crate::ui::icon_el(face,240.0,k.c.border_strong)))
        .child(button(mirror(128.0),58.0,10.0,if left {"Y"} else {"B"},active(1)))
        .child(button(mirror(112.0),77.0,10.0,if left {"X"} else {"A"},active(0)))
        .child(button(mirror(86.0),75.0,8.0,"○",active(5)))
        .child(button(mirror(77.0),55.0,8.0,if left {"≡"} else {"▣"},left && active(6)))
        .child(el().absolute(stick_x-14.0,stick_y-14.0).size(28.0,28.0).radius(14.0)
            .border(1.5,if active(2) {k.c.bg_accent} else {k.c.border_strong}).fill(k.c.layer_02))
        .child(el().absolute(stick_x-7.0+sx/mag*6.0,stick_y-7.0-sy/mag*6.0).size(14.0,14.0).radius(7.0)
            .fill(if active(2) {k.c.bg_accent} else {k.c.border_strong}).key(if left {"left-stick-dot"} else {"right-stick-dot"}))
        .child(el().absolute(side_x,140.0).size(84.0,84.0).child(crate::ui::icon_el(&CONTROLLER_SIDE,84.0,k.c.border_strong)))
        .child(button(side_x+34.0,162.0,8.0,"T",active(3)))
        .child(button(side_x+46.0,185.0,8.0,"G",active(4)))
        .child(el().absolute(side_x+5.0,226.0).child(text(s.t("侧视","Side").to_owned()).font(k.ty.text_xsmall_medium).color(k.c.text_muted)));
    // The right physical capture key is not proven to correspond to the
    // protocol menu bit. Its drawn icon stays neutral; show the raw menu
    // event on the separate mapping row instead.
    if left {
        canvas=canvas.child(el().absolute(10.0,32.0).child(text(s.t("菜单","Menu").to_owned()).font(k.ty.text_xsmall_medium).color(k.c.text_muted)));
    } else {
        canvas=canvas.child(el().absolute(185.0,32.0).child(text(s.t("截/录屏","Capture").to_owned()).font(k.ty.text_xsmall_medium).color(k.c.text_muted)));
    }
    canvas
}

/// Physical button mapping rows, synchronized with the illustration's slot order.
/// Two controller-shaped cards, with explicit left/right labels and individual
/// selectable button rows. The actual input routing uses the same slot order.
fn controller_map(s:&Gui,k:&Kit,layer:&mut Vec<El>,t:&DesktopInputTuning,left:bool)->El {
    let codes=if left {t.left_buttons} else {t.right_buttons};
    let ids=if left {["map-l-x","map-l-y","map-l-stick","map-l-trigger","map-l-grip","map-l-home","map-l-menu"]}
        else {["map-r-a","map-r-b","map-r-stick","map-r-trigger","map-r-grip","map-r-home","map-r-menu"]};
    let labels=[if left {"X"} else {"A"},if left {"Y"} else {"B"},s.t("摇杆按压","Stick click"),
        s.t("扳机","Trigger"),s.t("握把","Grip"),"Home",if left {"Menu"} else {s.t("Menu 事件","Menu event")}];
    let live=if left {&s.vr.left_controller} else {&s.vr.right_controller};
    let pressed=if live.active {live.state_bitmask} else {0};
    let mut body=col().grow(1.0).w(0.0).gap(6.0).radius(16.0).border(1.0,k.c.border_base).fill(k.c.layer_02).px(10.0).py(10.0)
        .child(text(s.t(if left {"左手柄"} else {"右手柄"},if left {"Left controller"} else {"Right controller"})).font(k.ty.body_medium).color(k.c.text_strong))
        .child(row().w_full().justify_center().child(controller_illustration(s,k,left,pressed,if live.active {live.joystick_x} else {0.0},if live.active {live.joystick_y} else {0.0})))
        .child(text(s.t("T 扳机 · G 握把 · 高亮为按下","T Trigger · G Grip · Highlight = pressed")).font(k.ty.text_xsmall_medium).color(k.c.text_muted));
    if !left {
        body=body.child(text(s.t("截/录屏为系统键，协议映射尚未确认。","Capture is a system key; protocol mapping unverified.")).font(k.ty.text_xsmall_medium).color(k.c.text_muted));
    }
    for slot in [3usize,4,2,1,0,5,6] {
        let mut options=vec![(BUTTON_NATIVE.to_string(),s.t("默认行为","Native / default").to_owned()),
            ("0".into(),s.t("禁用","Disabled").to_owned()),("272".into(),s.t("鼠标左键","Mouse left").to_owned()),
            ("273".into(),s.t("鼠标右键","Mouse right").to_owned()),("274".into(),s.t("鼠标中键","Mouse middle").to_owned())];
        for key in ["esc","backspace","tab","enter","space","left","right","up","down","home","end","pageup","pagedown","delete","ctrl","shift","alt","super","back","forward","f1","f2","f3","f4","f5","f6","f7","f8","f9","f10","f11","f12","a","b","c","d","e","f","g","h","i","j","k","l","m","n","o","p","q","r","s","t","u","v","w","x","y","z","0","1","2","3","4","5","6","7","8","9"] {
            if let Ok(Some(code))=pico_connect_linux::desktop::input::parse_back_button_key(key) {
                if !options.iter().any(|(id,_)|id==&code.to_string()) {options.push((code.to_string(),key.to_uppercase()));}
            }
        }
        let current=codes[slot].to_string();
        if !options.iter().any(|(id,_)|id==&current) {options.push((current.clone(),format!("evdev {}",codes[slot])));}
        let label=if pressed & CONTROLLER_BUTTON_MASKS[slot]!=0 {format!("● {}",labels[slot])} else {labels[slot].to_owned()};
        body=body.child(item(k,&label,crate::ui::select_owned_width(s,k,layer,ids[slot],options,&current,150.0,move |s,id| {
            if let Ok(code)=id.parse::<u16>() {
                let t=s.cfg.desktop_input_tuning.get_or_insert_with(DesktopInputTuning::default);
                if left {t.left_buttons[slot]=code;} else {t.right_buttons[slot]=code;}
            }
        })));
    }
    body
}
