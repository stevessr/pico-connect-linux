//! PICO Face Tracking & Eye Tracking protocol implementation + Built-in VRCFaceTracking (VRCFT v5)
//! Standalone Unified Expressions v2 Engine (no external VRCFT app required!).
//!
//! Protocol messages (verified from `face_tracking.proto` & `eye_tracking.proto`):
//! - Control PC -> HMD (over PICO Connect Switch channel):
//!   - `ps_rpc.ChangeFaceTrackingStateEvent { enable_flag, facial_simulation_mode }`
//!     (verified against HMD `libstreaming_server.so` `OpenXrProgramImpl::Convert` jump table):
//!     - Mode 1: `FaceOnly` -> OpenXR `0x0008` (52 IR facial blendshapes, `FT_only`)
//!     - Mode 2: `HybridFaceAndLips` -> OpenXR `0x200c` (52 face + 20 audio lip-sync + eye, `FT + Lipsync`)
//!     - Mode 4: `FaceAndLips` -> OpenXR `0x2008` (52 face + 20 audio lip-sync without eye bit)
//!     - Mode 8: `LipsOnly` -> OpenXR `0x2000` (20 audio lip-sync weights only)
//!   - `ps_rpc.ChangeEyeTrackingStateEvent { enable_flag }`
//!   - `ps_rpc.ChangeHandTrackingStateEvent { enable_flag }`
//! - Data HMD -> PC (over VR `EventStream` channel):
//!   - `ps_rpc.FacialSimulationDataEvent`
//!   - `ps_rpc.EyeTrackingDataEvent`
//!
//! Calibrated against PICO Official `PICO-Space-Pro-VRCFT-1.0.0` (`VRCFTPicoModule.dll`) and
//! `benaclejames/VRCFaceTracking` v5 (`UnifiedExpressionsParameters.cs`, `BinaryBaseParameter.cs`,
//! `NativeParameters.cs`):
//! - Asymmetric eye gaze Y-up gain (`1.30` up / `1.0` down)
//! - Wink latch preventing symmetric half-lid collapse when winking while looking toward FOV edges
//! - PICO Space Pro rest-floor & gain mouth calibration (`JawOpen`, `MouthFrown`, `MouthSmile`,
//!   `MouthPucker`, `MouthFunnel`, `MouthRollUpper/Lower`, `CheekPuff` cross-cheek heuristic,
//!   differential + smoothed `MouthLeft`/`MouthRight`)
//! - Full bidirectional OSCQuery (server advertising `/avatar/change` + mDNS browser discovering
//!   `VRChat-Client-*._oscjson._tcp.local.` to fetch VRChat's exact `OSC_PORT` and live
//!   `/avatar/parameters` tree)
//! - Complete Float + Binary Bool (`1/2/4/8/16` + `Negative`) + Status Bool (`EyeTrackingActive`,
//!   `LipTrackingActive`, `ExpressionTrackingActive`) + conditional native VRChat eye OSC
//!   (`/tracking/eye/LeftRightPitchYaw`, `/tracking/eye/EyesClosedAmount`)

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use bytes::{BufMut, BytesMut};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Notify, watch};
use tracing::{debug, info, trace, warn};

use crate::proto::ps_rpc::{EyeTrackingDataEvent, FacialSimulationDataEvent};

#[inline]
fn sanitize_f32(v: f32, min: f32, max: f32) -> f32 {
    if v.is_finite() {
        v.clamp(min, max)
    } else {
        0.0
    }
}

#[inline]
fn calibrate_shape(raw: f32, floor: f32, gain: f32) -> f32 {
    sanitize_f32((raw - floor) * gain, 0.0, 1.0)
}

/// Compute `(pitch_deg, yaw_deg)` from a 3D gaze direction vector (OpenXR/PICO: +X right, +Y up, -Z forward).
/// Returns `(0.0, 0.0)` for degenerate / non-finite vectors so `atan2(0, -0)` never produces `+180°`.
#[inline]
fn gaze_pitch_yaw_deg(v: [f32; 3]) -> (f32, f32) {
    let len_sq = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    if !len_sq.is_finite() || len_sq < 1e-6 {
        return (0.0, 0.0);
    }
    let inv = len_sq.sqrt().recip();
    let x = v[0] * inv;
    let y = v[1] * inv;
    let z = v[2] * inv;
    // VRChat /tracking/eye/LeftRightPitchYaw convention: +pitch looks down, +yaw looks right
    let pitch = (-y).clamp(-1.0, 1.0).asin().to_degrees();
    let yaw = x.atan2(-z).to_degrees();
    (
        sanitize_f32(pitch, -90.0, 90.0),
        sanitize_f32(yaw, -90.0, 90.0),
    )
}

/// Standard PICO XR / ARKit 52 facial expression blendshape names in exact index order (0..52).
pub const PICO_BLENDSHAPE_NAMES: [&str; 52] = [
    "EyeLookDownLeft",     // 0
    "NoseSneerLeft",       // 1
    "EyeLookInLeft",       // 2
    "BrowInnerUp",         // 3
    "BrowDownRight",       // 4
    "MouthClose",          // 5
    "MouthLowerDownRight", // 6
    "JawOpen",             // 7
    "MouthUpperUpRight",   // 8
    "MouthShrugUpper",     // 9
    "MouthFunnel",         // 10
    "EyeLookInRight",      // 11
    "EyeLookDownRight",    // 12
    "NoseSneerRight",      // 13
    "MouthRollUpper",      // 14
    "JawRight",            // 15
    "BrowDownLeft",        // 16
    "MouthShrugLower",     // 17
    "MouthRollLower",      // 18
    "MouthSmileLeft",      // 19
    "MouthPressLeft",      // 20
    "MouthSmileRight",     // 21
    "MouthPressRight",     // 22
    "MouthDimpleRight",    // 23
    "MouthLeft",           // 24
    "JawForward",          // 25
    "EyeSquintLeft",       // 26
    "MouthFrownLeft",      // 27
    "EyeBlinkLeft",        // 28
    "CheekSquintLeft",     // 29
    "BrowOuterUpLeft",     // 30
    "EyeLookUpLeft",       // 31
    "JawLeft",             // 32
    "MouthStretchLeft",    // 33
    "MouthPucker",         // 34
    "EyeLookUpRight",      // 35
    "BrowOuterUpRight",    // 36
    "CheekSquintRight",    // 37
    "EyeBlinkRight",       // 38
    "MouthUpperUpLeft",    // 39
    "MouthFrownRight",     // 40
    "EyeSquintRight",      // 41
    "MouthStretchRight",   // 42
    "CheekPuff",           // 43
    "EyeLookOutLeft",      // 44
    "EyeLookOutRight",     // 45
    "EyeWideRight",        // 46
    "EyeWideLeft",         // 47
    "MouthRight",          // 48
    "MouthDimpleLeft",     // 49
    "MouthLowerDownLeft",  // 50
    "TongueOut",           // 51
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(i32)]
pub enum FaceTrackingMode {
    Disabled = 0,
    /// OpenXR `0x0008` (`FT_only`): 52 IR optical facial blendshapes.
    FaceOnly = 1,
    /// OpenXR `0x200c` (`FT + Lipsync`): 52 IR facial + 20 audio lip-sync + eye tracking (recommended).
    HybridFaceAndLips = 2,
    /// OpenXR `0x2008`: 52 IR facial + 20 audio lip-sync (without eye bit).
    FaceAndLips = 4,
    /// OpenXR `0x2000`: 20 audio lip-sync blendshapes only.
    LipsOnly = 8,
}

/// Output protocol mode for face & eye tracking data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VrcftOutputMode {
    /// Built-in VRCFaceTracking v5 (Unified Expressions v2 Float + Binary Bool + native VRChat eye OSC + OSCQuery).
    #[default]
    VrcftStandalone,
    /// Raw PICO 72-float UDP bridge (`127.0.0.1:29763`) for external VRCFaceTracking modules.
    ExternalVrcftUdp,
    /// Emit both Standalone Unified Expressions OSC and External VRCFT UDP bridge simultaneously.
    Dual,
}

#[derive(Debug, Clone, Serialize)]
pub struct FaceTrackingSnapshot {
    pub active: bool,
    pub upper_valid: bool,
    pub lower_valid: bool,
    pub timestamp_ns: i64,
    /// Up to 72 PICO blendshape weights (indices 0..52 match `PICO_BLENDSHAPE_NAMES`).
    pub weights: Vec<f32>,
    pub lip_weights: Vec<f32>,
}

impl Default for FaceTrackingSnapshot {
    fn default() -> Self {
        Self {
            active: false,
            upper_valid: false,
            lower_valid: false,
            timestamp_ns: 0,
            weights: vec![0.0; 52],
            lip_weights: Vec::new(),
        }
    }
}

impl FaceTrackingSnapshot {
    pub fn update_from_proto(&mut self, ev: &FacialSimulationDataEvent) {
        self.active = ev.is_active;
        self.upper_valid = ev.upper_face_data_valid;
        self.lower_valid = ev.lower_face_data_valid;
        self.timestamp_ns = ev.timestamp_ns;
        if !ev.face_expression_weight.is_empty() {
            self.weights = ev.face_expression_weight.clone();
        }
        if !ev.lip_expression_data.is_empty() {
            self.lip_weights = ev.lip_expression_data.clone();
        }
    }

    pub fn weight(&self, idx: usize) -> f32 {
        sanitize_f32(self.weights.get(idx).copied().unwrap_or(0.0), 0.0, 1.0)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EyeTrackingSnapshot {
    pub active: bool,
    pub timestamp_ns: i64,
    pub left_gaze_dir: [f32; 3],
    pub right_gaze_dir: [f32; 3],
    pub combined_gaze_dir: [f32; 3],
    pub left_openness: f32,
    pub right_openness: f32,
    pub left_pupil_dilation: f32,
    pub right_pupil_dilation: f32,
    /// Normalized 2D gaze coordinates (0..1) for foveated encoding.
    pub left_gaze_2d: [f32; 2],
    pub right_gaze_2d: [f32; 2],
}

impl Default for EyeTrackingSnapshot {
    fn default() -> Self {
        Self {
            active: false,
            timestamp_ns: 0,
            left_gaze_dir: [0.0, 0.0, -1.0],
            right_gaze_dir: [0.0, 0.0, -1.0],
            combined_gaze_dir: [0.0, 0.0, -1.0],
            left_openness: 1.0,
            right_openness: 1.0,
            left_pupil_dilation: 0.5,
            right_pupil_dilation: 0.5,
            left_gaze_2d: [0.5, 0.5],
            right_gaze_2d: [0.5, 0.5],
        }
    }
}

impl EyeTrackingSnapshot {
    /// Gaze direction for SteamVR's `/eyetracking` input (head space, -Z forward, +Y up): the
    /// headset's combined gaze, else the mean of the two eyes; `None` while the eyes are not
    /// tracked (headset off, eyes closed).
    pub fn steamvr_gaze_dir(&self) -> Option<[f32; 3]> {
        if !self.active || self.left_openness.max(self.right_openness) < 0.1 {
            return None;
        }
        let unit = |v: [f32; 3]| -> Option<[f32; 3]> {
            let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            (n.is_finite() && n > 0.5).then(|| [v[0] / n, v[1] / n, v[2] / n])
        };
        unit(self.combined_gaze_dir).or_else(|| {
            let l = unit(self.left_gaze_dir)?;
            let r = unit(self.right_gaze_dir)?;
            unit([l[0] + r[0], l[1] + r[1], l[2] + r[2]])
        })
    }

    pub fn update_from_proto(&mut self, ev: &EyeTrackingDataEvent) {
        self.timestamp_ns = ev.timestamp_ns;
        self.active = ev.et_pico_available && ev.et_pico.is_some();
        if self.active
            && let Some(et) = &ev.et_pico
        {
            if let Some(v) = &et.left_eye_gaze_vector {
                self.left_gaze_dir = [
                    sanitize_f32(v.x, -10.0, 10.0),
                    sanitize_f32(v.y, -10.0, 10.0),
                    sanitize_f32(v.z, -10.0, 10.0),
                ];
            }
            if let Some(v) = &et.right_eye_gaze_vector {
                self.right_gaze_dir = [
                    sanitize_f32(v.x, -10.0, 10.0),
                    sanitize_f32(v.y, -10.0, 10.0),
                    sanitize_f32(v.z, -10.0, 10.0),
                ];
            }
            if let Some(v) = &et.combined_eye_gaze_vector {
                self.combined_gaze_dir = [
                    sanitize_f32(v.x, -10.0, 10.0),
                    sanitize_f32(v.y, -10.0, 10.0),
                    sanitize_f32(v.z, -10.0, 10.0),
                ];
            }
            self.left_openness = sanitize_f32(et.left_eye_openness, 0.0, 1.0);
            self.right_openness = sanitize_f32(et.right_eye_openness, 0.0, 1.0);
            self.left_pupil_dilation = sanitize_f32(et.left_eye_pupil_dilation, 0.0, 1.0);
            self.right_pupil_dilation = sanitize_f32(et.right_eye_pupil_dilation, 0.0, 1.0);
        }
        if let Some(g) = &ev.gaze_data {
            // HMD `OpenXrProgramImpl::TransformScreenToEye` emits 2D gaze in OpenGL NDC
            // `[-1.0, +1.0]` (X: -1=left..+1=right, Y: -1=bottom..+1=top).
            // Convert to normalized `[0.0, 1.0]` top-down UV matching `AADTModuleGLES` & Vulkan.
            let ndc_to_uv = |nx: f32, ny: f32| -> [f32; 2] {
                if !nx.is_finite() || !ny.is_finite() {
                    return [0.5, 0.5];
                }
                let u = ((nx.clamp(-1.0, 1.0) + 1.0) * 0.5).clamp(0.0, 1.0);
                let v = (1.0 - (ny.clamp(-1.0, 1.0) + 1.0) * 0.5).clamp(0.0, 1.0);
                [u, v]
            };
            self.left_gaze_2d = ndc_to_uv(g.left_eye_gaze_x, g.left_eye_gaze_y);
            self.right_gaze_2d = ndc_to_uv(g.right_eye_gaze_x, g.right_eye_gaze_y);
        }
    }
}

/// PICO Space Pro calibration state (matches PICO Official `VRCFTPicoModule.dll` defaults).
#[derive(Debug, Clone)]
pub struct PicoSpaceProCalibration {
    wink_latched: bool,
    latched_blink_l: f32,
    latched_blink_r: f32,
    last_mouth_left: f32,
    last_mouth_right: f32,
}

impl Default for PicoSpaceProCalibration {
    fn default() -> Self {
        Self {
            wink_latched: false,
            latched_blink_l: 0.0,
            latched_blink_r: 0.0,
            last_mouth_left: 0.0,
            last_mouth_right: 0.0,
        }
    }
}

impl PicoSpaceProCalibration {
    const EYE_GAIN_X: f32 = 1.0;
    const EYE_GAIN_Y: f32 = 1.0;
    const EYE_GAIN_Y_UP: f32 = 1.30;
    const EYE_GAIN_Y_DOWN: f32 = 1.0;

    const JAW_OPEN_FLOOR: f32 = 0.05;
    const JAW_OPEN_GAIN: f32 = 1.0;
    const MOUTH_FROWN_FLOOR: f32 = 0.14;
    const MOUTH_FROWN_GAIN: f32 = 3.30;
    const MOUTH_SMILE_GAIN: f32 = 1.50;
    const MOUTH_PUCKER_FLOOR: f32 = 0.10;
    const MOUTH_PUCKER_GAIN: f32 = 1.0;
    const MOUTH_FUNNEL_FLOOR: f32 = 0.05;
    const MOUTH_ROLL_LOWER_FLOOR: f32 = 0.16;
    const MOUTH_ROLL_UPPER_FLOOR: f32 = 0.05;
    const CHEEK_PUFF_FLOOR: f32 = 0.14;
    const CHEEK_PUFF_GAIN: f32 = 2.50;
    const CHEEK_PUFF_CROSS_THRESHOLD: f32 = 0.25;
    const MOUTH_LR_SMOOTH: f32 = 0.50;

    const WINK_TRIGGER_HIGH: f32 = 0.65;
    const WINK_TRIGGER_LOW: f32 = 0.30;
    const WINK_COLLAPSE_LOW: f32 = 0.35;
    const WINK_SYMMETRY_BAND: f32 = 0.10;

    /// Apply PICO Space Pro wink-latch hysteresis to `(EyeBlinkLeft, EyeBlinkRight)`.
    pub fn filter_blinks(&mut self, raw_l: f32, raw_r: f32) -> (f32, f32) {
        let l = sanitize_f32(raw_l, 0.0, 1.0);
        let r = sanitize_f32(raw_r, 0.0, 1.0);
        let clean_wink = (l >= Self::WINK_TRIGGER_HIGH && r <= Self::WINK_TRIGGER_LOW)
            || (r >= Self::WINK_TRIGGER_HIGH && l <= Self::WINK_TRIGGER_LOW);

        if clean_wink {
            self.wink_latched = true;
            self.latched_blink_l = l;
            self.latched_blink_r = r;
            return (l, r);
        }

        if self.wink_latched {
            let in_collapse = (Self::WINK_COLLAPSE_LOW..=Self::WINK_TRIGGER_HIGH).contains(&l)
                && (Self::WINK_COLLAPSE_LOW..=Self::WINK_TRIGGER_HIGH).contains(&r)
                && (l - r).abs() <= Self::WINK_SYMMETRY_BAND;
            if in_collapse {
                return (self.latched_blink_l, self.latched_blink_r);
            }
            // Genuine open eyes or double blink disarms the latch
            let both_open = l < Self::WINK_COLLAPSE_LOW && r < Self::WINK_COLLAPSE_LOW;
            let both_closed = l > Self::WINK_TRIGGER_HIGH && r > Self::WINK_TRIGGER_HIGH;
            if both_open || both_closed {
                self.wink_latched = false;
            }
        }
        (l, r)
    }

    #[inline]
    pub fn compute_gaze_y(raw_y: f32) -> f32 {
        let scaled = if raw_y >= 0.0 {
            raw_y * Self::EYE_GAIN_Y_UP
        } else {
            raw_y * Self::EYE_GAIN_Y_DOWN
        };
        sanitize_f32(scaled * Self::EYE_GAIN_Y, -1.0, 1.0)
    }

    #[inline]
    pub fn compute_gaze_x(raw_x: f32) -> f32 {
        sanitize_f32(raw_x * Self::EYE_GAIN_X, -1.0, 1.0)
    }

    pub fn smooth_mouth_lr(&mut self, raw_left: f32, raw_right: f32) -> (f32, f32) {
        let diff_l = (raw_left - raw_right).max(0.0);
        let diff_r = (raw_right - raw_left).max(0.0);
        self.last_mouth_left =
            self.last_mouth_left * (1.0 - Self::MOUTH_LR_SMOOTH) + diff_l * Self::MOUTH_LR_SMOOTH;
        self.last_mouth_right =
            self.last_mouth_right * (1.0 - Self::MOUTH_LR_SMOOTH) + diff_r * Self::MOUTH_LR_SMOOTH;
        (
            sanitize_f32(self.last_mouth_left, 0.0, 1.0),
            sanitize_f32(self.last_mouth_right, 0.0, 1.0),
        )
    }
}

/// Complete evaluated VRCFT Unified Expressions v2 parameter table for one tracking tick.
#[derive(Debug, Default)]
pub struct UnifiedFrame {
    /// Canonical parameter name WITHOUT `FT/v2/` or `v2/` prefix (e.g. `"JawOpen"`, `"SmileFrownLeft"`).
    pub floats: HashMap<&'static str, f32>,
    /// Status bool parameters (`EyeTrackingActive`, `LipTrackingActive`, `ExpressionTrackingActive`).
    pub bools: HashMap<&'static str, bool>,
    /// Native VRChat eye tracking values `(left_pitch, left_yaw, right_pitch, right_yaw)` in degrees.
    pub native_eye_lr_pitch_yaw: Option<[f32; 4]>,
    /// Native VRChat `/tracking/eye/EyesClosedAmount` (0 = open, 1 = closed).
    pub native_eyes_closed: Option<f32>,
}

/// Evaluate all VRCFT Unified Expressions v2 parameters from PICO face & eye snapshots using
/// official VRCFT v5 formulas + PICO Space Pro calibration.
pub fn evaluate_unified_frame(
    face: &FaceTrackingSnapshot,
    eye: &EyeTrackingSnapshot,
    cal: &mut PicoSpaceProCalibration,
) -> UnifiedFrame {
    let mut out = UnifiedFrame::default();
    let has_face = face.active && face.weights.len() >= 52;
    let has_eye_sensor = eye.active;
    let has_face_eye_data = has_face
        && [0usize, 2, 11, 12, 26, 28, 31, 35, 38, 41, 44, 45, 46, 47]
            .iter()
            .any(|&i| face.weight(i).abs() > 1e-4);
    let eye_active = has_eye_sensor || has_face_eye_data;

    out.bools.insert("EyeTrackingActive", eye_active);
    out.bools.insert("LipTrackingActive", has_face);
    out.bools.insert("ExpressionTrackingActive", has_face);

    // ---- 1. Eye Openness, Blink, Wide, Squint & Gaze ----
    let (blink_l, blink_r) = if has_face {
        cal.filter_blinks(face.weight(28), face.weight(38))
    } else if has_eye_sensor {
        (
            1.0 - sanitize_f32(eye.left_openness, 0.0, 1.0),
            1.0 - sanitize_f32(eye.right_openness, 0.0, 1.0),
        )
    } else {
        (0.0, 0.0)
    };

    // Combine eye-tracker openness & face blink so blinks always register cleanly
    let open_l = if has_eye_sensor && has_face {
        sanitize_f32(eye.left_openness, 0.0, 1.0).min(1.0 - blink_l)
    } else if has_eye_sensor {
        sanitize_f32(eye.left_openness, 0.0, 1.0)
    } else {
        1.0 - blink_l
    };
    let open_r = if has_eye_sensor && has_face {
        sanitize_f32(eye.right_openness, 0.0, 1.0).min(1.0 - blink_r)
    } else if has_eye_sensor {
        sanitize_f32(eye.right_openness, 0.0, 1.0)
    } else {
        1.0 - blink_r
    };
    let open_avg = 0.5 * (open_l + open_r);
    let closed_l = 1.0 - open_l;
    let closed_r = 1.0 - open_r;
    let closed_avg = 1.0 - open_avg;

    let wide_l = if has_face { face.weight(47) } else { 0.0 };
    let wide_r = if has_face { face.weight(46) } else { 0.0 };
    let squint_l = if has_face { face.weight(26) } else { 0.0 };
    let squint_r = if has_face { face.weight(41) } else { 0.0 };

    if eye_active {
        // Compute gaze X/Y in VRCFT convention (+X right, +Y up, clamped [-1, 1]).
        // Prefer PICO blendshape LookIn/Out/Up/Down with Space Pro asymmetric Y-up gain when
        // face data is present (matches PICO Official VRCFTPicoModule.dll); fall back to 3D gaze
        // vectors when only EyeTrackingDataEvent is active.
        let (lx, ly, rx, ry, lr_pitch_yaw) = if has_face {
            let bs_lx = PicoSpaceProCalibration::compute_gaze_x(face.weight(2) - face.weight(44));
            let bs_ly = PicoSpaceProCalibration::compute_gaze_y(face.weight(31) - face.weight(0));
            let bs_rx = PicoSpaceProCalibration::compute_gaze_x(face.weight(45) - face.weight(11));
            let bs_ry = PicoSpaceProCalibration::compute_gaze_y(face.weight(35) - face.weight(12));
            let has_bs_gaze = (bs_lx.abs() + bs_ly.abs() + bs_rx.abs() + bs_ry.abs()) > 1e-4;

            if has_bs_gaze || !has_eye_sensor {
                let py = if has_eye_sensor {
                    let (lp, ly_d) = gaze_pitch_yaw_deg(eye.left_gaze_dir);
                    let (rp, ry_d) = gaze_pitch_yaw_deg(eye.right_gaze_dir);
                    [lp, ly_d, rp, ry_d]
                } else {
                    [-bs_ly * 35.0, bs_lx * 45.0, -bs_ry * 35.0, bs_rx * 45.0]
                };
                (bs_lx, bs_ly, bs_rx, bs_ry, py)
            } else {
                let (lp, ly_d) = gaze_pitch_yaw_deg(eye.left_gaze_dir);
                let (rp, ry_d) = gaze_pitch_yaw_deg(eye.right_gaze_dir);
                (
                    PicoSpaceProCalibration::compute_gaze_x(ly_d / 45.0),
                    PicoSpaceProCalibration::compute_gaze_y(-lp / 35.0),
                    PicoSpaceProCalibration::compute_gaze_x(ry_d / 45.0),
                    PicoSpaceProCalibration::compute_gaze_y(-rp / 35.0),
                    [lp, ly_d, rp, ry_d],
                )
            }
        } else {
            let (lp, ly_d) = gaze_pitch_yaw_deg(eye.left_gaze_dir);
            let (rp, ry_d) = gaze_pitch_yaw_deg(eye.right_gaze_dir);
            (
                PicoSpaceProCalibration::compute_gaze_x(ly_d / 45.0),
                PicoSpaceProCalibration::compute_gaze_y(-lp / 35.0),
                PicoSpaceProCalibration::compute_gaze_x(ry_d / 45.0),
                PicoSpaceProCalibration::compute_gaze_y(-rp / 35.0),
                [lp, ly_d, rp, ry_d],
            )
        };

        out.native_eye_lr_pitch_yaw = Some(lr_pitch_yaw);
        out.native_eyes_closed = Some(closed_avg);

        out.floats.insert("EyeLeftX", lx);
        out.floats.insert("EyeLeftY", ly);
        out.floats.insert("EyeRightX", rx);
        out.floats.insert("EyeRightY", ry);
        out.floats.insert("EyeX", 0.5 * (lx + rx));
        out.floats.insert("EyeY", 0.5 * (ly + ry));

        let pupil_l = if has_eye_sensor {
            sanitize_f32(eye.left_pupil_dilation, 0.0, 1.0)
        } else {
            0.5
        };
        let pupil_r = if has_eye_sensor {
            sanitize_f32(eye.right_pupil_dilation, 0.0, 1.0)
        } else {
            0.5
        };
        let pupil_avg = 0.5 * (pupil_l + pupil_r);
        out.floats.insert("PupilDilation", pupil_avg);
        out.floats.insert("EyeDilation", pupil_avg);
        out.floats.insert("PupilDiameterLeft", pupil_l);
        out.floats.insert("PupilDiameterRight", pupil_r);
        out.floats.insert("PupilDiameter", pupil_avg);

        // Official VRCFT EyeLid formula: Openness * 0.75 + EyeWide * 0.25
        // (0.0 = closed, 0.75 = neutral open, 1.0 = wide open)
        let lid_l = (open_l * 0.75 + wide_l * 0.25).clamp(0.0, 1.0);
        let lid_r = (open_r * 0.75 + wide_r * 0.25).clamp(0.0, 1.0);
        let lid_avg = 0.5 * (lid_l + lid_r);

        out.floats.insert("EyeOpenLeft", open_l);
        out.floats.insert("EyeOpenRight", open_r);
        out.floats.insert("EyeOpen", open_avg);
        out.floats.insert("EyeClosedLeft", closed_l);
        out.floats.insert("EyeClosedRight", closed_r);
        out.floats.insert("EyeClosed", closed_avg);
        out.floats.insert("EyeWideLeft", wide_l);
        out.floats.insert("EyeWideRight", wide_r);
        out.floats.insert("EyeWide", wide_l.max(wide_r));
        out.floats.insert("EyeSquintLeft", squint_l);
        out.floats.insert("EyeSquintRight", squint_r);
        out.floats.insert("EyeSquint", squint_l.max(squint_r));
        out.floats.insert("EyesSquint", squint_l.max(squint_r));

        out.floats.insert("EyeLidLeft", lid_l);
        out.floats.insert("EyeLidRight", lid_r);
        out.floats.insert("EyeLid", lid_avg);
        out.floats.insert("EyeLidExpandedLeft", lid_l);
        out.floats.insert("EyeLidExpandedRight", lid_r);
        out.floats.insert("EyeLidExpanded", lid_avg);

        let exp_sq_l = if open_l < 0.05 { -squint_l } else { lid_l };
        let exp_sq_r = if open_r < 0.05 { -squint_r } else { lid_r };
        out.floats.insert("EyeLidExpandedSqueezeLeft", exp_sq_l);
        out.floats.insert("EyeLidExpandedSqueezeRight", exp_sq_r);
        out.floats
            .insert("EyeLidExpandedSqueeze", 0.5 * (exp_sq_l + exp_sq_r));
    }

    // ---- 2. Facial Expressions (with PICO Space Pro rest-floor & gain calibration) ----
    if has_face {
        // Brows
        let brow_in = face.weight(3);
        let brow_out_l = face.weight(30);
        let brow_out_r = face.weight(36);
        let brow_dn_l = face.weight(16);
        let brow_dn_r = face.weight(4);
        let brow_up_l = brow_out_l * 0.60 + brow_in * 0.40;
        let brow_up_r = brow_out_r * 0.60 + brow_in * 0.40;
        let brow_expr_l =
            ((brow_in * 0.5 + brow_out_l * 0.5).min(1.0) - brow_dn_l).clamp(-1.0, 1.0);
        let brow_expr_r =
            ((brow_in * 0.5 + brow_out_r * 0.5).min(1.0) - brow_dn_r).clamp(-1.0, 1.0);

        out.floats.insert("BrowInnerUp", brow_in);
        out.floats.insert("BrowInnerUpLeft", brow_in);
        out.floats.insert("BrowInnerUpRight", brow_in);
        out.floats.insert("BrowOuterUpLeft", brow_out_l);
        out.floats.insert("BrowOuterUpRight", brow_out_r);
        out.floats
            .insert("BrowOuterUp", 0.5 * (brow_out_l + brow_out_r));
        out.floats.insert("BrowLowererLeft", brow_dn_l);
        out.floats.insert("BrowLowererRight", brow_dn_r);
        out.floats.insert("BrowPinchLeft", brow_dn_l);
        out.floats.insert("BrowPinchRight", brow_dn_r);
        out.floats.insert("BrowDownLeft", brow_dn_l);
        out.floats.insert("BrowDownRight", brow_dn_r);
        out.floats.insert("BrowDown", 0.5 * (brow_dn_l + brow_dn_r));
        out.floats.insert("BrowUpLeft", brow_up_l);
        out.floats.insert("BrowUpRight", brow_up_r);
        out.floats.insert("BrowUp", 0.5 * (brow_up_l + brow_up_r));
        out.floats.insert("BrowExpressionLeft", brow_expr_l);
        out.floats.insert("BrowExpressionRight", brow_expr_r);
        out.floats
            .insert("BrowExpression", 0.5 * (brow_expr_l + brow_expr_r));

        // Jaw & Mouth Core
        let jaw_open = calibrate_shape(
            face.weight(7),
            PicoSpaceProCalibration::JAW_OPEN_FLOOR,
            PicoSpaceProCalibration::JAW_OPEN_GAIN,
        );
        let jaw_l = face.weight(32);
        let jaw_r = face.weight(15);
        let jaw_x = (jaw_r - jaw_l).clamp(-1.0, 1.0);
        let jaw_fwd = face.weight(25);
        let mouth_closed = face.weight(5);
        let (mouth_l, mouth_r) = cal.smooth_mouth_lr(face.weight(24), face.weight(48));
        let mouth_x = (mouth_r - mouth_l).clamp(-1.0, 1.0);

        out.floats.insert("JawOpen", jaw_open);
        out.floats.insert("JawLeft", jaw_l);
        out.floats.insert("JawRight", jaw_r);
        out.floats.insert("JawX", jaw_x);
        out.floats.insert("JawForward", jaw_fwd);
        out.floats.insert("JawZ", jaw_fwd);
        out.floats.insert("MouthClosed", mouth_closed);
        out.floats.insert("MouthUpperLeft", mouth_l);
        out.floats.insert("MouthLowerLeft", mouth_l);
        out.floats.insert("MouthUpperRight", mouth_r);
        out.floats.insert("MouthLowerRight", mouth_r);
        out.floats.insert("MouthUpperX", mouth_x);
        out.floats.insert("MouthLowerX", mouth_x);
        out.floats.insert("MouthX", mouth_x);

        // Lips (Funnel, Pucker, Suck, Raiser)
        let funnel = calibrate_shape(
            face.weight(10),
            PicoSpaceProCalibration::MOUTH_FUNNEL_FLOOR,
            1.0,
        );
        let pucker = calibrate_shape(
            face.weight(34),
            PicoSpaceProCalibration::MOUTH_PUCKER_FLOOR,
            PicoSpaceProCalibration::MOUTH_PUCKER_GAIN,
        );
        let roll_up = calibrate_shape(
            face.weight(14),
            PicoSpaceProCalibration::MOUTH_ROLL_UPPER_FLOOR,
            1.0,
        );
        let roll_lo = calibrate_shape(
            face.weight(18),
            PicoSpaceProCalibration::MOUTH_ROLL_LOWER_FLOOR,
            1.0,
        );
        let shrug_up = face.weight(9);
        let shrug_lo = face.weight(17);

        out.floats.insert("LipFunnel", funnel);
        out.floats.insert("LipFunnelUpper", funnel);
        out.floats.insert("LipFunnelLower", funnel);
        out.floats.insert("LipFunnelUpperLeft", funnel);
        out.floats.insert("LipFunnelUpperRight", funnel);
        out.floats.insert("LipFunnelLowerLeft", funnel);
        out.floats.insert("LipFunnelLowerRight", funnel);

        out.floats.insert("LipPucker", pucker);
        out.floats.insert("LipPuckerUpper", pucker);
        out.floats.insert("LipPuckerLower", pucker);
        out.floats.insert("LipPuckerLeft", pucker);
        out.floats.insert("LipPuckerRight", pucker);
        out.floats.insert("LipPuckerUpperLeft", pucker);
        out.floats.insert("LipPuckerUpperRight", pucker);
        out.floats.insert("LipPuckerLowerLeft", pucker);
        out.floats.insert("LipPuckerLowerRight", pucker);

        out.floats.insert("LipSuck", 0.5 * (roll_up + roll_lo));
        out.floats.insert("LipSuckUpper", roll_up);
        out.floats.insert("LipSuckLower", roll_lo);
        out.floats.insert("LipSuckUpperLeft", roll_up);
        out.floats.insert("LipSuckUpperRight", roll_up);
        out.floats.insert("LipSuckLowerLeft", roll_lo);
        out.floats.insert("LipSuckLowerRight", roll_lo);
        out.floats
            .insert("LipSuckFunnelUpper", (roll_up - funnel).clamp(-1.0, 1.0));
        out.floats
            .insert("LipSuckFunnelLower", (roll_lo - funnel).clamp(-1.0, 1.0));

        out.floats.insert("MouthRaiserUpper", shrug_up);
        out.floats.insert("MouthRaiserLower", shrug_lo);

        // Mouth Expressions & Combined VRCFT v2 Parameters
        let smile_l = calibrate_shape(
            face.weight(19),
            0.0,
            PicoSpaceProCalibration::MOUTH_SMILE_GAIN,
        );
        let smile_r = calibrate_shape(
            face.weight(21),
            0.0,
            PicoSpaceProCalibration::MOUTH_SMILE_GAIN,
        );
        let frown_l = calibrate_shape(
            face.weight(27),
            PicoSpaceProCalibration::MOUTH_FROWN_FLOOR,
            PicoSpaceProCalibration::MOUTH_FROWN_GAIN,
        );
        let frown_r = calibrate_shape(
            face.weight(40),
            PicoSpaceProCalibration::MOUTH_FROWN_FLOOR,
            PicoSpaceProCalibration::MOUTH_FROWN_GAIN,
        );
        let stretch_l = face.weight(33);
        let stretch_r = face.weight(42);
        let sad_l = frown_l.max(stretch_l);
        let sad_r = frown_r.max(stretch_r);
        let up_l = face.weight(39);
        let up_r = face.weight(8);
        let lo_l = face.weight(50);
        let lo_r = face.weight(6);
        let dimple_l = face.weight(49);
        let dimple_r = face.weight(23);
        let press_l = face.weight(20);
        let press_r = face.weight(22);

        out.floats.insert("MouthCornerPullLeft", smile_l);
        out.floats.insert("MouthCornerPullRight", smile_r);
        out.floats.insert("MouthCornerSlantLeft", smile_l);
        out.floats.insert("MouthCornerSlantRight", smile_r);
        out.floats.insert("MouthSmileLeft", smile_l);
        out.floats.insert("MouthSmileRight", smile_r);
        out.floats.insert("MouthSmile", 0.5 * (smile_l + smile_r));

        out.floats.insert("MouthFrownLeft", frown_l);
        out.floats.insert("MouthFrownRight", frown_r);
        out.floats.insert("MouthFrown", 0.5 * (frown_l + frown_r));
        out.floats.insert("MouthSadLeft", sad_l);
        out.floats.insert("MouthSadRight", sad_r);
        out.floats.insert("MouthSad", 0.5 * (sad_l + sad_r));

        let smile_frown_l = (smile_l - frown_l).clamp(-1.0, 1.0);
        let smile_frown_r = (smile_r - frown_r).clamp(-1.0, 1.0);
        out.floats.insert("SmileFrownLeft", smile_frown_l);
        out.floats.insert("SmileFrownRight", smile_frown_r);
        out.floats
            .insert("SmileFrown", 0.5 * (smile_frown_l + smile_frown_r));
        out.floats.insert("MouthCornerYLeft", smile_frown_l);
        out.floats.insert("MouthCornerYRight", smile_frown_r);
        out.floats
            .insert("MouthCornerY", 0.5 * (smile_frown_l + smile_frown_r));

        let smile_sad_l = (smile_l - sad_l).clamp(-1.0, 1.0);
        let smile_sad_r = (smile_r - sad_r).clamp(-1.0, 1.0);
        out.floats.insert("SmileSadLeft", smile_sad_l);
        out.floats.insert("SmileSadRight", smile_sad_r);
        out.floats
            .insert("SmileSad", 0.5 * (smile_sad_l + smile_sad_r));

        out.floats.insert("MouthUpperUpLeft", up_l);
        out.floats.insert("MouthUpperUpRight", up_r);
        out.floats.insert("MouthUpperUp", 0.5 * (up_l + up_r));
        out.floats.insert("MouthLowerDownLeft", lo_l);
        out.floats.insert("MouthLowerDownRight", lo_r);
        out.floats.insert("MouthLowerDown", 0.5 * (lo_l + lo_r));

        out.floats.insert("MouthStretchLeft", stretch_l);
        out.floats.insert("MouthStretchRight", stretch_r);
        out.floats
            .insert("MouthStretch", 0.5 * (stretch_l + stretch_r));

        out.floats.insert("MouthDimpleLeft", dimple_l);
        out.floats.insert("MouthDimpleRight", dimple_r);
        out.floats
            .insert("MouthDimple", 0.5 * (dimple_l + dimple_r));

        out.floats.insert("MouthPressLeft", press_l);
        out.floats.insert("MouthPressRight", press_r);
        out.floats.insert("MouthPress", 0.5 * (press_l + press_r));
        out.floats.insert("MouthTightenerLeft", press_l);
        out.floats.insert("MouthTightenerRight", press_r);
        out.floats
            .insert("MouthTightener", 0.5 * (press_l + press_r));

        // Cheeks (PICO Space Pro cross-cheek heuristic when mouth shifts during puff)
        let puff_raw = calibrate_shape(
            face.weight(43),
            PicoSpaceProCalibration::CHEEK_PUFF_FLOOR,
            PicoSpaceProCalibration::CHEEK_PUFF_GAIN,
        );
        let (puff_l, puff_r) = if puff_raw > PicoSpaceProCalibration::CHEEK_PUFF_CROSS_THRESHOLD {
            if mouth_l > mouth_r + 0.10 {
                (0.0, puff_raw)
            } else if mouth_r > mouth_l + 0.10 {
                (puff_raw, 0.0)
            } else {
                (puff_raw, puff_raw)
            }
        } else {
            (puff_raw, puff_raw)
        };
        let cheek_sq_l = face.weight(29);
        let cheek_sq_r = face.weight(37);
        let sneer_l = face.weight(1);
        let sneer_r = face.weight(13);

        out.floats.insert("CheekPuffLeft", puff_l);
        out.floats.insert("CheekPuffRight", puff_r);
        out.floats.insert("CheekPuff", 0.5 * (puff_l + puff_r));
        out.floats.insert("CheekPuffSuckLeft", puff_l);
        out.floats.insert("CheekPuffSuckRight", puff_r);
        out.floats.insert("CheekPuffSuck", 0.5 * (puff_l + puff_r));
        out.floats.insert("CheekSquintLeft", cheek_sq_l);
        out.floats.insert("CheekSquintRight", cheek_sq_r);
        out.floats
            .insert("CheekSquint", 0.5 * (cheek_sq_l + cheek_sq_r));
        out.floats.insert("NoseSneerLeft", sneer_l);
        out.floats.insert("NoseSneerRight", sneer_r);
        out.floats.insert("NoseSneer", 0.5 * (sneer_l + sneer_r));

        // Tongue (PICO 52-blendshape provides TongueOut; TongueX/Y default 0)
        out.floats.insert("TongueOut", face.weight(51));
        out.floats.insert("TongueX", 0.0);
        out.floats.insert("TongueY", 0.0);
    }

    out
}

/// All canonical VRCFT Unified Expressions v2 parameter names (longest-first matching avoids
/// partial collisions when parsing `<prefix><Name><Bit>`).
const VRCFT_FLOAT_PARAM_NAMES: &[&str] = &[
    "EyeLidExpandedSqueezeRight",
    "EyeLidExpandedSqueezeLeft",
    "EyeLidExpandedSqueeze",
    "EyeLidExpandedRight",
    "EyeLidExpandedLeft",
    "EyeLidExpanded",
    "BrowExpressionRight",
    "BrowExpressionLeft",
    "BrowExpression",
    "BrowInnerUpRight",
    "BrowInnerUpLeft",
    "BrowInnerUp",
    "BrowOuterUpRight",
    "BrowOuterUpLeft",
    "BrowOuterUp",
    "BrowLowererRight",
    "BrowLowererLeft",
    "BrowPinchRight",
    "BrowPinchLeft",
    "BrowDownRight",
    "BrowDownLeft",
    "BrowDown",
    "BrowUpRight",
    "BrowUpLeft",
    "BrowUp",
    "CheekPuffSuckRight",
    "CheekPuffSuckLeft",
    "CheekPuffSuck",
    "CheekPuffRight",
    "CheekPuffLeft",
    "CheekPuff",
    "CheekSquintRight",
    "CheekSquintLeft",
    "CheekSquint",
    "NoseSneerRight",
    "NoseSneerLeft",
    "NoseSneer",
    "LipFunnelUpperRight",
    "LipFunnelUpperLeft",
    "LipFunnelLowerRight",
    "LipFunnelLowerLeft",
    "LipFunnelUpper",
    "LipFunnelLower",
    "LipFunnel",
    "LipPuckerUpperRight",
    "LipPuckerUpperLeft",
    "LipPuckerLowerRight",
    "LipPuckerLowerLeft",
    "LipPuckerUpper",
    "LipPuckerLower",
    "LipPuckerRight",
    "LipPuckerLeft",
    "LipPucker",
    "LipSuckFunnelUpper",
    "LipSuckFunnelLower",
    "LipSuckUpperRight",
    "LipSuckUpperLeft",
    "LipSuckLowerRight",
    "LipSuckLowerLeft",
    "LipSuckUpper",
    "LipSuckLower",
    "LipSuck",
    "MouthCornerSlantRight",
    "MouthCornerSlantLeft",
    "MouthCornerPullRight",
    "MouthCornerPullLeft",
    "MouthCornerYRight",
    "MouthCornerYLeft",
    "MouthCornerY",
    "MouthLowerDownRight",
    "MouthLowerDownLeft",
    "MouthLowerDown",
    "MouthUpperUpRight",
    "MouthUpperUpLeft",
    "MouthUpperUp",
    "MouthTightenerRight",
    "MouthTightenerLeft",
    "MouthTightener",
    "MouthStretchRight",
    "MouthStretchLeft",
    "MouthStretch",
    "MouthRaiserUpper",
    "MouthRaiserLower",
    "MouthDimpleRight",
    "MouthDimpleLeft",
    "MouthDimple",
    "MouthPressRight",
    "MouthPressLeft",
    "MouthPress",
    "MouthSmileRight",
    "MouthSmileLeft",
    "MouthSmile",
    "MouthFrownRight",
    "MouthFrownLeft",
    "MouthFrown",
    "MouthSadRight",
    "MouthSadLeft",
    "MouthSad",
    "MouthUpperRight",
    "MouthUpperLeft",
    "MouthLowerRight",
    "MouthLowerLeft",
    "MouthUpperX",
    "MouthLowerX",
    "MouthClosed",
    "MouthX",
    "SmileFrownRight",
    "SmileFrownLeft",
    "SmileFrown",
    "SmileSadRight",
    "SmileSadLeft",
    "SmileSad",
    "JawForward",
    "JawOpen",
    "JawRight",
    "JawLeft",
    "JawX",
    "JawZ",
    "PupilDiameterRight",
    "PupilDiameterLeft",
    "PupilDiameter",
    "PupilDilation",
    "EyeDilation",
    "EyeSquintRight",
    "EyeSquintLeft",
    "EyeSquint",
    "EyesSquint",
    "EyeWideRight",
    "EyeWideLeft",
    "EyeWide",
    "EyeOpenRight",
    "EyeOpenLeft",
    "EyeOpen",
    "EyeClosedRight",
    "EyeClosedLeft",
    "EyeClosed",
    "EyeLidRight",
    "EyeLidLeft",
    "EyeLid",
    "EyeRightX",
    "EyeRightY",
    "EyeLeftX",
    "EyeLeftY",
    "EyeX",
    "EyeY",
    "TongueOut",
    "TongueX",
    "TongueY",
];

const VRCFT_STATUS_BOOL_NAMES: &[&str] = &[
    "EyeTrackingActive",
    "LipTrackingActive",
    "ExpressionTrackingActive",
];

#[derive(Debug, Clone)]
pub struct AvatarFloatParam {
    pub address: String,
    pub canonical: &'static str,
}

#[derive(Debug, Clone)]
pub struct AvatarBinaryGroup {
    pub canonical: &'static str,
    /// `(osc_address, bit_shift_index)` e.g. `("/avatar/parameters/FT/v2/MouthX4", 2)`.
    pub bits: Vec<(String, u32)>,
    pub negative_address: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AvatarStatusBoolParam {
    pub address: String,
    pub canonical: &'static str,
}

/// Compiled parameter bindings discovered from VRChat's live OSCQuery `/avatar/parameters` tree.
#[derive(Debug, Clone, Default)]
pub struct AvatarParamMap {
    pub generation: u64,
    pub floats: Vec<AvatarFloatParam>,
    pub binary_groups: Vec<AvatarBinaryGroup>,
    pub status_bools: Vec<AvatarStatusBoolParam>,
    /// True if avatar defines VRCFT v2 eye gaze (`Eye*X`/`Eye*Y`) -> suppress native `/tracking/eye/LeftRightPitchYaw`.
    pub has_v2_eye_gaze: bool,
    /// True if avatar defines VRCFT v2 eyelid/open (`Eye*Lid`/`Eye*Open`) -> suppress native `/tracking/eye/EyesClosedAmount`.
    pub has_v2_eye_lid: bool,
}

#[derive(Debug, Clone, Default)]
pub struct OscQueryDiscoveryState {
    pub vrchat_osc_target: Option<SocketAddr>,
    pub avatar_params: Option<AvatarParamMap>,
}

pub type SharedOscQueryDiscovery = Arc<RwLock<OscQueryDiscoveryState>>;

fn is_power_of_two_step(n: u32) -> Option<u32> {
    if n == 0 || (n & (n - 1)) != 0 || n > 128 {
        return None;
    }
    Some(n.trailing_zeros())
}

/// Extract canonical VRCFT parameter suffix from an avatar parameter path (e.g.
/// `"/avatar/parameters/FT/v2/MouthX4"` -> `("MouthX4", is_v2_prefix=true)`).
fn strip_avatar_param_prefix(full_path: &str) -> (&str, bool) {
    let tail = full_path
        .strip_prefix("/avatar/parameters/")
        .unwrap_or(full_path);
    if let Some(idx) = tail.rfind("/v2/") {
        return (&tail[idx + 4..], true);
    }
    if let Some(rest) = tail.strip_prefix("v2/") {
        return (rest, true);
    }
    if let Some(idx) = tail.rfind('/') {
        return (&tail[idx + 1..], false);
    }
    (tail, false)
}

/// Compile a VRChat OSCQuery `/avatar/parameters` node list into exact Float + Binary Bool +
/// Status Bool bindings matching official VRCFaceTracking v5 rules.
pub fn compile_avatar_param_map(nodes: &[(String, String)], generation: u64) -> AvatarParamMap {
    let mut map = AvatarParamMap {
        generation,
        ..Default::default()
    };

    // Group binary bools by `(prefix_before_canonical, canonical_name)` so an avatar with e.g.
    // `FT/v2/MouthX1/2/4/8/Negative` builds one exact BinaryBaseParameter group.
    type BinaryGroup = (Vec<(String, u32)>, Option<String>);
    let mut bin_acc: HashMap<(String, &'static str), BinaryGroup> = HashMap::new();

    for (full_path, osc_type) in nodes {
        let is_float = osc_type.contains('f');
        let is_bool = osc_type.contains('T') || osc_type.contains('F') || osc_type == "b";
        let (leaf, _is_v2) = strip_avatar_param_prefix(full_path);

        if is_bool {
            if let Some(&canon) = VRCFT_STATUS_BOOL_NAMES.iter().find(|&&n| n == leaf) {
                map.status_bools.push(AvatarStatusBoolParam {
                    address: full_path.clone(),
                    canonical: canon,
                });
                continue;
            }

            // Check `<Canonical>Negative`
            if let Some(base) = leaf.strip_suffix("Negative")
                && let Some(&canon) = VRCFT_FLOAT_PARAM_NAMES.iter().find(|&&n| n == base)
            {
                let prefix = full_path.strip_suffix(leaf).unwrap_or("").to_string();
                let entry = bin_acc.entry((prefix, canon)).or_default();
                entry.1 = Some(full_path.clone());
                continue;
            }

            // Check `<Canonical><power-of-two>` (e.g. `MouthX1`, `MouthX2`, `MouthX4`, `MouthX8`)
            let num_start = leaf
                .bytes()
                .rposition(|b| !b.is_ascii_digit())
                .map(|i| i + 1)
                .unwrap_or(0);
            if num_start > 0 && num_start < leaf.len() {
                let base = &leaf[..num_start];
                let num_str = &leaf[num_start..];
                if let Ok(bit_val) = num_str.parse::<u32>()
                    && let Some(shift) = is_power_of_two_step(bit_val)
                    && let Some(&canon) = VRCFT_FLOAT_PARAM_NAMES.iter().find(|&&n| n == base)
                {
                    let prefix = full_path.strip_suffix(leaf).unwrap_or("").to_string();
                    let entry = bin_acc.entry((prefix, canon)).or_default();
                    entry.0.push((full_path.clone(), shift));
                    continue;
                }
            }
        }

        if is_float && let Some(&canon) = VRCFT_FLOAT_PARAM_NAMES.iter().find(|&&n| n == leaf) {
            map.floats.push(AvatarFloatParam {
                address: full_path.clone(),
                canonical: canon,
            });
        }
    }

    for ((_prefix, canon), (mut bits, neg)) in bin_acc {
        if bits.is_empty() && neg.is_none() {
            continue;
        }
        bits.sort_by_key(|(_, shift)| *shift);
        map.binary_groups.push(AvatarBinaryGroup {
            canonical: canon,
            bits,
            negative_address: neg,
        });
    }

    // Match VRCFT NativeParameters.cs check: suppress `/tracking/eye/...` when avatar drives eyes via v2 params
    let any_eye_gaze = map.floats.iter().any(|p| {
        matches!(
            p.canonical,
            "EyeLeftX" | "EyeLeftY" | "EyeRightX" | "EyeRightY" | "EyeX" | "EyeY"
        )
    }) || map.binary_groups.iter().any(|g| {
        matches!(
            g.canonical,
            "EyeLeftX" | "EyeLeftY" | "EyeRightX" | "EyeRightY" | "EyeX" | "EyeY"
        )
    });
    let any_eye_lid = map.floats.iter().any(|p| {
        matches!(
            p.canonical,
            "EyeLidLeft"
                | "EyeLidRight"
                | "EyeLid"
                | "EyeLidExpandedLeft"
                | "EyeLidExpandedRight"
                | "EyeLidExpanded"
                | "EyeLidExpandedSqueezeLeft"
                | "EyeLidExpandedSqueezeRight"
                | "EyeLidExpandedSqueeze"
                | "EyeOpenLeft"
                | "EyeOpenRight"
                | "EyeOpen"
        )
    }) || map.binary_groups.iter().any(|g| {
        matches!(
            g.canonical,
            "EyeLidLeft"
                | "EyeLidRight"
                | "EyeLid"
                | "EyeLidExpandedLeft"
                | "EyeLidExpandedRight"
                | "EyeLidExpanded"
                | "EyeLidExpandedSqueezeLeft"
                | "EyeLidExpandedSqueezeRight"
                | "EyeLidExpandedSqueeze"
                | "EyeOpenLeft"
                | "EyeOpenRight"
                | "EyeOpen"
        )
    });
    map.has_v2_eye_gaze = any_eye_gaze;
    map.has_v2_eye_lid = any_eye_lid;

    map
}

/// Official VRCFT `BinaryBaseParameter.ProcessBinary` bit evaluation.
#[inline]
pub fn eval_vrcft_binary_bit(value: f32, has_negative: bool, bit_count: usize, shift: u32) -> bool {
    if !has_negative && value < 0.0 {
        return false;
    }
    let abs_v = sanitize_f32(value.abs(), 0.0, 1.0);
    if abs_v > 0.99999 {
        return true;
    }
    let max_bin = 1u32 << (bit_count.min(16) as u32);
    let big = (abs_v * max_bin as f32) as u32;
    ((big >> shift) & 1) == 1
}

/// Recursively collect `(FULL_PATH, TYPE)` from a VRChat OSCQuery `/avatar/parameters` JSON tree.
pub fn parse_oscquery_avatar_params(json: &serde_json::Value) -> Vec<(String, String)> {
    fn walk(node: &serde_json::Value, out: &mut Vec<(String, String)>) {
        if let (Some(path), Some(ty)) = (
            node.get("FULL_PATH").and_then(|v| v.as_str()),
            node.get("TYPE").and_then(|v| v.as_str()),
        ) {
            // ACCESS: 2 = write-only, 3 = read-write (or omitted -> assume writable)
            let access = node.get("ACCESS").and_then(|v| v.as_u64()).unwrap_or(3);
            if access == 2 || access == 3 {
                out.push((path.to_string(), ty.to_string()));
            }
        }
        if let Some(contents) = node.get("CONTENTS").and_then(|v| v.as_object()) {
            for child in contents.values() {
                walk(child, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(json, &mut out);
    out
}

/// Pure-Rust VRCFaceTracking (VRCFT v5) Standalone OSC 1.0 + External VRCFT UDP Bridge emitter.
pub struct OscFaceForwarder {
    sock: Option<UdpSocket>,
    target: SocketAddr,
    vrcft_udp_target: SocketAddr,
    mode: VrcftOutputMode,
    enabled: bool,
    discovery: SharedOscQueryDiscovery,
    cal: PicoSpaceProCalibration,
    last_avatar_gen: u64,
    last_floats: HashMap<String, f32>,
    last_bools: HashMap<String, bool>,
    last_full_refresh: Instant,
}

impl OscFaceForwarder {
    pub fn new(target: SocketAddr, enabled: bool, discovery: SharedOscQueryDiscovery) -> Self {
        let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok().and_then(|s| {
            s.set_nonblocking(true).ok()?;
            UdpSocket::from_std(s).ok()
        });
        Self {
            sock,
            target,
            vrcft_udp_target: "127.0.0.1:29763".parse().unwrap(),
            mode: VrcftOutputMode::VrcftStandalone,
            enabled,
            discovery,
            cal: PicoSpaceProCalibration::default(),
            last_avatar_gen: 0,
            last_floats: HashMap::new(),
            last_bools: HashMap::new(),
            last_full_refresh: Instant::now() - Duration::from_secs(10),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn set_target(&mut self, target: SocketAddr) {
        self.target = target;
    }

    pub fn set_mode(&mut self, mode: VrcftOutputMode) {
        self.mode = mode;
    }

    pub async fn send_face_and_eye(
        &mut self,
        face: &FaceTrackingSnapshot,
        eye: &EyeTrackingSnapshot,
    ) {
        if !self.enabled {
            return;
        }
        let Some(sock) = &self.sock else {
            return;
        };

        if matches!(
            self.mode,
            VrcftOutputMode::VrcftStandalone | VrcftOutputMode::Dual
        ) {
            let (effective_target, avatar_map) = {
                let d = self.discovery.read().unwrap();
                (
                    d.vrchat_osc_target.unwrap_or(self.target),
                    d.avatar_params.clone(),
                )
            };

            let frame = evaluate_unified_frame(face, eye, &mut self.cal);
            let now = Instant::now();
            let full_refresh = now.duration_since(self.last_full_refresh) >= Duration::from_secs(2);

            let bundles = if let Some(amap) = avatar_map {
                if amap.generation != self.last_avatar_gen {
                    self.last_avatar_gen = amap.generation;
                    self.last_floats.clear();
                    self.last_bools.clear();
                }
                let force = full_refresh || self.last_floats.is_empty();
                if force {
                    self.last_full_refresh = now;
                }
                build_avatar_matched_bundles(
                    &frame,
                    &amap,
                    &mut self.last_floats,
                    &mut self.last_bools,
                    force,
                )
            } else {
                // Fallback when VRChat OSCQuery hasn't responded yet: emit standard FT/v2 float
                // + status bools + native eye tracking to configured target (`127.0.0.1:9000`).
                if full_refresh {
                    self.last_full_refresh = now;
                }
                build_fallback_vrcft_bundles(&frame)
            };

            for b in bundles {
                if let Err(e) = sock.send_to(&b, effective_target).await {
                    debug!(target = %effective_target, "VRCFT OSC UDP send error: {e}");
                } else {
                    trace!(target = %effective_target, bytes = b.len(), "sent VRCFT Unified Expressions OSC bundle");
                }
            }
        }

        if matches!(
            self.mode,
            VrcftOutputMode::ExternalVrcftUdp | VrcftOutputMode::Dual
        ) && face.active
        {
            let pkt = encode_pico_vrcft_udp_packet(face);
            let _ = sock.send_to(&pkt, self.vrcft_udp_target).await;
        }
    }
}

/// Build OSC bundles tailored to the exact parameters discovered on the user's current VRChat avatar
/// (Float + Binary Bool `1/2/4/8/Negative` + Status Bools + conditional native `/tracking/eye/...`).
pub fn build_avatar_matched_bundles(
    frame: &UnifiedFrame,
    map: &AvatarParamMap,
    last_floats: &mut HashMap<String, f32>,
    last_bools: &mut HashMap<String, bool>,
    force_all: bool,
) -> Vec<BytesMut> {
    let mut entries: Vec<BytesMut> = Vec::with_capacity(96);

    // 1. Float parameters present on avatar
    for fp in &map.floats {
        if let Some(&val) = frame.floats.get(fp.canonical) {
            let changed = force_all
                || last_floats
                    .get(&fp.address)
                    .map(|&prev| (prev - val).abs() > 1e-4)
                    .unwrap_or(true);
            if changed {
                last_floats.insert(fp.address.clone(), val);
                entries.push(encode_osc_message_f32(&fp.address, val));
            }
        }
    }

    // 2. Binary Bool parameters (`1/2/4/8/16` + `Negative`) present on avatar
    for grp in &map.binary_groups {
        if let Some(&val) = frame.floats.get(grp.canonical) {
            let has_neg = grp.negative_address.is_some();
            if let Some(neg_addr) = &grp.negative_address {
                let is_neg = val < 0.0;
                let changed = force_all
                    || last_bools
                        .get(neg_addr)
                        .map(|&prev| prev != is_neg)
                        .unwrap_or(true);
                if changed {
                    last_bools.insert(neg_addr.clone(), is_neg);
                    entries.push(encode_osc_message_bool(neg_addr, is_neg));
                }
            }
            let bit_count = grp.bits.len();
            for (bit_addr, shift) in &grp.bits {
                let bit_on = eval_vrcft_binary_bit(val, has_neg, bit_count, *shift);
                let changed = force_all
                    || last_bools
                        .get(bit_addr)
                        .map(|&prev| prev != bit_on)
                        .unwrap_or(true);
                if changed {
                    last_bools.insert(bit_addr.clone(), bit_on);
                    entries.push(encode_osc_message_bool(bit_addr, bit_on));
                }
            }
        }
    }

    // 3. Status Bool parameters (`EyeTrackingActive`, `LipTrackingActive`, `ExpressionTrackingActive`)
    for sb in &map.status_bools {
        if let Some(&val) = frame.bools.get(sb.canonical) {
            let changed = force_all
                || last_bools
                    .get(&sb.address)
                    .map(|&prev| prev != val)
                    .unwrap_or(true);
            if changed {
                last_bools.insert(sb.address.clone(), val);
                entries.push(encode_osc_message_bool(&sb.address, val));
            }
        }
    }

    // 4. Native VRChat Eye Tracking (ONLY when avatar doesn't override eyes with VRCFT v2 params)
    if !map.has_v2_eye_gaze
        && let Some(py) = frame.native_eye_lr_pitch_yaw
    {
        entries.push(encode_osc_message_f32x4(
            "/tracking/eye/LeftRightPitchYaw",
            py,
        ));
    }
    if !map.has_v2_eye_lid
        && let Some(closed) = frame.native_eyes_closed
    {
        let changed = force_all
            || last_floats
                .get("/tracking/eye/EyesClosedAmount")
                .map(|&prev| (prev - closed).abs() > 1e-4)
                .unwrap_or(true);
        if changed {
            last_floats.insert("/tracking/eye/EyesClosedAmount".to_string(), closed);
            entries.push(encode_osc_message_f32(
                "/tracking/eye/EyesClosedAmount",
                closed,
            ));
        }
    }

    pack_osc_bundles(entries)
}

/// Fallback bundle builder when VRChat's OSCQuery `/avatar/parameters` tree has not been discovered yet.
pub fn build_fallback_vrcft_bundles(frame: &UnifiedFrame) -> Vec<BytesMut> {
    let mut entries: Vec<BytesMut> = Vec::with_capacity(96);

    for (&name, &val) in &frame.floats {
        entries.push(encode_osc_message_f32(
            &format!("/avatar/parameters/FT/v2/{name}"),
            val,
        ));
    }
    for (&name, &val) in &frame.bools {
        entries.push(encode_osc_message_bool(
            &format!("/avatar/parameters/{name}"),
            val,
        ));
    }
    if let Some(py) = frame.native_eye_lr_pitch_yaw {
        entries.push(encode_osc_message_f32x4(
            "/tracking/eye/LeftRightPitchYaw",
            py,
        ));
    }
    if let Some(closed) = frame.native_eyes_closed {
        entries.push(encode_osc_message_f32(
            "/tracking/eye/EyesClosedAmount",
            closed,
        ));
    }

    pack_osc_bundles(entries)
}

/// Convenience wrapper building MTU-safe VRCFT Unified Expressions v2 OSC bundles directly from snapshots.
pub fn build_vrcft_unified_bundles(
    face: &FaceTrackingSnapshot,
    eye: &EyeTrackingSnapshot,
) -> Vec<BytesMut> {
    let mut cal = PicoSpaceProCalibration::default();
    let frame = evaluate_unified_frame(face, eye, &mut cal);
    build_fallback_vrcft_bundles(&frame)
}

fn pack_osc_bundles(entries: Vec<BytesMut>) -> Vec<BytesMut> {
    let mut bundles = Vec::new();
    let mut cur = new_osc_bundle();
    for msg in entries {
        if cur.len() + 4 + msg.len() > 1150 && cur.len() > 16 {
            bundles.push(cur);
            cur = new_osc_bundle();
        }
        cur.put_u32(msg.len() as u32);
        cur.put_slice(&msg);
    }
    if cur.len() > 16 {
        bundles.push(cur);
    }
    bundles
}

/// Encode raw PICO 72-float packet (52 ARKit face + 20 lip blendshapes, little-endian f32)
/// compatible with external VRCFaceTracking PICO UDP modules (default `127.0.0.1:29763`).
pub fn encode_pico_vrcft_udp_packet(face: &FaceTrackingSnapshot) -> Vec<u8> {
    let mut out = Vec::with_capacity(72 * 4);
    for i in 0..52 {
        out.extend_from_slice(&face.weight(i).to_le_bytes());
    }
    for i in 0..20 {
        let v = sanitize_f32(face.lip_weights.get(i).copied().unwrap_or(0.0), 0.0, 1.0);
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Perform a minimal HTTP/1.1 GET request against VRChat's local OSCQuery server and parse JSON body.
async fn oscquery_http_get_json(addr: SocketAddr, path: &str) -> Option<serde_json::Value> {
    let mut stream = tokio::time::timeout(Duration::from_millis(800), TcpStream::connect(addr))
        .await
        .ok()?
        .ok()?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        addr
    );
    tokio::time::timeout(Duration::from_millis(800), stream.write_all(req.as_bytes()))
        .await
        .ok()?
        .ok()?;
    let mut resp = Vec::with_capacity(16 * 1024);
    let _ = tokio::time::timeout(Duration::from_millis(1200), stream.read_to_end(&mut resp)).await;
    let header_end = resp.windows(4).position(|w| w == b"\r\n\r\n")?;
    let body = &resp[header_end + 4..];
    serde_json::from_slice(body).ok()
}

async fn refresh_vrchat_oscquery(
    http_addr: SocketAddr,
    discovery: &SharedOscQueryDiscovery,
    gen_counter: &mut u64,
) {
    // 1. Fetch HOST_INFO for VRChat's exact OSC UDP port
    if let Some(hi) = oscquery_http_get_json(http_addr, "/?HOST_INFO").await {
        let osc_ip = hi
            .get("OSC_IP")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<IpAddr>().ok())
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        if let Some(osc_port) = hi.get("OSC_PORT").and_then(|v| v.as_u64())
            && osc_port > 0
            && osc_port <= 65535
        {
            let target = SocketAddr::new(osc_ip, osc_port as u16);
            let mut d = discovery.write().unwrap();
            if d.vrchat_osc_target != Some(target) {
                info!(vrchat_osc = %target, oscquery = %http_addr, "{}", crate::i18n::tr("discovered VRChat OSC endpoint via OSCQuery", "已通过 OSCQuery 发现 VRChat OSC 端点"));
                d.vrchat_osc_target = Some(target);
            }
        }
    }

    // 2. Fetch `/avatar/parameters` for the currently worn avatar
    if let Some(tree) = oscquery_http_get_json(http_addr, "/avatar/parameters").await {
        let nodes = parse_oscquery_avatar_params(&tree);
        if !nodes.is_empty() {
            *gen_counter = gen_counter.wrapping_add(1).max(1);
            let map = compile_avatar_param_map(&nodes, *gen_counter);
            let bin_bool_cnt: usize = map
                .binary_groups
                .iter()
                .map(|g| g.bits.len() + usize::from(g.negative_address.is_some()))
                .sum();
            info!(
                oscquery = %http_addr,
                total_nodes = nodes.len(),
                v2_floats = map.floats.len(),
                v2_binary_groups = map.binary_groups.len(),
                v2_binary_bools = bin_bool_cnt,
                status_bools = map.status_bools.len(),
                native_eye_gaze = !map.has_v2_eye_gaze,
                native_eye_lid = !map.has_v2_eye_lid,
                "{}",
                crate::i18n::tr(
                    "VRCFT OSCQuery synced live VRChat avatar parameters",
                    "VRCFT OSCQuery 已同步实时 VRChat 模型参数",
                )
            );
            discovery.write().unwrap().avatar_params = Some(map);
        }
    }
}

/// Spawn bidirectional OSCQuery HTTP + mDNS (`_oscjson._tcp.local.`) service:
/// - Server: advertises `PICO-Connect-VRCFT` with `/avatar/change` so VRChat notifies us on avatar switch.
/// - Client: browses `_oscjson._tcp.local.` for `VRChat-Client-*` and syncs VRChat's live OSC port
///   and `/avatar/parameters` tree (Float + Binary Bool + Status Bool + Native Eye rules).
pub fn spawn_vrcft_oscquery_service(
    mut stop_rx: watch::Receiver<bool>,
    discovery: SharedOscQueryDiscovery,
) {
    tokio::spawn(async move {
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) => {
                debug!("OSCQuery HTTP bind failed: {e}");
                return;
            }
        };
        let http_port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        if http_port == 0 {
            return;
        }

        // Bind a real ephemeral UDP port for incoming VRChat OSC notifications (e.g. /avatar/change)
        let osc_rx_sock = match UdpSocket::bind("127.0.0.1:0").await {
            Ok(s) => s,
            Err(e) => {
                debug!("OSCQuery UDP listener bind failed: {e}");
                return;
            }
        };
        let osc_rx_port = osc_rx_sock.local_addr().map(|a| a.port()).unwrap_or(0);
        if osc_rx_port == 0 {
            return;
        }

        let avatar_changed_notify = Arc::new(Notify::new());

        // Listen for incoming VRChat OSC notifications (`/avatar/change`)
        let mut udp_stop = stop_rx.clone();
        let notify_udp = Arc::clone(&avatar_changed_notify);
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                tokio::select! {
                    res = udp_stop.changed() => {
                        if res.is_err() || *udp_stop.borrow() {
                            break;
                        }
                    }
                    res = osc_rx_sock.recv_from(&mut buf) => {
                        match res {
                            Ok((n, _)) => {
                                if buf[..n].starts_with(b"/avatar/change\0") {
                                    debug!("received VRChat /avatar/change OSC notification -> refreshing OSCQuery");
                                    notify_udp.notify_one();
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });

        // Start mDNS daemon: advertise our OSCQuery server AND browse for VRChat's OSCQuery server!
        let mdns_guard = ServiceDaemon::new().ok();
        let vrchat_http_addr: Arc<RwLock<Option<SocketAddr>>> = Arc::new(RwLock::new(None));

        if let Some(mdns) = &mdns_guard {
            let host = format!("pico-vrcft-{http_port}.local.");
            if let Ok(info) = ServiceInfo::new(
                "_oscjson._tcp.local.",
                "PICO-Connect-VRCFT",
                &host,
                "127.0.0.1",
                http_port,
                None,
            ) {
                let _ = mdns.register(info);
            }

            if let Ok(browse_rx) = mdns.browse("_oscjson._tcp.local.") {
                let mut browse_stop = stop_rx.clone();
                let vrchat_addr_slot = Arc::clone(&vrchat_http_addr);
                let notify_mdns = Arc::clone(&avatar_changed_notify);
                let disc_browse = Arc::clone(&discovery);
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            res = browse_stop.changed() => {
                                if res.is_err() || *browse_stop.borrow() {
                                    break;
                                }
                            }
                            ev = browse_rx.recv_async() => {
                                match ev {
                                    Ok(ServiceEvent::ServiceResolved(svc)) => {
                                        let fullname = svc.get_fullname();
                                        if fullname.starts_with("VRChat-Client-") {
                                            let ip = svc
                                                .get_addresses_v4()
                                                .into_iter()
                                                .next()
                                                .map(|ip| IpAddr::V4(*ip))
                                                .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
                                            let port = svc.get_port();
                                            if port > 0 {
                                                let addr = SocketAddr::new(ip, port);
                                                *vrchat_addr_slot.write().unwrap() = Some(addr);
                                                notify_mdns.notify_one();
                                            }
                                        }
                                    }
                                    Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                                        if fullname.starts_with("VRChat-Client-") {
                                            *vrchat_addr_slot.write().unwrap() = None;
                                            let mut d = disc_browse.write().unwrap();
                                            d.vrchat_osc_target = None;
                                            d.avatar_params = None;
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                });
            }
        }

        // Background task: query VRChat's OSCQuery HTTP server on discovery or `/avatar/change`
        {
            let mut query_stop = stop_rx.clone();
            let vrchat_addr_slot = Arc::clone(&vrchat_http_addr);
            let disc_q = Arc::clone(&discovery);
            let notify_q = Arc::clone(&avatar_changed_notify);
            tokio::spawn(async move {
                let mut gen_counter: u64 = 0;
                let mut tick = tokio::time::interval(Duration::from_secs(10));
                loop {
                    let triggered = tokio::select! {
                        res = query_stop.changed() => {
                            if res.is_err() || *query_stop.borrow() {
                                break;
                            }
                            false
                        }
                        _ = notify_q.notified() => {
                            // Brief settle so VRChat finishes populating its new avatar OSCQuery tree
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            true
                        }
                        _ = tick.tick() => {
                            // Periodic retry if VRChat was discovered but avatar params weren't ready yet
                            disc_q.read().unwrap().avatar_params.is_none()
                        }
                    };
                    if triggered {
                        let addr_opt = *vrchat_addr_slot.read().unwrap();
                        if let Some(http_addr) = addr_opt {
                            refresh_vrchat_oscquery(http_addr, &disc_q, &mut gen_counter).await;
                        }
                    }
                }
            });
        }

        info!(
            http_port,
            osc_port = osc_rx_port,
            "{}",
            crate::i18n::tr(
                "built-in VRCFT v5 OSCQuery HTTP/mDNS service active (server + VRChat client discovery)",
                "内置 VRCFT v5 OSCQuery HTTP/mDNS 服务已启动（服务端 + VRChat 客户端发现）",
            )
        );

        let host_info = serde_json::json!({
            "NAME": "PICO-Connect-Linux-VRCFT",
            "OSC_IP": "127.0.0.1",
            "OSC_PORT": osc_rx_port,
            "OSC_TRANSPORT": "UDP",
            "EXTENSIONS": {
                "ACCESS": true,
                "CLIPMODE": false,
                "RANGE": true,
                "TYPE": true,
                "VALUE": true
            }
        })
        .to_string();

        let avatar_change_node = serde_json::json!({
            "FULL_PATH": "/avatar/change",
            "ACCESS": 2,
            "TYPE": "s"
        })
        .to_string();

        let avatar_node = serde_json::json!({
            "FULL_PATH": "/avatar",
            "ACCESS": 0,
            "CONTENTS": {
                "change": {
                    "FULL_PATH": "/avatar/change",
                    "ACCESS": 2,
                    "TYPE": "s"
                }
            }
        })
        .to_string();

        let root_node = serde_json::json!({
            "FULL_PATH": "/",
            "ACCESS": 0,
            "CONTENTS": {
                "avatar": {
                    "FULL_PATH": "/avatar",
                    "ACCESS": 0,
                    "CONTENTS": {
                        "change": {
                            "FULL_PATH": "/avatar/change",
                            "ACCESS": 2,
                            "TYPE": "s"
                        }
                    }
                }
            }
        })
        .to_string();

        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    let Ok((mut stream, _)) = accept_res else {
                        warn!("{}", crate::i18n::tr("OSCQuery accept ended", "OSCQuery 连接接收已结束"));
                        break;
                    };
                    let hi = host_info.clone();
                    let rn = root_node.clone();
                    let an = avatar_node.clone();
                    let acn = avatar_change_node.clone();
                    tokio::spawn(async move {
                        let mut req_buf = [0u8; 1024];
                        if let Ok(n) = stream.read(&mut req_buf).await {
                            let req = String::from_utf8_lossy(&req_buf[..n]);
                            let target = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let (path, query) = match target.split_once('?') {
                                Some((p, q)) => (p, Some(q)),
                                None => (target, None),
                            };
                            let (status, body) = if query.map(|q| q.contains("HOST_INFO")).unwrap_or(false) {
                                ("200 OK", hi)
                            } else {
                                match path {
                                    "/" => ("200 OK", rn),
                                    "/avatar" => ("200 OK", an),
                                    "/avatar/change" => ("200 OK", acn),
                                    _ => ("404 Not Found", "{}".to_string()),
                                }
                            };
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                    });
                }
            }
        }

        if let Some(mdns) = mdns_guard {
            let _ = mdns.shutdown();
        }
        debug!("OSCQuery HTTP/mDNS service stopped");
    });
}

fn new_osc_bundle() -> BytesMut {
    let mut bundle = BytesMut::with_capacity(1200);
    bundle.put_slice(b"#bundle\0");
    bundle.put_u64(1); // immediate OSC timetag
    bundle
}

fn put_osc_str(buf: &mut BytesMut, s: &str) {
    buf.put_slice(s.as_bytes());
    buf.put_u8(0);
    while !buf.len().is_multiple_of(4) {
        buf.put_u8(0);
    }
}

pub fn encode_osc_message_f32(address: &str, value: f32) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + 16);
    put_osc_str(&mut buf, address);
    put_osc_str(&mut buf, ",f");
    buf.put_f32(value);
    buf
}

pub fn encode_osc_message_bool(address: &str, value: bool) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + 12);
    put_osc_str(&mut buf, address);
    put_osc_str(&mut buf, if value { ",T" } else { ",F" });
    buf
}

pub fn encode_osc_message_f32x4(address: &str, values: [f32; 4]) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + 32);
    put_osc_str(&mut buf, address);
    put_osc_str(&mut buf, ",ffff");
    for v in values {
        buf.put_f32(v);
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_f32_alignment_and_big_endian() {
        let m = encode_osc_message_f32("/avatar/parameters/FT/v2/JawOpen", 0.75);
        assert_eq!(m.len() % 4, 0);
        assert!(m.starts_with(b"/avatar/parameters/FT/v2/JawOpen\0"));
        let f = f32::from_be_bytes(m[m.len() - 4..].try_into().unwrap());
        assert!((f - 0.75).abs() < 1e-6);

        let bt = encode_osc_message_bool("/avatar/parameters/EyeTrackingActive", true);
        assert_eq!(bt.len() % 4, 0);
        assert!(bt.ends_with(b",T\0\0"));
        let bf = encode_osc_message_bool("/avatar/parameters/LipTrackingActive", false);
        assert_eq!(bf.len() % 4, 0);
        assert!(bf.ends_with(b",F\0\0"));
    }

    #[test]
    fn vrcft_standalone_unified_expressions_bundles_mtu_safe() {
        let mut face = FaceTrackingSnapshot {
            active: true,
            ..Default::default()
        };
        face.weights[7] = 0.9; // JawOpen
        face.weights[19] = 0.7; // MouthSmileLeft
        let eye = EyeTrackingSnapshot {
            active: true,
            ..Default::default()
        };
        let bundles = build_vrcft_unified_bundles(&face, &eye);
        assert!(bundles.len() >= 2);
        for b in &bundles {
            assert!(b.starts_with(b"#bundle\0"));
            assert!(b.len() <= 1200);
        }
        let udp = encode_pico_vrcft_udp_packet(&face);
        assert_eq!(udp.len(), 72 * 4);
    }

    #[test]
    fn vrcft_binary_param_and_avatar_oscquery_matching() {
        // Simulates a real Jerry's Template VRChat avatar (Float + Binary Bool + Status Bools)
        let nodes = vec![
            (
                "/avatar/parameters/FT/v2/SmileFrownLeft".to_string(),
                "f".to_string(),
            ),
            (
                "/avatar/parameters/FT/v2/SmileFrownLeftNegative".to_string(),
                "T".to_string(),
            ),
            (
                "/avatar/parameters/FT/v2/SmileFrownLeft4".to_string(),
                "T".to_string(),
            ),
            (
                "/avatar/parameters/FT/v2/SmileFrownLeft2".to_string(),
                "T".to_string(),
            ),
            (
                "/avatar/parameters/FT/v2/SmileFrownLeft1".to_string(),
                "T".to_string(),
            ),
            (
                "/avatar/parameters/FT/v2/EyeLeftX".to_string(),
                "f".to_string(),
            ),
            (
                "/avatar/parameters/FT/v2/EyeLidLeft".to_string(),
                "f".to_string(),
            ),
            (
                "/avatar/parameters/EyeTrackingActive".to_string(),
                "T".to_string(),
            ),
            (
                "/avatar/parameters/LipTrackingActive".to_string(),
                "T".to_string(),
            ),
        ];
        let map = compile_avatar_param_map(&nodes, 1);
        assert_eq!(map.floats.len(), 3);
        assert_eq!(map.binary_groups.len(), 1);
        assert_eq!(map.binary_groups[0].bits.len(), 3);
        assert!(map.binary_groups[0].negative_address.is_some());
        assert_eq!(map.status_bools.len(), 2);
        assert!(map.has_v2_eye_gaze);
        assert!(map.has_v2_eye_lid);

        // Binary encoding check: 3 bits (max_bin = 8), value = -0.625 => |v|*8 = 5 (0b101) => bit0=1, bit1=0, bit2=1
        assert!(eval_vrcft_binary_bit(-0.625, true, 3, 0));
        assert!(!eval_vrcft_binary_bit(-0.625, true, 3, 1));
        assert!(eval_vrcft_binary_bit(-0.625, true, 3, 2));
        // Negative cut when Negative param is absent
        assert!(!eval_vrcft_binary_bit(-0.625, false, 3, 0));
        // Saturation at 1.0
        assert!(eval_vrcft_binary_bit(1.0, true, 3, 2));

        // Wink latch check: clean left wink arms, symmetric collapse preserves wink, both open releases
        let mut cal = PicoSpaceProCalibration::default();
        assert_eq!(cal.filter_blinks(0.85, 0.10), (0.85, 0.10));
        assert_eq!(cal.filter_blinks(0.48, 0.45), (0.85, 0.10)); // held during collapse!
        assert_eq!(cal.filter_blinks(0.10, 0.10), (0.10, 0.10)); // released!
    }

    #[test]
    fn sanitizes_nan_zero_gaze_and_eye_y_sign() {
        let mut face = FaceTrackingSnapshot {
            active: true,
            ..Default::default()
        };
        face.weights[7] = f32::NAN;
        face.weights[19] = f32::INFINITY;
        assert_eq!(face.weight(7), 0.0);
        assert_eq!(face.weight(19), 0.0);

        // Zero gaze vector must return (0, 0), not +180 degrees
        assert_eq!(gaze_pitch_yaw_deg([0.0, 0.0, 0.0]), (0.0, 0.0));
        assert_eq!(gaze_pitch_yaw_deg([f32::NAN, 0.0, -1.0]), (0.0, 0.0));

        // Looking UP (+Y) produces negative VRChat pitch and positive VRCFT EyeY
        let (pitch, yaw) = gaze_pitch_yaw_deg([0.0, 0.5, -0.866_025_4]);
        assert!(pitch < -25.0 && pitch > -35.0);
        assert!(yaw.abs() < 1e-3);
        let eye_y = sanitize_f32(-pitch / 35.0, -1.0, 1.0);
        assert!(eye_y > 0.7);

        // EyeGazeData2D is OpenGL NDC [-1, +1] (Y-up) -> normalized top-down UV [0, 1]
        let mut eye = EyeTrackingSnapshot::default();
        eye.update_from_proto(&EyeTrackingDataEvent {
            gaze_data: Some(crate::proto::ps_rpc::EyeGazeData2D {
                left_eye_gaze_x: 0.0,
                left_eye_gaze_y: 0.0,
                right_eye_gaze_x: -1.0,
                right_eye_gaze_y: 1.0,
            }),
            ..Default::default()
        });
        assert!((eye.left_gaze_2d[0] - 0.5).abs() < 1e-6);
        assert!((eye.left_gaze_2d[1] - 0.5).abs() < 1e-6);
        assert!(eye.right_gaze_2d[0].abs() < 1e-6);
        assert!(eye.right_gaze_2d[1].abs() < 1e-6);
    }

    #[test]
    fn audio_lipsync_without_eye_sensor_does_not_report_eye_tracking_active() {
        let mut face = FaceTrackingSnapshot {
            active: true,
            ..Default::default()
        };
        face.weights[7] = 0.6; // JawOpen only
        let eye = EyeTrackingSnapshot::default();
        let mut cal = PicoSpaceProCalibration::default();
        let frame = evaluate_unified_frame(&face, &eye, &mut cal);
        assert_eq!(frame.bools.get("LipTrackingActive"), Some(&true));
        assert_eq!(frame.bools.get("ExpressionTrackingActive"), Some(&true));
        assert_eq!(frame.bools.get("EyeTrackingActive"), Some(&false));
        assert!(frame.native_eye_lr_pitch_yaw.is_none());
    }
}
