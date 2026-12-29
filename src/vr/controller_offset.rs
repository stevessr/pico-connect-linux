//! Controller pose offsets of the official PICO PC driver.
//!
//! The headset reports each controller at PICO's own tracking origin. The official SteamVR
//! driver (`driver_pico.dll` of PICO Connect 20.6.7.8 for Windows, `PicoController::UpdatePose`
//! -> `FUN_180014350`) moves that pose to the origin its render models and input profiles are
//! built for before handing it to SteamVR:
//!
//! ```text
//! q_steamvr = q_pico * q_off                       q_off = Z(roll) * Y(yaw) * X(pitch)
//! p_steamvr = p_pico + rotate(q_steamvr, t)        t in the controller's own frame (metres)
//! ```
//!
//! Velocities are passed through unchanged, as the official driver does. The SteamVR render
//! models (`{vrlink}` Steam Link and the official `{pico}` ones) share this origin, so without
//! the offset controllers sit about 6 cm back and 4 cm low and are pitched 30 degrees.
//!
//! The model is chosen from the headset's device name like the official driver does
//! (`FUN_18000dea0`): a '2' -> Neo 2, else a '3' -> Neo 3, else "4 Ultra" -> PICO 4S / 4 Ultra,
//! else a '4' -> PICO 4, else PICO 4S / 4 Ultra (e.g. PICO Space Pro, which reports "swan").
//!
//! Values per model (left / right; angles in degrees, `FUN_180017fd0`):
//!
//! | Model                  | x              | y     | z      | pitch | yaw         | roll |
//! | ---------------------- | -------------- | ----- | ------ | ----- | ----------- | ---- |
//! | Neo 2 (oculus_touch)   | 0              | 0     | 0      | 0     | 0           | 0    |
//! | Neo 3                  | -0.006 / 0.006 | 0.007 | -0.077 | 28    | 0           | 0    |
//! | PICO 4                 | -0.002 / 0.002 | 0.007 | -0.075 | 33    | -3 / 3      | 0    |
//! | PICO 4S / 4 Ultra      | -0.002 / 0.002 | 0.007 | -0.075 | 30    | -3 / 3      | 0    |
//!
//! When the official driver drives a controller device from bare-hand tracking ("Pico Hand",
//! `FUN_180014740`) it applies a second offset after the first: x 0.04 / -0.04, y 0.01,
//! z -0.03, pitch 5, yaw 7 / -7, roll -95 / 95. This driver models hands separately, so that one
//! is recorded here only.

/// Controller families the official driver tells apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerModel {
    Neo2,
    Neo3,
    Pico4,
    Pico4S,
}

/// A pose offset: translation `t` (metres, controller frame) and Euler angles (degrees).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoseOffset {
    pub t: [f64; 3],
    pub pitch: f64,
    pub yaw: f64,
    pub roll: f64,
}

/// Precomputed controller pose offset with constant quaternion `q_off = Z(roll) * Y(yaw) * X(pitch)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompiledPoseOffset {
    pub t: [f64; 3],
    pub q_off: [f64; 4], // w, x, y, z
}

impl PoseOffset {
    pub fn compile(&self) -> CompiledPoseOffset {
        CompiledPoseOffset {
            t: self.t,
            q_off: mul(mul(axis(2, self.roll), axis(1, self.yaw)), axis(0, self.pitch)),
        }
    }
}

static MODEL_OFFSETS: std::sync::LazyLock<[[CompiledPoseOffset; 2]; 4]> =
    std::sync::LazyLock::new(|| {
        [
            [
                ControllerModel::Neo2.offset(true).compile(),
                ControllerModel::Neo2.offset(false).compile(),
            ],
            [
                ControllerModel::Neo3.offset(true).compile(),
                ControllerModel::Neo3.offset(false).compile(),
            ],
            [
                ControllerModel::Pico4.offset(true).compile(),
                ControllerModel::Pico4.offset(false).compile(),
            ],
            [
                ControllerModel::Pico4S.offset(true).compile(),
                ControllerModel::Pico4S.offset(false).compile(),
            ],
        ]
    });

impl ControllerModel {
    /// The official driver's choice from the headset device name.
    pub fn from_device_name(name: &str) -> Self {
        if name.contains('2') {
            Self::Neo2
        } else if name.contains('3') {
            Self::Neo3
        } else if name.contains("4 Ultra") || name.contains("4 ultra") {
            Self::Pico4S
        } else if name.contains('4') {
            Self::Pico4
        } else {
            Self::Pico4S
        }
    }

    pub fn offset(self, left: bool) -> PoseOffset {
        let side = if left { -1.0 } else { 1.0 };
        match self {
            Self::Neo2 => PoseOffset {
                t: [0.0; 3],
                pitch: 0.0,
                yaw: 0.0,
                roll: 0.0,
            },
            Self::Neo3 => PoseOffset {
                t: [0.006 * side, 0.007, -0.077],
                pitch: 28.0,
                yaw: 0.0,
                roll: 0.0,
            },
            Self::Pico4 => PoseOffset {
                t: [0.002 * side, 0.007, -0.075],
                pitch: 33.0,
                yaw: 3.0 * side,
                roll: 0.0,
            },
            Self::Pico4S => PoseOffset {
                t: [0.002 * side, 0.007, -0.075],
                pitch: 30.0,
                yaw: 3.0 * side,
                roll: 0.0,
            },
        }
    }

    /// Return the precomputed constant quaternion + translation offset for this model and hand
    /// (zero per-packet `sin`/`cos`).
    pub fn compiled_offset(self, left: bool) -> &'static CompiledPoseOffset {
        &MODEL_OFFSETS[self as usize][usize::from(!left)]
    }
}

type Quat = [f64; 4]; // w, x, y, z

fn mul(a: Quat, b: Quat) -> Quat {
    [
        a[0] * b[0] - a[1] * b[1] - a[2] * b[2] - a[3] * b[3],
        a[0] * b[1] + a[1] * b[0] + a[2] * b[3] - a[3] * b[2],
        a[0] * b[2] - a[1] * b[3] + a[2] * b[0] + a[3] * b[1],
        a[0] * b[3] + a[1] * b[2] - a[2] * b[1] + a[3] * b[0],
    ]
}

fn axis(i: usize, deg: f64) -> Quat {
    let h = deg.to_radians() / 2.0;
    let mut q = [h.cos(), 0.0, 0.0, 0.0];
    q[1 + i] = h.sin();
    q
}

fn rotate(q: Quat, v: [f64; 3]) -> [f64; 3] {
    let r = mul(mul(q, [0.0, v[0], v[1], v[2]]), [q[0], -q[1], -q[2], -q[3]]);
    [r[1], r[2], r[3]]
}

/// Move a PICO controller pose (`rot` as `[x, y, z, w]`) using a precomputed offset (no trig).
pub fn apply_compiled(off: &CompiledPoseOffset, pos: &mut [f32; 3], rot: &mut [f32; 4]) {
    if off.t == [0.0; 3] && off.q_off == [1.0, 0.0, 0.0, 0.0] {
        return;
    }
    let q = [rot[3], rot[0], rot[1], rot[2]].map(f64::from);
    let q = mul(q, off.q_off);
    let d = rotate(q, off.t);
    for i in 0..3 {
        pos[i] = (f64::from(pos[i]) + d[i]) as f32;
    }
    *rot = [q[1], q[2], q[3], q[0]].map(|c| c as f32);
}

/// Move a PICO controller pose (`rot` as `[x, y, z, w]`) to the official driver's origin.
pub fn apply(off: &PoseOffset, pos: &mut [f32; 3], rot: &mut [f32; 4]) {
    apply_compiled(&off.compile(), pos, rot);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_official_driver() {
        // Expected values from running the decompiled official code (FUN_180014350 with the
        // PICO 4S left offset) on an identity pose.
        let mut pos = [0.0f32; 3];
        let mut rot = [0.0f32, 0.0, 0.0, 1.0];
        apply(&ControllerModel::Pico4S.offset(true), &mut pos, &mut rot);
        let close = |a: f32, b: f64| (f64::from(a) - b).abs() < 1e-5;
        assert!(
            close(pos[0], 0.00122) && close(pos[1], 0.04356) && close(pos[2], -0.06147),
            "{pos:?}"
        );
        assert!(
            close(rot[3], 0.96559)
                && close(rot[0], 0.25873)
                && close(rot[1], -0.02528)
                && close(rot[2], 0.00678),
            "{rot:?}"
        );
    }

    #[test]
    fn offset_is_in_the_controller_frame() {
        // A controller turned 180 degrees about Y: "forward" (-z) is world +z.
        let mut pos = [1.0f32, 1.0, 1.0];
        let mut rot = [0.0f32, 1.0, 0.0, 0.0];
        let off = PoseOffset {
            t: [0.0, 0.0, -0.1],
            pitch: 0.0,
            yaw: 0.0,
            roll: 0.0,
        };
        apply(&off, &mut pos, &mut rot);
        assert!(
            (pos[2] - 1.1).abs() < 1e-6 && (pos[0] - 1.0).abs() < 1e-6,
            "{pos:?}"
        );
    }

    #[test]
    fn model_follows_the_headset_name() {
        assert_eq!(
            ControllerModel::from_device_name("swan"),
            ControllerModel::Pico4S
        );
        assert_eq!(
            ControllerModel::from_device_name("PICO 4 Ultra"),
            ControllerModel::Pico4S
        );
        assert_eq!(
            ControllerModel::from_device_name("PICO 4"),
            ControllerModel::Pico4
        );
        assert_eq!(
            ControllerModel::from_device_name("PICO Neo3 Link"),
            ControllerModel::Neo3
        );
        assert_eq!(
            ControllerModel::from_device_name("Pico Neo 2"),
            ControllerModel::Neo2
        );
    }

    #[test]
    fn compiled_offsets_match_euler_apply_for_all_models() {
        for model in [
            ControllerModel::Neo2,
            ControllerModel::Neo3,
            ControllerModel::Pico4,
            ControllerModel::Pico4S,
        ] {
            for left in [true, false] {
                let mut p1 = [0.25f32, 1.15, -0.42];
                let mut r1 = [0.1f32, -0.2, 0.3, 0.92736185];
                let mut p2 = p1;
                let mut r2 = r1;
                apply(&model.offset(left), &mut p1, &mut r1);
                apply_compiled(model.compiled_offset(left), &mut p2, &mut r2);
                assert_eq!(p1, p2, "{model:?} left={left}");
                assert_eq!(r1, r2, "{model:?} left={left}");
            }
        }
    }
}
