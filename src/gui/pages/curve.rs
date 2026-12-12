//! Edit the same deadzone-normalized power law used by joystick scrolling.
use crate::{
    state::Gui,
    ui::{explained, muted, slider},
};
use pico_connect_linux::desktop::input::DesktopInputTuning;
use rune::{Drag, El, Shape, Tx, canvas_with, col, row, spacer};
use rune_kit::Kit;

fn exponent(x: f64, y: f64, dead: f64) -> Option<f64> {
    let u = (x - dead) / (1.0 - dead);
    // Neither endpoint determines an exponent.
    if !(0.01..=0.99).contains(&u) {
        return None;
    }
    Some((y.clamp(1e-9, 1.0).ln() / u.ln()).clamp(0.5, 3.0))
}

pub(super) fn editor(s: &Gui, k: &Kit, t: &DesktopInputTuning) -> El {
    let (dead, power) = (t.stick_deadzone as f32, t.stick_curve as f32);
    let (accent, grid, point) = (k.c.bg_accent, k.c.border_base, k.c.text_strong);
    let title = s.t("响应曲线", "Response curve");
    let plot = canvas_with(move |[w, h], _| {
        let mut shape = Shape::new().rect([0., 0., w * dead, h], accent.alpha(0.09));
        for i in 0..=4 {
            let f = i as f32 / 4.;
            shape = shape.stroke([[w * f, 0.], [w * f, h]], 1., grid).stroke(
                [[0., h * f], [w, h * f]],
                1.,
                grid,
            );
        }
        let at = |u: f32| [w * (dead + (1. - dead) * u), h * (1. - u.powf(power))];
        let path: Vec<_> = std::iter::once([0., h])
            .chain((0..=128).map(|i| at(i as f32 / 128.)))
            .collect();
        let [x, y] = at(0.5);
        shape
            .stroke([at(0.), at(1.)], 1., point.alpha(0.25))
            .stroke(path, 3., accent)
            .rounded_rect([x - 7., y - 7., 14., 14.], 7., accent)
            .rounded_rect([x - 4., y - 4., 8., 8.], 4., point)
    })
    .w_full()
    .h(146.)
    .key("stick-plot")
    .label(title)
    .on_drag(|s: &mut Gui, d: &mut Drag, _: &mut Tx| {
        if let Some(t) = &mut s.cfg.desktop_input_tuning {
            if let Some(v) = exponent(
                (d.x / d.w) as f64,
                1. - (d.y / d.h) as f64,
                t.stick_deadzone,
            ) {
                t.stick_curve = (v * 100.).round() / 100.;
            }
        }
    });
    col()
        .w_full()
        .child(explained(
            k,
            title,
            s.t(
                "拖动曲线调整灵敏度。阴影为死区，斜线为线性响应。",
                "Drag to shape sensitivity. Shading marks the deadzone; the diagonal is linear.",
            ),
            slider(
                k,
                title,
                "p4u-stick-curve",
                power,
                0.5..=3.,
                0.01,
                format!("{power:.2}"),
                |s, v, _| {
                    if let Some(t) = &mut s.cfg.desktop_input_tuning {
                        t.stick_curve = v as f64;
                    }
                },
            ),
        ))
        .child(
            col()
                .w_full()
                .px(22.)
                .pb(14.)
                .gap(8.)
                .child(muted(k, s.t("滚动输出 · 100%", "Scroll output · 100%")))
                .child(plot)
                .child(
                    row()
                        .w_full()
                        .child(muted(k, "0%"))
                        .child(spacer())
                        .child(muted(k, s.t("摇杆偏移 · 100%", "Stick travel · 100%"))),
                ),
        )
}

#[test]
fn drag_inverts_scroll_response() {
    for p in [0.5, 1., 1.6, 3.] {
        assert!((exponent(0.6, 0.5_f64.powf(p), 0.2).unwrap() - p).abs() < 1e-6);
    }
    assert_eq!(exponent(0.1, 0.9, 0.2), None);
    assert_eq!(exponent(1., 1., 0.2), None);
}
