//! VRCFaceTracking-compatible avatar output.
//!
//! A port of what VRCFaceTracking (`VRCFaceTracking.Core/Params`, `OSC/DataTypes`) and PICO's
//! official `VRCFTPicoModule` 1.0.0 do together, so avatars behave as they would with VRCFT:
//!
//! 1. [`PicoMapper`]: PICO's 52 face weights + the eye tracker → Unified Expressions
//!    ([`UnifiedData`]), as `VRCFTPicoModule`'s `Updater` does with its `config.ini` defaults,
//!    except that gaze, openness and pupils come from the eye tracker when there is one (the
//!    module only sees face weights). VRCFT's default-on "Unified Correctors" run afterwards.
//! 2. [`ParamDef`] list: every parameter VRCFT can drive (`v2/*` expressions and combined shapes,
//!    legacy eye parameters, legacy SRanipal lip shapes and merged shapes, head, tracking status),
//!    each as float, bool and binary-bit variants.
//! 3. [`Binding::compile`]: matched against the worn avatar's OSCQuery parameters with VRCFT's
//!    rules (address suffix match not preceded by `v<digits>`, binary `Name1/2/4…` +
//!    `NameNegative`), plus VRChat's native `/tracking/eye/*` when the avatar has no eye
//!    parameters. Avatars with VRChat native face tracking (`avatarfullfacetracking`) get the
//!    `/tracking/face/v1` blob instead of any parameter.

use std::collections::HashSet;

use super::face_tracking::{EyeTrackingSnapshot, FaceTrackingSnapshot};

// Generated from VRCFaceTracking `UnifiedExpressions.cs` (enum order is the wire order of the
// native `/tracking/face/v1` blob and of `v2/<Name>` parameters).
pub const UE_COUNT: usize = 88;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Ue {
    EyeSquintRight,
    EyeSquintLeft,
    EyeWideRight,
    EyeWideLeft,
    BrowPinchRight,
    BrowPinchLeft,
    BrowLowererRight,
    BrowLowererLeft,
    BrowInnerUpRight,
    BrowInnerUpLeft,
    BrowOuterUpRight,
    BrowOuterUpLeft,
    NasalDilationRight,
    NasalDilationLeft,
    NasalConstrictRight,
    NasalConstrictLeft,
    CheekSquintRight,
    CheekSquintLeft,
    CheekPuffRight,
    CheekPuffLeft,
    CheekSuckRight,
    CheekSuckLeft,
    JawOpen,
    JawRight,
    JawLeft,
    JawForward,
    JawBackward,
    JawClench,
    JawMandibleRaise,
    MouthClosed,
    LipSuckUpperRight,
    LipSuckUpperLeft,
    LipSuckLowerRight,
    LipSuckLowerLeft,
    LipSuckCornerRight,
    LipSuckCornerLeft,
    LipFunnelUpperRight,
    LipFunnelUpperLeft,
    LipFunnelLowerRight,
    LipFunnelLowerLeft,
    LipPuckerUpperRight,
    LipPuckerUpperLeft,
    LipPuckerLowerRight,
    LipPuckerLowerLeft,
    MouthUpperUpRight,
    MouthUpperUpLeft,
    MouthUpperDeepenRight,
    MouthUpperDeepenLeft,
    NoseSneerRight,
    NoseSneerLeft,
    MouthLowerDownRight,
    MouthLowerDownLeft,
    MouthUpperRight,
    MouthUpperLeft,
    MouthLowerRight,
    MouthLowerLeft,
    MouthCornerPullRight,
    MouthCornerPullLeft,
    MouthCornerSlantRight,
    MouthCornerSlantLeft,
    MouthFrownRight,
    MouthFrownLeft,
    MouthStretchRight,
    MouthStretchLeft,
    MouthDimpleRight,
    MouthDimpleLeft,
    MouthRaiserUpper,
    MouthRaiserLower,
    MouthPressRight,
    MouthPressLeft,
    MouthTightenerRight,
    MouthTightenerLeft,
    TongueOut,
    TongueUp,
    TongueDown,
    TongueRight,
    TongueLeft,
    TongueRoll,
    TongueBendDown,
    TongueCurlUp,
    TongueSquish,
    TongueFlat,
    TongueTwistRight,
    TongueTwistLeft,
    SoftPalateClose,
    ThroatSwallow,
    NeckFlexRight,
    NeckFlexLeft,
}
#[rustfmt::skip]
pub const UE_NAMES: [&str; UE_COUNT] = [
    "EyeSquintRight",
    "EyeSquintLeft",
    "EyeWideRight",
    "EyeWideLeft",
    "BrowPinchRight",
    "BrowPinchLeft",
    "BrowLowererRight",
    "BrowLowererLeft",
    "BrowInnerUpRight",
    "BrowInnerUpLeft",
    "BrowOuterUpRight",
    "BrowOuterUpLeft",
    "NasalDilationRight",
    "NasalDilationLeft",
    "NasalConstrictRight",
    "NasalConstrictLeft",
    "CheekSquintRight",
    "CheekSquintLeft",
    "CheekPuffRight",
    "CheekPuffLeft",
    "CheekSuckRight",
    "CheekSuckLeft",
    "JawOpen",
    "JawRight",
    "JawLeft",
    "JawForward",
    "JawBackward",
    "JawClench",
    "JawMandibleRaise",
    "MouthClosed",
    "LipSuckUpperRight",
    "LipSuckUpperLeft",
    "LipSuckLowerRight",
    "LipSuckLowerLeft",
    "LipSuckCornerRight",
    "LipSuckCornerLeft",
    "LipFunnelUpperRight",
    "LipFunnelUpperLeft",
    "LipFunnelLowerRight",
    "LipFunnelLowerLeft",
    "LipPuckerUpperRight",
    "LipPuckerUpperLeft",
    "LipPuckerLowerRight",
    "LipPuckerLowerLeft",
    "MouthUpperUpRight",
    "MouthUpperUpLeft",
    "MouthUpperDeepenRight",
    "MouthUpperDeepenLeft",
    "NoseSneerRight",
    "NoseSneerLeft",
    "MouthLowerDownRight",
    "MouthLowerDownLeft",
    "MouthUpperRight",
    "MouthUpperLeft",
    "MouthLowerRight",
    "MouthLowerLeft",
    "MouthCornerPullRight",
    "MouthCornerPullLeft",
    "MouthCornerSlantRight",
    "MouthCornerSlantLeft",
    "MouthFrownRight",
    "MouthFrownLeft",
    "MouthStretchRight",
    "MouthStretchLeft",
    "MouthDimpleRight",
    "MouthDimpleLeft",
    "MouthRaiserUpper",
    "MouthRaiserLower",
    "MouthPressRight",
    "MouthPressLeft",
    "MouthTightenerRight",
    "MouthTightenerLeft",
    "TongueOut",
    "TongueUp",
    "TongueDown",
    "TongueRight",
    "TongueLeft",
    "TongueRoll",
    "TongueBendDown",
    "TongueCurlUp",
    "TongueSquish",
    "TongueFlat",
    "TongueTwistRight",
    "TongueTwistLeft",
    "SoftPalateClose",
    "ThroatSwallow",
    "NeckFlexRight",
    "NeckFlexLeft",
];

// Generated from `SRanipal_LipShape_v2` (legacy lip parameters, in enum value order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sr {
    JawRight,
    JawLeft,
    JawForward,
    JawOpen,
    MouthApeShape,
    MouthUpperRight,
    MouthUpperLeft,
    MouthLowerRight,
    MouthLowerLeft,
    MouthUpperOverturn,
    MouthLowerOverturn,
    MouthPout,
    MouthSmileRight,
    MouthSmileLeft,
    MouthSadRight,
    MouthSadLeft,
    CheekPuffRight,
    CheekPuffLeft,
    CheekSuck,
    MouthUpperUpRight,
    MouthUpperUpLeft,
    MouthLowerDownRight,
    MouthLowerDownLeft,
    MouthUpperInside,
    MouthLowerInside,
    MouthLowerOverlay,
    TongueLongStep1,
    TongueLeft,
    TongueRight,
    TongueUp,
    TongueDown,
    TongueRoll,
    TongueLongStep2,
    TongueUpRightMorph,
    TongueUpLeftMorph,
    TongueDownRightMorph,
    TongueDownLeftMorph,
}
#[rustfmt::skip]
pub const SR_ALL: [(Sr, &str); 37] = [
    (Sr::JawRight, "JawRight"),
    (Sr::JawLeft, "JawLeft"),
    (Sr::JawForward, "JawForward"),
    (Sr::JawOpen, "JawOpen"),
    (Sr::MouthApeShape, "MouthApeShape"),
    (Sr::MouthUpperRight, "MouthUpperRight"),
    (Sr::MouthUpperLeft, "MouthUpperLeft"),
    (Sr::MouthLowerRight, "MouthLowerRight"),
    (Sr::MouthLowerLeft, "MouthLowerLeft"),
    (Sr::MouthUpperOverturn, "MouthUpperOverturn"),
    (Sr::MouthLowerOverturn, "MouthLowerOverturn"),
    (Sr::MouthPout, "MouthPout"),
    (Sr::MouthSmileRight, "MouthSmileRight"),
    (Sr::MouthSmileLeft, "MouthSmileLeft"),
    (Sr::MouthSadRight, "MouthSadRight"),
    (Sr::MouthSadLeft, "MouthSadLeft"),
    (Sr::CheekPuffRight, "CheekPuffRight"),
    (Sr::CheekPuffLeft, "CheekPuffLeft"),
    (Sr::CheekSuck, "CheekSuck"),
    (Sr::MouthUpperUpRight, "MouthUpperUpRight"),
    (Sr::MouthUpperUpLeft, "MouthUpperUpLeft"),
    (Sr::MouthLowerDownRight, "MouthLowerDownRight"),
    (Sr::MouthLowerDownLeft, "MouthLowerDownLeft"),
    (Sr::MouthUpperInside, "MouthUpperInside"),
    (Sr::MouthLowerInside, "MouthLowerInside"),
    (Sr::MouthLowerOverlay, "MouthLowerOverlay"),
    (Sr::TongueLongStep1, "TongueLongStep1"),
    (Sr::TongueLeft, "TongueLeft"),
    (Sr::TongueRight, "TongueRight"),
    (Sr::TongueUp, "TongueUp"),
    (Sr::TongueDown, "TongueDown"),
    (Sr::TongueRoll, "TongueRoll"),
    (Sr::TongueLongStep2, "TongueLongStep2"),
    (Sr::TongueUpRightMorph, "TongueUpRightMorph"),
    (Sr::TongueUpLeftMorph, "TongueUpLeftMorph"),
    (Sr::TongueDownRightMorph, "TongueDownRightMorph"),
    (Sr::TongueDownLeftMorph, "TongueDownLeftMorph"),
];

// Generated from `LipShapeMerger.MergedShapes`.
#[rustfmt::skip]
pub const SR_MERGED: &[(&str, Merge)] = &[
    ("JawX", Merge::PosNeg(Sr::JawRight, Sr::JawLeft, false)),
    ("MouthUpper", Merge::PosNeg(Sr::MouthUpperRight, Sr::MouthUpperLeft, false)),
    ("MouthLower", Merge::PosNeg(Sr::MouthLowerRight, Sr::MouthLowerLeft, false)),
    ("MouthX", Merge::Avg(&[Sr::MouthUpperRight, Sr::MouthLowerRight], &[Sr::MouthUpperLeft, Sr::MouthLowerLeft], true)),
    ("SmileSadRight", Merge::PosNeg(Sr::MouthSmileRight, Sr::MouthSadRight, false)),
    ("SmileSadLeft", Merge::PosNeg(Sr::MouthSmileLeft, Sr::MouthSadLeft, false)),
    ("SmileSad", Merge::Avg(&[Sr::MouthSmileLeft, Sr::MouthSmileRight], &[Sr::MouthSadLeft, Sr::MouthSadRight], false)),
    ("TongueY", Merge::PosNeg(Sr::TongueUp, Sr::TongueDown, false)),
    ("TongueX", Merge::PosNeg(Sr::TongueRight, Sr::TongueLeft, false)),
    ("PuffSuckRight", Merge::PosNeg(Sr::CheekPuffRight, Sr::CheekSuck, false)),
    ("PuffSuckLeft", Merge::PosNeg(Sr::CheekPuffLeft, Sr::CheekSuck, false)),
    ("PuffSuck", Merge::Avg(&[Sr::CheekPuffLeft, Sr::CheekPuffRight], &[Sr::CheekSuck], true)),
    ("JawOpenApe", Merge::PosNeg(Sr::JawOpen, Sr::MouthApeShape, false)),
    ("JawOpenPuff", Merge::Avg(&[Sr::JawOpen], &[Sr::CheekPuffLeft, Sr::CheekPuffRight], false)),
    ("JawOpenPuffRight", Merge::PosNeg(Sr::JawOpen, Sr::CheekPuffRight, false)),
    ("JawOpenPuffLeft", Merge::PosNeg(Sr::JawOpen, Sr::CheekPuffLeft, false)),
    ("JawOpenSuck", Merge::PosNeg(Sr::JawOpen, Sr::CheekSuck, false)),
    ("JawOpenForward", Merge::PosNeg(Sr::JawOpen, Sr::JawForward, false)),
    ("JawOpenOverlay", Merge::PosNeg(Sr::JawOpen, Sr::MouthLowerOverlay, false)),
    ("MouthUpperUpRightUpperInside", Merge::PosNeg(Sr::MouthUpperUpRight, Sr::MouthUpperInside, false)),
    ("MouthUpperUpRightPuffRight", Merge::PosNeg(Sr::MouthUpperUpRight, Sr::CheekPuffRight, false)),
    ("MouthUpperUpRightApe", Merge::PosNeg(Sr::MouthUpperUpRight, Sr::MouthApeShape, false)),
    ("MouthUpperUpRightPout", Merge::PosNeg(Sr::MouthUpperUpRight, Sr::MouthPout, false)),
    ("MouthUpperUpRightOverlay", Merge::PosNeg(Sr::MouthUpperUpRight, Sr::MouthLowerOverlay, false)),
    ("MouthUpperUpRightSuck", Merge::PosNeg(Sr::MouthUpperUpRight, Sr::CheekSuck, false)),
    ("MouthUpperUpLeftUpperInside", Merge::PosNeg(Sr::MouthUpperUpLeft, Sr::MouthUpperInside, false)),
    ("MouthUpperUpLeftPuffLeft", Merge::PosNeg(Sr::MouthUpperUpLeft, Sr::CheekPuffLeft, false)),
    ("MouthUpperUpLeftApe", Merge::PosNeg(Sr::MouthUpperUpLeft, Sr::MouthApeShape, false)),
    ("MouthUpperUpLeftPout", Merge::PosNeg(Sr::MouthUpperUpLeft, Sr::MouthPout, false)),
    ("MouthUpperUpLeftOverlay", Merge::PosNeg(Sr::MouthUpperUpLeft, Sr::MouthLowerOverlay, false)),
    ("MouthUpperUpLeftSuck", Merge::PosNeg(Sr::MouthUpperUpLeft, Sr::CheekSuck, false)),
    ("MouthUpperUpUpperInside", Merge::Avg(&[Sr::MouthUpperUpLeft, Sr::MouthUpperUpRight], &[Sr::MouthUpperInside], false)),
    ("MouthUpperUpInside", Merge::Avg(&[Sr::MouthUpperUpLeft, Sr::MouthUpperUpRight], &[Sr::MouthUpperInside, Sr::MouthLowerInside], true)),
    ("MouthUpperUpPuff", Merge::Avg(&[Sr::MouthUpperUpLeft, Sr::MouthUpperUpRight], &[Sr::CheekPuffLeft, Sr::CheekPuffRight], false)),
    ("MouthUpperUpPuffLeft", Merge::Avg(&[Sr::MouthUpperUpLeft, Sr::MouthUpperUpRight], &[Sr::CheekPuffLeft], false)),
    ("MouthUpperUpPuffRight", Merge::Avg(&[Sr::MouthUpperUpLeft, Sr::MouthUpperUpRight], &[Sr::CheekPuffRight], false)),
    ("MouthUpperUpApe", Merge::Avg(&[Sr::MouthUpperUpLeft, Sr::MouthUpperUpRight], &[Sr::MouthApeShape], false)),
    ("MouthUpperUpPout", Merge::Avg(&[Sr::MouthUpperUpLeft, Sr::MouthUpperUpRight], &[Sr::MouthPout], false)),
    ("MouthUpperUpOverlay", Merge::Avg(&[Sr::MouthUpperUpLeft, Sr::MouthUpperUpRight], &[Sr::MouthLowerOverlay], false)),
    ("MouthUpperUpSuck", Merge::Avg(&[Sr::MouthUpperUpLeft, Sr::MouthUpperUpRight], &[Sr::CheekSuck], false)),
    ("MouthLowerDownRightLowerInside", Merge::PosNeg(Sr::MouthLowerDownRight, Sr::MouthLowerInside, false)),
    ("MouthLowerDownRightPuffRight", Merge::PosNeg(Sr::MouthLowerDownRight, Sr::CheekPuffRight, false)),
    ("MouthLowerDownRightApe", Merge::PosNeg(Sr::MouthLowerDownRight, Sr::MouthApeShape, false)),
    ("MouthLowerDownRightPout", Merge::PosNeg(Sr::MouthLowerDownRight, Sr::MouthPout, false)),
    ("MouthLowerDownRightOverlay", Merge::PosNeg(Sr::MouthLowerDownRight, Sr::MouthLowerOverlay, false)),
    ("MouthLowerDownRightSuck", Merge::PosNeg(Sr::MouthLowerDownRight, Sr::CheekSuck, false)),
    ("MouthLowerDownLeftLowerInside", Merge::PosNeg(Sr::MouthLowerDownLeft, Sr::MouthLowerInside, false)),
    ("MouthLowerDownLeftPuffLeft", Merge::PosNeg(Sr::MouthLowerDownLeft, Sr::CheekPuffLeft, false)),
    ("MouthLowerDownLeftApe", Merge::PosNeg(Sr::MouthLowerDownLeft, Sr::MouthApeShape, false)),
    ("MouthLowerDownLeftPout", Merge::PosNeg(Sr::MouthLowerDownLeft, Sr::MouthPout, false)),
    ("MouthLowerDownLeftOverlay", Merge::PosNeg(Sr::MouthLowerDownLeft, Sr::MouthLowerOverlay, false)),
    ("MouthLowerDownLeftSuck", Merge::PosNeg(Sr::MouthLowerDownLeft, Sr::CheekSuck, false)),
    ("MouthLowerDownLowerInside", Merge::Avg(&[Sr::MouthLowerDownLeft, Sr::MouthLowerDownRight], &[Sr::MouthLowerInside], false)),
    ("MouthLowerDownInside", Merge::Avg(&[Sr::MouthLowerDownLeft, Sr::MouthLowerDownRight], &[Sr::MouthUpperInside, Sr::MouthLowerInside], true)),
    ("MouthLowerDownPuff", Merge::Avg(&[Sr::MouthLowerDownLeft, Sr::MouthLowerDownRight], &[Sr::CheekPuffLeft, Sr::CheekPuffRight], false)),
    ("MouthLowerDownPuffLeft", Merge::Avg(&[Sr::MouthLowerDownLeft, Sr::MouthLowerDownRight], &[Sr::CheekPuffLeft], false)),
    ("MouthLowerDownPuffRight", Merge::Avg(&[Sr::MouthLowerDownLeft, Sr::MouthLowerDownRight], &[Sr::CheekPuffRight], false)),
    ("MouthLowerDownApe", Merge::Avg(&[Sr::MouthLowerDownLeft, Sr::MouthLowerDownRight], &[Sr::MouthApeShape], false)),
    ("MouthLowerDownPout", Merge::Avg(&[Sr::MouthLowerDownLeft, Sr::MouthLowerDownRight], &[Sr::MouthPout], false)),
    ("MouthLowerDownOverlay", Merge::Avg(&[Sr::MouthLowerDownLeft, Sr::MouthLowerDownRight], &[Sr::MouthLowerOverlay], false)),
    ("MouthLowerDownSuck", Merge::Avg(&[Sr::MouthLowerDownLeft, Sr::MouthLowerDownRight], &[Sr::CheekSuck], false)),
    ("MouthUpperInsideOverturn", Merge::PosNeg(Sr::MouthUpperInside, Sr::MouthUpperOverturn, false)),
    ("MouthLowerInsideOverturn", Merge::PosNeg(Sr::MouthLowerInside, Sr::MouthLowerOverturn, false)),
    ("SmileRightUpperOverturn", Merge::PosNeg(Sr::MouthSmileRight, Sr::MouthUpperOverturn, false)),
    ("SmileRightLowerOverturn", Merge::PosNeg(Sr::MouthSmileRight, Sr::MouthLowerOverturn, false)),
    ("SmileRightOverturn", Merge::Avg(&[Sr::MouthSmileRight], &[Sr::MouthUpperOverturn, Sr::MouthLowerOverturn], false)),
    ("SmileRightApe", Merge::PosNeg(Sr::MouthSmileRight, Sr::MouthApeShape, false)),
    ("SmileRightOverlay", Merge::PosNeg(Sr::MouthSmileRight, Sr::MouthLowerOverlay, false)),
    ("SmileRightPout", Merge::PosNeg(Sr::MouthSmileRight, Sr::MouthPout, false)),
    ("SmileLeftUpperOverturn", Merge::PosNeg(Sr::MouthSmileLeft, Sr::MouthUpperOverturn, false)),
    ("SmileLeftLowerOverturn", Merge::PosNeg(Sr::MouthSmileLeft, Sr::MouthLowerOverturn, false)),
    ("SmileLeftOverturn", Merge::Avg(&[Sr::MouthSmileLeft], &[Sr::MouthUpperOverturn, Sr::MouthLowerOverturn], false)),
    ("SmileLeftApe", Merge::PosNeg(Sr::MouthSmileLeft, Sr::MouthApeShape, false)),
    ("SmileLeftOverlay", Merge::PosNeg(Sr::MouthSmileLeft, Sr::MouthLowerOverlay, false)),
    ("SmileLeftPout", Merge::PosNeg(Sr::MouthSmileLeft, Sr::MouthPout, false)),
    ("SmileUpperOverturn", Merge::Avg(&[Sr::MouthSmileLeft, Sr::MouthSmileRight], &[Sr::MouthUpperOverturn], false)),
    ("SmileLowerOverturn", Merge::Avg(&[Sr::MouthSmileLeft, Sr::MouthSmileRight], &[Sr::MouthLowerOverturn], false)),
    ("SmileOverturn", Merge::Avg(&[Sr::MouthSmileLeft, Sr::MouthSmileRight], &[Sr::MouthUpperOverturn, Sr::MouthLowerOverturn], false)),
    ("SmileApe", Merge::Avg(&[Sr::MouthSmileLeft, Sr::MouthSmileRight], &[Sr::MouthApeShape], false)),
    ("SmileOverlay", Merge::Avg(&[Sr::MouthSmileLeft, Sr::MouthSmileRight], &[Sr::MouthLowerOverlay], false)),
    ("SmilePout", Merge::Avg(&[Sr::MouthSmileLeft, Sr::MouthSmileRight], &[Sr::MouthPout], false)),
    ("PuffRightUpperOverturn", Merge::PosNeg(Sr::CheekPuffRight, Sr::MouthUpperOverturn, false)),
    ("PuffRightLowerOverturn", Merge::PosNeg(Sr::CheekPuffRight, Sr::MouthLowerOverturn, false)),
    ("PuffRightOverturn", Merge::Avg(&[Sr::CheekPuffRight], &[Sr::MouthUpperOverturn, Sr::MouthLowerOverturn], true)),
    ("PuffLeftUpperOverturn", Merge::PosNeg(Sr::CheekPuffLeft, Sr::MouthUpperOverturn, false)),
    ("PuffLeftLowerOverturn", Merge::PosNeg(Sr::CheekPuffLeft, Sr::MouthLowerOverturn, false)),
    ("PuffLeftOverturn", Merge::Avg(&[Sr::CheekPuffLeft], &[Sr::MouthUpperOverturn, Sr::MouthLowerOverturn], true)),
    ("PuffUpperOverturn", Merge::Avg(&[Sr::CheekPuffRight, Sr::CheekPuffLeft], &[Sr::MouthUpperOverturn], false)),
    ("PuffLowerOverturn", Merge::Avg(&[Sr::CheekPuffRight, Sr::CheekPuffLeft], &[Sr::MouthLowerOverturn], false)),
    ("PuffOverturn", Merge::Avg(&[Sr::CheekPuffRight, Sr::CheekPuffLeft], &[Sr::MouthUpperOverturn, Sr::MouthLowerOverturn], true)),
    ("TongueSteps", Merge::PosNeg(Sr::TongueLongStep1, Sr::TongueLongStep2, true)),
];

pub enum Merge {
    /// `PositiveNegativeShape(pos, neg, steps)`.
    PosNeg(Sr, Sr, bool),
    /// `PositiveNegativeAveragedShape(pos[], neg[], useMax)`.
    Avg(&'static [Sr], &'static [Sr], bool),
}

// ---------------------------------------------------------------------------------------------
// Unified data
// ---------------------------------------------------------------------------------------------

/// `UnifiedSingleEyeData`. `gaze` is VRCFT's tangent-space look direction (`x` = tan(yaw) to the
/// right, `y` = tan(pitch) upwards).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SingleEye {
    pub gaze: [f32; 2],
    pub openness: f32,
    pub pupil_mm: f32,
}

impl Default for SingleEye {
    fn default() -> Self {
        Self {
            gaze: [0.0, 0.0],
            openness: 1.0,
            pupil_mm: 0.0,
        }
    }
}

impl SingleEye {
    /// `Vector2.ToPitch()`: degrees, positive looking down.
    pub fn pitch_deg(&self) -> f32 {
        -self.gaze[1].atan().to_degrees()
    }

    /// `Vector2.ToYaw()`: degrees, positive looking right.
    pub fn yaw_deg(&self) -> f32 {
        self.gaze[0].atan().to_degrees()
    }
}

/// `UnifiedTrackingData` after the mutators, with `Eye.Combined()` evaluated once.
#[derive(Clone, Debug)]
pub struct UnifiedData {
    pub left: SingleEye,
    pub right: SingleEye,
    /// `Eye.Combined()`: mean gaze and openness; `pupil_mm` is the dilation normalised over the
    /// range seen so far (0..1).
    pub combined: SingleEye,
    /// Gaze for the avatar's `EyeX/Y` parameters (left, right, combined): the eye-tracker angle
    /// over [`EyeOptions::param_range_deg`], so ±1 is a full look like the face-blendshape path.
    pub param_gaze: [[f32; 2]; 3],
    pub shapes: [f32; UE_COUNT],
    /// Yaw, pitch, roll, x, y, z (`UnifiedHeadData`); PICO's module leaves it at zero.
    pub head: [f32; 6],
    pub eye_active: bool,
    pub expression_active: bool,
}

impl Default for UnifiedData {
    fn default() -> Self {
        Self {
            left: SingleEye::default(),
            right: SingleEye::default(),
            combined: SingleEye::default(),
            param_gaze: [[0.0; 2]; 3],
            shapes: [0.0; UE_COUNT],
            head: [0.0; 6],
            eye_active: false,
            expression_active: false,
        }
    }
}

impl UnifiedData {
    #[inline]
    pub fn s(&self, e: Ue) -> f32 {
        self.shapes[e as usize]
    }

    fn set(&mut self, e: Ue, v: f32) {
        self.shapes[e as usize] = if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    /// `UnifiedEyeData.CopyTo`: the 102-byte `/tracking/face/v1` blob for VRChat native face
    /// tracking (14 eye bytes, then every Unified Expression in enum order).
    pub fn native_face_blob(&self) -> [u8; NATIVE_FACE_BLOB_LEN] {
        let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0) as u8;
        let pupil = |mm: f32| {
            if !mm.is_finite() || mm <= 0.0 {
                0.0
            } else {
                (mm / 5.0 - 1.0).clamp(-1.0, 1.0)
            }
        };
        let mut b = [0u8; NATIVE_FACE_BLOB_LEN];
        let (l, r) = (&self.left, &self.right);
        b[0] = byte(r.gaze[0]);
        b[1] = byte(-r.gaze[0]);
        b[2] = byte(r.gaze[1]);
        b[3] = byte(-r.gaze[1]);
        b[8] = byte(1.0 - r.openness);
        b[4] = byte(-l.gaze[0]);
        b[5] = byte(l.gaze[0]);
        b[6] = byte(l.gaze[1]);
        b[7] = byte(-l.gaze[1]);
        b[9] = byte(1.0 - l.openness);
        let (rp, lp) = (pupil(r.pupil_mm), pupil(l.pupil_mm));
        b[10] = byte(rp.max(0.0));
        b[11] = byte(lp.max(0.0));
        b[12] = byte((-rp).max(0.0));
        b[13] = byte((-lp).max(0.0));
        for (i, v) in self.shapes.iter().enumerate() {
            b[14 + i] = byte(*v);
        }
        b
    }
}

pub const NATIVE_FACE_BLOB_LEN: usize = 102;
const _: () = assert!(14 + UE_COUNT == NATIVE_FACE_BLOB_LEN);

/// `UnifiedEyeData` pupil range: `Combined()` widens a running min/max whenever a diameter
/// changes and maps the mean diameter into it.
#[derive(Clone, Copy, Debug)]
struct DilationRange {
    max: f32,
    min: f32,
    last_l: f32,
    last_r: f32,
}

impl Default for DilationRange {
    fn default() -> Self {
        Self {
            max: 0.0,
            min: 999.0,
            last_l: 0.0,
            last_r: 0.0,
        }
    }
}

impl DilationRange {
    fn combined(&mut self, l: &SingleEye, r: &SingleEye) -> SingleEye {
        let avg = (l.pupil_mm + r.pupil_mm) / 2.0;
        let l_changed = self.last_l != l.pupil_mm;
        let r_changed = self.last_r != r.pupil_mm;
        if l_changed || r_changed {
            if avg > self.max {
                self.max = avg;
            } else if avg < self.min {
                self.min = avg;
            }
        }
        if l_changed {
            self.last_l = l.pupil_mm;
        }
        if r_changed {
            self.last_r = r.pupil_mm;
        }
        let n = (avg - self.min) / (self.max - self.min);
        SingleEye {
            gaze: [(l.gaze[0] + r.gaze[0]) / 2.0, (l.gaze[1] + r.gaze[1]) / 2.0],
            openness: (l.openness + r.openness) / 2.0,
            pupil_mm: if n.is_finite() { n } else { 0.5 },
        }
    }
}

// ---------------------------------------------------------------------------------------------
// PICO → Unified (VRCFTPicoModule 1.0.0 `Updater`, `config.ini` defaults)
// ---------------------------------------------------------------------------------------------

/// PICO face weight indices (`VRCFTPicoModule.Data.BlendShape.Index`).
mod pico {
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

fn calibrate(raw: f32, floor: f32, gain: f32) -> f32 {
    ((raw - floor) * gain).clamp(0.0, 1.0)
}

/// Eye tracker direction (+X right, +Y up, -Z forward) → VRCFT tangent gaze.
fn tangent_gaze(v: [f32; 3]) -> Option<[f32; 2]> {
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

fn smoothstep(edge0: f32, edge1: f32, v: f32) -> f32 {
    let t = ((v - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// PICO under-reports MouthFunnel: an "o" mostly shows up as MouthPucker. Hand the pucker over to
/// the funnel as the pucker grows and the lips are not pressed, on one continuous curve (VRCFT's
/// module switched at pucker > 0.3 / press < 0.2 and drove both outputs at full strength). From
/// FaceGaze Bridge's PICO Space Pro module (Apache-2.0, Aqamoe).
fn set_funnel_pucker(d: &mut UnifiedData, funnel: f32, pucker: f32, press_l: f32, press_r: f32) {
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
// Parameter definitions
// ---------------------------------------------------------------------------------------------

type ValFn = Box<dyn Fn(&UnifiedData) -> f32 + Send + Sync>;
type BoolFn = Box<dyn Fn(&UnifiedData) -> bool + Send + Sync>;

pub enum ParamDef {
    /// `EParam`: a bool (`value < threshold`), a float and, unless skipped, a binary parameter,
    /// all named `name`.
    E {
        name: String,
        val: ValFn,
        threshold: f32,
        binary: bool,
    },
    /// `BaseParam<bool>` / `ConditionalBoolParameter`.
    Bool { name: String, val: BoolFn },
    /// `BinaryBaseParameter` alone.
    Binary { name: String, val: ValFn },
}

impl ParamDef {
    fn name(&self) -> &str {
        match self {
            ParamDef::E { name, .. }
            | ParamDef::Bool { name, .. }
            | ParamDef::Binary { name, .. } => name,
        }
    }
}

fn e(
    name: impl Into<String>,
    threshold: f32,
    val: impl Fn(&UnifiedData) -> f32 + Send + Sync + 'static,
) -> ParamDef {
    ParamDef::E {
        name: name.into(),
        val: Box::new(val),
        threshold,
        binary: true,
    }
}

/// `EParam(name, …)` with the default 0.5 bool threshold.
fn e5(name: &str, val: impl Fn(&UnifiedData) -> f32 + Send + Sync + 'static) -> ParamDef {
    e(name, 0.5, val)
}

/// `EParam(name, Vector2 …)`: `nameX` and `nameY`.
fn e_xy(
    out: &mut Vec<ParamDef>,
    name: &str,
    val: impl Fn(&UnifiedData) -> [f32; 2] + Send + Sync + Clone + 'static,
) {
    let vx = val.clone();
    out.push(e5(&format!("{name}X"), move |d| vx(d)[0]));
    out.push(e5(&format!("{name}Y"), move |d| val(d)[1]));
}

fn b(name: &str, val: impl Fn(&UnifiedData) -> bool + Send + Sync + 'static) -> ParamDef {
    ParamDef::Bool {
        name: name.into(),
        val: Box::new(val),
    }
}

/// `UnifiedSimplifier.ExpressionMap`.
fn simple(d: &UnifiedData, name: &str) -> f32 {
    use Ue::*;
    match name {
        "BrowUpRight" => d.s(BrowOuterUpRight) * 0.60 + d.s(BrowInnerUpRight) * 0.40,
        "BrowUpLeft" => d.s(BrowOuterUpLeft) * 0.60 + d.s(BrowInnerUpLeft) * 0.40,
        "BrowDownRight" => d.s(BrowLowererRight) * 0.75 + d.s(BrowPinchRight) * 0.25,
        "BrowDownLeft" => d.s(BrowLowererLeft) * 0.75 + d.s(BrowPinchLeft) * 0.25,
        "MouthSmileRight" => d.s(MouthCornerPullRight) * 0.8 + d.s(MouthCornerSlantRight) * 0.2,
        "MouthSmileLeft" => d.s(MouthCornerPullLeft) * 0.8 + d.s(MouthCornerSlantLeft) * 0.2,
        "MouthSadRight" => d.s(MouthFrownRight).max(d.s(MouthStretchRight)),
        "MouthSadLeft" => d.s(MouthFrownLeft).max(d.s(MouthStretchLeft)),
        _ => 0.0,
    }
}

const SIMPLE_NAMES: [&str; 8] = [
    "BrowUpRight",
    "BrowUpLeft",
    "BrowDownRight",
    "BrowDownLeft",
    "MouthSmileRight",
    "MouthSmileLeft",
    "MouthSadRight",
    "MouthSadLeft",
];

/// `UnifiedSRanMapper.ShapeMap`: Unified → SRanipal lip shape.
fn sr(d: &UnifiedData, shape: Sr) -> f32 {
    use Ue::*;
    let avg2 = |a: Ue, b: Ue| (d.s(a) + d.s(b)) / 2.0;
    match shape {
        Sr::JawRight => d.s(JawRight),
        Sr::JawLeft => d.s(JawLeft),
        Sr::JawForward => d.s(JawForward),
        Sr::JawOpen => (d.s(JawOpen) - d.s(MouthClosed)).clamp(0.0, 1.0),
        Sr::MouthApeShape => d.s(MouthClosed),
        Sr::MouthUpperRight => d.s(MouthUpperRight),
        Sr::MouthUpperLeft => d.s(MouthUpperLeft),
        Sr::MouthLowerRight => d.s(MouthLowerRight),
        Sr::MouthLowerLeft => d.s(MouthLowerLeft),
        Sr::MouthUpperOverturn => avg2(LipFunnelUpperLeft, LipFunnelUpperRight),
        Sr::MouthLowerOverturn => avg2(LipFunnelLowerLeft, LipFunnelLowerRight),
        Sr::MouthPout => {
            (d.s(LipPuckerUpperLeft)
                + d.s(LipPuckerUpperRight)
                + d.s(LipPuckerLowerLeft)
                + d.s(LipPuckerLowerRight))
                / 4.0
        }
        Sr::MouthSmileRight => simple(d, "MouthSmileRight").max(d.s(MouthDimpleRight)),
        Sr::MouthSmileLeft => simple(d, "MouthSmileLeft").max(d.s(MouthDimpleLeft)),
        Sr::MouthSadRight => {
            let frown = avg2(MouthFrownRight, MouthFrownLeft);
            let sad = if frown > d.s(MouthStretchRight) {
                frown
            } else {
                d.s(MouthStretchRight)
            };
            (sad - sr(d, Sr::MouthSmileRight)).max(0.0)
        }
        Sr::MouthSadLeft => {
            let frown = avg2(MouthFrownRight, MouthFrownLeft);
            let sad = if frown > d.s(MouthStretchLeft) {
                frown
            } else {
                d.s(MouthStretchLeft)
            };
            (sad - sr(d, Sr::MouthSmileLeft)).max(0.0)
        }
        Sr::CheekPuffLeft => d.s(CheekPuffLeft),
        Sr::CheekPuffRight => d.s(CheekPuffRight),
        Sr::CheekSuck => avg2(CheekSuckLeft, CheekSuckRight),
        Sr::MouthUpperUpRight => (d.s(MouthUpperUpRight)
            + (1.0 - d.s(LipPuckerUpperRight)) * d.s(LipFunnelUpperRight))
        .max(0.0),
        Sr::MouthUpperUpLeft => (d.s(MouthUpperUpLeft)
            + (1.0 - d.s(LipPuckerUpperLeft)) * d.s(LipFunnelUpperLeft))
        .max(0.0),
        Sr::MouthLowerDownRight => (d.s(MouthLowerDownRight)
            + (1.0 - d.s(LipPuckerLowerRight)) * d.s(LipFunnelLowerRight))
        .max(0.0),
        Sr::MouthLowerDownLeft => (d.s(MouthLowerDownLeft)
            + (1.0 - d.s(LipPuckerLowerLeft)) * d.s(LipFunnelLowerLeft))
        .max(0.0),
        Sr::MouthUpperInside => avg2(LipSuckUpperLeft, LipSuckUpperRight).max(0.0),
        Sr::MouthLowerInside => avg2(LipSuckLowerLeft, LipSuckLowerRight).max(0.0),
        Sr::MouthLowerOverlay => d.s(MouthRaiserLower),
        Sr::TongueLongStep1 => (d.s(TongueOut) * 2.0).min(1.0),
        Sr::TongueLongStep2 => (d.s(TongueOut) * 2.0 - 1.0).clamp(0.0, 1.0),
        Sr::TongueDown => d.s(TongueDown),
        Sr::TongueUp => d.s(TongueUp),
        Sr::TongueRight => d.s(TongueRight),
        Sr::TongueLeft => d.s(TongueLeft),
        Sr::TongueRoll => d.s(TongueRoll),
        Sr::TongueUpLeftMorph
        | Sr::TongueUpRightMorph
        | Sr::TongueDownLeftMorph
        | Sr::TongueDownRightMorph => 0.0,
    }
}

/// `PositiveNegativeShape` / `PositiveNegativeAveragedShape`.
fn merged(d: &UnifiedData, m: &Merge) -> f32 {
    match m {
        Merge::PosNeg(pos, neg, steps) => {
            let (p, n) = (sr(d, *pos), sr(d, *neg));
            if *steps { p + n - 1.0 } else { p - n }
        }
        Merge::Avg(pos, neg, use_max) => {
            if *use_max {
                let pmax = pos.iter().map(|s| sr(d, *s)).fold(f32::MIN, f32::max);
                let nmax = neg.iter().map(|s| sr(d, *s)).fold(f32::MIN, f32::max);
                pmax - nmax
            } else {
                let pavg = pos.iter().map(|s| sr(d, *s)).sum::<f32>() / pos.len() as f32;
                let navg = neg.iter().map(|s| sr(d, *s)).sum::<f32>() / neg.len() as f32;
                pavg - navg
            }
        }
    }
}

/// Legacy `EyeTrackingParams.Squeeze`.
fn squeeze(d: &UnifiedData, left: bool) -> f32 {
    let (eye, squint) = if left {
        (d.left, d.s(Ue::EyeSquintLeft))
    } else {
        (d.right, d.s(Ue::EyeSquintRight))
    };
    (1.0 - eye.openness.max(0.0).powf(0.15)) * squint
}

/// Every parameter VRCFT drives, in `UnifiedTracking.AllParameters` order (v2, legacy lip +
/// eye, head). Built once.
pub fn param_defs() -> &'static [ParamDef] {
    static DEFS: std::sync::OnceLock<Vec<ParamDef>> = std::sync::OnceLock::new();
    DEFS.get_or_init(build_param_defs)
}

fn build_param_defs() -> Vec<ParamDef> {
    use Ue::*;
    let mut v: Vec<ParamDef> = Vec::with_capacity(400);
    let max2 = |a: Ue, b: Ue| move |d: &UnifiedData| d.s(a).max(d.s(b));
    let avg2 = |a: Ue, b: Ue| move |d: &UnifiedData| (d.s(a) + d.s(b)) / 2.0;
    let diff = |a: Ue, b: Ue| move |d: &UnifiedData| d.s(a) - d.s(b);

    // ---- v2: every Unified Expression and simple expression (bool threshold 0) ----
    for (i, name) in UE_NAMES.iter().enumerate() {
        v.push(e(format!("v2/{name}"), 0.0, move |d| d.shapes[i]));
    }
    for name in SIMPLE_NAMES {
        v.push(e(format!("v2/{name}"), 0.0, move |d| simple(d, name)));
    }

    // ---- v2 combined shapes (`UnifiedCombinedShapes`) ----
    e_xy(&mut v, "v2/Eye", |d| d.param_gaze[2]);
    e_xy(&mut v, "v2/EyeLeft", |d| d.param_gaze[0]);
    e_xy(&mut v, "v2/EyeRight", |d| d.param_gaze[1]);
    v.push(e5("v2/PupilDilation", |d| d.combined.pupil_mm));
    v.push(e5("v2/PupilDiameterLeft", |d| d.left.pupil_mm * 0.1));
    v.push(e5("v2/PupilDiameterRight", |d| d.right.pupil_mm * 0.1));
    v.push(e5("v2/PupilDiameter", |d| {
        (d.left.pupil_mm + d.right.pupil_mm) * 0.05
    }));
    v.push(e5("v2/EyeOpenLeft", |d| d.left.openness));
    v.push(e5("v2/EyeOpenRight", |d| d.right.openness));
    v.push(e5("v2/EyeOpen", |d| {
        (d.left.openness + d.right.openness) / 2.0
    }));
    v.push(e5("v2/EyeClosedLeft", |d| 1.0 - d.left.openness));
    v.push(e5("v2/EyeClosedRight", |d| 1.0 - d.right.openness));
    v.push(e5("v2/EyeClosed", |d| {
        1.0 - (d.left.openness + d.right.openness) / 2.0
    }));
    v.push(e5("v2/EyeWide", max2(EyeWideLeft, EyeWideRight)));
    v.push(e5("v2/EyeLidLeft", |d| {
        d.left.openness * 0.75 + d.s(EyeWideLeft) * 0.25
    }));
    v.push(e5("v2/EyeLidRight", |d| {
        d.right.openness * 0.75 + d.s(EyeWideRight) * 0.25
    }));
    v.push(e5("v2/EyeLid", |d| {
        (d.left.openness + d.right.openness) / 2.0 * 0.75
            + (d.s(EyeWideRight) + d.s(EyeWideLeft)) / 2.0 * 0.25
    }));
    v.push(e5("v2/EyeSquint", max2(EyeSquintLeft, EyeSquintRight)));
    v.push(e5("v2/EyesSquint", max2(EyeSquintLeft, EyeSquintRight)));
    v.push(e5("v2/BrowUp", |d| {
        (simple(d, "BrowUpRight") + simple(d, "BrowUpLeft")) * 0.5
    }));
    v.push(e5("v2/BrowDown", |d| {
        (simple(d, "BrowDownRight") + simple(d, "BrowDownLeft")) * 0.5
    }));
    v.push(e5(
        "v2/BrowInnerUp",
        avg2(BrowInnerUpLeft, BrowInnerUpRight),
    ));
    v.push(e5(
        "v2/BrowOuterUp",
        avg2(BrowOuterUpLeft, BrowOuterUpRight),
    ));
    v.push(e5("v2/BrowExpressionRight", |d| {
        (d.s(BrowInnerUpRight) * 0.5 + d.s(BrowOuterUpRight) * 0.5).min(1.0)
            - simple(d, "BrowDownRight")
    }));
    v.push(e5("v2/BrowExpressionLeft", |d| {
        (d.s(BrowInnerUpLeft) * 0.5 + d.s(BrowOuterUpLeft) * 0.5).min(1.0)
            - simple(d, "BrowDownLeft")
    }));
    v.push(e5("v2/BrowExpression", |d| {
        (((d.s(BrowInnerUpRight) + d.s(BrowOuterUpRight)) * 0.5).min(1.0)
            - simple(d, "BrowDownRight")
            + ((d.s(BrowInnerUpLeft) + d.s(BrowOuterUpLeft)) * 0.5).min(1.0)
            - simple(d, "BrowDownLeft"))
            * 0.5
    }));
    v.push(e5("v2/JawX", diff(JawRight, JawLeft)));
    v.push(e5("v2/JawZ", diff(JawForward, JawBackward)));
    v.push(e5(
        "v2/CheekSquint",
        avg2(CheekSquintLeft, CheekSquintRight),
    ));
    v.push(e5(
        "v2/CheekPuffSuckLeft",
        diff(CheekPuffLeft, CheekSuckLeft),
    ));
    v.push(e5(
        "v2/CheekPuffSuckRight",
        diff(CheekPuffRight, CheekSuckRight),
    ));
    v.push(e5("v2/CheekPuffSuck", |d| {
        (d.s(CheekPuffRight) + d.s(CheekPuffLeft)) / 2.0
            - (d.s(CheekSuckRight) + d.s(CheekSuckLeft)) / 2.0
    }));
    v.push(e5("v2/CheekSuck", avg2(CheekSuckLeft, CheekSuckRight)));
    v.push(e5("v2/MouthUpperX", diff(MouthUpperRight, MouthUpperLeft)));
    v.push(e5("v2/MouthLowerX", diff(MouthLowerRight, MouthLowerLeft)));
    v.push(e5("v2/MouthX", |d| {
        (d.s(MouthUpperRight) + d.s(MouthLowerRight)) / 2.0
            - (d.s(MouthUpperLeft) + d.s(MouthLowerLeft)) / 2.0
    }));
    let avg4 = |a: Ue, b: Ue, c: Ue, e: Ue| {
        move |d: &UnifiedData| (d.s(a) + d.s(b) + d.s(c) + d.s(e)) / 4.0
    };
    v.push(e5(
        "v2/LipSuckUpper",
        avg2(LipSuckUpperRight, LipSuckUpperLeft),
    ));
    v.push(e5(
        "v2/LipSuckLower",
        avg2(LipSuckLowerRight, LipSuckLowerLeft),
    ));
    v.push(e5(
        "v2/LipSuck",
        avg4(
            LipSuckUpperRight,
            LipSuckUpperLeft,
            LipSuckLowerRight,
            LipSuckLowerLeft,
        ),
    ));
    v.push(e5(
        "v2/LipFunnelUpper",
        avg2(LipFunnelUpperRight, LipFunnelUpperLeft),
    ));
    v.push(e5(
        "v2/LipFunnelLower",
        avg2(LipFunnelLowerRight, LipFunnelLowerLeft),
    ));
    v.push(e5(
        "v2/LipFunnel",
        avg4(
            LipFunnelUpperRight,
            LipFunnelUpperLeft,
            LipFunnelLowerRight,
            LipFunnelLowerLeft,
        ),
    ));
    v.push(e5(
        "v2/LipPuckerUpper",
        avg2(LipPuckerUpperRight, LipPuckerUpperLeft),
    ));
    v.push(e5(
        "v2/LipPuckerLower",
        avg2(LipPuckerLowerRight, LipPuckerLowerLeft),
    ));
    v.push(e5(
        "v2/LipPuckerRight",
        avg2(LipPuckerUpperRight, LipPuckerLowerRight),
    ));
    v.push(e5(
        "v2/LipPuckerLeft",
        avg2(LipPuckerUpperLeft, LipPuckerLowerLeft),
    ));
    v.push(e5(
        "v2/LipPucker",
        avg4(
            LipPuckerUpperRight,
            LipPuckerUpperLeft,
            LipPuckerLowerRight,
            LipPuckerLowerLeft,
        ),
    ));
    v.push(e5("v2/LipSuckFunnelUpper", |d| {
        (d.s(LipSuckUpperRight) + d.s(LipSuckUpperLeft)) / 2.0
            - (d.s(LipFunnelUpperRight) + d.s(LipFunnelUpperLeft)) / 2.0
    }));
    v.push(e5("v2/LipSuckFunnelLower", |d| {
        (d.s(LipSuckLowerRight) + d.s(LipSuckLowerLeft)) / 2.0
            - (d.s(LipFunnelLowerRight) + d.s(LipFunnelLowerLeft)) / 2.0
    }));
    v.push(e5(
        "v2/LipSuckFunnelLowerLeft",
        diff(LipSuckLowerLeft, LipFunnelLowerLeft),
    ));
    v.push(e5(
        "v2/LipSuckFunnelLowerRight",
        diff(LipSuckLowerRight, LipFunnelLowerRight),
    ));
    v.push(e5(
        "v2/LipSuckFunnelUpperLeft",
        diff(LipSuckUpperLeft, LipFunnelUpperLeft),
    ));
    v.push(e5(
        "v2/LipSuckFunnelUpperRight",
        diff(LipSuckUpperRight, LipFunnelUpperRight),
    ));
    v.push(e5("v2/MouthUpperUp", |d| {
        d.s(MouthUpperUpRight) * 0.5 + d.s(MouthUpperUpLeft) * 0.5
    }));
    v.push(e5("v2/MouthLowerDown", |d| {
        d.s(MouthLowerDownRight) * 0.5 + d.s(MouthLowerDownLeft) * 0.5
    }));
    v.push(e5("v2/MouthOpen", |d| {
        d.s(MouthUpperUpRight) * 0.25
            + d.s(MouthUpperUpLeft) * 0.25
            + d.s(MouthLowerDownRight) * 0.25
            + d.s(MouthLowerDownLeft) * 0.25
    }));
    v.push(e5(
        "v2/MouthStretch",
        avg2(MouthStretchRight, MouthStretchLeft),
    ));
    v.push(e5(
        "v2/MouthTightener",
        avg2(MouthTightenerRight, MouthTightenerLeft),
    ));
    v.push(e5("v2/MouthPress", avg2(MouthPressRight, MouthPressLeft)));
    v.push(e5(
        "v2/MouthDimple",
        avg2(MouthDimpleRight, MouthDimpleLeft),
    ));
    v.push(e5("v2/NoseSneer", avg2(NoseSneerRight, NoseSneerLeft)));
    v.push(e5("v2/MouthTightenerStretch", |d| {
        (d.s(MouthTightenerRight) + d.s(MouthTightenerLeft)) / 2.0
            - (d.s(MouthStretchRight) + d.s(MouthStretchLeft)) / 2.0
    }));
    v.push(e5(
        "v2/MouthTightenerStretchLeft",
        diff(MouthTightenerLeft, MouthStretchLeft),
    ));
    v.push(e5(
        "v2/MouthTightenerStretchRight",
        diff(MouthTightenerRight, MouthStretchRight),
    ));
    v.push(e5(
        "v2/MouthCornerYLeft",
        diff(MouthCornerSlantLeft, MouthFrownLeft),
    ));
    v.push(e5(
        "v2/MouthCornerYRight",
        diff(MouthCornerSlantRight, MouthFrownRight),
    ));
    v.push(e5("v2/MouthCornerY", |d| {
        (d.s(MouthCornerSlantLeft) - d.s(MouthFrownLeft) + d.s(MouthCornerSlantRight)
            - d.s(MouthFrownRight))
            * 0.5
    }));
    v.push(e5("v2/SmileFrownRight", |d| {
        simple(d, "MouthSmileRight") - d.s(MouthFrownRight)
    }));
    v.push(e5("v2/SmileFrownLeft", |d| {
        simple(d, "MouthSmileLeft") - d.s(MouthFrownLeft)
    }));
    v.push(e5("v2/SmileFrown", |d| {
        simple(d, "MouthSmileRight") * 0.5 + simple(d, "MouthSmileLeft") * 0.5
            - d.s(MouthFrownRight) * 0.5
            - d.s(MouthFrownLeft) * 0.5
    }));
    v.push(e5("v2/SmileSadRight", |d| {
        simple(d, "MouthSmileRight") - simple(d, "MouthSadRight")
    }));
    v.push(e5("v2/SmileSadLeft", |d| {
        simple(d, "MouthSmileLeft") - simple(d, "MouthSadLeft")
    }));
    v.push(e5("v2/SmileSad", |d| {
        (simple(d, "MouthSmileLeft") + simple(d, "MouthSmileRight")) / 2.0
            - (simple(d, "MouthSadLeft") + simple(d, "MouthSadRight")) / 2.0
    }));
    v.push(e5("v2/TongueX", diff(TongueRight, TongueLeft)));
    v.push(e5("v2/TongueY", diff(TongueUp, TongueDown)));
    v.push(e5("v2/TongueArchY", diff(TongueCurlUp, TongueBendDown)));
    v.push(e5("v2/TongueShape", diff(TongueFlat, TongueSquish)));
    v.push(b("EyeTrackingActive", |d| d.eye_active));
    v.push(b("ExpressionTrackingActive", |d| d.expression_active));
    v.push(b("LipTrackingActive", |d| d.expression_active));

    // ---- v1: legacy SRanipal lip shapes and merged shapes (`LipShapeMerger`) ----
    for (shape, name) in SR_ALL {
        v.push(e(name, 0.0, move |d| sr(d, shape)));
    }
    for (name, m) in SR_MERGED {
        v.push(e(*name, 0.0, move |d| merged(d, m)));
    }

    // ---- v1: legacy eye parameters (`EyeTrackingParams`) ----
    e_xy(&mut v, "Eyes", |d| d.param_gaze[2]);
    e_xy(&mut v, "LeftEye", |d| d.param_gaze[0]);
    e_xy(&mut v, "RightEye", |d| d.param_gaze[1]);
    v.push(e5("LeftEyeWiden", |d| d.s(EyeWideLeft)));
    v.push(e5("RightEyeWiden", |d| d.s(EyeWideRight)));
    v.push(e5("EyeWiden", avg2(EyeWideLeft, EyeWideRight)));
    v.push(e5("LeftEyeSqueeze", |d| d.s(EyeSquintLeft)));
    v.push(e5("RightEyeSqueeze", |d| d.s(EyeSquintRight)));
    v.push(e5("EyesSqueeze", avg2(EyeSquintLeft, EyeSquintRight)));
    v.push(e5("EyesDilation", |d| d.combined.pupil_mm));
    v.push(e5("EyesPupilDiameter", |d| {
        (d.left.pupil_mm + d.right.pupil_mm) * 0.5
    }));
    v.push(e5("LeftEyeLid", |d| d.left.openness));
    v.push(e5("RightEyeLid", |d| d.right.openness));
    v.push(e5("CombinedEyeLid", |d| {
        (d.left.openness + d.right.openness) / 2.0
    }));
    let lid_exp_l = |d: &UnifiedData| d.s(EyeWideLeft) * 0.2 + d.left.openness * 0.8;
    let lid_exp_r = |d: &UnifiedData| d.s(EyeWideRight) * 0.2 + d.right.openness * 0.8;
    let no_bin = |name: &str, val: ValFn| ParamDef::E {
        name: name.into(),
        val,
        threshold: 0.5,
        binary: false,
    };
    v.push(no_bin("LeftEyeLidExpanded", Box::new(lid_exp_l)));
    v.push(no_bin("RightEyeLidExpanded", Box::new(lid_exp_r)));
    v.push(no_bin(
        "EyeLidExpanded",
        Box::new(|d| {
            (d.s(EyeWideLeft) + d.s(EyeWideRight)) * 0.1
                + (d.left.openness + d.right.openness) * 0.4
        }),
    ));
    let lid_sq_l = move |d: &UnifiedData| lid_exp_l(d) - squeeze(d, true);
    let lid_sq_r = move |d: &UnifiedData| lid_exp_r(d) - squeeze(d, false);
    let lid_sq = |d: &UnifiedData| {
        ((d.s(EyeWideLeft) + d.s(EyeWideRight)) * 0.2 + (d.left.openness + d.right.openness) * 0.8
            - squeeze(d, true)
            - squeeze(d, false))
            * 0.5
    };
    v.push(no_bin("LeftEyeLidExpandedSqueeze", Box::new(lid_sq_l)));
    v.push(no_bin("RightEyeLidExpandedSqueeze", Box::new(lid_sq_r)));
    v.push(no_bin("EyeLidExpandedSqueeze", Box::new(lid_sq)));
    let binary = |name: &str, val: ValFn| ParamDef::Binary {
        name: name.into(),
        val,
    };
    v.push(binary(
        "LeftEyeLidExpanded",
        Box::new(move |d| {
            if lid_exp_l(d) > 0.8 {
                d.s(EyeWideLeft)
            } else {
                d.left.openness
            }
        }),
    ));
    v.push(binary(
        "RightEyeLidExpanded",
        Box::new(move |d| {
            if lid_exp_r(d) > 0.8 {
                d.s(EyeWideRight)
            } else {
                d.right.openness
            }
        }),
    ));
    v.push(binary(
        "CombinedEyeLidExpanded",
        Box::new(|d| {
            let wide = (d.s(EyeWideLeft) + d.s(EyeWideRight)) / 2.0;
            if wide > 0.0 {
                wide
            } else {
                d.combined.openness
            }
        }),
    ));
    v.push(binary(
        "LeftEyeLidExpandedSqueeze",
        Box::new(move |d| {
            let lid = lid_sq_l(d);
            if lid > 0.8 {
                d.s(EyeWideLeft)
            } else if lid >= 0.0 {
                d.left.openness
            } else {
                squeeze(d, true)
            }
        }),
    ));
    v.push(binary(
        "RightEyeLidExpandedSqueeze",
        Box::new(move |d| {
            let lid = lid_sq_r(d);
            if lid > 0.8 {
                d.s(EyeWideRight)
            } else if lid >= 0.0 {
                d.right.openness
            } else {
                squeeze(d, false)
            }
        }),
    ));
    v.push(binary(
        "CombinedEyeLidExpandedSqueeze",
        Box::new(move |d| {
            let lid = lid_sq(d);
            if lid > 0.8 {
                (d.s(EyeWideRight) + d.s(EyeWideLeft)) * 0.5
            } else if lid >= 0.0 {
                d.combined.openness
            } else {
                (squeeze(d, true) + squeeze(d, false)) * 0.5
            }
        }),
    ));
    v.push(b("LeftEyeWidenToggle", move |d| lid_exp_l(d) > 0.8));
    v.push(b("RightEyeWidenToggle", move |d| lid_exp_r(d) > 0.8));
    v.push(b("EyesWidenToggle", move |d| {
        (lid_exp_r(d) + lid_exp_l(d)) / 2.0 > 0.8
    }));
    v.push(b("LeftEyeSqueezeToggle", move |d| lid_sq_l(d) < 0.0));
    v.push(b("RightEyeSqueezeToggle", move |d| lid_sq_r(d) < 0.0));
    v.push(b("EyesSqueezeToggle", move |d| {
        (lid_sq_r(d) + lid_sq_l(d)) / 2.0 < 0.0
    }));
    v.push(e5("BrowsInnerUp", max2(BrowInnerUpLeft, BrowInnerUpRight)));
    v.push(e5("BrowInnerUpLeft", |d| d.s(BrowInnerUpLeft)));
    v.push(e5("BrowInnerUpRight", |d| d.s(BrowInnerUpRight)));
    v.push(e5("BrowsOuterUp", max2(BrowOuterUpLeft, BrowOuterUpRight)));
    v.push(e5("BrowOuterUpLeft", |d| d.s(BrowOuterUpLeft)));
    v.push(e5("BrowOuterUpRight", |d| d.s(BrowOuterUpRight)));
    let brow_down_l = |d: &UnifiedData| (d.s(BrowPinchLeft) + d.s(BrowLowererLeft)) / 2.0;
    let brow_down_r = |d: &UnifiedData| (d.s(BrowPinchRight) + d.s(BrowLowererRight)) / 2.0;
    v.push(e5("BrowsDown", move |d| brow_down_l(d).max(brow_down_r(d))));
    v.push(e5("BrowDownLeft", brow_down_l));
    v.push(e5("BrowDownRight", brow_down_r));
    v.push(e5("MouthRaiserLower", |d| d.s(MouthRaiserLower)));
    v.push(e5("MouthRaiserUpper", |d| d.s(MouthRaiserUpper)));
    for (combined, left, right, l, r) in [
        (
            "EyesSquint",
            "EyeSquintLeft",
            "EyeSquintRight",
            EyeSquintLeft,
            EyeSquintRight,
        ),
        (
            "CheeksSquint",
            "CheekSquintLeft",
            "CheekSquintRight",
            CheekSquintLeft,
            CheekSquintRight,
        ),
        (
            "MouthDimple",
            "MouthDimpleLeft",
            "MouthDimpleRight",
            MouthDimpleLeft,
            MouthDimpleRight,
        ),
        (
            "MouthPress",
            "MouthPressLeft",
            "MouthPressRight",
            MouthPressLeft,
            MouthPressRight,
        ),
        (
            "MouthStretch",
            "MouthStretchLeft",
            "MouthStretchRight",
            MouthStretchLeft,
            MouthStretchRight,
        ),
        (
            "MouthTightener",
            "MouthTightenerLeft",
            "MouthTightenerRight",
            MouthTightenerLeft,
            MouthTightenerRight,
        ),
        (
            "NoseSneer",
            "NoseSneerLeft",
            "NoseSneerRight",
            NoseSneerLeft,
            NoseSneerRight,
        ),
    ] {
        v.push(e5(combined, avg2(l, r)));
        v.push(e5(left, move |d| d.s(l)));
        v.push(e5(right, move |d| d.s(r)));
    }

    // ---- Head (`UnifiedHeadParameters`) ----
    for (i, name) in ["Yaw", "Pitch", "Roll", "PosX", "PosY", "PosZ"]
        .into_iter()
        .enumerate()
    {
        v.push(e5(&format!("v2/Head/{name}"), move |d| d.head[i]));
    }
    v
}

// ---------------------------------------------------------------------------------------------
// Matching against the avatar
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamType {
    Float,
    Bool,
    Int,
    Other,
}

impl ParamType {
    /// OSCQuery `TYPE` tag.
    pub fn from_osc_tag(tag: &str) -> Self {
        match tag {
            "f" => ParamType::Float,
            "T" | "F" => ParamType::Bool,
            "i" => ParamType::Int,
            _ => ParamType::Other,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AvatarParam {
    /// Full OSC address, e.g. `/avatar/parameters/FT/v2/JawOpen`.
    pub address: String,
    pub ty: ParamType,
}

fn ends_with_v_digits(s: &str) -> bool {
    let t = s.trim_end_matches(|c: char| c.is_ascii_digit());
    t.len() < s.len() && t.ends_with('v')
}

/// `BaseParam` regex `(?<!(v\d+))(/NAME)$|^(NAME)$`: any prefix, except that a legacy name
/// must not bind to a versioned (`v2/…`) parameter.
fn matches_name(address: &str, name: &str) -> bool {
    if address == name {
        return true;
    }
    address
        .strip_suffix(name)
        .and_then(|rest| rest.strip_suffix('/'))
        .is_some_and(|before| !ends_with_v_digits(before))
}

/// `BinaryBaseParameter` regex `(?<!(v\d+))/NAME\d+$|^NAME\d+$`: the bit's index (1, 2, 4, …).
/// Names may end in digits themselves (`TongueLongStep1`), so the split is searched within the
/// trailing digit run.
fn binary_index(address: &str, name: &str) -> Option<u32> {
    let digits_start = address.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    (digits_start..address.len())
        .find(|&k| matches_name(&address[..k], name))
        .and_then(|k| address[k..].parse().ok())
}

/// `GetBinarySteps`: shift for a power-of-two index.
fn binary_shift(index: u32) -> Option<u32> {
    (index > 0 && index.is_power_of_two()).then(|| index.trailing_zeros())
}

#[derive(Clone, Debug)]
struct BinaryBinding {
    def: usize,
    bits: Vec<(String, u32)>,
    max: u32,
    negative: Option<String>,
}

/// One OSC value VRCFT would send.
#[derive(Clone, Debug, PartialEq)]
pub enum OscOut {
    Float(f32),
    Bool(bool),
    Floats4([f32; 4]),
    Blob(Vec<u8>),
}

/// The worn avatar's parameters bound to [`param_defs`].
#[derive(Clone, Debug, Default)]
pub struct Binding {
    pub generation: u64,
    /// VRChat native face tracking avatar: only the `/tracking/face/v1` blob is sent.
    pub full_face_tracking: bool,
    floats: Vec<(usize, String)>,
    bools: Vec<(usize, String)>,
    binaries: Vec<BinaryBinding>,
    /// `/tracking/eye/LeftRightPitchYaw`: the avatar has no VRCFT eye-look parameters.
    pub native_gaze: bool,
    /// `/tracking/eye/EyesClosedAmount`: the avatar has no VRCFT eyelid parameters.
    pub native_lid: bool,
}

impl Binding {
    pub fn compile(params: &[AvatarParam], full_face_tracking: bool, generation: u64) -> Self {
        let defs = param_defs();
        let mut out = Binding {
            generation,
            full_face_tracking,
            ..Binding::default()
        };
        // VRChat built-in `/tracking/eye/*` stays on unless the avatar drives its eyes itself.
        let eye_names = eye_param_names(defs);
        let avatar_has = |pred: &dyn Fn(&str) -> bool| {
            params.iter().any(|p| {
                // `OscQueryNode.Name`: the last path segment.
                let leaf = p.address.rsplit('/').next().unwrap_or(&p.address);
                // Binary bits (`…EyeLidLeft4`) count too: VRCFT lists them among the names.
                let bare = p.address.trim_end_matches(|c: char| c.is_ascii_digit());
                pred(leaf)
                    && eye_names
                        .iter()
                        .any(|n| p.address.ends_with(n.as_str()) || bare.ends_with(n.as_str()))
            })
        };
        out.native_gaze = !full_face_tracking
            && !avatar_has(&|n: &str| n.contains("Eye") && (n.contains('X') || n.contains('Y')));
        out.native_lid = !full_face_tracking
            && !avatar_has(&|n: &str| {
                n.contains("Eye") && (n.contains("Open") || n.contains("Lid"))
            });
        if full_face_tracking {
            return out;
        }

        let mut used: HashSet<(String, bool)> = HashSet::new();
        let mut take = |ty: ParamType, name: &str| -> Option<String> {
            let p = params
                .iter()
                .find(|p| p.ty == ty && matches_name(&p.address, name))?;
            let key = (p.address.clone(), ty == ParamType::Bool);
            used.insert(key).then(|| p.address.clone())
        };
        for (i, def) in defs.iter().enumerate() {
            match def {
                ParamDef::E { name, binary, .. } => {
                    if let Some(a) = take(ParamType::Bool, name) {
                        out.bools.push((i, a));
                    }
                    if let Some(a) = take(ParamType::Float, name) {
                        out.floats.push((i, a));
                    }
                    if *binary && let Some(bb) = compile_binary(params, i, name, &mut take) {
                        out.binaries.push(bb);
                    }
                }
                ParamDef::Bool { name, .. } => {
                    if let Some(a) = take(ParamType::Bool, name) {
                        out.bools.push((i, a));
                    }
                }
                ParamDef::Binary { name, .. } => {
                    if let Some(bb) = compile_binary(params, i, name, &mut take) {
                        out.binaries.push(bb);
                    }
                }
            }
        }
        out
    }

    /// Canonical names of the parameters bound on this avatar (for the log).
    pub fn bound_names(&self) -> Vec<&'static str> {
        let defs = param_defs();
        let mut names: Vec<&'static str> = self
            .floats
            .iter()
            .chain(self.bools.iter())
            .map(|(i, _)| defs[*i].name())
            .chain(self.binaries.iter().map(|b| defs[b.def].name()))
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    pub fn bound_count(&self) -> usize {
        self.floats.len()
            + self.bools.len()
            + self
                .binaries
                .iter()
                .map(|b| b.bits.len() + usize::from(b.negative.is_some()))
                .sum::<usize>()
    }

    /// Emit everything VRCFT would send for this frame without allocating parameter address strings.
    pub fn evaluate_each(&self, d: &UnifiedData, mut emit: impl FnMut(&str, OscOut)) {
        let defs = param_defs();
        if self.full_face_tracking {
            emit(
                "/tracking/face/v1",
                OscOut::Blob(d.native_face_blob().to_vec()),
            );
            return;
        }
        for (i, addr) in &self.floats {
            if let ParamDef::E { val, .. } = &defs[*i] {
                emit(addr.as_str(), OscOut::Float(finite(val(d))));
            }
        }
        for (i, addr) in &self.bools {
            let v = match &defs[*i] {
                ParamDef::E { val, threshold, .. } => val(d) < *threshold,
                ParamDef::Bool { val, .. } => val(d),
                ParamDef::Binary { .. } => continue,
            };
            emit(addr.as_str(), OscOut::Bool(v));
        }
        for bb in &self.binaries {
            let v = match &defs[bb.def] {
                ParamDef::E { val, .. } | ParamDef::Binary { val, .. } => finite(val(d)),
                ParamDef::Bool { .. } => continue,
            };
            if let Some(neg) = &bb.negative {
                emit(neg.as_str(), OscOut::Bool(v < 0.0));
            }
            for (addr, shift) in &bb.bits {
                emit(
                    addr.as_str(),
                    OscOut::Bool(binary_bit(v, bb.negative.is_some(), bb.max, *shift)),
                );
            }
        }
        native_eye_each(d, self.native_gaze, self.native_lid, emit);
    }

    /// Everything VRCFT would send for this frame.
    pub fn evaluate(&self, d: &UnifiedData) -> Vec<(String, OscOut)> {
        let mut out = Vec::with_capacity(self.floats.len() + self.bools.len() + 8);
        self.evaluate_each(d, |addr, val| out.push((addr.to_owned(), val)));
        out
    }
}

fn finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// `BinaryBaseParameter.ProcessBinary`.
pub fn binary_bit(value: f32, has_negative: bool, max: u32, shift: u32) -> bool {
    if !has_negative && value < 0.0 {
        return false;
    }
    let v = value.abs();
    if v > 0.99999 {
        return true;
    }
    let big = (v * max as f32) as u32;
    (big >> shift) & 1 == 1
}

fn compile_binary(
    params: &[AvatarParam],
    def: usize,
    name: &str,
    take: &mut impl FnMut(ParamType, &str) -> Option<String>,
) -> Option<BinaryBinding> {
    let negative = take(ParamType::Bool, &format!("{name}Negative"));
    let mut seen = HashSet::new();
    let mut bits = Vec::new();
    for p in params.iter().filter(|p| p.ty == ParamType::Bool) {
        let Some(index) = binary_index(&p.address, name) else {
            continue;
        };
        let Some(shift) = binary_shift(index) else {
            continue;
        };
        if seen.insert(index)
            && let Some(addr) = take(ParamType::Bool, &format!("{name}{index}"))
        {
            bits.push((addr, shift));
        }
    }
    if bits.is_empty() && negative.is_none() {
        return None;
    }
    Some(BinaryBinding {
        def,
        max: 1u32 << bits.len().min(31),
        bits,
        negative,
    })
}

/// Names of all v2 and legacy eye parameters (`VRCNativeParameters.IsEyeParameter`).
fn eye_param_names(defs: &[ParamDef]) -> Vec<String> {
    let mut v = Vec::new();
    for d in defs {
        let n = d.name();
        let versioned_or_eye = n.starts_with("v2/") || n.contains("Eye");
        if versioned_or_eye {
            v.push(n.to_string());
            v.push(format!("{n}Negative"));
        }
    }
    v
}

/// VRChat's native `/tracking/eye/*` (`VRCNativeParameters`) emitted via callback without allocating.
pub fn native_eye_each(
    d: &UnifiedData,
    gaze: bool,
    lid: bool,
    mut emit: impl FnMut(&str, OscOut),
) {
    if !d.eye_active {
        return;
    }
    if gaze {
        emit(
            "/tracking/eye/LeftRightPitchYaw",
            OscOut::Floats4([
                d.left.pitch_deg(),
                d.left.yaw_deg(),
                d.right.pitch_deg(),
                d.right.yaw_deg(),
            ]),
        );
    }
    if lid {
        emit(
            "/tracking/eye/EyesClosedAmount",
            OscOut::Float(1.0 - d.combined.openness),
        );
    }
}

/// VRChat's native `/tracking/eye/*` (`VRCNativeParameters`).
pub fn native_eye(d: &UnifiedData, gaze: bool, lid: bool) -> Vec<(String, OscOut)> {
    let mut out = Vec::with_capacity(usize::from(gaze) + usize::from(lid));
    native_eye_each(d, gaze, lid, |addr, val| out.push((addr.to_owned(), val)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn avatar(params: &[(&str, ParamType)]) -> Vec<AvatarParam> {
        params
            .iter()
            .map(|(a, t)| AvatarParam {
                address: format!("/avatar/parameters/{a}"),
                ty: *t,
            })
            .collect()
    }

    fn sent(b: &Binding, d: &UnifiedData, addr: &str) -> Option<OscOut> {
        b.evaluate(d)
            .into_iter()
            .find(|(a, _)| a == &format!("/avatar/parameters/{addr}") || a == addr)
            .map(|(_, v)| v)
    }

    #[test]
    fn names_match_any_prefix_but_legacy_names_skip_versioned_parameters() {
        assert!(matches_name(
            "/avatar/parameters/FT/v2/JawOpen",
            "v2/JawOpen"
        ));
        assert!(matches_name("/avatar/parameters/v2/JawOpen", "v2/JawOpen"));
        assert!(matches_name("/avatar/parameters/JawOpen", "JawOpen"));
        assert!(!matches_name("/avatar/parameters/FT/v2/JawOpen", "JawOpen"));
        assert!(!matches_name(
            "/avatar/parameters/v2/MyJawOpen",
            "v2/JawOpen"
        ));
        assert_eq!(
            binary_index("/avatar/parameters/FT/v2/JawOpen4", "v2/JawOpen"),
            Some(4)
        );
        assert_eq!(
            binary_index("/avatar/parameters/FT/v2/JawOpen", "v2/JawOpen"),
            None
        );
        assert_eq!(
            binary_index("/avatar/parameters/TongueLongStep12", "TongueLongStep1"),
            Some(2)
        );
        assert_eq!(binary_shift(1), Some(0));
        assert_eq!(binary_shift(8), Some(3));
        assert_eq!(binary_shift(3), None);
    }

    #[test]
    fn binary_parameters_encode_like_vrcft() {
        let a = avatar(&[
            ("FT/v2/JawX1", ParamType::Bool),
            ("FT/v2/JawX2", ParamType::Bool),
            ("FT/v2/JawX4", ParamType::Bool),
            ("FT/v2/JawXNegative", ParamType::Bool),
        ]);
        let b = Binding::compile(&a, false, 1);
        let mut d = UnifiedData::default();
        d.shapes[Ue::JawLeft as usize] = 0.5; // JawX = -0.5 → 0.5 * 8 = 4 → bit 4, negative
        assert_eq!(sent(&b, &d, "FT/v2/JawXNegative"), Some(OscOut::Bool(true)));
        assert_eq!(sent(&b, &d, "FT/v2/JawX4"), Some(OscOut::Bool(true)));
        assert_eq!(sent(&b, &d, "FT/v2/JawX2"), Some(OscOut::Bool(false)));
        assert_eq!(sent(&b, &d, "FT/v2/JawX1"), Some(OscOut::Bool(false)));
        assert!(binary_bit(1.0, false, 8, 0));
        assert!(!binary_bit(-0.5, false, 8, 2));
    }

    #[test]
    fn pucker_hands_over_to_funnel_continuously() {
        let funnel_at = |pucker: f32, press: f32| {
            let mut face = FaceTrackingSnapshot {
                active: true,
                weights: vec![0.0; 52],
                ..FaceTrackingSnapshot::default()
            };
            face.weights[pico::MOUTH_PUCKER] = pucker;
            face.weights[pico::MOUTH_PRESS_L] = press;
            face.weights[pico::MOUTH_PRESS_R] = press;
            let d = PicoMapper::default().update(&face, &EyeTrackingSnapshot::default());
            (d.s(Ue::LipFunnelUpperLeft), d.s(Ue::LipPuckerUpperLeft))
        };
        // A full pucker with relaxed lips is an "o": all funnel, no double-driven pucker.
        let (funnel, pucker) = funnel_at(0.9, 0.0);
        assert!((funnel - 0.8).abs() < 1e-6 && pucker.abs() < 1e-6);
        // Pressed lips keep it a pucker.
        let (funnel, pucker) = funnel_at(0.9, 0.5);
        assert!(funnel.abs() < 1e-6 && (pucker - 0.8).abs() < 1e-6);
        // No jump across the old 0.3 switch.
        let (below, _) = funnel_at(0.399, 0.0);
        let (above, _) = funnel_at(0.401, 0.0);
        assert!((above - below).abs() < 0.01);
    }

    #[test]
    fn pico_tongue_reaches_v2_and_legacy_tongue_parameters() {
        let mut face = FaceTrackingSnapshot {
            active: true,
            weights: vec![0.0; 52],
            ..FaceTrackingSnapshot::default()
        };
        face.weights[pico::TONGUE_OUT] = 0.8;
        face.weights[pico::JAW_OPEN] = 1.0;
        let d = PicoMapper::default().update(&face, &EyeTrackingSnapshot::default());
        assert!((d.s(Ue::TongueOut) - 0.6).abs() < 1e-6);

        let a = avatar(&[
            ("FT/v2/TongueOut", ParamType::Float),
            ("TongueSteps", ParamType::Float),
            ("TongueLongStep1", ParamType::Float),
            ("TongueLongStep2", ParamType::Float),
        ]);
        let b = Binding::compile(&a, false, 1);
        let f = |addr| match sent(&b, &d, addr) {
            Some(OscOut::Float(v)) => v,
            other => panic!("{addr}: {other:?}"),
        };
        assert!((f("FT/v2/TongueOut") - 0.6).abs() < 1e-6);
        assert!((f("TongueLongStep1") - 1.0).abs() < 1e-6);
        assert!((f("TongueLongStep2") - 0.2).abs() < 1e-5);
        // -1 fully in, 0 on the edge, 1 fully out.
        assert!((f("TongueSteps") - 0.2).abs() < 1e-5);
    }

    #[test]
    fn native_eye_only_without_avatar_eye_parameters() {
        let none = Binding::compile(&avatar(&[("FT/v2/JawOpen", ParamType::Float)]), false, 1);
        assert!(none.native_gaze && none.native_lid);
        let gaze = Binding::compile(&avatar(&[("FT/v2/EyeLeftX", ParamType::Float)]), false, 1);
        assert!(!gaze.native_gaze && gaze.native_lid);
        let lid = Binding::compile(&avatar(&[("LeftEyeLid", ParamType::Float)]), false, 1);
        assert!(lid.native_gaze && !lid.native_lid);
        // Eyelids driven only through binary bits (no `Negative`) still count.
        let bits = Binding::compile(
            &avatar(&[
                ("FT/v2/EyeLidLeft1", ParamType::Bool),
                ("FT/v2/EyeLidLeft2", ParamType::Bool),
            ]),
            false,
            1,
        );
        assert!(!bits.native_lid);
    }

    #[test]
    fn native_face_tracking_avatars_get_only_the_blob() {
        let b = Binding::compile(&avatar(&[("FT/v2/JawOpen", ParamType::Float)]), true, 1);
        let mut d = UnifiedData::default();
        d.shapes[Ue::JawOpen as usize] = 1.0;
        let out = b.evaluate(&d);
        assert_eq!(out.len(), 1);
        let (addr, OscOut::Blob(blob)) = &out[0] else {
            panic!("{out:?}")
        };
        assert_eq!(addr, "/tracking/face/v1");
        assert_eq!(blob.len(), NATIVE_FACE_BLOB_LEN);
        assert_eq!(blob[14 + Ue::JawOpen as usize], 255);
    }

    #[test]
    fn audio_lipsync_alone_does_not_emit_eye_tracking() {
        let mut face = FaceTrackingSnapshot {
            active: true,
            weights: vec![0.0; 52],
            ..Default::default()
        };
        face.weights[pico::JAW_OPEN] = 0.6; // JawOpen only, no gaze or blink.
        let mut mapper = PicoMapper::default();
        let data = mapper.update(&face, &EyeTrackingSnapshot::default());
        assert!(data.expression_active);
        assert!(!data.eye_active);
        assert!(native_eye(&data, true, true).is_empty());
        face.weights[0] = 0.6; // Now a real eye blendshape is present.
        let data = mapper.update(&face, &EyeTrackingSnapshot::default());
        assert!(data.eye_active);
        assert_eq!(native_eye(&data, true, true).len(), 2);
    }

    #[test]
    fn eye_tracker_gaze_is_tangent_space() {
        let yaw = 20f32.to_radians();
        let dir = [yaw.sin(), 0.0, -yaw.cos()];
        let eye = EyeTrackingSnapshot {
            active: true,
            left_gaze_dir: dir,
            right_gaze_dir: dir,
            left_openness: 1.0,
            right_openness: 1.0,
            ..EyeTrackingSnapshot::default()
        };
        let d = PicoMapper::default().update(&FaceTrackingSnapshot::default(), &eye);
        assert!((d.left.yaw_deg() - 20.0).abs() < 1e-3);
        assert!(d.left.pitch_deg().abs() < 1e-3);
        assert!(d.eye_active);
    }

    #[test]
    fn synced_eyes_share_the_mean_gaze_and_params_use_the_range() {
        let dir = |deg: f32| {
            let r = deg.to_radians();
            [r.sin(), 0.0, -r.cos()]
        };
        let eye = EyeTrackingSnapshot {
            active: true,
            left_gaze_dir: dir(10.0),
            right_gaze_dir: dir(20.0),
            ..EyeTrackingSnapshot::default()
        };
        let face = FaceTrackingSnapshot::default();
        let mut m = PicoMapper::default();
        let d = m.update(&face, &eye);
        assert_eq!(d.left.gaze, d.right.gaze);
        assert!((d.left.yaw_deg() - 15.0).abs() < 0.2);
        // 15° of the default 30° range.
        assert!((d.param_gaze[0][0] - 0.5).abs() < 0.01);

        m.set_eye_options(EyeOptions {
            param_range_deg: None,
            sync_eyes: false,
        });
        let d = m.update(&face, &eye);
        assert!((d.left.yaw_deg() - 10.0).abs() < 1e-3);
        assert!((d.right.yaw_deg() - 20.0).abs() < 1e-3);
        assert_eq!(d.param_gaze[0], d.left.gaze);
    }

    #[test]
    fn every_unified_expression_has_a_v2_parameter() {
        let defs = param_defs();
        for name in UE_NAMES {
            let want = format!("v2/{name}");
            assert!(defs.iter().any(|d| d.name() == want), "{want}");
        }
        assert!(defs.iter().any(|d| d.name() == "TongueSteps"));
        assert!(defs.iter().any(|d| d.name() == "EyesDilation"));
    }

    #[test]
    fn evaluate_each_matches_evaluate() {
        let params = avatar(&[
            ("FT/v2/JawOpen", ParamType::Float),
            ("FT/v2/EyeLidLeft", ParamType::Float),
            ("FT/v2/MouthSmileLeft1", ParamType::Bool),
            ("FT/v2/MouthSmileLeft2", ParamType::Bool),
            ("EyeTrackingActive", ParamType::Bool),
        ]);
        let b = Binding::compile(&params, false, 1);
        let eye = EyeTrackingSnapshot {
            active: true,
            left_openness: 0.7,
            right_openness: 0.8,
            ..EyeTrackingSnapshot::default()
        };
        let mut face = FaceTrackingSnapshot::default();
        face.active = true;
        face.weights[7] = 0.42;
        face.weights[19] = 0.65;
        let mut m = PicoMapper::default();
        let d = m.update(&face, &eye);
        let expected = b.evaluate(&d);
        let mut actual = Vec::new();
        b.evaluate_each(&d, |addr, val| actual.push((addr.to_owned(), val)));
        assert_eq!(actual, expected);
    }
}
