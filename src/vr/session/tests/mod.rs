use tokio::io::AsyncReadExt;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::time::{Duration, Instant};
use bytes::{Bytes, BytesMut};
use tokio::sync::{mpsc, watch};
use super::hub::{PoseArrival, eye_pair_ipd, normalize_ipd, rescale_eye_pair};
use super::streamer::{
    DriverOrder, EncodedStereoGate, EyePacket, FramePoseMeta, StereoWire, ensure_bytes_mut,
    fallback_rate_due, package_shm_eye, package_shm_eye_parts, package_shm_eye_slice,
    read_exact_into_bytes_mut, render_vr_horizon_frame, spawn_vr_stereo_streamer_at,
};
use super::types::now_ms;
use super::*;
use crate::media::dynamic_packet::VideoPacketFormat;
use crate::media::encoder::{VideoEncoderConfig, is_vr_keyframe_au, spawn_rate_controlled_encoder};
use crate::proto::ps_rpc::package_config::PackageType;
use crate::proto::ps_rpc::pico_connect::{DevicePoseAdjustment, DevicePoseAdjustmentEvent};
use crate::proto::ps_rpc::{
    BodyJointLocationsEvent, ControllerButtonEvent, DeviceBatteryVolumesEvent, DevicePose,
    DevicePoseEvent, DeviceTrackingOriginEvent, DeviceType, HandJointLocations,
    HandJointLocationsEvent, IpdChangedEvent, SideType, UpdateBodyTrackerStateEvent,
    UpdateLocalSpaceHeightEvent,
};
use crate::transport::tcp::PeerSender;
use crate::vr::steamvr_bridge::{
    BRIDGE_MAGIC, BRIDGE_VERSION, BridgeBodyTrackerData, BridgeHandData, BridgeTrackingPacket,
    ENCODED_MAGIC, battery_fraction,
};
use crate::proto::ps_rpc::{HandAimState, HandJointLocation, Pose, Quaternion, Vector};

mod bridge_packet;
mod hub_state;
mod stereo_pipeline;
mod tracking_and_calibration;
