//! Small orthographic software renderer for the PICO4S pack.
//! A shared depth/part buffer makes only the exposed surfaces clickable.
use super::{Gui, Hand, IDS, Kit, SIZE, stick_offset};
use rune::{El, Pixels, el};
use std::cell::RefCell;

const DATA: [&[u8]; 2] = [
    include_bytes!("../../assets/pico4s/left.bin"),
    include_bytes!("../../assets/pico4s/right.bin"),
];
const IDENTITY: [f32; 4] = [0., 0., 0., 1.];
const ATLAS: usize = 512 * 512 * 3;
const TRI: usize = 1 + 3 * 8 * 4;

const QUAT_DEADBAND_DOT: f32 = 0.999_997_6; // cos(0.25° / 2)
/// Cap software 3D preview redraws to 10 Hz while actively VR streaming.
const LIVE_PREVIEW_VR_STREAM_MIN_INTERVAL: f64 = 0.1;

#[derive(Clone, Copy, PartialEq)]
struct Pose {
    orientation: [f32; 4],
    yaw: f32,
    stick: (f32, f32),
    pressed: [bool; 7],
}

impl Pose {
    fn approx_eq(&self, other: &Self) -> bool {
        self.yaw == other.yaw
            && self.stick == other.stick
            && self.pressed == other.pressed
            && orientation_close(self.orientation, other.orientation)
    }
}

fn orientation_close(a: [f32; 4], b: [f32; 4]) -> bool {
    let dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
    let na = a[0] * a[0] + a[1] * a[1] + a[2] * a[2] + a[3] * a[3];
    let nb = b[0] * b[0] + b[1] * b[1] + b[2] * b[2] + b[3] * b[3];
    if na <= 1e-6 || nb <= 1e-6 {
        return a == b;
    }
    dot.abs() >= QUAT_DEADBAND_DOT * (na * nb).sqrt()
}

struct Scratch {
    depth: Vec<f32>,
    parts: Vec<u8>,
    rgba: Vec<u8>,
}

struct Frame {
    pose: Pose,
    pixels: Pixels,
    hits: [Option<[f32; 4]>; 7],
    rendered_at: f64,
}
thread_local! {
    static CACHE:RefCell<[Option<Frame>;2]>=const {RefCell::new([None,None])};
    static SCRATCH: RefCell<Scratch> = const { RefCell::new(Scratch { depth: Vec::new(), parts: Vec::new(), rgba: Vec::new() }) };
}

// OpenVR model coordinates and pose snapshots both use XYZW rotations.
// Rotate around the mesh centre, before the fixed preview camera transform.
fn rotation([x, y, z, w]: [f32; 4]) -> impl Fn([f32; 3]) -> [f32; 3] {
    let rows = [
        [
            1. - 2. * (y * y + z * z),
            2. * (x * y - z * w),
            2. * (x * z + y * w),
        ],
        [
            2. * (x * y + z * w),
            1. - 2. * (x * x + z * z),
            2. * (y * z - x * w),
        ],
        [
            2. * (x * z - y * w),
            2. * (y * z + x * w),
            1. - 2. * (x * x + y * y),
        ],
    ];
    move |[a, b, c]| rows.map(|r| r[0] * a + r[1] * b + r[2] * c)
}

fn render<const EDITOR: bool>(data: &[u8], pose: Pose, pixels: Pixels, rendered_at: f64) -> Frame {
    let scale = if EDITOR { 2 } else { 1 };
    let width = SIZE as usize * scale;
    let height = 218 * scale;
    let rotate = rotation(pose.orientation);
    let zoom = if EDITOR { 1.53 } else { 1.48 };
    let (sin, cos) = pose.yaw.sin_cos();
    let (sp, cp) = 0.31_f32.sin_cos();
    SCRATCH.with_borrow_mut(|scratch| {
        let len = width * height;
        scratch.depth.resize(len, f32::NEG_INFINITY);
        scratch.depth.fill(f32::NEG_INFINITY);
        if EDITOR {
            scratch.parts.resize(len, 7u8);
            scratch.parts.fill(7u8);
        }
        let depth = &mut scratch.depth;
        let parts = &mut scratch.parts;
        let mut rgba = std::mem::take(&mut scratch.rgba);
        rgba.resize(len * 4, 0);
        rgba.fill(0);
        for tri in data[ATLAS..].as_chunks::<TRI>().0 {
            let slot = tri[0];
            let vertex = |n: usize| {
                let at = |i: usize| {
                    let j = 1 + n * 32 + 4 * i;
                    f32::from_le_bytes(tri[j..j + 4].try_into().unwrap())
                };
                let (dx, dy) = if slot == 2 { pose.stick } else { (0., 0.) };
                let [x, y, z] = rotate([
                    at(0) * 1000. + dx / zoom,
                    at(1) * 1000. + 10. + dy * sp / zoom,
                    at(2) * 1000. - 89. + dy * cp / zoom,
                ]);
                let front = y * cp - z * sp;
                let [nx, up, back] = rotate([at(5), at(6), at(7)]);
                let nf = up * cp - back * sp;
                let ny = up * sp + back * cp;
                let light = 0.77
                    + 0.22 * (0.78 * (nf * cos - nx * sin) - 0.45 * (nx * cos + nf * sin) - 0.43 * ny);
                [
                    (SIZE * 0.5 + zoom * (x * cos + front * sin)) * scale as f32,
                    (110. + zoom * (y * sp + z * cp)) * scale as f32,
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
            for y in span(1, height) {
                for x in span(0, width) {
                    let (px, py) = (x as f32 + 0.5 - a[0], y as f32 + 0.5 - a[1]);
                    let u = (px * (c[1] - a[1]) - py * (c[0] - a[0])) / det;
                    let v = (py * (b[0] - a[0]) - px * (b[1] - a[1])) / det;
                    if u < 0. || v < 0. || u + v > 1. {
                        continue;
                    }
                    let interp = |i: usize| a[i] + u * (b[i] - a[i]) + v * (c[i] - a[i]);
                    let p = y * width + x;
                    let z = interp(2);
                    if z <= depth[p] {
                        continue;
                    }
                    depth[p] = z;
                    if EDITOR {
                        parts[p] = slot;
                    }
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
        let mut bounds = [[width, height, 0, 0, 0]; 7];
        if EDITOR {
            for (p, &slot) in parts.iter().enumerate() {
                if let Some(b) = bounds.get_mut(slot as usize) {
                    let (x, y) = (p % width, p / width);
                    b[0] = b[0].min(x);
                    b[1] = b[1].min(y);
                    b[2] = b[2].max(x);
                    b[3] = b[3].max(y);
                    b[4] += 1;
                }
            }
        }
        let hits = bounds.map(|[l, t, r, b, count]| {
            if count < 32 * scale * scale {
                return None;
            }
            let scale = scale as f32;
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
        scratch.rgba = pixels.replace(width as u32, height as u32, rgba);
        Frame {
            pose,
            pixels,
            hits,
            rendered_at,
        }
    })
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
        orientation: IDENTITY,
        yaw: s.controller_yaw[index],
        stick: stick_offset(hand.live(s)),
        pressed: std::array::from_fn(|i| (hand == Hand::Left || i != 6) && hand.pressed(s, i)),
    };
    let (pixels, hits) = CACHE.with_borrow_mut(|cache| {
        let entry = &mut cache[index];
        if entry.as_ref().is_none_or(|f| f.pose != pose) {
            let pixels = entry.take().map_or_else(Pixels::new, |frame| frame.pixels);
            *entry = Some(render::<true>(DATA[index], pose, pixels, s.now));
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

pub(super) fn live(s: &Gui, hand: Hand, orientation: Option<[f32; 4]>) -> El {
    el().size(186., 163.5)
        .pixels(&live_pixels(s, hand, orientation))
}

fn live_pixels(s: &Gui, hand: Hand, orientation: Option<[f32; 4]>) -> Pixels {
    // Keep the smaller read-only preview independent of the binding editor's hit map.
    thread_local! {
        static LIVE: RefCell<[Option<Frame>; 2]> = const { RefCell::new([None, None]) };
    }
    let index = hand as usize;
    let c = hand.live(s);
    let input = s.st.connected_peer.is_some() && c.active;
    // Desktop sessions may send only buttons. Use a fixed three-quarter view,
    // never the last tracked pose. Subpixel stick noise need not redraw the mesh.
    let (dx, dy) = if input { stick_offset(c) } else { (0., 0.) };
    let pose = Pose {
        orientation: orientation.unwrap_or(IDENTITY),
        yaw: match (orientation, hand) {
            (Some(_), _) => 0.,
            (None, Hand::Left) => -0.38,
            (None, Hand::Right) => 0.38,
        },
        stick: (dx.round(), dy.round()),
        pressed: std::array::from_fn(|i| {
            input
                && (((hand == Hand::Left || i != 6) && hand.pressed(s, i))
                    || (i == 3 && c.trigger > 0.05)
                    || (i == 4 && c.grip > 0.05))
        }),
    };
    let streaming = !s.demo
        && (s
            .st
            .connected_peer
            .as_ref()
            .is_some_and(|p| p.vr_streaming || p.desktop_streaming)
            || s.st
                .connected_peers
                .values()
                .any(|p| p.vr_streaming || p.desktop_streaming));
    LIVE.with_borrow_mut(|cache| {
        let entry = &mut cache[index];
        let needs_render = match entry.as_ref() {
            None => true,
            Some(frame) => {
                if frame.pose.approx_eq(&pose) {
                    false
                } else {
                    !(streaming
                        && s.now > frame.rendered_at
                        && s.now - frame.rendered_at < LIVE_PREVIEW_VR_STREAM_MIN_INTERVAL)
                }
            }
        };
        if needs_render {
            // Keep the texture identity stable as tracking samples arrive.
            let pixels = entry.take().map_or_else(Pixels::new, |frame| frame.pixels);
            *entry = Some(render::<false>(DATA[index], pose, pixels, s.now));
        }
        entry.as_ref().unwrap().pixels.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_view_reuses_frames_and_still_accepts_input() {
        let mut s = Gui::new(true);
        crate::demo::fill(&mut s);
        s.vr.left_controller.active = true;
        s.vr.left_controller.joystick_x = 0.;
        let frame = |s: &Gui| live_pixels(s, Hand::Left, None).signature();
        let initial = frame(&s);
        s.vr.left_controller.joystick_x = 0.002;
        s.vr.left_controller.battery_percent = 50;
        assert_eq!(frame(&s), initial);
        s.vr.left_controller.joystick_x = 0.9;
        let moved = frame(&s);
        assert_ne!(moved, initial);
        s.vr.left_controller.state_bitmask = super::super::CONTROLLER_BUTTON_MASKS[0];
        let pressed = frame(&s);
        assert_ne!(pressed, moved);
        assert_eq!(frame(&s), pressed);
        s.st.connected_peer = None;
        assert_ne!(frame(&s), pressed);
    }

    #[test]
    fn live_frames_follow_all_three_axes_and_button_input() {
        let base = Pose {
            orientation: IDENTITY,
            yaw: 0.,
            stick: (0., 0.),
            pressed: [false; 7],
        };
        let pixels = Pixels::new();
        let draw = |pose| render::<false>(DATA[0], pose, pixels.clone(), 0.0).pixels.rgba();
        let neutral = draw(base);
        assert!(neutral.chunks_exact(4).any(|p| p[3] != 0));
        for axis in 0..3 {
            let mut pose = base;
            pose.orientation[3] = std::f32::consts::FRAC_1_SQRT_2;
            pose.orientation[axis] = pose.orientation[3];
            assert!(draw(pose) != neutral, "axis {axis}");
        }
        let mut pressed = base;
        pressed.pressed[0] = true;
        assert!(draw(pressed) != neutral);
        assert!(
            draw(Pose {
                stick: (3., 0.),
                ..base
            }) != neutral
        );
    }

    #[test]
    fn live_preview_throttles_rerender_during_active_vr_streaming() {
        let mut s = Gui::new(false);
        crate::demo::fill(&mut s);
        s.vr.left_controller.active = true;
        s.now = 10.0;
        let q0 = Some([0.0, 0.0, 0.0, 1.0]);
        let q1 = Some([0.0, 0.38268343, 0.0, 0.92387953]);
        let sig0 = live_pixels(&s, Hand::Left, q0).signature();
        // Within 100 ms while vr_streaming is active, pose churn reuses cached preview pixels.
        s.now = 10.033;
        let sig_throttled = live_pixels(&s, Hand::Left, q1).signature();
        assert_eq!(sig_throttled, sig0);
        // Once the 100 ms window elapses, preview updates.
        s.now = 10.12;
        let sig_updated = live_pixels(&s, Hand::Left, q1).signature();
        assert_ne!(sig_updated, sig0);
    }
}
