//! PICO 4 Ultra input monitor and desktop bindings.
//! Geometry reference: PICO 4 Ultra User Guide, pp. 4 and 8. The drawn shell
//! is shared by both hands. Reflect the hardware, not the legends or axes.
use pico_connect_linux::desktop::input::{
    BUTTON_NATIVE, CONTROLLER_BUTTON_MASKS, DesktopInputTuning, parse_back_button_key,
};
use pico_connect_linux::vr::session::ControllerSnapshot;
use rune::{Color, El, Icon, col, el, row, spacer, text};
use rune_kit::Kit;

use crate::state::Gui;
use crate::ui::{dot, explained, icon_el, info, muted, row_pad, tag};

const SIZE: f32 = 248.0;
const IDS: [[&str; 7]; 2] = [
    [
        "map-l-x",
        "map-l-y",
        "map-l-stick",
        "map-l-trigger",
        "map-l-grip",
        "map-l-home",
        "map-l-menu",
    ],
    [
        "map-r-a",
        "map-r-b",
        "map-r-stick",
        "map-r-trigger",
        "map-r-grip",
        "map-r-home",
        "map-r-menu",
    ],
];

static HOME: Icon = Icon {
    name: "p4u-home",
    view: 12.0,
    body: r#"<circle cx="6" cy="6" r="3.8" stroke="currentColor" stroke-width="1.4" fill="none"/>"#,
};
static MENU: Icon = Icon {
    name: "p4u-menu",
    view: 12.0,
    body: r#"<path d="M2 3H10M2 6H10M2 9H10" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"/>"#,
};
static CAPTURE: Icon = Icon {
    name: "p4u-capture",
    view: 12.0,
    body: r#"<path d="M1 4V1H4M8 1H11V4M11 8V11H8M4 11H1V8" stroke="currentColor" fill="none" stroke-width="1.1"/><circle cx="6" cy="6" r="2.1" stroke="currentColor" stroke-width="1.2" fill="none"/>"#,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hand {
    Left,
    Right,
}

impl Hand {
    fn live(self, s: &Gui) -> &ControllerSnapshot {
        if self == Self::Left {
            &s.vr.left_controller
        } else {
            &s.vr.right_controller
        }
    }

    fn pressed(self, s: &Gui, slot: usize) -> bool {
        let c = self.live(s);
        c.active && c.state_bitmask & CONTROLLER_BUTTON_MASKS[slot] != 0
    }
}

fn stick_offset(c: &ControllerSnapshot) -> (f32, f32) {
    let axis = |v: f32| {
        if c.active && v.is_finite() {
            v.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    };
    let (x, y) = (axis(c.joystick_x), axis(c.joystick_y));
    let travel = 4.0 / x.hypot(y).max(1.0);
    (x * travel, -y * travel)
}

// Horizontal elliptical sections (height, lateral offset, depth, radii).
// Orthographic rotation keeps the model and its projected key targets in sync.
const SHELL: &[[f32; 5]] = &[
    [6., 0., 0., 1., 1.],
    [9., 0., 0., 20., 12.],
    [16., 0., 0., 34., 22.],
    [28., 0., 0., 46., 30.],
    [45., 0., 0., 52., 34.],
    [61., 0., 0., 53., 34.],
    [76., 0., 0., 48., 30.],
    [88., -3., -1., 39., 26.],
    [97., -7., -3., 29., 23.],
    [108., -10., -6., 24., 22.],
    [129., -13., -12., 22., 21.],
    [183., -19., -28., 20., 19.],
    [197., -20., -32., 19., 18.],
    [204., -20., -33., 16., 15.],
    [209., -20., -33., 10., 9.],
    [211., -20., -33., 1., 1.],
];

fn shell(yaw: f32, mirror: f32) -> rune::Shape {
    let (sin, cos) = yaw.sin_cos();
    let mut points = Vec::new();
    let mut colors = Vec::new();
    for pair in SHELL.windows(2) {
        let vertex = |[y, x, z, rx, rz]: [f32; 5], a: f32| {
            let (sa, ca) = a.sin_cos();
            [
                SIZE / 2. + mirror * (x + rx * sa) * cos + (z + rz * ca) * sin,
                y,
            ]
        };
        for i in 0..64 {
            let step = std::f32::consts::TAU / 64.;
            let a = i as f32 * step;
            let b = a + step;
            let [p, q, r, t] = [
                vertex(pair[0], a),
                vertex(pair[0], b),
                vertex(pair[1], b),
                vertex(pair[1], a),
            ];
            if mirror * (q[0] - p[0] + r[0] - t[0]) <= 0. {
                continue;
            }
            let angle = mirror * (a + step / 2.) + yaw;
            let slope = (pair[1][3] - pair[0][3]) / (pair[1][0] - pair[0][0]);
            let light = ((angle + 0.48).cos() + 0.55 * slope) / slope.hypot(1.);
            let v = (0.48 + 0.39 * light).clamp(0.19, 0.94);
            let color = Color {
                r: v * 0.94,
                g: v * 0.97,
                b: v + 0.054,
                a: 1.,
            };
            points.extend([p, q, r, p, r, t]);
            colors.extend([color, color]);
        }
    }
    rune::Shape::new().triangles(points, colors)
}

fn illustration(s: &Gui, k: &Kit, hand: Hand, title: &str, labels: [&str; 7]) -> El {
    let left = hand == Hand::Left;
    let index = hand as usize;
    let mirror = if left { 1. } else { -1. };
    let yaw = s.controller_yaw[index];
    let (sin, cos) = yaw.sin_cos();
    let mut diagram = el()
        .size(SIZE, 218.)
        .key(format!("model-{index}"))
        .child(rune::canvas(shell(yaw, mirror)).size(SIZE, 218.))
        .on_drag(move |s: &mut Gui, d: &mut rune::Drag, _: &mut rune::Tx| {
            if matches!(d.phase, rune::Phase::Down) {
                d.data = s.controller_yaw[index];
            }
            s.controller_yaw[index] = (d.data + d.dx * 0.018).rem_euclid(std::f32::consts::TAU);
        });
    let ink = rune::color::hex("#343b49").unwrap();
    let rim = rune::color::hex("#8993a4").unwrap();
    let (dx, dy) = stick_offset(hand.live(s));
    // Model-space centres and outward normals. Never pick through the shell.
    let keys = [
        (10., 68., 33., 0.20, 0.98),
        (29., 46., 29., 0.44, 0.90),
        (-10., 34., 33., -0.16, 0.99),
        (0., 68., -34., 0., -1.),
        (13., 115., -8., 1., 0.),
        (-17., 68., 31., -0.26, 0.97),
        (-34., 50., 26., -0.52, 0.85),
    ];
    for (slot, (x, y, z, nx, nz)) in keys.into_iter().enumerate() {
        if nz * cos - mirror * nx * sin < 0.38 {
            continue;
        }
        let cx = SIZE / 2. + mirror * x * cos + z * sin;
        let reserved = !left && slot == 6;
        let pressed = !reserved && hand.pressed(s, slot);
        let (w, h) = match slot {
            2 => (28., 28.),
            3 => (44., 29.),
            4 => (34., 26.),
            _ => (21., 21.),
        };
        let fg = if pressed { Color::WHITE } else { ink };
        let legend = match slot {
            2 => el()
                .absolute(3. + dx, 3. + dy)
                .size(22., 22.)
                .radius(11.)
                .linear_gradient(150., [(0., Color::WHITE), (1., rim)])
                .border(2., Color::WHITE),
            5 => icon_el(&HOME, 12., fg),
            6 => icon_el(if left { &MENU } else { &CAPTURE }, 11., fg),
            _ => text(
                match slot {
                    3 => s.t("扳机", "Trigger"),
                    4 => s.t("抓握", "Grip"),
                    _ => labels[slot],
                }
                .to_owned(),
            )
            .font(k.ty.text_xsmall_medium)
            .color(fg),
        };
        let mut cap = row()
            .absolute(cx - w / 2., y - h / 2.)
            .size(w, h)
            .radius(h / 2.)
            .center()
            .border(1., rim)
            .fill(if pressed {
                k.c.bg_accent
            } else if slot == 2 {
                rim
            } else {
                Color::WHITE
            })
            .shadow(1., 2., Color::BLACK.alpha(0.24))
            .child(legend);
        if reserved {
            cap = cap.help(s.t("截屏 / 录屏 · 系统保留", "Capture · system key"));
        } else {
            let id = IDS[index][slot];
            let label = format!("{title} · {}", labels[slot]);
            cap = cap
                .key(format!("hit-{id}"))
                .label(label.clone())
                .help(label)
                .hover_fill(k.c.bg_accent)
                .on_press(move |s: &mut Gui| s.open = Some(id));
        }
        diagram = diagram.child(cap);
    }
    let mut views = row().gap(5.).center_y();
    for (name, angle) in [
        (s.t("正面", "Front"), 0.),
        (s.t("侧面", "Side"), -mirror * std::f32::consts::FRAC_PI_2),
        (s.t("背面", "Back"), std::f32::consts::PI),
    ] {
        views = views.child(
            row()
                .center()
                .size(54., 23.)
                .radius(6.)
                .fill(if (yaw - angle).cos() > 0.98 {
                    k.c.layer_04
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(k.c.hover)
                .child(muted(k, name))
                .key(format!("view-{index}-{name}"))
                .on_press(move |s: &mut Gui| s.controller_yaw[index] = angle),
        );
    }
    col()
        .child(diagram)
        .child(row().w_full().justify_center().child(views))
}

const KEY_ROWS: &[&str] = &[
    "esc f1 f2 f3 f4 f5 f6 f7 f8 f9 f10 f11 f12",
    "` 1 2 3 4 5 6 7 8 9 0 - = backspace",
    r"tab q w e r t y u i o p [ ] \",
    "capslock a s d f g h j k l ; ' enter",
    "shift z x c v b n m , . / up",
    "ctrl super alt space left down right",
    "back forward home end pageup pagedown insert delete",
];

fn choices(s: &Gui) -> Vec<Vec<(u16, String)>> {
    let mut groups = vec![
        vec![
            (BUTTON_NATIVE, s.t("默认行为", "Native / default").into()),
            (0, s.t("禁用", "Disabled").into()),
        ],
        vec![
            (272, s.t("鼠标左键", "Mouse left").into()),
            (273, s.t("鼠标右键", "Mouse right").into()),
            (274, s.t("鼠标中键", "Mouse middle").into()),
        ],
    ];
    for line in KEY_ROWS {
        groups.push(
            line.split_whitespace()
                .filter_map(|name| {
                    let code = parse_back_button_key(name).ok()??;
                    Some((code, name.to_uppercase()))
                })
                .collect(),
        );
    }
    groups
}

fn binding(
    s: &Gui,
    k: &Kit,
    layer: &mut Vec<El>,
    groups: &[Vec<(u16, String)>],
    hand: Hand,
    slot: usize,
    title: String,
) -> El {
    let id = IDS[hand as usize][slot];
    let left = hand == Hand::Left;
    let current = s
        .cfg
        .desktop_input_tuning
        .as_ref()
        .map_or(BUTTON_NATIVE, |t| {
            if left {
                t.left_buttons[slot]
            } else {
                t.right_buttons[slot]
            }
        });
    let caption = groups
        .iter()
        .flatten()
        .find(|v| v.0 == current)
        .map(|v| v.1.clone())
        .unwrap_or_else(|| format!("evdev {current}"));
    if s.open == Some(id) {
        let mut body = col().w_full().px(16.).pb(16.).gap(5.);
        for (i, options) in groups.iter().enumerate() {
            if i == 1 {
                body = body.child(muted(k, s.t("鼠标", "Mouse")));
            } else if i == 2 {
                body = body.child(muted(k, s.t("虚拟键盘", "Virtual keyboard")));
            }
            let mut keys = row().w_full().gap(4.);
            for (code, name) in options {
                let code = *code;
                keys = keys.child(
                    row()
                        .grow((name.len() as f32 * 0.28).max(1.))
                        .w(0.)
                        .h(30.)
                        .center()
                        .radius(6.)
                        .fill(if code == current {
                            k.c.bg_accent
                        } else {
                            k.c.layer_03
                        })
                        .hover_fill(k.c.layer_04)
                        .child(text(name.clone()).font(k.ty.text_xsmall_medium).color(
                            if code == current {
                                Color::WHITE
                            } else {
                                k.c.text_base
                            },
                        ))
                        .label(name.clone())
                        .key(format!("{id}-option-{code}"))
                        .on_press(move |s: &mut Gui| {
                            let t = s
                                .cfg
                                .desktop_input_tuning
                                .get_or_insert_with(DesktopInputTuning::default);
                            if left {
                                t.left_buttons[slot] = code;
                            } else {
                                t.right_buttons[slot] = code;
                            }
                            s.open = None;
                        }),
                );
            }
            body = body.child(keys);
        }
        rune_kit::Dialog::new("binding-picker", title.clone())
            .width(680.)
            .fit()
            .open(true)
            .on_close(|s: &mut Gui| s.open = None)
            .close_label(s.t("关闭", "Close"))
            .child(body)
            .build(k, layer);
    }
    row()
        .size(132., 27.)
        .radius(6.)
        .center()
        .fill(k.c.layer_01)
        .hover_fill(k.c.hover)
        .child(muted(k, caption))
        .label(title)
        .key(format!("{id}-trigger"))
        .on_press(move |s: &mut Gui| s.open = Some(id))
}

pub(super) fn rows(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<El> {
    let groups = choices(s);
    let mut card = |hand: Hand| {
        let left = hand == Hand::Left;
        let live = hand.live(s);
        let status = if live.active {
            if (0..=100).contains(&live.battery_percent) {
                format!("{}%", live.battery_percent)
            } else {
                s.t("实时", "Live").to_owned()
            }
        } else {
            s.t("等待输入", "Waiting for input").to_owned()
        };
        let title = if left {
            s.t("左手柄", "Left controller")
        } else {
            s.t("右手柄", "Right controller")
        };
        let labels = [
            if left { "X" } else { "A" },
            if left { "Y" } else { "B" },
            s.t("摇杆按压", "Stick click"),
            s.t("扳机键", "Trigger"),
            s.t("抓握键", "Grip"),
            "Home",
            if left {
                s.t("菜单键", "Menu")
            } else {
                s.t("截屏 / 录屏", "Capture")
            },
        ];
        let mut body = col()
            .grow(1.0)
            .w(0.0)
            .min_w(0.0)
            .radius(12.0)
            .border(1.0, k.c.border_base)
            .fill(k.c.layer_02)
            .px(12.0)
            .py(10.0)
            .child(
                row()
                    .w_full()
                    .center_y()
                    .h(24.0)
                    .gap(6.0)
                    .child(text(title).font(k.ty.body_medium).color(k.c.text_strong))
                    .child(info(
                        k,
                        s.t(
                            "左右拖动旋转，点击按键修改映射。",
                            "Drag horizontally to rotate. Click a key to remap.",
                        ),
                    ))
                    .child(spacer())
                    .child(dot(
                        if live.active {
                            k.c.success.icon
                        } else {
                            k.c.text_faint
                        },
                        6.0,
                    ))
                    .child(muted(k, status)),
            )
            .child(
                row()
                    .w_full()
                    .justify_center()
                    .child(illustration(s, k, hand, title, labels)),
            )
            .child(el().w_full().h(8.0))
            .child(el().w_full().h(1.0).fill(k.c.border_base))
            .child(el().w_full().h(5.0));
        for slot in [0usize, 1, 3, 4, 2, 5, 6] {
            let capture = !left && slot == 6;
            let pressed = !capture && hand.pressed(s, slot);
            let control = if capture {
                tag(k, s.t("系统保留", "System key"))
            } else {
                binding(
                    s,
                    k,
                    layer,
                    &groups,
                    hand,
                    slot,
                    format!("{title} · {}", labels[slot]),
                )
            };
            let mut line = row()
                .w_full()
                .center_y()
                .h(32.0)
                .px(3.0)
                .gap(6.0)
                .radius(6.0)
                .fill(if pressed {
                    k.c.bg_accent.alpha(0.10)
                } else {
                    Color::TRANSPARENT
                });
            if pressed {
                line = line.child(dot(k.c.bg_accent, 6.0));
            }
            body = body.child(
                line.child(text(labels[slot]).font(k.ty.ui_medium).color(if pressed {
                    k.c.text_accent
                } else {
                    k.c.text_base
                }))
                .child(spacer())
                .child(control),
            );
        }
        body.key(if left {
            "controller-left"
        } else {
            "controller-right"
        })
    };
    let pair = row()
        .w_full()
        .gap(12.0)
        .items_start()
        .child(card(Hand::Left))
        .child(card(Hand::Right));
    let event = s.t("右手柄 Menu 事件", "Right controller Menu event");
    let label = if Hand::Right.pressed(s, 6) {
        format!("● {event}")
    } else {
        event.to_owned()
    };
    let note = s.t(
        "按下时高亮。右手柄的截屏 / 录屏键是系统键，尚未确认它是否触发 Menu 事件。仅能映射头显转发的按键。",
        "Pressed buttons are highlighted. The headset may not forward the Capture key as a Menu event. Only forwarded events can be mapped.",
    );
    vec![
        row_pad(pair),
        explained(
            k,
            &label,
            note,
            binding(s, k, layer, &groups, Hand::Right, 6, event.to_owned()),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stick_travel_is_bounded_and_ignores_stale_or_invalid_axes() {
        let mut c = ControllerSnapshot {
            joystick_x: 1.0,
            joystick_y: 1.0,
            ..Default::default()
        };
        assert_eq!(stick_offset(&c), (0.0, 0.0));
        c.active = true;
        let (dx, dy) = stick_offset(&c);
        assert!(dx > 0.0 && dy < 0.0 && (dx.hypot(dy) - 4.0).abs() < 0.001);
        c.joystick_x = f32::NAN;
        c.joystick_y = -3.0;
        assert_eq!(stick_offset(&c), (0.0, 4.0));
    }
}
