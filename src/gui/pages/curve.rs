//! Edit the same normalized response used by joystick scrolling.
use crate::{
    state::Gui,
    ui::{explained, muted, slider},
};
use pico_connect_linux::desktop::input::{StickProfile, stick_response};
use rune::{Drag, El, Phase, Shape, Tx, canvas_with, col, row, spacer};
use rune_kit::Kit;

fn exponent(x: f64, y: f64, dead: f64) -> Option<f64> {
    let u = (x - dead) / (1.0 - dead);
    // Neither endpoint determines an exponent.
    if !(0.01..=0.99).contains(&u) {
        return None;
    }
    Some((y.clamp(1e-9, 1.0).ln() / u.ln()).clamp(0.5, 3.0))
}

// d.data tracks a grabbed knot for the whole gesture, not whichever is
// nearest later. A click adds a knot; dragging empty space retains power editing.
fn edit(t: &mut StickProfile, d: &mut Drag) {
    if d.cancelled() || d.w <= 0. || d.h <= 0. {
        return;
    }
    let dead = t.stick_deadzone;
    let width = d.w as f64 * (1. - dead);
    let x = (d.x as f64 - d.w as f64 * dead) / width;
    let y = (1. - d.y as f64 / d.h as f64).clamp(0., 1.);
    let points = &mut t.stick_points;
    if matches!(d.phase, Phase::Down) {
        d.data = 0.;
        let distance = |p: &[f64; 2]| ((p[0] - x) * width).hypot((p[1] - y) * d.h as f64);
        if let Some((i, _)) = points
            .iter()
            .enumerate()
            .filter(|(_, p)| distance(p) < 10.)
            .min_by(|(_, a), (_, b)| distance(a).total_cmp(&distance(b)))
        {
            if d.clicks == 2 {
                points.remove(i);
                d.data = -1.;
            } else {
                d.data = (i + 1) as f32;
            }
        }
        return;
    }
    if d.data < 0. {
        return;
    }
    let moved = d.dx.hypot(d.dy) > 3.;
    if d.data > 0. {
        if !moved {
            return;
        }
        let i = d.data as usize - 1;
        if i >= points.len() {
            return;
        }
        let lo = if i == 0 { 0. } else { points[i - 1][0] };
        let hi = points.get(i + 1).map_or(1., |p| p[0]);
        let gap = (4. / width).min((hi - lo) / 3.);
        if lo + gap < hi - gap {
            points[i] = [x.clamp(lo + gap, hi - gap), y];
        }
    } else if moved && points.is_empty() {
        if let Some(v) = exponent(d.x as f64 / d.w as f64, y, dead) {
            t.stick_curve = (v * 100.).round() / 100.;
        }
    } else if !moved && matches!(d.phase, Phase::Up) && x > 0. && x < 1. {
        let i = points.partition_point(|p| p[0] < x);
        if let Some(p) = points.iter_mut().find(|p| (p[0] - x).abs() * width < 4.) {
            p[1] = y;
        } else {
            points.insert(i, [x, y]);
        }
    }
}

pub(super) fn editor(s: &Gui, k: &Kit, t: &StickProfile, side: usize) -> El {
    let (dead, power) = (t.stick_deadzone as f32, t.stick_curve as f32);
    let (accent, grid, point) = (k.c.bg_accent, k.c.border_base, k.c.text_strong);
    let title = s.t("响应曲线", "Response curve");
    let points = t.stick_points.clone();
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
        let at = |u: f32, v: f32| [w * (dead + (1. - dead) * u), h * (1. - v)];
        let sample = |u: f64| at(u as f32, stick_response(u, power as f64, &points) as f32);
        let mut path = vec![[0., h], sample(0.)];
        let mut start = 0.0;
        for end in points.iter().map(|p| p[0]).chain([1.0]) {
            let steps = ((end - start) * w as f64 / 2.0).ceil().max(2.0) as usize;
            path.extend(
                (1..=steps).map(|i| sample(start + (end - start) * i as f64 / steps as f64)),
            );
            start = end;
        }
        let handles = if points.is_empty() {
            vec![sample(0.5)]
        } else {
            points.iter().map(|p| sample(p[0])).collect()
        };
        shape = shape
            .stroke([at(0., 0.), at(1., 1.)], 1., point.alpha(0.25))
            .stroke(path, 3., accent);
        for [x, y] in handles {
            shape = shape
                .rounded_rect([x - 7., y - 7., 14., 14.], 7., accent)
                .rounded_rect([x - 4., y - 4., 8., 8.], 4., point);
        }
        shape
    })
    .w_full()
    .h(146.)
    .key("stick-plot")
    .label(title)
    .on_drag(move |s: &mut Gui, d: &mut Drag, _: &mut Tx| {
        if let Some(t) = &mut s.cfg.desktop_input_tuning {
            edit(t.profile_mut(side), d);
        }
    });
    let control = if !t.stick_points.is_empty() {
        row()
            .center_y()
            .gap(12.)
            .child(muted(
                k,
                format!("{} · {}", s.t("自定义", "Custom"), t.stick_points.len()),
            ))
            .child(
                rune_kit::Button::new(s.t("恢复指数曲线", "Restore power curve"))
                    .variant(rune_kit::ButtonVariant::Outline)
                    .on_press(move |s: &mut Gui| {
                        if let Some(t) = &mut s.cfg.desktop_input_tuning {
                            t.profile_mut(side).stick_points.clear();
                        }
                    })
                    .build(k)
                    .key("curve-reset"),
            )
    } else {
        slider(
            k,
            title,
            "p4u-stick-curve",
            power,
            0.5..=3.,
            0.01,
            format!("{power:.2}"),
            move |s, v, _| {
                if let Some(t) = &mut s.cfg.desktop_input_tuning {
                    t.profile_mut(side).stick_curve = v as f64;
                }
            },
        )
    };
    col()
        .w_full()
        .child(explained(
            k,
            title,
            s.t(
                "单击添加中间点，拖动调整，双击删除。无中间点时拖动调整指数。阴影为死区。",
                "Click to add points, drag to move, double-click to remove. Drag without points to adjust the exponent. Shading marks the deadzone.",
            ),
            control,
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
