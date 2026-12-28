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

use super::vrcft;
use crate::proto::ps_rpc::{EyeTrackingDataEvent, FacialSimulationDataEvent};

#[inline]
fn sanitize_f32(v: f32, min: f32, max: f32) -> f32 {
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

#[derive(Debug, Clone, Serialize)]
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

#[derive(Debug, Clone, Default)]
pub struct OscQueryDiscoveryState {
    pub vrchat_osc_target: Option<SocketAddr>,
    /// The worn avatar's parameters bound to VRCFT's parameter set (`None` until OSCQuery
    /// answered for the current avatar).
    pub avatar_params: Option<Arc<vrcft::Binding>>,
}

pub type SharedOscQueryDiscovery = Arc<RwLock<OscQueryDiscoveryState>>;

/// VRChat OSCQuery `/avatar` node: its parameters and whether the avatar uses VRChat native face
/// tracking (`avatarfullfacetracking`), like VRCFT's `OscQueryAvatarInfo`.
pub fn parse_oscquery_avatar(json: &serde_json::Value) -> (Vec<vrcft::AvatarParam>, bool) {
    let contents = json.get("CONTENTS");
    let full_face_tracking = contents
        .and_then(|c| c.get("avatarfullfacetracking"))
        .and_then(|n| n.get("VALUE"))
        .and_then(|v| v.get(0))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // `/avatar` holds `parameters`; a `/avatar/parameters` reply is the parameters node itself.
    let params_node = contents.and_then(|c| c.get("parameters")).unwrap_or(json);
    let params = parse_oscquery_avatar_params(params_node)
        .into_iter()
        .map(|(address, ty)| vrcft::AvatarParam {
            address,
            ty: vrcft::ParamType::from_osc_tag(&ty),
        })
        .collect();
    (params, full_face_tracking)
}

/// Recursively collect `(FULL_PATH, TYPE)` from a VRChat OSCQuery `/avatar/parameters` JSON tree.
pub fn parse_oscquery_avatar_params(json: &serde_json::Value) -> Vec<(String, String)> {
    // Like VRCFT's `OscQueryAvatarInfo`: nodes with `CONTENTS` are folders, every other node
    // with a `TYPE` is a parameter.
    fn walk(node: &serde_json::Value, out: &mut Vec<(String, String)>) {
        if let Some(contents) = node.get("CONTENTS").and_then(|v| v.as_object()) {
            for child in contents.values() {
                walk(child, out);
            }
        } else if let (Some(path), Some(ty)) = (
            node.get("FULL_PATH").and_then(|v| v.as_str()),
            node.get("TYPE").and_then(|v| v.as_str()),
        ) && !ty.is_empty()
        {
            out.push((path.to_string(), ty.to_string()));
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
    mapper: vrcft::PicoMapper,
    last_avatar_gen: u64,
    /// Last value sent per address: VRCFT only sends changes.
    last_sent: HashMap<String, vrcft::OscOut>,
    last_full_refresh: Instant,
    /// Reusable scratch buffer for encoding one OSC message before appending to a bundle.
    msg_buf: BytesMut,
    /// Reusable pool of UDP bundle buffers (cleared and refilled each frame).
    bundles: Vec<BytesMut>,
}

impl OscFaceForwarder {
    pub fn new(target: SocketAddr, enabled: bool, discovery: SharedOscQueryDiscovery) -> Self {
        let sock = match std::net::UdpSocket::bind("0.0.0.0:0") {
            Ok(s) => s
                .set_nonblocking(true)
                .ok()
                .and_then(|()| UdpSocket::from_std(s).ok()),
            Err(e) => {
                warn!("{}", crate::tr_fmt!("VRCFT OSC send socket bind failed: {e}", "绑定 VRCFT OSC 发送套接字失败：{e}"));
                None
            }
        };
        Self {
            sock,
            target,
            vrcft_udp_target: "127.0.0.1:29763".parse().unwrap(),
            mode: VrcftOutputMode::VrcftStandalone,
            enabled,
            discovery,
            mapper: vrcft::PicoMapper::default(),
            last_avatar_gen: 0,
            last_sent: HashMap::new(),
            last_full_refresh: Instant::now() - Duration::from_secs(10),
            msg_buf: BytesMut::with_capacity(256),
            bundles: Vec::with_capacity(4),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn set_target(&mut self, target: SocketAddr) {
        self.target = target;
    }

    pub fn set_eye_options(&mut self, options: vrcft::EyeOptions) {
        self.mapper.set_eye_options(options);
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

            let data = self.mapper.update(face, eye);
            let now = Instant::now();
            // Re-send everything now and then, so a restarted VRChat or a missed packet recovers.
            let mut force = now.duration_since(self.last_full_refresh) >= Duration::from_secs(2);
            let mut used_bundles = 0usize;
            if let Some(binding) = &avatar_map
                && binding.generation != self.last_avatar_gen
            {
                self.last_avatar_gen = binding.generation;
                self.last_sent.clear();
                force = true;
            }
            if force {
                self.last_full_refresh = now;
            }
            let last_sent = &mut self.last_sent;
            let msg_buf = &mut self.msg_buf;
            let bundles = &mut self.bundles;
            let mut emit = |addr: &str, value: vrcft::OscOut| {
                let existing = last_sent.get_mut(addr);
                if !force && existing.as_ref().is_some_and(|prev| **prev == value) {
                    return;
                }
                msg_buf.clear();
                match &value {
                    vrcft::OscOut::Float(v) => encode_osc_message_f32_into(msg_buf, addr, *v),
                    vrcft::OscOut::Bool(v) => encode_osc_message_bool_into(msg_buf, addr, *v),
                    vrcft::OscOut::Floats4(v) => encode_osc_message_f32x4_into(msg_buf, addr, *v),
                    vrcft::OscOut::Blob(v) => encode_osc_message_blob_into(msg_buf, addr, v),
                }
                if used_bundles == 0 {
                    if bundles.is_empty() {
                        bundles.push(new_osc_bundle());
                    } else {
                        reset_osc_bundle(&mut bundles[0]);
                    }
                    used_bundles = 1;
                } else {
                    let cur = &bundles[used_bundles - 1];
                    if cur.len() + 4 + msg_buf.len() > 1150 && cur.len() > 16 {
                        if used_bundles == bundles.len() {
                            bundles.push(new_osc_bundle());
                        } else {
                            reset_osc_bundle(&mut bundles[used_bundles]);
                        }
                        used_bundles += 1;
                    }
                }
                let cur = &mut bundles[used_bundles - 1];
                cur.put_u32(msg_buf.len() as u32);
                cur.put_slice(msg_buf);
                if let Some(slot) = existing {
                    *slot = value;
                } else {
                    last_sent.insert(addr.to_owned(), value);
                }
            };
            match &avatar_map {
                Some(binding) => binding.evaluate_each(&data, &mut emit),
                // VRChat's OSCQuery has not answered yet: only its built-in eye tracking.
                None => vrcft::native_eye_each(&data, true, true, &mut emit),
            }

            for b in &self.bundles[..used_bundles] {
                if b.len() <= 16 {
                    continue;
                }
                if let Err(e) = sock.send_to(b, effective_target).await {
                    debug!(target = %effective_target, "{}", crate::tr_fmt!("VRCFT OSC UDP send error: {e}", "VRCFT OSC UDP 发送失败：{e}"));
                } else {
                    trace!(target = %effective_target, bytes = b.len(), "{}", crate::i18n::tr("sent VRCFT Unified Expressions OSC bundle", "已发送 VRCFT 统一表情 OSC 数据包"));
                }
            }
        }

        if matches!(
            self.mode,
            VrcftOutputMode::ExternalVrcftUdp | VrcftOutputMode::Dual
        ) && face.active
        {
            let pkt = encode_pico_vrcft_udp_bytes(face);
            let _ = sock.send_to(&pkt, self.vrcft_udp_target).await;
        }
    }
}

/// Encode raw PICO 72-float packet (52 ARKit face + 20 lip blendshapes, little-endian f32)
/// into a stack buffer with zero heap allocation.
pub fn encode_pico_vrcft_udp_bytes(face: &FaceTrackingSnapshot) -> [u8; 72 * 4] {
    let mut out = [0u8; 72 * 4];
    for i in 0..52 {
        out[i * 4..(i + 1) * 4].copy_from_slice(&face.weight(i).to_le_bytes());
    }
    for i in 0..20 {
        let v = sanitize_f32(face.lip_weights.get(i).copied().unwrap_or(0.0), 0.0, 1.0);
        let off = (52 + i) * 4;
        out[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

/// Encode raw PICO 72-float packet (52 ARKit face + 20 lip blendshapes, little-endian f32)
/// compatible with external VRCFaceTracking PICO UDP modules (default `127.0.0.1:29763`).
pub fn encode_pico_vrcft_udp_packet(face: &FaceTrackingSnapshot) -> Vec<u8> {
    encode_pico_vrcft_udp_bytes(face).to_vec()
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

/// The VRChat instance whose OSCQuery server we follow.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VrchatInstance {
    http: SocketAddr,
    /// mDNS instance name (`VRChat-Client-XXXXXX`), or the OSCQuery `NAME` when found by probing.
    name: String,
}

/// What one OSCQuery refresh saw.
struct RefreshOutcome {
    /// `/?HOST_INFO` answered: VRChat is alive.
    alive: bool,
}

/// Fingerprint of an avatar's parameter set, so a periodic refresh only rebinds (and logs) when
/// the avatar actually changed.
fn avatar_fingerprint(params: &[vrcft::AvatarParam], full_face_tracking: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut keys: Vec<(&str, String)> = params
        .iter()
        .map(|p| (p.address.as_str(), format!("{:?}", p.ty)))
        .collect();
    keys.sort();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    keys.hash(&mut h);
    full_face_tracking.hash(&mut h);
    h.finish()
}

async fn refresh_vrchat_oscquery(
    http_addr: SocketAddr,
    discovery: &SharedOscQueryDiscovery,
    gen_counter: &mut u64,
    fingerprint: &mut Option<u64>,
) -> RefreshOutcome {
    // 1. Fetch HOST_INFO for VRChat's exact OSC UDP port
    let Some(hi) = oscquery_http_get_json(http_addr, "/?HOST_INFO").await else {
        return RefreshOutcome { alive: false };
    };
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
        let changed = {
            let mut d = discovery.write().unwrap();
            let changed = d.vrchat_osc_target != Some(target);
            d.vrchat_osc_target = Some(target);
            changed
        };
        if changed {
            info!(vrchat_osc = %target, oscquery = %http_addr, "{}", crate::i18n::tr("discovered VRChat OSC endpoint via OSCQuery", "通过 OSCQuery 发现 VRChat OSC 端点"));
            log_osc_port_conflicts(target.port()).await;
        }
    }

    // 2. The worn avatar, read in parts like VRCFT's `OscQueryAvatarReader` (VRChat sends a
    //    wrong length for `/avatar` when the avatar name has non-ASCII characters).
    let Some(tree) = oscquery_http_get_json(http_addr, "/avatar/parameters").await else {
        debug!(oscquery = %http_addr, "{}", crate::i18n::tr("VRChat OSCQuery has no avatar parameters yet", "VRChat OSCQuery 暂无虚拟形象参数"));
        return RefreshOutcome { alive: true };
    };
    let (params, _) = parse_oscquery_avatar(&tree);
    if params.is_empty() {
        debug!(oscquery = %http_addr, "{}", crate::i18n::tr("VRChat OSCQuery avatar parameter list is empty (avatar loading?)", "VRChat OSCQuery 虚拟形象参数列表为空（可能仍在加载）"));
        return RefreshOutcome { alive: true };
    }
    let full_face_tracking = oscquery_http_get_json(http_addr, "/avatar/avatarfullfacetracking")
        .await
        .and_then(|n| n.get("VALUE")?.get(0)?.as_bool())
        .unwrap_or(false);
    let fp = avatar_fingerprint(&params, full_face_tracking);
    let bound = discovery.read().unwrap().avatar_params.is_some();
    if bound && *fingerprint == Some(fp) {
        return RefreshOutcome { alive: true };
    }
    *fingerprint = Some(fp);
    *gen_counter = gen_counter.wrapping_add(1).max(1);
    let binding = vrcft::Binding::compile(&params, full_face_tracking, *gen_counter);
    debug!(
        oscquery = %http_addr,
        avatar_params = params.len(),
        bound = binding.bound_count(),
        full_face_tracking,
        native_eye_gaze = binding.native_gaze,
        native_eye_lid = binding.native_lid,
        "{}", crate::i18n::tr("VRCFT OSCQuery synced live VRChat avatar parameters", "VRCFT OSCQuery 已同步当前 VRChat 虚拟形象参数")
    );
    debug!(params = %binding.bound_names().join(","), "{}", crate::i18n::tr("VRCFT parameters the avatar takes", "虚拟形象支持的 VRCFT 参数"));
    discovery.write().unwrap().avatar_params = Some(Arc::new(binding));
    RefreshOutcome { alive: true }
}

/// `(pid, comm)` of every process holding a socket whose inode is in `inodes`.
/// When `comm_filter` is set, `/proc/<pid>/comm` is checked before opening `fd/`.
fn socket_owners(
    inodes: &std::collections::HashSet<u64>,
    comm_filter: Option<fn(&str) -> bool>,
) -> Vec<(u32, String, u64)> {
    let mut out = Vec::new();
    if inodes.is_empty() {
        return out;
    }
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return out;
    };
    for p in procs.flatten() {
        let Some(pid) = p.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let path = p.path();
        let mut cached_comm = None;
        if let Some(keep) = comm_filter {
            let Ok(raw) = std::fs::read_to_string(path.join("comm")) else {
                continue;
            };
            let trimmed = raw.trim_end();
            if !keep(trimmed) {
                continue;
            }
            cached_comm = Some(trimmed.to_string());
        }
        let Ok(fds) = std::fs::read_dir(path.join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(link) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let Some(inode) = link
                .to_str()
                .and_then(|l| l.strip_prefix("socket:["))
                .and_then(|l| l.strip_suffix(']'))
                .and_then(|l| l.parse::<u64>().ok())
            else {
                continue;
            };
            if inodes.contains(&inode) {
                let comm = cached_comm.get_or_insert_with(|| {
                    std::fs::read_to_string(path.join("comm"))
                        .map(|c| c.trim_end().to_string())
                        .unwrap_or_default()
                });
                out.push((pid, comm.clone(), inode));
            }
        }
    }
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0 && a.2 == b.2);
    out
}

/// `(local port, inode)` of `/proc/net/{tcp,udp}{,6}` entries, optionally only in `state`
/// (`0A` = TCP LISTEN).
fn proc_net_sockets(kind: &str, state: Option<&str>) -> Vec<(u16, u64)> {
    let mut out = Vec::new();
    for file in [format!("/proc/net/{kind}"), format!("/proc/net/{kind}6")] {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 || state.is_some_and(|st| cols[3] != st) {
                continue;
            }
            let Some(port) = cols[1]
                .rsplit_once(':')
                .and_then(|(_, p)| u16::from_str_radix(p, 16).ok())
            else {
                continue;
            };
            if let Ok(inode) = cols[9].parse::<u64>()
                && inode != 0
            {
                out.push((port, inode));
            }
        }
    }
    out
}

fn is_vrchat_process(comm: &str) -> bool {
    comm.starts_with("VRChat") || comm.starts_with("wine")
}

/// Warn when other programs hold the UDP port VRChat receives OSC on (they would steal or race
/// for the face tracking packets), or the default 9000 when VRChat had to use another port.
async fn log_osc_port_conflicts(vrchat_port: u16) {
    let owners = tokio::task::spawn_blocking(move || {
        let socks = proc_net_sockets("udp", None);
        let mut by_port = Vec::new();
        for port in [vrchat_port, 9000] {
            let inodes = socks
                .iter()
                .filter(|(p, _)| *p == port)
                .map(|(_, i)| *i)
                .collect();
            by_port.push((port, socket_owners(&inodes, None)));
        }
        by_port
    })
    .await
    .unwrap_or_default();
    for (port, procs) in owners {
        let others: Vec<String> = procs
            .iter()
            .filter(|(_, comm, _)| !is_vrchat_process(comm))
            .map(|(pid, comm, _)| format!("{comm}({pid})"))
            .collect();
        if port == vrchat_port && !others.is_empty() {
            warn!(port, holders = %others.join(","), "{}", crate::i18n::tr("OSC port conflict: other programs also bound VRChat's OSC receive port", "OSC 端口冲突：其他程序也绑定了 VRChat 的 OSC 接收端口"));
        } else if port == 9000 && vrchat_port != 9000 {
            warn!(
                vrchat_port,
                holders = %others.join(","),
                "{}", crate::i18n::tr("VRChat is not receiving OSC on 9000 (port taken?); sending to the port its OSCQuery reports", "VRChat 未在 9000 端口接收 OSC（端口可能被占用），改用 OSCQuery 报告的端口")
            );
        }
    }
}

/// Find VRChat's OSCQuery server without mDNS: probe the TCP ports the VRChat / Wine processes
/// listen on and keep the one whose `HOST_INFO` names a VRChat client.
async fn probe_local_vrchat_oscquery() -> Option<VrchatInstance> {
    let ports = tokio::task::spawn_blocking(|| {
        let listening = proc_net_sockets("tcp", Some("0A"));
        let inodes = listening.iter().map(|(_, i)| *i).collect();
        let owners = socket_owners(&inodes, Some(is_vrchat_process));
        let mut ports: Vec<u16> = listening
            .iter()
            .filter(|(_, inode)| {
                owners
                    .iter()
                    .any(|(_, comm, i)| i == inode && is_vrchat_process(comm))
            })
            .map(|(p, _)| *p)
            .collect();
        ports.sort_unstable();
        ports.dedup();
        ports.truncate(64);
        ports
    })
    .await
    .unwrap_or_default();
    for port in ports {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        if let Some(hi) = oscquery_http_get_json(addr, "/?HOST_INFO").await
            && let Some(name) = hi.get("NAME").and_then(|n| n.as_str())
            && name.starts_with("VRChat-Client")
        {
            return Some(VrchatInstance {
                http: addr,
                name: name.to_string(),
            });
        }
    }
    None
}

/// Switch to `inst` if it is a different VRChat instance than the one followed: the old avatar
/// binding and OSC target belong to the previous instance and are dropped.
fn follow_vrchat(
    slot: &RwLock<Option<VrchatInstance>>,
    discovery: &SharedOscQueryDiscovery,
    inst: VrchatInstance,
    via: &str,
) {
    let mut cur = slot.write().unwrap();
    if cur.as_ref().map(|c| c.http) == Some(inst.http) {
        return;
    }
    info!(instance = %inst.name, oscquery = %inst.http, via, "{}", crate::i18n::tr("following VRChat OSCQuery instance", "正在跟踪 VRChat OSCQuery 实例"));
    *cur = Some(inst);
    let mut d = discovery.write().unwrap();
    d.vrchat_osc_target = None;
    d.avatar_params = None;
}

/// Spawn bidirectional OSCQuery HTTP + mDNS (`_oscjson._tcp.local.`) service:
/// - Server: advertises `PICO-Connect-VRCFT` with `/avatar/change` so VRChat notifies us on avatar switch.
/// - Client: browses `_oscjson._tcp.local.` for `VRChat-Client-*` and syncs VRChat's live OSC port
///   and `/avatar/parameters` tree (Float + Binary Bool + Status Bool + Native Eye rules).
pub fn spawn_vrcft_oscquery_service(
    mut stop_rx: watch::Receiver<bool>,
    discovery: SharedOscQueryDiscovery,
    manual_refresh: Arc<Notify>,
) {
    tokio::spawn(async move {
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) => {
                warn!("{}", crate::tr_fmt!("VRCFT OSCQuery HTTP server bind failed (127.0.0.1:0): {e}", "绑定 VRCFT OSCQuery HTTP 服务失败（127.0.0.1:0）：{e}"));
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
                warn!("{}", crate::tr_fmt!("VRCFT OSC receive socket bind failed (127.0.0.1:0): {e}", "绑定 VRCFT OSC 接收套接字失败（127.0.0.1:0）：{e}"));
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
                                    debug!("{}", crate::i18n::tr("received VRChat /avatar/change OSC notification -> refreshing OSCQuery", "收到 VRChat /avatar/change OSC 通知，正在刷新 OSCQuery"));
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
        let mdns_guard = match ServiceDaemon::new() {
            Ok(d) => Some(d),
            Err(e) => {
                warn!(
                    "{}", crate::tr_fmt!("mDNS unavailable (UDP 5353 taken?): {e}; finding VRChat by probing its local ports only", "mDNS 不可用（UDP 5353 可能被占用）：{e}；仅通过探测本地端口查找 VRChat")
                );
                None
            }
        };
        let vrchat: Arc<RwLock<Option<VrchatInstance>>> = Arc::new(RwLock::new(None));

        if let Some(mdns) = &mdns_guard {
            let host = format!("pico-vrcft-{http_port}.local.");
            if let Ok(info) = ServiceInfo::new(
                "_oscjson._tcp.local.",
                "PICO-Connect-VRCFT",
                &host,
                "127.0.0.1",
                http_port,
                None,
            ) && let Err(e) = mdns.register(info)
            {
                warn!("{}", crate::tr_fmt!("mDNS register of the VRCFT OSCQuery service failed: {e}", "通过 mDNS 注册 VRCFT OSCQuery 服务失败：{e}"));
            }

            match mdns.browse("_oscjson._tcp.local.") {
                Err(e) => warn!("{}", crate::tr_fmt!("mDNS browse for VRChat OSCQuery failed: {e}", "通过 mDNS 查找 VRChat OSCQuery 失败：{e}")),
                Ok(browse_rx) => {
                    let mut browse_stop = stop_rx.clone();
                    let vrchat_slot = Arc::clone(&vrchat);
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
                                                    let inst = VrchatInstance {
                                                        http: SocketAddr::new(ip, port),
                                                        name: fullname.to_string(),
                                                    };
                                                    follow_vrchat(&vrchat_slot, &disc_browse, inst, "mDNS");
                                                    notify_mdns.notify_one();
                                                }
                                            }
                                        }
                                        Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                                            // Only the instance we follow: a restarted VRChat's old
                                            // instance often says goodbye after the new one appeared.
                                            let mut slot = vrchat_slot.write().unwrap();
                                            if slot.as_ref().is_some_and(|v| v.name == fullname) {
                                                info!(instance = %fullname, "{}", crate::i18n::tr("VRChat OSCQuery service went away", "VRChat OSCQuery 服务已离线"));
                                                *slot = None;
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
        }

        // Background task: follow VRChat's OSCQuery server. Refresh on discovery, `/avatar/change`
        // and the GUI's manual refresh, and poll every 5 s: VRChat does not always send
        // `/avatar/change` to us, and right after it starts its avatar tree is not there yet.
        {
            let mut query_stop = stop_rx.clone();
            let vrchat_slot = Arc::clone(&vrchat);
            let disc_q = Arc::clone(&discovery);
            let notify_q = Arc::clone(&avatar_changed_notify);
            tokio::spawn(async move {
                let mut gen_counter: u64 = 0;
                let mut fingerprint: Option<u64> = None;
                let mut dead_polls = 0u32;
                let mut tick = tokio::time::interval(Duration::from_secs(5));
                loop {
                    let manual = tokio::select! {
                        res = query_stop.changed() => {
                            if res.is_err() || *query_stop.borrow() {
                                break;
                            }
                            continue;
                        }
                        _ = notify_q.notified() => {
                            // Brief settle so VRChat finishes populating its new avatar OSCQuery tree
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            false
                        }
                        _ = manual_refresh.notified() => {
                            debug!("{}", crate::i18n::tr("VRCFT OSCQuery refresh requested", "收到 VRCFT OSCQuery 刷新请求"));
                            fingerprint = None;
                            true
                        }
                        _ = tick.tick() => false,
                    };
                    let current = vrchat_slot.read().unwrap().clone();
                    // Without an instance (or on a manual refresh), look for VRChat ourselves.
                    if (current.is_none() || manual)
                        && let Some(found) = probe_local_vrchat_oscquery().await
                        && current.as_ref().map(|c| c.http) != Some(found.http)
                    {
                        follow_vrchat(&vrchat_slot, &disc_q, found, "local port probe");
                    }
                    let Some(inst) = vrchat_slot.read().unwrap().clone() else {
                        if manual {
                            warn!(
                                "{}", crate::i18n::tr("VRCFT refresh: VRChat OSCQuery not found (VRChat not running, or OSC disabled in VRChat?)", "刷新 VRCFT 时未找到 VRChat OSCQuery（请检查 VRChat 是否运行并已启用 OSC）")
                            );
                        }
                        continue;
                    };
                    if current.as_ref() != Some(&inst) {
                        fingerprint = None;
                        dead_polls = 0;
                    }
                    let outcome = refresh_vrchat_oscquery(
                        inst.http,
                        &disc_q,
                        &mut gen_counter,
                        &mut fingerprint,
                    )
                    .await;
                    if outcome.alive {
                        dead_polls = 0;
                        continue;
                    }
                    dead_polls += 1;
                    if dead_polls >= 3 {
                        warn!(instance = %inst.name, oscquery = %inst.http, "{}", crate::i18n::tr("VRChat OSCQuery stopped answering; forgetting it", "VRChat OSCQuery 已停止响应，正在清除该实例"));
                        let mut slot = vrchat_slot.write().unwrap();
                        if slot.as_ref() == Some(&inst) {
                            *slot = None;
                            let mut d = disc_q.write().unwrap();
                            d.vrchat_osc_target = None;
                            d.avatar_params = None;
                        }
                        dead_polls = 0;
                    }
                }
            });
        }

        info!(
            http_port,
            osc_port = osc_rx_port,
            "{}", crate::i18n::tr("built-in VRCFT v5 OSCQuery HTTP/mDNS service active (server + VRChat client discovery)", "内置 VRCFT v5 OSCQuery HTTP/mDNS 服务已启动（服务端 + VRChat 客户端发现）")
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
        debug!("{}", crate::i18n::tr("OSCQuery HTTP/mDNS service stopped", "OSCQuery HTTP/mDNS 服务已停止"));
    });
}

fn reset_osc_bundle(bundle: &mut BytesMut) {
    bundle.clear();
    bundle.put_slice(b"#bundle\0");
    bundle.put_u64(1); // immediate OSC timetag
}

fn new_osc_bundle() -> BytesMut {
    let mut bundle = BytesMut::with_capacity(1200);
    reset_osc_bundle(&mut bundle);
    bundle
}

fn put_osc_str(buf: &mut BytesMut, s: &str) {
    buf.put_slice(s.as_bytes());
    buf.put_u8(0);
    while !buf.len().is_multiple_of(4) {
        buf.put_u8(0);
    }
}

fn encode_osc_message_f32_into(buf: &mut BytesMut, address: &str, value: f32) {
    put_osc_str(buf, address);
    put_osc_str(buf, ",f");
    buf.put_f32(value);
}

fn encode_osc_message_bool_into(buf: &mut BytesMut, address: &str, value: bool) {
    put_osc_str(buf, address);
    put_osc_str(buf, if value { ",T" } else { ",F" });
}

fn encode_osc_message_blob_into(buf: &mut BytesMut, address: &str, data: &[u8]) {
    put_osc_str(buf, address);
    put_osc_str(buf, ",b");
    buf.put_u32(data.len() as u32);
    buf.put_slice(data);
    while !buf.len().is_multiple_of(4) {
        buf.put_u8(0);
    }
}

fn encode_osc_message_f32x4_into(buf: &mut BytesMut, address: &str, values: [f32; 4]) {
    put_osc_str(buf, address);
    put_osc_str(buf, ",ffff");
    for v in values {
        buf.put_f32(v);
    }
}

pub fn encode_osc_message_f32(address: &str, value: f32) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + 16);
    encode_osc_message_f32_into(&mut buf, address, value);
    buf
}

pub fn encode_osc_message_bool(address: &str, value: bool) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + 12);
    encode_osc_message_bool_into(&mut buf, address, value);
    buf
}

pub fn encode_osc_message_blob(address: &str, data: &[u8]) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + data.len() + 16);
    encode_osc_message_blob_into(&mut buf, address, data);
    buf
}

pub fn encode_osc_message_f32x4(address: &str, values: [f32; 4]) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + 32);
    encode_osc_message_f32x4_into(&mut buf, address, values);
    buf
}

#[cfg(test)]
mod tests {

    #[test]
    fn pupil_millimetres_map_onto_the_range_seen() {
        let mut r = PupilRange::default();
        // One sample: no range yet.
        r.observe(3.5);
        assert_eq!(r.normalize(3.5), Some(0.5));
        r.observe(4.5);
        assert!((r.normalize(4.0).unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(r.normalize(4.5), Some(1.0));
        assert_eq!(r.normalize(3.5), Some(0.0));
        // Closed / lost eyes report 0 mm: ignored, the caller keeps the last value.
        r.observe(0.0);
        assert_eq!(r.normalize(0.0), None);
        assert!((r.normalize(4.0).unwrap() - 0.5).abs() < 1e-6);
    }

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
    fn vrcft_udp_bytes_match_vec_packet() {
        let mut face = FaceTrackingSnapshot::default();
        face.active = true;
        face.weights[0] = 0.25;
        face.weights[51] = 0.75;
        face.lip_weights = vec![0.5; 20];
        let arr = encode_pico_vrcft_udp_bytes(&face);
        let vec = encode_pico_vrcft_udp_packet(&face);
        assert_eq!(&arr[..], &vec[..]);
        assert_eq!(arr.len(), 72 * 4);
    }
}
