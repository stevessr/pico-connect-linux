//! VR Streaming engine (SteamVR / OpenXR mode) + real-time 6DoF, Face & Eye Tracking hub.
//!
//! Supports BOTH:
//! - Live SteamVR game frames captured via our ALVR-style Vulkan layer (`vr-frames.shm`)
//! - Procedural 6DoF-reactive 3D stereo test scene (automatic fallback when SteamVR isn't presenting)
//! - PICO Face Tracking (`FacialSimulationDataEvent`) + Eye Tracking (`EyeTrackingDataEvent`)
//!   with built-in VRChat OSC (`127.0.0.1:9000`) forwarder!

mod hub;
#[path = "../shm_encoder/mod.rs"]
mod shm_encoder;
mod streamer;
mod types;

pub use hub::{
    DP_STATUS_IDLE, DP_STATUS_NO_LEASE, DP_STATUS_NO_VR_MODE, DP_STATUS_SCANOUT, VrTrackingHub,
};
pub use streamer::spawn_vr_stereo_streamer;
pub use types::{
    BODY_JOINT_COUNT, BODY_TRACKER_JOINTS, BodyJointSnapshot, BodyTrackingSnapshot,
    ControllerSnapshot, FovSnapshot, HAND_JOINT_COUNT, HandJointPose, HandSnapshot,
    MotionTrackerSnapshot, PoseAdjustment, PoseSnapshot, SpaceCalibration, TrackingOriginLevel,
    VrFrameSource, VrTrackingState,
};

// Re-export internal items expected by `crate::vr::session::shm_encoder` via `super::`.
use streamer::{
    EncodedStereoGate, EyePacket, FramePoseMeta, StereoWire, package_shm_eye_parts,
    package_shm_eye_slice,
};
use types::now_ms;

#[cfg(test)]
mod tests;
