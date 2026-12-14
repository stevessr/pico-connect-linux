//! Small, dependency-free waiting room rendered in headset space, not a game launcher.
use super::office::{HEIGHT, Panel, WIDTH};
use super::session::{FovSnapshot, VrTrackingState};

pub(super) const FPS: u32 = 30;

type Vec3 = [f32; 3];
type Quat = [f32; 4];

#[derive(Default)]
pub(super) struct Home {
    anchor: Option<Vec3>,
}

impl Home {
    pub(super) fn render(
        &mut self,
        width: usize,
        height: usize,
        state: &VrTrackingState,
        panels: &[Panel],
    ) -> Option<[Vec<u8>; 2]> {
        let hmd = &state.hmd;
        if !hmd.active || hmd.timestamp_ns <= 0 || !hmd.position.iter().all(|p| p.is_finite()) {
            return None;
        }
        let q = normalize(hmd.orientation)?;
        let anchor = *self.anchor.get_or_insert(hmd.position);
        let center = [
            (hmd.position[0] - anchor[0]).clamp(-2.7, 2.7),
            (1.58 + hmd.position[1] - anchor[1]).clamp(0.24, 2.74),
            (hmd.position[2] - anchor[2]).clamp(-2.7, 2.7),
        ];
        let ipd = if (0.04..0.09).contains(&state.ipd) {
            state.ipd
        } else {
            0.064
        };
        let render = |eye: usize, fov: &FovSnapshot| {
            let offset = if state.eye_to_head_valid {
                [state.left_eye_pos, state.right_eye_pos][eye]
            } else {
                [ipd * if eye == 0 { -0.5 } else { 0.5 }, 0., 0.]
            };
            let offset = if offset.iter().all(|v| v.is_finite() && v.abs() < 0.15) {
                rotate(q, offset)
            } else {
                [0.; 3]
            };
            let origin = std::array::from_fn(|i| center[i] + offset[i]);
            let eye_q = if state.eye_to_head_valid {
                normalize([state.left_eye_rot, state.right_eye_rot][eye])
                    .unwrap_or([0., 0., 0., 1.])
            } else {
                [0., 0., 0., 1.]
            };
            draw_eye(
                width,
                height,
                origin,
                q,
                eye_q,
                fov,
                state.enc_aadt_mode,
                state.render_eye_width >= 3000,
                panels,
            )
        };
        Some([render(0, &state.left_fov), render(1, &state.right_fov)])
    }
}

fn normalize(q: Quat) -> Option<Quat> {
    let norm = q.iter().map(|x| x * x).sum::<f32>();
    (0.8..=1.2)
        .contains(&norm)
        .then(|| q.map(|x| x / norm.sqrt()))
}

fn rotate([x, y, z, w]: Quat, v: Vec3) -> Vec3 {
    let t = [
        2. * (y * v[2] - z * v[1]),
        2. * (z * v[0] - x * v[2]),
        2. * (x * v[1] - y * v[0]),
    ];
    [
        v[0] + w * t[0] + y * t[2] - z * t[1],
        v[1] + w * t[1] + z * t[0] - x * t[2],
        v[2] + w * t[2] + x * t[1] - y * t[0],
    ]
}

// Same fixed and centered curves as native-openvr/aadt.h.
fn source_uv(v: f32, mode: u32, large: bool) -> f32 {
    if mode == 1 {
        let lo = if large { 2. / 11. } else { 0.125 };
        let a = if large { 0.580_937_5 } else { 0.5 };
        if v <= lo {
            return (v * a).sqrt();
        }
        if v >= 1. - lo {
            return 1. - ((1. - v) * a).sqrt();
        }
        return if large {
            (v - lo) * 0.55 + 0.325
        } else {
            (v - lo) * (2. / 3.) + 0.25
        };
    }
    if mode != 0 {
        return v;
    }
    let mut prev = (0., 0.);
    let (inner, outer) = if large { (1.6, 0.64) } else { (4. / 3., 0.8) };
    for i in 1..=30 {
        let x = if i == 30 { 1. } else { (i + 1) as f32 / 32. };
        let f = if x < 0.25 {
            2. * x * x
        } else if x > 0.75 {
            1. - 2. * (1. - x).powi(2)
        } else {
            (x - 0.25) * 1.5 + 0.125
        };
        let y = f.min(0.3125) * outer
            + (f - 0.3125).clamp(0., 0.375) * inner
            + (f - 0.6875).max(0.) * outer;
        if y >= v || i == 30 {
            return (prev.0 + (v - prev.1) / (y - prev.1) * (x - prev.0)).clamp(0., 1.);
        }
        prev = (x, y);
    }
    v
}

fn draw_eye(
    width: usize,
    height: usize,
    origin: Vec3,
    q: Quat,
    eye_q: Quat,
    fov: &FovSnapshot,
    mode: u32,
    large: bool,
    panels: &[Panel],
) -> Vec<u8> {
    // Raycast a stylized low-detail room, then expand to the negotiated AADT size.
    // Work per frame is bounded even on 4K headsets.
    let sw = width.div_ceil(6).clamp(1, 240);
    let sh = height.div_ceil(6).clamp(1, 240);
    let [l, r, u, b] = if fov.left < 0.
        && fov.right > 0.
        && fov.up > 0.
        && fov.down < 0.
        && [fov.left, fov.right, fov.up, fov.down]
            .iter()
            .all(|a| a.abs() < 1.55)
    {
        [
            fov.left.tan(),
            fov.right.tan(),
            fov.up.tan(),
            fov.down.tan(),
        ]
    } else {
        [-1., 1., 1., -1.]
    };
    let xs: Vec<_> = (0..sw)
        .map(|x| l + (r - l) * source_uv((x as f32 + 0.5) / sw as f32, mode, large))
        .collect();
    let ys: Vec<_> = (0..sh)
        .map(|y| u + (b - u) * source_uv((y as f32 + 0.5) / sh as f32, mode, large))
        .collect();
    let mut image = Vec::with_capacity(width * height * 4);
    let mut row = vec![0; width * 4];
    for (y, dy) in ys.into_iter().enumerate() {
        let y0 = (y * height).div_ceil(sh);
        let y1 = ((y + 1) * height).div_ceil(sh);
        for (x, dx) in xs.iter().copied().enumerate() {
            let ray = rotate(q, rotate(eye_q, [dx, dy, -1.]));
            let color = room_color(origin, ray);
            let begin = (x * width).div_ceil(sw) * 4;
            let end = ((x + 1) * width).div_ceil(sw) * 4;
            for pixel in row[begin..end].chunks_exact_mut(4) {
                pixel.copy_from_slice(&color);
            }
        }
        for _ in y0..y1 {
            image.extend_from_slice(&row);
        }
    }
    if !panels.is_empty() {
        // Project text at native eye resolution, not the coarse room resolution.
        let xs: Vec<_> = (0..width)
            .map(|x| l + (r - l) * source_uv((x as f32 + 0.5) / width as f32, mode, large))
            .collect();
        let ys: Vec<_> = (0..height)
            .map(|y| u + (b - u) * source_uv((y as f32 + 0.5) / height as f32, mode, large))
            .collect();
        let world = |ray| rotate(q, rotate(eye_q, ray));
        let right = world([1., 0., 0.]);
        for panel in panels {
            overlay(&mut image, &xs, &ys, origin, right, &world, panel);
        }
    }
    image
}

// For each row the rotated sightline is base + x*right. Intersect the
// panel's four half-spaces in tangent coordinates before sampling. This
// skips off-screen windows without scanning the full eye once per panel.
fn overlay(
    image: &mut [u8],
    xs: &[f32],
    ys: &[f32],
    origin: Vec3,
    right: Vec3,
    world: &impl Fn(Vec3) -> Vec3,
    panel: &Panel,
) {
    let p = panel.layout;
    let depth = origin[2] + p.distance;
    if depth <= 0.01 || panel.pixels.len() != WIDTH * HEIGHT * 4 {
        return;
    }
    let h = p.width * HEIGHT as f32 / WIDTH as f32;
    let left = p.x - p.width * 0.5 - origin[0];
    let bottom = 1.58 + p.y - h * 0.5 - origin[1];
    let bounds = |v: Vec3| {
        [
            -v[2],
            depth * v[0] + left * v[2],
            -depth * v[0] - (left + p.width) * v[2],
            depth * v[1] + bottom * v[2],
            -depth * v[1] - (bottom + h) * v[2],
        ]
    };
    let slopes = bounds(right);
    let scale = WIDTH as f32 / p.width;
    'rows: for (&y, row) in ys.iter().zip(image.chunks_exact_mut(xs.len() * 4)) {
        let base = world([0., y, -1.]);
        let (mut lo, mut hi) = (xs[0], xs[xs.len() - 1]);
        for (a, b) in slopes.into_iter().zip(bounds(base)) {
            if a > 0. {
                lo = lo.max(-b / a);
            } else if a < 0. {
                hi = hi.min(-b / a);
            } else if b < 0. {
                continue 'rows;
            }
        }
        if hi < lo {
            continue;
        }
        let start = xs.partition_point(|&x| x < lo);
        let end = xs.partition_point(|&x| x <= hi);
        for (&x, pixel) in xs[start..end]
            .iter()
            .zip(row[start * 4..end * 4].chunks_exact_mut(4))
        {
            let t = -depth / (base[2] + x * right[2]);
            let u = (((base[0] + x * right[0]) * t - left) * scale) as usize;
            let v = ((bottom + h - (base[1] + x * right[1]) * t) * scale) as usize;
            let offset = 4 * (u.min(WIDTH - 1) + WIDTH * v.min(HEIGHT - 1));
            pixel.copy_from_slice(&panel.pixels[offset..offset + 4]);
        }
    }
}

fn room_color(p: Vec3, d: Vec3) -> [u8; 4] {
    let mut best = f32::INFINITY;
    let mut face = 0;
    for axis in 0..3 {
        if d[axis].abs() < 1e-5 {
            continue;
        }
        let boundary = match (axis, d[axis] > 0.) {
            (1, true) => 3.,
            (1, false) => 0.,
            (_, true) => 3.,
            (_, false) => -3.,
        };
        let t = (boundary - p[axis]) / d[axis];
        if t > 0. && t < best {
            best = t;
            face = axis;
        }
    }
    let [x, y, z] = std::array::from_fn(|i| p[i] + best * d[i]);
    let near_grid = |p: f32| (p - p.round()).abs() < 0.027;
    let color = match face {
        1 if d[1] < 0. => {
            let checker = (x.floor() as i32 + z.floor() as i32) & 1;
            if near_grid(x) || near_grid(z) {
                [50, 94, 96]
            } else if checker == 0 {
                [28, 44, 50]
            } else {
                [34, 53, 60]
            }
        }
        1 if x.abs() < 0.13 || z.abs() < 0.13 => [104, 183, 160],
        1 => [31, 37, 53],
        2 if d[2] < 0. && x.abs() < 1.1 && (0.62..2.48).contains(&y) => {
            if x.abs() > 0.97 || y < 0.75 || y > 2.35 {
                [239, 108, 82]
            } else if ((x * x + (y - 1.55).powi(2)).sqrt() - 0.46).abs() < 0.045 {
                [247, 166, 112]
            } else {
                [36, 52, 71]
            }
        }
        _ if y < 0.18 => [74, 156, 148],
        _ if y > 2.7 => [66, 106, 126],
        _ => [37 + face as u8 * 6, 56, 69],
    };
    [color[0], color[1], color[2], 255]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_home_stereo_room_tracks_motion() {
        let mut house = Home::default();
        let mut state = VrTrackingState::default();
        assert!(house.render(173, 137, &state, &[]).is_none());
        state.hmd.active = true;
        state.hmd.timestamp_ns = 72;
        let [l, r] = house.render(173, 137, &state, &[]).unwrap();
        assert_eq!(l.len(), 173 * 137 * 4);
        assert_eq!(l.len(), r.len());
        assert_ne!(l, r);
        assert!(l.chunks_exact(4).any(|p| p == [239, 108, 82, 255]));
        state.hmd.position[0] += 0.4;
        let moved = house.render(173, 137, &state, &[]).unwrap();
        assert_ne!(moved[0], l);
    }

    #[test]
    fn native_home_office_uses_stereo_projection_and_full_resolution() {
        let mut home = Home::default();
        let mut state = VrTrackingState::default();
        state.hmd.active = true;
        state.hmd.timestamp_ns = 72;
        let panel = |distance, c: [u8; 4]| Panel {
            layout: super::super::office::Layout {
                x: 0.,
                y: 0.,
                width: 1.,
                distance,
            },
            pixels: std::sync::Arc::new(c.repeat(WIDTH * HEIGHT)),
        };
        let marker = [8, 9, 10, 255];
        let bounds = |img: &[u8]| {
            let row = &img[120 * 321 * 4..121 * 321 * 4];
            let l = row.chunks_exact(4).position(|p| p == marker).unwrap();
            let r = row.chunks_exact(4).rposition(|p| p == marker).unwrap();
            (l, r)
        };
        for mode in [0, 1, 2] {
            state.enc_aadt_mode = mode;
            let near = home
                .render(
                    321,
                    241,
                    &state,
                    &[panel(2.0, [1, 2, 3, 255]), panel(1.0, marker)],
                )
                .unwrap();
            let far = home
                .render(321, 241, &state, &[panel(2.0, marker)])
                .unwrap();
            let (l, r) = bounds(&near[0]);
            let (a, b) = bounds(&far[0]);
            assert!(r - l > b - a && l > bounds(&near[1]).0);
            state.hmd.position[0] = 0.12;
            let moved = home
                .render(321, 241, &state, &[panel(1.0, marker)])
                .unwrap();
            assert!(bounds(&moved[0]).0 < l);
            state.hmd.position[0] = 0.;
        }
        state.hmd.orientation = [0., 1., 0., 0.];
        let behind = home
            .render(321, 241, &state, &[panel(1.0, marker)])
            .unwrap();
        assert!(!behind[0].chunks_exact(4).any(|p| p == marker));
    }
}
