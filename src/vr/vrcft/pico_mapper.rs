use super::*;

// ---------------------------------------------------------------------------------------------

/// PICO face weight indices (`VRCFTPicoModule.Data.BlendShape.Index`).
pub(super) mod pico {
    pub const EYE_LOOK_DOWN_L: usize = 0;
    pub const NOSE_SNEER_L: usize = 1;
    pub const EYE_LOOK_IN_L: usize = 2;
    pub const BROW_INNER_UP: usize = 3;
    pub const BROW_DOWN_R: usize = 4;
    pub const MOUTH_CLOSE: usize = 5;
    pub const MOUTH_LOWER_DOWN_R: usize = 6;
    pub const JAW_OPEN: usize = 7;
    pub const MOUTH_UPPER_UP_R: usize = 8;
    pub const MOUTH_SHRUG_UPPER: usize = 9;
    pub const MOUTH_FUNNEL: usize = 10;
    pub const EYE_LOOK_IN_R: usize = 11;
    pub const EYE_LOOK_DOWN_R: usize = 12;
    pub const NOSE_SNEER_R: usize = 13;
    pub const MOUTH_ROLL_UPPER: usize = 14;
    pub const JAW_RIGHT: usize = 15;
    pub const BROW_DOWN_L: usize = 16;
    pub const MOUTH_SHRUG_LOWER: usize = 17;
    pub const MOUTH_ROLL_LOWER: usize = 18;
    pub const MOUTH_SMILE_L: usize = 19;
    pub const MOUTH_PRESS_L: usize = 20;
    pub const MOUTH_SMILE_R: usize = 21;
    pub const MOUTH_PRESS_R: usize = 22;
    pub const MOUTH_DIMPLE_R: usize = 23;
    pub const MOUTH_LEFT: usize = 24;
    pub const JAW_FORWARD: usize = 25;
    pub const EYE_SQUINT_L: usize = 26;
    pub const MOUTH_FROWN_L: usize = 27;
    pub const EYE_BLINK_L: usize = 28;
    pub const CHEEK_SQUINT_L: usize = 29;
    pub const BROW_OUTER_UP_L: usize = 30;
    pub const EYE_LOOK_UP_L: usize = 31;
    pub const JAW_LEFT: usize = 32;
    pub const MOUTH_STRETCH_L: usize = 33;
    pub const MOUTH_PUCKER: usize = 34;
    pub const EYE_LOOK_UP_R: usize = 35;
    pub const BROW_OUTER_UP_R: usize = 36;
    pub const CHEEK_SQUINT_R: usize = 37;
    pub const EYE_BLINK_R: usize = 38;
    pub const MOUTH_UPPER_UP_L: usize = 39;
    pub const MOUTH_FROWN_R: usize = 40;
    pub const EYE_SQUINT_R: usize = 41;
    pub const MOUTH_STRETCH_R: usize = 42;
    pub const CHEEK_PUFF: usize = 43;
    pub const EYE_LOOK_OUT_L: usize = 44;
    pub const EYE_LOOK_OUT_R: usize = 45;
    pub const EYE_WIDE_R: usize = 46;
    pub const EYE_WIDE_L: usize = 47;
    pub const MOUTH_RIGHT: usize = 48;
    pub const MOUTH_DIMPLE_L: usize = 49;
    pub const MOUTH_LOWER_DOWN_L: usize = 50;
    pub const TONGUE_OUT: usize = 51;

    /// `Updater.GetShapeMult`: per-shape gain for shapes passed straight through.
    ///
    /// Except MouthUpperUp (x1.7), MouthLowerDown (x1.2) and MouthStretch (x1.5), which stay at
    /// 1: those weights already rest well above zero on the Space Pro (UpperUp ~0.15, Stretch
    /// ~0.42), and the module's gains (tuned on a PICO 4 Pro) left the avatar's lips parted.
    pub fn mult(i: usize) -> f32 {
        match i {
            47 | 46 | 16 | 4 => 1.25,
            30 | 36 => 1.15,
            32 | 15 => 1.6,
            24 | 48 => 1.35,
            49 | 23 => 1.4,
            29 | 37 => 1.5,
            51 => 0.75,
            _ => 1.0,
        }
    }
}

/// `config.ini` defaults the module writes on first run (tuned on PICO headsets).
mod cfg {
    pub const EYE_GAIN_X: f32 = 1.0;
    pub const EYE_GAIN_Y: f32 = 1.0;
    pub const EYE_GAIN_Y_UP: f32 = 1.30;
    pub const EYE_GAIN_Y_DOWN: f32 = 1.0;
    pub const JAW_OPEN_FLOOR: f32 = 0.05;
    pub const JAW_OPEN_GAIN: f32 = 1.0;
    pub const MOUTH_FROWN_FLOOR: f32 = 0.14;
    pub const MOUTH_FROWN_GAIN: f32 = 3.30;
    pub const MOUTH_SMILE_GAIN: f32 = 1.50;
    pub const MOUTH_PUCKER_FLOOR: f32 = 0.10;
    pub const MOUTH_PUCKER_GAIN: f32 = 1.0;
    pub const MOUTH_FUNNEL_FLOOR: f32 = 0.05;
    pub const MOUTH_ROLL_LOWER_FLOOR: f32 = 0.16;
    pub const MOUTH_ROLL_UPPER_FLOOR: f32 = 0.05;
    pub const CHEEK_PUFF_FLOOR: f32 = 0.14;
    pub const CHEEK_PUFF_GAIN: f32 = 2.50;
    pub const CHEEK_PUFF_CROSS_THRESHOLD: f32 = 0.25;
    pub const WINK_TRIGGER_HIGH: f32 = 0.65;
    pub const WINK_TRIGGER_LOW: f32 = 0.30;
    pub const WINK_COLLAPSE_LOW: f32 = 0.35;
    pub const WINK_SYMMETRY_BAND: f32 = 0.10;
    /// `Updater.SmoothingFactor`.
    pub const SMOOTHING: f32 = 0.5;
}

pub(super) fn calibrate(raw: f32, floor: f32, gain: f32) -> f32 {
    ((raw - floor) * gain).clamp(0.0, 1.0)
}

/// Eye tracker direction (+X right, +Y up, -Z forward) → VRCFT tangent gaze.
pub(super) fn tangent_gaze(v: [f32; 3]) -> Option<[f32; 2]> {
    let n2 = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    if !n2.is_finite() || n2 < 0.25 || v[2] > -0.05 {
        return None;
    }
    let fwd = -v[2];
    Some([(v[0] / fwd).clamp(-1.0, 1.0), (v[1] / fwd).clamp(-1.0, 1.0)])
}

/// How the eye tracker's gaze reaches the avatar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EyeOptions {
    /// Gaze angle sent as ±1 on the avatar's `EyeX/Y` parameters; `None` sends VRCFT's raw
    /// tangent (±1 only at 45°, so most avatars barely move their eyes).
    pub param_range_deg: Option<f32>,
    /// Drive both eyes from the combined gaze: the per-eye samples disagree by their own noise
    /// and dropouts, which looks cross-eyed on the avatar.
    pub sync_eyes: bool,
}

impl Default for EyeOptions {
    fn default() -> Self {
        Self {
            param_range_deg: Some(30.0),
            sync_eyes: true,
        }
    }
}

impl EyeOptions {
    fn param_gaze(&self, tangent: [f32; 2]) -> [f32; 2] {
        match self.param_range_deg {
            Some(range) if range > 1.0 => {
                tangent.map(|t| (t.atan().to_degrees() / range).clamp(-1.0, 1.0))
            }
            _ => tangent,
        }
    }
}

/// Stateful PICO → Unified mapping (wink latch, cheek-puff smoothing, pupil range, last valid
/// eye-tracker samples).
#[derive(Debug, Default)]
pub struct PicoMapper {
    wink_armed: bool,
    latched_blink: (f32, f32),
    last_mouth_left: f32,
    last_mouth_right: f32,
    last_gaze: ([f32; 2], [f32; 2]),
    last_pupil_mm: (f32, f32),
    dilation: DilationRange,
    eye_options: EyeOptions,
}

pub(super) fn smoothstep(edge0: f32, edge1: f32, v: f32) -> f32 {
    let t = ((v - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// PICO under-reports MouthFunnel: an "o" mostly shows up as MouthPucker. Hand the pucker over to
/// the funnel as the pucker grows and the lips are not pressed, on one continuous curve (VRCFT's
/// module switched at pucker > 0.3 / press < 0.2 and drove both outputs at full strength). From
/// FaceGaze Bridge's PICO Space Pro module (Apache-2.0, Aqamoe).
pub(super) fn set_funnel_pucker(d: &mut UnifiedData, funnel: f32, pucker: f32, press_l: f32, press_r: f32) {
    let amount = smoothstep(0.15, 0.35, pucker);
    let w_l = amount * smoothstep(0.30, 0.12, press_l);
    let w_r = amount * smoothstep(0.30, 0.12, press_r);
    let funnel_l = funnel + (pucker - funnel) * w_l;
    let funnel_r = funnel + (pucker - funnel) * w_r;
    d.set(Ue::LipFunnelUpperLeft, funnel_l);
    d.set(Ue::LipFunnelLowerLeft, funnel_l);
    d.set(Ue::LipFunnelUpperRight, funnel_r);
    d.set(Ue::LipFunnelLowerRight, funnel_r);
    d.set(Ue::LipPuckerUpperLeft, pucker * (1.0 - w_l));
    d.set(Ue::LipPuckerLowerLeft, pucker * (1.0 - w_l));
    d.set(Ue::LipPuckerUpperRight, pucker * (1.0 - w_r));
    d.set(Ue::LipPuckerLowerRight, pucker * (1.0 - w_r));
}

impl PicoMapper {
    pub fn set_eye_options(&mut self, options: EyeOptions) {
        self.eye_options = options;
    }

    /// `Updater.ApplyWinkLatch`: hold the last clean wink while PICO's blink estimate collapses
    /// to a symmetric half-closed value.
    fn wink_latch(&mut self, bl: f32, br: f32) -> (f32, f32) {
        let (hi, lo) = (cfg::WINK_TRIGGER_HIGH, cfg::WINK_TRIGGER_LOW);
        if (bl >= hi && br <= lo) || (br >= hi && bl <= lo) {
            self.wink_armed = true;
        } else if (bl <= lo && br <= lo) || (bl >= hi && br >= hi) {
            self.wink_armed = false;
        }
        if self.wink_armed
            && bl >= cfg::WINK_COLLAPSE_LOW
            && bl < hi
            && br >= cfg::WINK_COLLAPSE_LOW
            && br < hi
            && (bl - br).abs() < cfg::WINK_SYMMETRY_BAND
        {
            return self.latched_blink;
        }
        self.latched_blink = (bl, br);
        (bl, br)
    }

    pub fn update(
        &mut self,
        face: &FaceTrackingSnapshot,
        eye: &EyeTrackingSnapshot,
    ) -> UnifiedData {
        let has_face = face.active && face.weights.len() >= 52;
        let has_eye = eye.active;
        let mut raw = [0.0f32; 52];
        for (r, v) in raw.iter_mut().zip(&face.weights) {
            *r = if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            };
        }
        let p = |i: usize| -> f32 { raw[i] };
        // `SetParam(pShape, index, …)`: raw weight times the module's per-shape gain.
        let pm = |i: usize| -> f32 { p(i) * pico::mult(i) };

        // Face data can be synthesized from audio with no eye samples at all.
        let has_face_eye_data = has_face
            && [0usize, 2, 11, 12, 26, 28, 31, 35, 38, 41, 44, 45, 46, 47]
                .iter()
                .any(|&i| p(i) > 1e-4);
        let mut d = UnifiedData {
            eye_active: has_eye || has_face_eye_data,
            expression_active: has_face,
            ..UnifiedData::default()
        };

        if !has_face {
            self.wink_armed = false;
            self.latched_blink = (0.0, 0.0);
        }

        // ---- Eyes (`UpdateEye`) ----
        if has_eye {
            // The eye tracker beats the face tracker's look/blink blendshapes: those rest well
            // above zero on the Space Pro (half-shut eyes) and barely move with the gaze.
            let left = tangent_gaze(eye.left_gaze_dir);
            let right = tangent_gaze(eye.right_gaze_dir);
            if self.eye_options.sync_eyes {
                // Mean of the eyes tracked this frame (`combined_gaze_dir` keeps its default
                // straight-ahead value when the headset does not send one).
                let both = match (left, right) {
                    (Some(l), Some(r)) => Some([(l[0] + r[0]) / 2.0, (l[1] + r[1]) / 2.0]),
                    (one, other) => one.or(other),
                };
                if let Some(g) = both {
                    self.last_gaze = (g, g);
                }
            } else {
                if let Some(g) = left {
                    self.last_gaze.0 = g;
                }
                if let Some(g) = right {
                    self.last_gaze.1 = g;
                }
            }
            d.left.gaze = self.last_gaze.0;
            d.right.gaze = self.last_gaze.1;
            d.left.openness = eye.left_openness.clamp(0.0, 1.0);
            d.right.openness = eye.right_openness.clamp(0.0, 1.0);
            // 0 mm means "not tracked" (closed or lost eye): keep the last diameter.
            if eye.left_pupil_mm >= 1.0 {
                self.last_pupil_mm.0 = eye.left_pupil_mm;
            }
            if eye.right_pupil_mm >= 1.0 {
                self.last_pupil_mm.1 = eye.right_pupil_mm;
            }
        } else if has_face {
            let (bl, br) = self.wink_latch(p(pico::EYE_BLINK_L), p(pico::EYE_BLINK_R));
            d.left.openness = 1.0 - bl;
            d.right.openness = 1.0 - br;
            let gaze_y = |up: f32, down: f32| {
                let v = up - down;
                let side = if v >= 0.0 {
                    cfg::EYE_GAIN_Y_UP
                } else {
                    cfg::EYE_GAIN_Y_DOWN
                };
                (v * side * cfg::EYE_GAIN_Y).clamp(-1.0, 1.0)
            };
            d.left.gaze = [
                ((p(pico::EYE_LOOK_IN_L) - p(pico::EYE_LOOK_OUT_L)) * cfg::EYE_GAIN_X)
                    .clamp(-1.0, 1.0),
                gaze_y(p(pico::EYE_LOOK_UP_L), p(pico::EYE_LOOK_DOWN_L)),
            ];
            d.right.gaze = [
                ((p(pico::EYE_LOOK_OUT_R) - p(pico::EYE_LOOK_IN_R)) * cfg::EYE_GAIN_X)
                    .clamp(-1.0, 1.0),
                gaze_y(p(pico::EYE_LOOK_UP_R), p(pico::EYE_LOOK_DOWN_R)),
            ];
            if self.eye_options.sync_eyes {
                let g = [
                    (d.left.gaze[0] + d.right.gaze[0]) / 2.0,
                    (d.left.gaze[1] + d.right.gaze[1]) / 2.0,
                ];
                d.left.gaze = g;
                d.right.gaze = g;
            }
        }

        if has_face {
            d.set(Ue::BrowInnerUpLeft, pm(pico::BROW_INNER_UP));
            d.set(Ue::BrowInnerUpRight, pm(pico::BROW_INNER_UP));
            d.set(Ue::BrowOuterUpLeft, pm(pico::BROW_OUTER_UP_L));
            d.set(Ue::BrowOuterUpRight, pm(pico::BROW_OUTER_UP_R));
            d.set(Ue::BrowLowererLeft, pm(pico::BROW_DOWN_L));
            d.set(Ue::BrowPinchLeft, pm(pico::BROW_DOWN_L));
            d.set(Ue::BrowLowererRight, pm(pico::BROW_DOWN_R));
            d.set(Ue::BrowPinchRight, pm(pico::BROW_DOWN_R));
            d.set(Ue::EyeSquintLeft, pm(pico::EYE_SQUINT_L));
            d.set(Ue::EyeSquintRight, pm(pico::EYE_SQUINT_R));
            d.set(Ue::EyeWideLeft, pm(pico::EYE_WIDE_L));
            d.set(Ue::EyeWideRight, pm(pico::EYE_WIDE_R));

            // ---- Expressions (`UpdateExpression`) ----
            let jaw = calibrate(p(pico::JAW_OPEN), cfg::JAW_OPEN_FLOOR, cfg::JAW_OPEN_GAIN);
            let frown_l = calibrate(
                p(pico::MOUTH_FROWN_L),
                cfg::MOUTH_FROWN_FLOOR,
                cfg::MOUTH_FROWN_GAIN,
            );
            let frown_r = calibrate(
                p(pico::MOUTH_FROWN_R),
                cfg::MOUTH_FROWN_FLOOR,
                cfg::MOUTH_FROWN_GAIN,
            );
            let smile_l = calibrate(p(pico::MOUTH_SMILE_L), 0.0, cfg::MOUTH_SMILE_GAIN);
            let smile_r = calibrate(p(pico::MOUTH_SMILE_R), 0.0, cfg::MOUTH_SMILE_GAIN);
            let pucker = calibrate(
                p(pico::MOUTH_PUCKER),
                cfg::MOUTH_PUCKER_FLOOR,
                cfg::MOUTH_PUCKER_GAIN,
            );
            let funnel = calibrate(p(pico::MOUTH_FUNNEL), cfg::MOUTH_FUNNEL_FLOOR, 1.0);
            let roll_lower = calibrate(p(pico::MOUTH_ROLL_LOWER), cfg::MOUTH_ROLL_LOWER_FLOOR, 1.0);
            let roll_upper = calibrate(p(pico::MOUTH_ROLL_UPPER), cfg::MOUTH_ROLL_UPPER_FLOOR, 1.0);
            let puff = calibrate(
                p(pico::CHEEK_PUFF),
                cfg::CHEEK_PUFF_FLOOR,
                cfg::CHEEK_PUFF_GAIN,
            );
            let press_l = p(pico::MOUTH_PRESS_L);
            let press_r = p(pico::MOUTH_PRESS_R);
            // `mouth_lr_differential`: PICO fires MouthLeft and MouthRight together; pass only
            // the dominant side.
            let (raw_left, raw_right) = (p(pico::MOUTH_LEFT), p(pico::MOUTH_RIGHT));
            let mouth_left = (raw_left - raw_right).max(0.0);
            let mouth_right = (raw_right - raw_left).max(0.0);

            d.set(Ue::JawOpen, jaw);
            d.set(Ue::JawLeft, pm(pico::JAW_LEFT));
            d.set(Ue::JawRight, pm(pico::JAW_RIGHT));
            d.set(Ue::JawForward, pm(pico::JAW_FORWARD));
            d.set(Ue::MouthClosed, pm(pico::MOUTH_CLOSE));
            d.set(Ue::CheekSquintLeft, p(pico::CHEEK_SQUINT_L));
            d.set(Ue::CheekSquintRight, p(pico::CHEEK_SQUINT_R));

            // Re-route a puff to the cheek opposite a clearly shifted mouth.
            let (mut puff_l, mut puff_r) = (puff, puff);
            if puff > cfg::CHEEK_PUFF_CROSS_THRESHOLD {
                self.last_mouth_left += (mouth_left - self.last_mouth_left) * cfg::SMOOTHING;
                self.last_mouth_right += (mouth_right - self.last_mouth_right) * cfg::SMOOTHING;
                let (sl, sr) = (self.last_mouth_left, self.last_mouth_right);
                if sl > sr + 0.15 {
                    puff_r = (puff + sl).min(1.0);
                } else if sr > sl + 0.15 {
                    puff_l = (puff + sr).min(1.0);
                }
            }
            d.set(Ue::CheekPuffLeft, puff_l);
            d.set(Ue::CheekPuffRight, puff_r);

            d.set(Ue::NoseSneerLeft, pm(pico::NOSE_SNEER_L));
            d.set(Ue::NoseSneerRight, pm(pico::NOSE_SNEER_R));
            d.set(Ue::MouthUpperUpLeft, pm(pico::MOUTH_UPPER_UP_L));
            d.set(Ue::MouthUpperUpRight, pm(pico::MOUTH_UPPER_UP_R));
            d.set(Ue::MouthLowerDownLeft, pm(pico::MOUTH_LOWER_DOWN_L));
            d.set(Ue::MouthLowerDownRight, pm(pico::MOUTH_LOWER_DOWN_R));
            d.set(Ue::MouthFrownLeft, frown_l);
            d.set(Ue::MouthFrownRight, frown_r);
            d.set(Ue::MouthDimpleLeft, pm(pico::MOUTH_DIMPLE_L));
            d.set(Ue::MouthDimpleRight, pm(pico::MOUTH_DIMPLE_R));
            d.set(Ue::MouthUpperLeft, mouth_left);
            d.set(Ue::MouthLowerLeft, mouth_left);
            d.set(Ue::MouthUpperRight, mouth_right);
            d.set(Ue::MouthLowerRight, mouth_right);
            d.set(Ue::MouthPressLeft, press_l);
            d.set(Ue::MouthPressRight, press_r);
            d.set(Ue::MouthRaiserLower, pm(pico::MOUTH_SHRUG_LOWER));
            d.set(Ue::MouthRaiserUpper, pm(pico::MOUTH_SHRUG_UPPER));
            let corner_l = (smile_l - roll_lower).max(0.0);
            let corner_r = (smile_r - roll_lower).max(0.0);
            d.set(Ue::MouthCornerPullLeft, corner_l);
            d.set(Ue::MouthCornerSlantLeft, corner_l);
            d.set(Ue::MouthCornerPullRight, corner_r);
            d.set(Ue::MouthCornerSlantRight, corner_r);
            d.set(Ue::MouthStretchLeft, pm(pico::MOUTH_STRETCH_L));
            d.set(Ue::MouthStretchRight, pm(pico::MOUTH_STRETCH_R));
            set_funnel_pucker(&mut d, funnel, pucker, press_l, press_r);
            d.set(Ue::LipSuckUpperLeft, roll_upper);
            d.set(Ue::LipSuckUpperRight, roll_upper);
            d.set(Ue::LipSuckLowerLeft, roll_lower);
            d.set(Ue::LipSuckLowerRight, roll_lower);
            d.set(Ue::TongueOut, pm(pico::TONGUE_OUT));
        }

        // Without eye data the last diameters stay: a 0 would drag the dilation range's minimum
        // to zero for good.
        d.left.pupil_mm = self.last_pupil_mm.0;
        d.right.pupil_mm = self.last_pupil_mm.1;

        // ---- VRCFT "Unified Correctors" (on by default) ----
        // Not its MouthClosed <= JawOpen clamp: PICO's MouthClose rests around 0.38 while JawOpen
        // rests around 0.12 on the Space Pro, and the clamp took away the lip closure that kept
        // the avatar's resting mouth shut.
        for (suck, against) in [
            (Ue::LipSuckLowerLeft, Ue::MouthLowerDownLeft),
            (Ue::LipSuckLowerRight, Ue::MouthLowerDownRight),
            (Ue::LipSuckUpperLeft, Ue::MouthUpperUpLeft),
            (Ue::LipSuckUpperRight, Ue::MouthUpperUpRight),
        ] {
            d.shapes[suck as usize] *= 1.0 - d.s(against);
        }

        d.combined = self.dilation.combined(&d.left, &d.right);
        d.param_gaze = if has_eye {
            [d.left.gaze, d.right.gaze, d.combined.gaze].map(|g| self.eye_options.param_gaze(g))
        } else {
            // Face blendshapes already reach ±1 at a full look.
            [d.left.gaze, d.right.gaze, d.combined.gaze]
        };
        d
    }
}

// ---------------------------------------------------------------------------------------------
