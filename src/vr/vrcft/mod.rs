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

mod binding;
mod params;
mod pico_mapper;
#[cfg(test)]
mod tests;

pub use binding::{AvatarParam, Binding, OscOut, ParamType, binary_bit, native_eye, native_eye_each};
pub use params::{ParamDef, param_defs};
pub use pico_mapper::{EyeOptions, PicoMapper};
