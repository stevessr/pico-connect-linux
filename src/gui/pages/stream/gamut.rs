//! CIE 1931 xy reference, not a measured headset gamut. The QSV control
//! changes matrix coefficients, not the stream's BT.709 primary metadata.
use crate::{state::Gui, ui::muted};
use rune::{Color, El, Pixels, col, el, row, text};
use rune_kit::Kit;
use std::sync::OnceLock;

type Point = [f32; 2];
const LOCUS: &[Point] = include!("cie_xy.in");
// ITU-T H.273 table 2, codes 1 and 6. BT.601 also has a 625-line variant.
const HD: [Point; 3] = [[0.64, 0.33], [0.30, 0.60], [0.15, 0.06]];
const SD: [Point; 3] = [[0.63, 0.34], [0.31, 0.595], [0.155, 0.07]];
const WHITE: Point = [0.3127, 0.3290];
const SIDE: usize = 400;

fn rgb([x, y]: Point) -> [u8; 3] {
    // XYZ -> linear sRGB, normalized for display. Out-of-gamut hues clip.
    let z = 1.0 - x - y;
    let rgb = [
        3.2406 * x - 1.5372 * y - 0.4986 * z,
        -0.9689 * x + 1.8758 * y + 0.0415 * z,
        0.0557 * x - 0.2040 * y + 1.057 * z,
    ];
    let peak = rgb.into_iter().fold(0.0, f32::max);
    rgb.map(|v| (rune::color::srgb_encode((v / peak).clamp(0., 1.)) * 255.).round() as u8)
}

fn triangle([x, y]: Point, points: &[Point; 3], width: f32) -> bool {
    for i in 0..3 {
        let [a, b] = points[i];
        let [c, d] = points[(i + 1) % 3];
        let (dx, dy) = (c - a, d - b);
        let length = dx.hypot(dy);
        let along = ((x - a) * dx + (y - b) * dy) / length;
        let distance = ((x - a) * dy - (y - b) * dx).abs() / length;
        if (0.0..=length).contains(&along) && distance < width {
            return true;
        }
    }
    false
}

fn chart(sd: bool) -> &'static Pixels {
    static IMAGES: [OnceLock<Pixels>; 2] = [const { OnceLock::new() }; 2];
    IMAGES[sd as usize].get_or_init(|| {
        let active = if sd { &SD } else { &HD };
        let mut bytes = Vec::with_capacity(SIDE * SIDE * 4);
        // Equal scales on both axes. Intersect the spectral boundary and
        // its closing line of purples once per scanline, not per pixel.
        for j in 0..SIDE {
            let y = 0.90 - (j as f32 + 0.5) / SIDE as f32;
            let mut crossings = Vec::new();
            let mut prev = LOCUS[LOCUS.len() - 1];
            for &[x1, y1] in LOCUS {
                let [x0, y0] = prev;
                if (y0 > y) != (y1 > y) {
                    crossings.push(x0 + (y - y0) * (x1 - x0) / (y1 - y0));
                }
                prev = [x1, y1];
            }
            for i in 0..SIDE {
                let x = (i as f32 + 0.5) / SIDE as f32 - 0.08;
                let p = [x, y];
                let radius = (x - WHITE[0]).hypot(y - WHITE[1]);
                let grid = |v: f32| (v * 10. - (v * 10.).round()).abs() < 0.014;
                let pixel = if radius < 0.009 {
                    [255; 3]
                } else if radius < 0.018 {
                    [24; 3]
                } else if triangle(p, active, 0.004) {
                    [255; 3]
                } else if triangle(p, active, 0.009) {
                    [17, 21, 30]
                } else if crossings.iter().filter(|&&v| v > x).count() % 2 == 1 {
                    let inside = (0..3).all(|i| {
                        let [a, b] = active[i];
                        let [c, d] = active[(i + 1) % 3];
                        (c - a) * (y - b) >= (d - b) * (x - a)
                    });
                    if inside {
                        rgb(p)
                    } else {
                        rgb(p).map(|v| v / 3 + 20)
                    }
                } else if (-0.002..=0.802).contains(&x)
                    && (-0.002..=0.88).contains(&y)
                    && (grid(x) || grid(y))
                {
                    [48, 55, 68]
                } else {
                    [17, 21, 30]
                };
                bytes.extend_from_slice(&pixel);
                bytes.push(255);
            }
        }
        Pixels::from_rgba(SIDE as u32, SIDE as u32, bytes)
    })
}

pub(super) fn preview(s: &Gui, k: &Kit) -> El {
    let sd = s.cfg.qsv_color.bt601;
    let mut plot = el().size(200., 200.).radius(8.).pixels(chart(sd));
    for (x, y, label) in [
        (5., 2., "y"),
        (1., 53., ".6"),
        (1., 93., ".4"),
        (1., 133., ".2"),
        (49., 181., "0.2"),
        (89., 181., "0.4"),
        (129., 181., "0.6"),
        (181., 181., "x"),
        (84., 108., "D65"),
        (47., 41., "G"),
        (149., 102., "R"),
        (26., 162., "B"),
    ] {
        plot = plot.child(
            text(label)
                .absolute(x, y)
                .font(k.ty.text_xsmall_medium)
                .color(if label == "D65" || label == "G" {
                    Color::BLACK
                } else {
                    Color::WHITE
                }),
        );
    }
    let line = |name: &str, on: bool| {
        text(name.to_owned())
            .font(k.ty.ui)
            .color(if on { k.c.text_accent } else { k.c.text_base })
    };
    let notes=col().grow(1.).min_w(0.).gap(7.)
        .child(text(s.t("CIE 1931 xy · 参考色域","CIE 1931 xy · Reference gamuts")).font(k.ty.ui).color(k.c.text_base))
        .child(line(s.t("BT.709 · 高清桌面","BT.709 · HD desktop"),!sd))
        .child(line(s.t("BT.601 · 525 行标清","BT.601 · 525-line SD"),sd))
        .child(muted(k,if sd {
            s.t("BT.601 计算亮度时，红、蓝权重更高。适用于按标清矩阵解码的设备。","BT.601 gives red and blue more weight in luma. Use with SD decoders.")
        } else {
            s.t("BT.709 计算亮度时，绿色权重更高。推荐用于高清桌面。","BT.709 gives green more weight in luma. Recommended for HD desktops.")
        }).wrap())
        .child(muted(k,s.t("两者共用 D65 白点。切换矩阵不改变 BT.709 原色。此图不是头显实测结果。",
            "Both use D65. The matrix switch keeps BT.709 primaries. This is not a headset measurement.")).wrap());
    row()
        .w_full()
        .px(16.)
        .py(12.)
        .gap(16.)
        .center_y()
        .child(plot)
        .child(notes)
        .key("qsv-matrix-preview")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gamut_reference_geometry() {
        assert!(rgb(WHITE).iter().all(|&v| v >= 254));
        assert!(triangle([0.47, 0.465], &HD, 0.004));
        assert!(!triangle(WHITE, &HD, 0.004));
        assert!(!triangle(WHITE, &SD, 0.004));
        assert_eq!(LOCUS.len(), 69);
        assert!(!std::ptr::eq(chart(true), chart(false)));
    }
}
