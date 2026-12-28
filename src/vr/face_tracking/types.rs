use serde::Serialize;

use crate::proto::ps_rpc::{EyeTrackingDataEvent, FacialSimulationDataEvent};

#[inline]
pub(super) fn sanitize_f32(v: f32, min: f32, max: f32) -> f32 {
    if v.is_finite() {
        v.clamp(min, max)
    } else {
        0.0
    }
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
            self.weights.clone_from(&ev.face_expression_weight);
        }
        if !ev.lip_expression_data.is_empty() {
            self.lip_weights.clone_from(&ev.lip_expression_data);
        }
    }

    pub fn copy_from(&mut self, other: &Self) {
        self.active = other.active;
        self.upper_valid = other.upper_valid;
        self.lower_valid = other.lower_valid;
        self.timestamp_ns = other.timestamp_ns;
        self.weights.clear();
        self.weights.extend_from_slice(&other.weights);
        self.lip_weights.clear();
        self.lip_weights.extend_from_slice(&other.lip_weights);
    }

    pub fn weight(&self, idx: usize) -> f32 {
        sanitize_f32(self.weights.get(idx).copied().unwrap_or(0.0), 0.0, 1.0)
    }
}

/// Running min/max of the pupil diameters seen, like VRCFaceTracking: a diameter maps to 0..1
/// within that range (0.5 until the range is at least 0.5 mm wide).
#[derive(Debug, Clone, Copy)]
pub struct PupilRange {
    min_mm: f32,
    max_mm: f32,
}

impl Default for PupilRange {
    fn default() -> Self {
        Self {
            min_mm: f32::MAX,
            max_mm: 0.0,
        }
    }
}

impl PupilRange {
    /// Diameters below 1 mm mean "not tracked" and are ignored.
    const MIN_VALID_MM: f32 = 1.0;
    const MIN_SPAN_MM: f32 = 0.5;

    pub fn observe(&mut self, mm: f32) {
        if mm.is_finite() && mm >= Self::MIN_VALID_MM {
            self.min_mm = self.min_mm.min(mm);
            self.max_mm = self.max_mm.max(mm);
        }
    }

    /// `None` for an untracked eye, so the previous value is kept.
    pub fn normalize(&self, mm: f32) -> Option<f32> {
        if !mm.is_finite() || mm < Self::MIN_VALID_MM {
            return None;
        }
        let span = self.max_mm - self.min_mm;
        if span.is_nan() || span < Self::MIN_SPAN_MM {
            return Some(0.5);
        }
        Some(((mm - self.min_mm) / span).clamp(0.0, 1.0))
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct EyeTrackingSnapshot {
    pub active: bool,
    pub timestamp_ns: i64,
    pub left_gaze_dir: [f32; 3],
    pub right_gaze_dir: [f32; 3],
    pub combined_gaze_dir: [f32; 3],
    pub left_openness: f32,
    pub right_openness: f32,
    /// Pupil dilation normalized to 0..1 over the diameters seen so far (see [`PupilRange`]).
    pub left_pupil_dilation: f32,
    pub right_pupil_dilation: f32,
    /// Raw pupil diameter from the headset in millimetres (0 while the eye is not tracked).
    pub left_pupil_mm: f32,
    pub right_pupil_mm: f32,
    #[serde(skip)]
    pub pupil_range: PupilRange,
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
            left_pupil_mm: 0.0,
            right_pupil_mm: 0.0,
            pupil_range: PupilRange::default(),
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
            // The headset reports pupil diameters in millimetres (about 2-8 mm, 0 while the eye
            // is closed or lost), not a 0..1 dilation.
            self.left_pupil_mm = sanitize_f32(et.left_eye_pupil_dilation, 0.0, 20.0);
            self.right_pupil_mm = sanitize_f32(et.right_eye_pupil_dilation, 0.0, 20.0);
            self.pupil_range.observe(self.left_pupil_mm);
            self.pupil_range.observe(self.right_pupil_mm);
            if let Some(v) = self.pupil_range.normalize(self.left_pupil_mm) {
                self.left_pupil_dilation = v;
            }
            if let Some(v) = self.pupil_range.normalize(self.right_pupil_mm) {
                self.right_pupil_dilation = v;
            }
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
