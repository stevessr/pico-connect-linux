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

mod osc;
mod oscquery;
mod oscquery_service;
mod types;

pub use osc::{
    OscFaceForwarder, encode_osc_message_blob, encode_osc_message_bool, encode_osc_message_f32,
    encode_osc_message_f32x4, encode_pico_vrcft_udp_bytes, encode_pico_vrcft_udp_packet,
};
pub use oscquery::{
    OscQueryDiscoveryState, SharedOscQueryDiscovery, parse_oscquery_avatar,
    parse_oscquery_avatar_params,
};
pub use oscquery_service::spawn_vrcft_oscquery_service;
pub use types::{
    EyeTrackingSnapshot, FaceTrackingMode, FaceTrackingSnapshot, PICO_BLENDSHAPE_NAMES, PupilRange,
    VrcftOutputMode,
};

#[cfg(test)]
mod tests;
