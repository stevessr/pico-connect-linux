//! Small orthographic software renderer for the PICO4S pack.
//! A shared depth/part buffer makes only the exposed surfaces clickable.
use super::{Gui, Hand, IDS, Kit, SIZE, stick_offset};
use rune::{El, Pixels, el};
use std::cell::RefCell;

const DATA: [&[u8]; 2] = [
    include_bytes!("../../assets/pico4s/left.bin"),
    include_bytes!("../../assets/pico4s/right.bin"),
];
const SCALE: usize = 2;
const W: usize = SIZE as usize * SCALE;
const H: usize = 218 * SCALE;
const ATLAS: usize = 512 * 512 * 3;
const TRI: usize = 1 + 3 * 8 * 4;

#[derive(Clone, Copy, PartialEq)]
struct Pose {
    yaw: f32,
    stick: (f32, f32),
    pressed: [bool; 7],
}
struct Frame {
    pose: Pose,
    pixels: Pixels,
    hits: [Option<[f32; 4]>; 7],
}
thread_local! {
    static CACHE:RefCell<[Option<Frame>;2]>=const {RefCell::new([None,None])};
}

fn render(data: &[u8], pose: Pose) -> Frame {
    let (sin, cos) = pose.yaw.sin_cos();
    let (sp, cp) = 0.31_f32.sin_cos();
    let mut depth = vec![f32::NEG_INFINITY; W * H];
    let mut parts = vec![7u8; W * H];
    let mut rgba = vec![0u8; W * H * 4];
    for tri in data[ATLAS..].chunks_exact(TRI) {
        let slot = tri[0];
        let vertex = |n: usize| {
            let at = |i: usize| {
                let j = 1 + n * 32 + 4 * i;
                f32::from_le_bytes(tri[j..j + 4].try_into().unwrap())
            };
            let (x, y, z) = (at(0) * 1000., at(1) * 1000. + 10., at(2) * 1000. - 89.);
            let front = y * cp - z * sp;
            let (dx, dy) = if slot == 2 { pose.stick } else { (0., 0.) };
            let nx = at(5);
            let nf = at(6) * cp - at(7) * sp;
            let ny = at(6) * sp + at(7) * cp;
            let light = 0.77
                + 0.22 * (0.78 * (nf * cos - nx * sin) - 0.45 * (nx * cos + nf * sin) - 0.43 * ny);
            [
                (SIZE * 0.5 + 1.53 * (x * cos + front * sin) + dx * cos) * SCALE as f32,
                (110. + 1.53 * (y * sp + z * cp) + dy) * SCALE as f32,
                front * cos - x * sin,
                at(3) * 512.,
                (1. - at(4)) * 512.,
                light,
            ]
        };
        let [a, b, c] = [vertex(0), vertex(1), vertex(2)];
        let det = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
        if det.abs() < 0.001 {
            continue;
        }
        let span = |i: usize, max| {
            (a[i].min(b[i]).min(c[i]) as usize)..(a[i].max(b[i]).max(c[i]).ceil() as usize).min(max)
        };
        for y in span(1, H) {
            for x in span(0, W) {
                let (px, py) = (x as f32 + 0.5 - a[0], y as f32 + 0.5 - a[1]);
                let u = (px * (c[1] - a[1]) - py * (c[0] - a[0])) / det;
                let v = (py * (b[0] - a[0]) - px * (b[1] - a[1])) / det;
                if u < 0. || v < 0. || u + v > 1. {
                    continue;
                }
                let interp = |i: usize| a[i] + u * (b[i] - a[i]) + v * (c[i] - a[i]);
                let p = y * W + x;
                let z = interp(2);
                if z <= depth[p] {
                    continue;
                }
                depth[p] = z;
                parts[p] = slot;
                let texel =
                    3 * ((interp(4) as usize).min(511) * 512 + (interp(3) as usize).min(511));
                let light = interp(5);
                let lit = pose.pressed.get(slot as usize) == Some(&true);
                for i in 0..3 {
                    let value = data[texel + i] as f32 * light;
                    rgba[p * 4 + i] = if lit {
                        (value * 0.25 + [82., 95., 193.][i]) as u8
                    } else {
                        value as u8
                    };
                }
                rgba[p * 4 + 3] = 255;
            }
        }
    }
    let mut bounds = [[W, H, 0, 0, 0]; 7];
    for (p, slot) in parts.into_iter().enumerate() {
        if let Some(b) = bounds.get_mut(slot as usize) {
            let (x, y) = (p % W, p / W);
            b[0] = b[0].min(x);
            b[1] = b[1].min(y);
            b[2] = b[2].max(x);
            b[3] = b[3].max(y);
            b[4] += 1;
        }
    }
    let hits = bounds.map(|[l, t, r, b, count]| {
        if count < 32 * SCALE * SCALE {
            return None;
        }
        let scale = SCALE as f32;
        let (w, h) = (
            ((r - l) as f32 / scale).max(16.),
            ((b - t) as f32 / scale).max(16.),
        );
        Some([
            ((l + r) as f32 / scale - w) * 0.5,
            ((t + b) as f32 / scale - h) * 0.5,
            w,
            h,
        ])
    });
    Frame {
        pose,
        pixels: Pixels::from_rgba(W as u32, H as u32, rgba),
        hits,
    }
}

pub(super) fn draw(
    mut diagram: El,
    s: &Gui,
    k: &Kit,
    hand: Hand,
    title: &str,
    labels: [&str; 7],
) -> El {
    let index = hand as usize;
    let pose = Pose {
        yaw: s.controller_yaw[index],
        stick: stick_offset(hand.live(s)),
        pressed: std::array::from_fn(|i| (hand == Hand::Left || i != 6) && hand.pressed(s, i)),
    };
    let (pixels, hits) = CACHE.with_borrow_mut(|cache| {
        let entry = &mut cache[index];
        if entry.as_ref().is_none_or(|f| f.pose != pose) {
            *entry = Some(render(DATA[index], pose));
        }
        let frame = entry.as_ref().unwrap();
        (frame.pixels.clone(), frame.hits)
    });
    diagram = diagram.child(el().size(SIZE, 218.).pixels(&pixels));
    for (slot, hit) in hits.into_iter().enumerate() {
        let Some([x, y, w, h]) = hit else { continue };
        let id = IDS[index][slot];
        let label = format!("{title} · {}", labels[slot]);
        let cap = el().absolute(x, y).size(w, h).radius(w.min(h) * 0.45);
        diagram = diagram.child(if hand == Hand::Right && slot == 6 {
            cap.help(s.t("截屏 / 录屏 · 系统保留", "Capture · system key"))
        } else {
            cap.key(format!("hit-{id}"))
                .hover_fill(k.c.bg_accent.alpha(0.4))
                .label(label.clone())
                .help(label)
                .on_press(move |s: &mut Gui| super::picker::open(s, hand, slot))
        });
    }
    diagram
}
