use super::*;

// Parameter definitions
// ---------------------------------------------------------------------------------------------

pub(super) type ValFn = Box<dyn Fn(&UnifiedData) -> f32 + Send + Sync>;
pub(super) type BoolFn = Box<dyn Fn(&UnifiedData) -> bool + Send + Sync>;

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
    pub(super) fn name(&self) -> &str {
        match self {
            ParamDef::E { name, .. }
            | ParamDef::Bool { name, .. }
            | ParamDef::Binary { name, .. } => name,
        }
    }
}

pub(super) fn e(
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
pub(super) fn e5(name: &str, val: impl Fn(&UnifiedData) -> f32 + Send + Sync + 'static) -> ParamDef {
    e(name, 0.5, val)
}

/// `EParam(name, Vector2 …)`: `nameX` and `nameY`.
pub(super) fn e_xy(
    out: &mut Vec<ParamDef>,
    name: &str,
    val: impl Fn(&UnifiedData) -> [f32; 2] + Send + Sync + Clone + 'static,
) {
    let vx = val.clone();
    out.push(e5(&format!("{name}X"), move |d| vx(d)[0]));
    out.push(e5(&format!("{name}Y"), move |d| val(d)[1]));
}

pub(super) fn b(name: &str, val: impl Fn(&UnifiedData) -> bool + Send + Sync + 'static) -> ParamDef {
    ParamDef::Bool {
        name: name.into(),
        val: Box::new(val),
    }
}

/// `UnifiedSimplifier.ExpressionMap`.
pub(super) fn simple(d: &UnifiedData, name: &str) -> f32 {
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

pub(super) const SIMPLE_NAMES: [&str; 8] = [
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
pub(super) fn sr(d: &UnifiedData, shape: Sr) -> f32 {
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
pub(super) fn merged(d: &UnifiedData, m: &Merge) -> f32 {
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
pub(super) fn squeeze(d: &UnifiedData, left: bool) -> f32 {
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

pub(super) fn build_param_defs() -> Vec<ParamDef> {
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
