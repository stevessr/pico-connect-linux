//! PICO 4 Ultra input monitor and desktop bindings.
//! The two PICO4S meshes share the same coordinate space and binding slots.
mod model;
mod picker;
use crate::state::Gui;
use crate::ui::{dot, explained, info, muted, row_pad, tag};
use picker::binding;
use pico_connect_linux::desktop::input::{CONTROLLER_BUTTON_MASKS, STICK_FIRST};
use pico_connect_linux::vr::session::ControllerSnapshot;
use rune::{Color, El, col, el, row, spacer, text};
use rune_kit::Kit;

const SIZE: f32 = 248.0;
const IDS: [[&str; STICK_FIRST + 4]; 2] = [
    [
        "map-l-x",
        "map-l-y",
        "map-l-stick",
        "map-l-trigger",
        "map-l-grip",
        "map-l-home",
        "map-l-menu",
        "map-l-stick-up",
        "map-l-stick-down",
        "map-l-stick-left",
        "map-l-stick-right",
    ],
    [
        "map-r-a",
        "map-r-b",
        "map-r-stick",
        "map-r-trigger",
        "map-r-grip",
        "map-r-home",
        "map-r-menu",
        "map-r-stick-up",
        "map-r-stick-down",
        "map-r-stick-left",
        "map-r-stick-right",
    ],
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Hand {
    Left,
    Right,
}

impl Hand {
    pub(super) fn live(self, s: &Gui) -> &ControllerSnapshot {
        if self == Self::Left {
            &s.vr.left_controller
        } else {
            &s.vr.right_controller
        }
    }

    pub(super) fn orientation(self, s: &Gui) -> Option<[f32; 4]> {
        s.st.connected_peer.as_ref()?;
        let pose = match self {
            Self::Left => &s.vr.left_controller_pose,
            Self::Right => &s.vr.right_controller_pose,
        };
        let norm = pose.orientation.iter().map(|v| v * v).sum::<f32>().sqrt();
        if !pose.active || !norm.is_finite() || norm < 1e-6 {
            return None;
        }
        Some(pose.orientation.map(|v| v / norm))
    }

    pub(super) fn preview(self, s: &Gui, orientation: Option<[f32; 4]>) -> El {
        model::live(s, self, orientation)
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
    let index = hand as usize;
    let mirror = if left { 1. } else { -1. };
    let yaw = s.controller_yaw[index];
    let diagram = el().size(SIZE, 218.).key(format!("model-{index}")).on_drag(
        move |s: &mut Gui, d: &mut rune::Drag, _: &mut rune::Tx| {
            if matches!(d.phase, rune::Phase::Down) {
                d.data = s.controller_yaw[index];
            }
            s.controller_yaw[index] = (d.data + d.dx * 0.018).rem_euclid(std::f32::consts::TAU);
        },
    );
    let diagram = model::draw(diagram, s, k, hand, title, labels);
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

pub(super) fn rows(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<El> {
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
        let side = hand as usize;
        if let Some(t) = &s.cfg.desktop_input_tuning {
            let enabled = t.scroll_enabled && [t.left_stick_enabled, t.right_stick_enabled][side];
            body = body.child(row().w_full().center_y().h(36.)
                .child(text(s.t("摇杆滚动", "Stick scrolling")).font(k.ty.ui_medium).color(k.c.text_base))
                .child(spacer())
                .child(crate::ui::switch(k, enabled, move |s| {
                    if let Some(t) = &mut s.cfg.desktop_input_tuning { t.toggle_scroll(side); }
                }).label(if side == 0 { s.t("左手柄摇杆滚动", "Left stick scrolling") }
                    else { s.t("右手柄摇杆滚动", "Right stick scrolling") })
                    .key(if side == 0 { "scroll-left" } else { "scroll-right" })));
        }
        let flick_label = s.t("摇杆快速拨动", "Quick stick flicks");
        let flick = s.cfg.desktop_input_tuning.as_ref().is_some_and(|t| t.stick_flick[side]);
        body = body.child(el().w_full().h(1.).fill(k.c.border_base)).child(
            row().w_full().center_y().gap(4.).h(36.)
                .child(text(flick_label).font(k.ty.ui_medium).color(k.c.text_base))
                .child(info(k, s.t(
                    "中位→单方向至少 90%→回中，两段均按时才触发一次，否则保持普通滚动。按压独立。可在摇杆与滚动中测时，实时生效。",
                    "Center → at least 90% → center within both time limits for one tap. A timeout resumes scrolling. Click is separate. Calibrate under Stick & scrolling. Applies live.",
                )))
                .child(spacer())
                .child(crate::ui::switch(k, flick, move |s| {
                    let tuning = s.cfg.desktop_input_tuning.get_or_insert_with(Default::default);
                    tuning.stick_flick[side] = !tuning.stick_flick[side];
                }).label(format!("{title} · {flick_label}")).key(if left { "map-l-flick" } else { "map-r-flick" })),
        );
        if flick {
            for (dir, label) in [
                s.t("上拨", "Flick up"), s.t("下拨", "Flick down"),
                s.t("左拨", "Flick left"), s.t("右拨", "Flick right"),
            ].into_iter().enumerate() {
                body = body.child(
                    row().w_full().center_y().h(32.).px(3.)
                        .child(text(label).font(k.ty.ui_medium).color(k.c.text_base))
                        .child(spacer())
                        .child(binding(s, k, layer, hand, STICK_FIRST + dir, format!("{title} · {label}"))),
                );
            }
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
            binding(s, k, layer, Hand::Right, 6, event.to_owned()),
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
