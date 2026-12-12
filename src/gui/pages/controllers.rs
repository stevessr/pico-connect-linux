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
use crate::ui::{dot, icon_el, item, muted, row_pad, select_owned_width, tag};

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

macro_rules! mirrored {
    ($name:literal, $svg:expr) => {
        [
            Icon {
                name: concat!($name, "-l"),
                view: SIZE,
                body: $svg,
            },
            Icon {
                name: concat!($name, "-r"),
                view: SIZE,
                body: concat!(
                    r#"<g transform="translate(248 0) scale(-1 1)">"#,
                    $svg,
                    "</g>"
                ),
            },
        ]
    };
}

static SHELL: [Icon; 2] = mirrored!("p4u-shell", include_str!("../assets/p4u-shell.svg"));
static TRIGGER: [Icon; 2] = mirrored!(
    "p4u-trigger",
    r##"
    <path d="M134 61C137 44 147 32 155 38C164 45 154 71 146 78Q142 80 132 72C129 69 132 66 134 61Z"
      fill="currentColor" stroke="#7b8494" stroke-width="1.1"/>
    <path d="M137 58Q144 37 153 39" stroke="white" stroke-opacity=".65" fill="none"/>"##
);
static GRIP: [Icon; 2] = mirrored!(
    "p4u-grip",
    r##"
    <path d="M192 83C199 79 211 83 214 89Q218 95 213 100L195 99Q188 98 188 92Q188 86 192 83Z"
      fill="currentColor" stroke="#7b8494" stroke-width="1.1"/>
    <path d="M191 89Q195 78 210 87" stroke="white" stroke-opacity=".65" fill="none"/>"##
);
static LEADERS: [Icon; 2] = mirrored!(
    "p4u-leaders",
    r#"
    <path d="M139 69L123 92H100M207 93L227 76H243" stroke="currentColor" stroke-width="1" stroke-linejoin="round" fill="none"/>
    <circle cx="139" cy="69" r="2" fill="currentColor"/><circle cx="207" cy="93" r="2" fill="currentColor"/>"#
);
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
    fn x(self, x: f32) -> f32 {
        if self == Self::Left { x } else { SIZE - x }
    }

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

fn illustration(s: &Gui, k: &Kit, hand: Hand, title: &str, labels: [&str; 7]) -> El {
    let left = hand == Hand::Left;
    let x = |v| hand.x(v);
    let on = |slot| hand.pressed(s, slot);
    let ink = rune::color::hex("#343b49").unwrap();
    let rim = rune::color::hex("#939caa").unwrap();
    let side_key = rune::color::hex("#d1d7e1").unwrap();
    let active = k.c.bg_accent;
    let layer = |asset: &'static [Icon; 2], color| {
        el().absolute(0.0, 0.0)
            .size(SIZE, SIZE)
            .child(icon_el(&asset[hand as usize], SIZE, color))
    };
    let cap = |cx: f32, cy: f32, r: f32, pressed: bool, legend: El| {
        col()
            .absolute(x(cx) - r, cy - r)
            .size(r * 2.0, r * 2.0)
            .center()
            .radius(r)
            .border(1.0, if pressed { active } else { rim })
            .fill(if pressed { active } else { Color::WHITE })
            .shadow(1.2, 1.8, Color::BLACK.alpha(0.18))
            .child(legend.color(if pressed { Color::WHITE } else { ink }))
    };
    let caption = |cx: f32, cy: f32, width: f32, title: &'static str, pressed: bool| {
        row()
            .absolute(x(cx) - width / 2.0, cy)
            .size(width, 16.0)
            .center()
            .child(text(title).font(k.ty.text_xsmall_medium).color(if pressed {
                k.c.text_accent
            } else {
                k.c.text_muted
            }))
    };
    let (dx, dy) = stick_offset(hand.live(s));
    let stick = row()
        .absolute(x(47.0) - 12.0, 22.0)
        .size(24.0, 24.0)
        .radius(12.0)
        .fill(rim)
        .border(1.0, if on(2) { active } else { ink.alpha(0.45) })
        .child(
            el().absolute(3.0 + dx, 3.0 + dy)
                .size(18.0, 18.0)
                .radius(9.0)
                .linear_gradient(150.0, [(0.0, Color::WHITE), (1.0, side_key)])
                .border(2.0, if on(2) { active } else { Color::WHITE })
                .shadow(1.0, 2.0, Color::BLACK.alpha(0.35))
                .key(if left {
                    "left-stick-dot"
                } else {
                    "right-stick-dot"
                }),
        );
    let mut diagram = el()
        .size(SIZE, 232.0)
        .child(layer(&SHELL, Color::WHITE))
        .child(layer(&TRIGGER, if on(3) { active } else { side_key }))
        .child(layer(&GRIP, if on(4) { active } else { side_key }))
        .child(layer(&LEADERS, k.c.text_muted))
        .child(stick)
        .child(cap(
            58.0,
            63.0,
            8.5,
            on(0),
            text(if left { "X" } else { "A" }).font(k.ty.small_medium),
        ))
        .child(cap(
            74.0,
            48.5,
            8.5,
            on(1),
            text(if left { "Y" } else { "B" }).font(k.ty.small_medium),
        ))
        .child(cap(33.0, 62.0, 7.5, on(5), icon_el(&HOME, 11.0, ink)))
        // There is no verified bit for Capture. Don't infer it from right Menu.
        .child(cap(
            24.0,
            44.0,
            7.5,
            left && on(6),
            icon_el(if left { &MENU } else { &CAPTURE }, 10.0, ink),
        ))
        .child(caption(111.0, 94.0, 48.0, s.t("扳机", "Trigger"), on(3)))
        .child(caption(234.0, 57.0, 28.0, s.t("抓握", "Grip"), on(4)))
        .child(caption(58.0, 213.0, 80.0, s.t("正面", "Front"), false))
        .child(caption(190.0, 213.0, 80.0, s.t("侧面", "Side"), false));

    // Hit targets stay fixed while the live stick moves. They are shortcuts
    // to the dropdowns, never synthetic button events.
    let hits = [
        (58.0, 63.0, 20.0, 20.0),
        (74.0, 48.5, 20.0, 20.0),
        (47.0, 34.0, 24.0, 24.0),
        (145.0, 58.0, 30.0, 44.0),
        (202.0, 91.0, 30.0, 24.0),
        (33.0, 62.0, 18.0, 18.0),
        (24.0, 44.0, 18.0, 18.0),
    ];
    for (slot, (cx, cy, w, h)) in hits.into_iter().enumerate() {
        if !left && slot == 6 {
            continue;
        } // Capture belongs to the headset.
        let id = IDS[hand as usize][slot];
        let label = format!(
            "{} · {title} · {}",
            s.t("更改映射", "Edit binding"),
            labels[slot]
        );
        diagram = diagram.child(
            el().absolute(x(cx) - w / 2.0, cy - h / 2.0)
                .size(w, h)
                .radius(w / 2.0)
                .hover_fill(active.alpha(0.25))
                .label(label.clone())
                .help(label)
                .key(format!("hit-{id}"))
                .on_press_tx(move |s: &mut Gui, tx| {
                    s.open = Some(id);
                    tx.scroll_key_to(format!("{id}-trigger"), 210.0);
                }),
        );
    }
    diagram
}

// Resolve evdev key names once per view, not once for every dropdown.
fn options(s: &Gui) -> Vec<(String, String)> {
    let mut options = vec![
        (
            BUTTON_NATIVE.to_string(),
            s.t("默认行为", "Native / default").to_owned(),
        ),
        ("0".into(), s.t("禁用", "Disabled").to_owned()),
        ("272".into(), s.t("鼠标左键", "Mouse left").to_owned()),
        ("273".into(), s.t("鼠标右键", "Mouse right").to_owned()),
        ("274".into(), s.t("鼠标中键", "Mouse middle").to_owned()),
    ];
    const KEYS: &str = "esc backspace tab enter space left right up down home end pageup pagedown
        delete ctrl shift alt super back forward f1 f2 f3 f4 f5 f6 f7 f8 f9 f10 f11 f12
        a b c d e f g h i j k l m n o p q r s t u v w x y z 0 1 2 3 4 5 6 7 8 9";
    for key in KEYS.split_whitespace() {
        if let Ok(Some(code)) = parse_back_button_key(key) {
            let id = code.to_string();
            if !options.iter().any(|v| v.0 == id) {
                options.push((id, key.to_uppercase()));
            }
        }
    }
    options
}

pub(super) fn rows(s: &Gui, k: &Kit, layer: &mut Vec<El>, tuning: &DesktopInputTuning) -> Vec<El> {
    let choices = options(s);
    let mut binding = |hand: Hand, slot: usize| {
        let left = hand == Hand::Left;
        let code = if left {
            tuning.left_buttons[slot]
        } else {
            tuning.right_buttons[slot]
        };
        let mut opts = choices.clone();
        let current = code.to_string();
        if !opts.iter().any(|v| v.0 == current) {
            opts.push((current.clone(), format!("evdev {code}")));
        }
        select_owned_width(
            s,
            k,
            layer,
            IDS[hand as usize][slot],
            opts,
            &current,
            144.0,
            move |s, id| {
                if let Ok(code) = id.parse::<u16>() {
                    let t = s
                        .cfg
                        .desktop_input_tuning
                        .get_or_insert_with(DesktopInputTuning::default);
                    if left {
                        t.left_buttons[slot] = code;
                    } else {
                        t.right_buttons[slot] = code;
                    }
                }
            },
        )
    };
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
        for slot in [3usize, 4, 2, 1, 0, 5, 6] {
            let capture = !left && slot == 6;
            let pressed = !capture && hand.pressed(s, slot);
            let control = if capture {
                tag(k, s.t("系统保留", "System key"))
            } else {
                binding(hand, slot).label(format!("{title} · {}", labels[slot]))
            };
            let mut line = row()
                .w_full()
                .center_y()
                .h(40.0)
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
        row_pad(
            col()
                .w_full()
                .gap(10.0)
                .child(muted(
                    k,
                    s.t(
                        "点击图中的按键可直接修改映射。",
                        "Click a button in the diagram to edit its binding.",
                    ),
                ))
                .child(pair),
        ),
        item(k, &label, binding(Hand::Right, 6).label(event)),
        row_pad(muted(k, note).w_full().wrap()),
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
