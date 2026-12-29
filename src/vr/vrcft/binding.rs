use super::*;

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

pub(super) fn ends_with_v_digits(s: &str) -> bool {
    let t = s.trim_end_matches(|c: char| c.is_ascii_digit());
    t.len() < s.len() && t.ends_with('v')
}

/// `BaseParam` regex `(?<!(v\d+))(/NAME)$|^(NAME)$`: any prefix, except that a legacy name
/// must not bind to a versioned (`v2/…`) parameter.
pub(super) fn matches_name(address: &str, name: &str) -> bool {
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
pub(super) fn binary_index(address: &str, name: &str) -> Option<u32> {
    let digits_start = address.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    (digits_start..address.len())
        .find(|&k| matches_name(&address[..k], name))
        .and_then(|k| address[k..].parse().ok())
}

/// `GetBinarySteps`: shift for a power-of-two index.
pub(super) fn binary_shift(index: u32) -> Option<u32> {
    (index > 0 && index.is_power_of_two()).then(|| index.trailing_zeros())
}

#[derive(Clone, Debug)]
pub(super) struct BinaryBinding {
    pub(super) def: usize,
    pub(super) bits: Vec<(String, u32)>,
    pub(super) max: u32,
    pub(super) negative: Option<String>,
}

/// One OSC value VRCFT would send.
#[derive(Clone, Debug, PartialEq)]
pub enum OscOut {
    Float(f32),
    Bool(bool),
    Floats4([f32; 4]),
    Blob([u8; NATIVE_FACE_BLOB_LEN]),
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

    /// Total dense parameter slot count emitted by [`Self::evaluate_each_indexed`],
    /// including native eye slots when enabled.
    pub fn slot_count(&self) -> usize {
        if self.full_face_tracking {
            1
        } else {
            self.bound_count() + usize::from(self.native_gaze) + usize::from(self.native_lid)
        }
    }

    /// Emit everything VRCFT would send for this frame with a stable dense slot index per
    /// parameter so callers can diff against a flat `Vec<Option<OscOut>>` without hashing.
    pub fn evaluate_each_indexed(
        &self,
        d: &UnifiedData,
        mut emit: impl FnMut(usize, &str, OscOut),
    ) {
        let defs = param_defs();
        if self.full_face_tracking {
            emit(0, "/tracking/face/v1", OscOut::Blob(d.native_face_blob()));
            return;
        }
        let mut slot = 0usize;
        for (i, addr) in &self.floats {
            let s = slot;
            slot += 1;
            if let ParamDef::E { val, .. } = &defs[*i] {
                emit(s, addr.as_str(), OscOut::Float(finite(val(d))));
            }
        }
        for (i, addr) in &self.bools {
            let s = slot;
            slot += 1;
            let v = match &defs[*i] {
                ParamDef::E { val, threshold, .. } => val(d) < *threshold,
                ParamDef::Bool { val, .. } => val(d),
                ParamDef::Binary { .. } => continue,
            };
            emit(s, addr.as_str(), OscOut::Bool(v));
        }
        for bb in &self.binaries {
            let v = match &defs[bb.def] {
                ParamDef::E { val, .. } | ParamDef::Binary { val, .. } => finite(val(d)),
                ParamDef::Bool { .. } => {
                    slot += usize::from(bb.negative.is_some()) + bb.bits.len();
                    continue;
                }
            };
            if let Some(neg) = &bb.negative {
                let s = slot;
                slot += 1;
                emit(s, neg.as_str(), OscOut::Bool(v < 0.0));
            }
            for (addr, shift) in &bb.bits {
                let s = slot;
                slot += 1;
                emit(
                    s,
                    addr.as_str(),
                    OscOut::Bool(binary_bit(v, bb.negative.is_some(), bb.max, *shift)),
                );
            }
        }
        Self::native_eye_each_indexed(d, self.native_gaze, self.native_lid, slot, emit);
    }

    /// VRChat's native `/tracking/eye/*` (`VRCNativeParameters`) emitted with stable slot indices
    /// starting at `base_slot`.
    pub fn native_eye_each_indexed(
        d: &UnifiedData,
        gaze: bool,
        lid: bool,
        base_slot: usize,
        mut emit: impl FnMut(usize, &str, OscOut),
    ) {
        if !d.eye_active {
            return;
        }
        let mut slot = base_slot;
        if gaze {
            emit(
                slot,
                "/tracking/eye/LeftRightPitchYaw",
                OscOut::Floats4([
                    d.left.pitch_deg(),
                    d.left.yaw_deg(),
                    d.right.pitch_deg(),
                    d.right.yaw_deg(),
                ]),
            );
            slot += 1;
        }
        if lid {
            emit(
                slot,
                "/tracking/eye/EyesClosedAmount",
                OscOut::Float(1.0 - d.combined.openness),
            );
        }
    }

    /// Emit everything VRCFT would send for this frame without allocating parameter address strings.
    pub fn evaluate_each(&self, d: &UnifiedData, mut emit: impl FnMut(&str, OscOut)) {
        self.evaluate_each_indexed(d, |_, addr, val| emit(addr, val));
    }

    /// Everything VRCFT would send for this frame.
    pub fn evaluate(&self, d: &UnifiedData) -> Vec<(String, OscOut)> {
        let mut out = Vec::with_capacity(self.floats.len() + self.bools.len() + 8);
        self.evaluate_each(d, |addr, val| out.push((addr.to_owned(), val)));
        out
    }
}

pub(super) fn finite(v: f32) -> f32 {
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

pub(super) fn compile_binary(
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
pub(super) fn eye_param_names(defs: &[ParamDef]) -> Vec<String> {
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
    Binding::native_eye_each_indexed(d, gaze, lid, 0, |_, addr, val| emit(addr, val));
}

/// VRChat's native `/tracking/eye/*` (`VRCNativeParameters`).
pub fn native_eye(d: &UnifiedData, gaze: bool, lid: bool) -> Vec<(String, OscOut)> {
    let mut out = Vec::with_capacity(usize::from(gaze) + usize::from(lid));
    native_eye_each(d, gaze, lid, |addr, val| out.push((addr.to_owned(), val)));
    out
}

