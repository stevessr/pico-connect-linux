use std::path::PathBuf;
use std::sync::atomic::AtomicU64;

use crate::vr::session::{HAND_JOINT_COUNT, HandSnapshot};

pub const BRIDGE_MAGIC: u32 = 0x5049_434F; // "PICO"
/// Driver -> GUI DP output status record (`BridgeDpStatusPacket`, same 20 bytes as haptics).
pub const DP_STATUS_MAGIC: u32 = 0x5044_5354; // "PDST"
pub const BRIDGE_VERSION: u32 = 10;
pub const SHM_MAGIC: u32 = 0x5056_4B46; // "PVKF" (PICO Vulkan Frame)
pub const ENCODED_MAGIC: u32 = 0x5045_4E43; // "PENC" (Zero-copy NVENC encoded eye frame)
pub const DMABUF_INIT_MAGIC: u32 = 0x5044_4D49; // "PDMI"
pub const DMABUF_FRAME_MAGIC: u32 = 0x5044_4D46; // "PDMF"
pub const DMABUF_ACK_MAGIC: u32 = 0x5044_4D41; // "PDMA"
pub const DMABUF_PROTOCOL_VERSION: u32 = 1;
pub const DMABUF_SLOTS: usize = 2;
pub const DMABUF_INIT_FLAG_STACKED_NV12: u32 = 1 << 0;
pub const DMABUF_INIT_FLAG_SYNC_FD: u32 = 1 << 1;
pub const DRM_FORMAT_NV12: u32 = u32::from_le_bytes(*b"NV12");

pub const SHM_MAX_W: usize = 16384;
pub const SHM_MAX_H: usize = 8192;
/// 256 MiB stereo RGBA8 frame slot (supports up to 5792x5792 per eye raw, plus GPU blit-downscale
/// inside `driver_pico_linux.so` for even higher 6xxx/8xxx SteamVR supersampled swapchains).
pub const SHM_SLOT_CAPACITY: usize = 256 * 1024 * 1024;
pub const SHM_HEADER_SIZE: usize = 128;
pub const SHM_TOTAL_SIZE: usize = SHM_HEADER_SIZE + SHM_SLOT_CAPACITY;

/// Shared data directory accessible from both NixOS host and SteamVR's bubblewrap container.
pub fn pico_data_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let dir = PathBuf::from(home).join(".local/share/pico-connect-linux");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn bridge_socket_path() -> PathBuf {
    pico_data_dir().join("vr-bridge.sock")
}

pub fn shm_frame_path() -> PathBuf {
    pico_data_dir().join("vr-frames.shm")
}

pub fn encoded_socket_path() -> PathBuf {
    pico_data_dir().join("vr-encoded.sock")
}

pub fn dmabuf_socket_path() -> PathBuf {
    pico_data_dir().join("vr-dmabuf.sock")
}

/// Binary 26-joint OpenXR hand tracking payload sent per hand in `BridgeTrackingPacket` (792 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BridgeHandData {
    pub active: u32,
    pub aim_valid: u32,
    pub aim_pos: [f32; 3],
    pub aim_rot: [f32; 4], // x, y, z, w
    pub pinch_index: f32,
    pub pinch_middle: f32,
    pub pinch_ring: f32,
    pub pinch_little: f32,
    pub grasp_value: f32,
    pub click_strength: f32,
    pub joint_valid_mask: u32,
    pub joint_pos: [[f32; 3]; HAND_JOINT_COUNT],
    pub joint_rot: [[f32; 4]; HAND_JOINT_COUNT], // x, y, z, w
}

impl Default for BridgeHandData {
    fn default() -> Self {
        Self {
            active: 0,
            aim_valid: 0,
            aim_pos: [0.0; 3],
            aim_rot: [0.0, 0.0, 0.0, 1.0],
            pinch_index: 0.0,
            pinch_middle: 0.0,
            pinch_ring: 0.0,
            pinch_little: 0.0,
            grasp_value: 0.0,
            click_strength: 0.0,
            joint_valid_mask: 0,
            joint_pos: [[0.0; 3]; HAND_JOINT_COUNT],
            joint_rot: [[0.0, 0.0, 0.0, 1.0]; HAND_JOINT_COUNT],
        }
    }
}

impl From<&HandSnapshot> for BridgeHandData {
    fn from(h: &HandSnapshot) -> Self {
        let mut out = Self {
            active: u32::from(h.active),
            aim_valid: u32::from(h.aim_valid) | (u32::from(h.menu_pressed) << 1),
            aim_pos: h.aim_pos,
            aim_rot: h.aim_rot,
            pinch_index: h.pinch_index,
            pinch_middle: h.pinch_middle,
            pinch_ring: h.pinch_ring,
            pinch_little: h.pinch_little,
            grasp_value: h.grasp_value,
            click_strength: h.click_strength,
            joint_valid_mask: 0,
            joint_pos: [[0.0; 3]; HAND_JOINT_COUNT],
            joint_rot: [[0.0, 0.0, 0.0, 1.0]; HAND_JOINT_COUNT],
        };
        for (i, j) in h.joints.iter().enumerate() {
            if j.valid {
                out.joint_valid_mask |= 1u32 << i;
                out.joint_pos[i] = j.pos;
                out.joint_rot[i] = j.rot;
            }
        }
        out
    }
}

pub const BODY_TRACKER_COUNT: usize = 8;

/// Binary SteamVR generic tracker payload sent per body tracker in `BridgeTrackingPacket` (64 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BridgeBodyTrackerData {
    pub active: u32,
    pub joint_type: u32,
    pub pos: [f32; 3],
    pub rot: [f32; 4], // x, y, z, w
    pub lin_vel: [f32; 3],
    pub ang_vel: [f32; 3],
    pub pad: u32,
}

impl Default for BridgeBodyTrackerData {
    fn default() -> Self {
        Self {
            active: 0,
            joint_type: 0,
            pos: [0.0; 3],
            rot: [0.0, 0.0, 0.0, 1.0],
            lin_vel: [0.0; 3],
            ang_vel: [0.0; 3],
            pad: 0,
        }
    }
}

/// Binary tracking packet sent from Rust server -> C++ `driver_pico_linux.so` over `vr-bridge.sock` (2536 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct BridgeTrackingPacket {
    pub magic: u32,
    pub version: u32,
    pub timestamp_ns: i64,
    // HMD pose
    pub hmd_active: u32,
    pub hmd_pos: [f32; 3],
    pub hmd_rot: [f32; 4], // x, y, z, w
    pub hmd_lin_vel: [f32; 3],
    pub hmd_ang_vel: [f32; 3],
    // Display & optics
    pub ipd: f32,
    pub refresh_rate: f32,
    pub eye_width: u32,
    pub eye_height: u32,
    // DP-VR Direct Mode (0 = streaming, 1..=3 = DP clarity mode) & eye rotation (0=90CW,1=90CCW,2=0,3=180)
    pub dp_mode: u32,
    pub dp_rotation: u32,
    // Zero-copy in-driver NVENC config (0=SHM fallback, 1=H264, 2=H265, 3=AV1)
    pub enc_codec: u32,
    pub enc_bitrate_kbps: u32,
    pub enc_force_idr_seq: u32,
    /// 0 = ET-AADT + Fixed-AADT Curve 1 (20.6.7+), 1 = Fixed-AADT Curve 1/2 (10.6.6 / PICO 4 Ultra),
    /// 2 = plain uniformly-sampled copy. Formerly `enc_plain_copy` / `enc_pad`.
    pub enc_aadt_mode: u32,
    pub left_gaze: [f32; 2],
    pub right_gaze: [f32; 2],
    pub left_fov: [f32; 4],  // left, right, up, down (tan or rad)
    pub right_fov: [f32; 4], // left, right, up, down
    // Left controller
    pub left_active: u32,
    pub left_pos: [f32; 3],
    pub left_rot: [f32; 4],
    pub left_lin_vel: [f32; 3],
    pub left_ang_vel: [f32; 3],
    pub left_buttons: u32,
    pub left_joy_x: f32,
    pub left_joy_y: f32,
    pub left_trigger: f32,
    pub left_grip: f32,
    // Right controller
    pub right_active: u32,
    pub right_pos: [f32; 3],
    pub right_rot: [f32; 4],
    pub right_lin_vel: [f32; 3],
    pub right_ang_vel: [f32; 3],
    pub right_buttons: u32,
    pub right_joy_x: f32,
    pub right_joy_y: f32,
    pub right_trigger: f32,
    pub right_grip: f32,
    // Left & Right OpenXR 26-joint hand tracking (PICO Space Pro hand tracking passthrough)
    pub left_hand: BridgeHandData,
    pub right_hand: BridgeHandData,
    // Eye-to-Head transforms from HMD `ViewLocationsEvent` (canted optics + Z eye depth)
    pub eye_to_head_valid: u32,
    pub eye_to_head_pad: u32,
    pub left_eye_pos: [f32; 3],
    pub left_eye_rot: [f32; 4], // x, y, z, w
    pub right_eye_pos: [f32; 3],
    pub right_eye_rot: [f32; 4], // x, y, z, w
    // Tracking origin (0=undef, 1=eye, 2=floor, 3=stage) & local space height (m)
    pub tracking_origin: u32,
    pub local_space_height: f32,
    // Normalized battery levels [0.0, 1.0] for HMD and controllers
    pub hmd_battery: f32,
    pub left_battery: f32,
    pub right_battery: f32,
    /// Optional v10 extension. Older drivers ignore the former battery padding.
    pub dp_relink_seq: u32,
    pub left_lin_acc: [f32; 3],
    pub right_lin_acc: [f32; 3],
    /// Combined gaze in head space (-Z forward, +Y up), valid when gaze_valid is 1.
    pub gaze_valid: u32,
    pub gaze_dir: [f32; 3],
    // 8-slot Full-Body Tracking (PICO Motion Tracker)
    pub body_trackers: [BridgeBodyTrackerData; BODY_TRACKER_COUNT],
}

/// Wire header sent from `driver_pico_linux.so` zero-copy NVENC over `vr-encoded.sock` (104 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct EncodedEyePacketHeader {
    pub magic: u32,
    pub eye: u32,         // 0 = left_eye, 1 = right_eye
    pub frame_index: u32, // strictly paired left/right frame index
    pub codec: u32,       // 1 = H264, 2 = H265, 3 = AV1
    pub width: u32,
    pub height: u32,
    pub payload_len: u32,
    pub flags: u32, // bit 0 = IDR
    pub orientation: [f32; 4],
    pub position: [f32; 3],
    pub gaze: [f32; 2],
    pub pad: u32,
    pub pose_ts_ns: i64,
    pub capture_ts_ns: i64,
    pub encode_start_ms: i64,
    pub encode_finish_ms: i64,
}

const _: () = assert!(std::mem::size_of::<BridgeBodyTrackerData>() == 64);
const _: () = assert!(std::mem::size_of::<BridgeTrackingPacket>() == 2536);
const _: () = assert!(std::mem::size_of::<EncodedEyePacketHeader>() == 104);

/// Sent with `SCM_RIGHTS` carrying `DMABUF_SLOTS` (2) DMA-BUF fds over `vr-dmabuf.sock` (56 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DmabufInitPacket {
    pub magic: u32,        // offset 0: DMABUF_INIT_MAGIC
    pub version: u32,      // offset 4: DMABUF_PROTOCOL_VERSION (1)
    pub generation: u32,   // offset 8
    pub slot_count: u32,   // offset 12: DMABUF_SLOTS (2)
    pub width: u32,        // offset 16: total stereo width (eye_w * 2)
    pub height: u32,       // offset 20: eye_h
    pub drm_fourcc: u32,   // offset 24: e.g. AB24 or AR24
    pub pad: u32,          // offset 28: 0
    pub modifier: u64,     // offset 32: DRM_FORMAT_MOD_LINEAR (0)
    pub strides: [u32; 2], // offset 40
    pub sizes: [u32; 2],   // offset 48
}

/// Sent per frame after Vulkan capture fence retires over `vr-dmabuf.sock` (96 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DmabufFramePacket {
    pub magic: u32,          // offset 0: DMABUF_FRAME_MAGIC
    pub generation: u32,     // offset 4
    pub slot: u32,           // offset 8: 0 or 1
    pub frame_index: u32,    // offset 12
    pub width: u32,          // offset 16
    pub height: u32,         // offset 20
    pub pose_flags: u32,     // offset 24: bit 0 = SHM_POSE_VALID
    pub pad: u32,            // offset 28
    pub pose_rot: [f32; 4],  // offset 32
    pub pose_pos: [f32; 3],  // offset 48
    pub pad2: f32,           // offset 60
    pub left_gaze: [f32; 2], // offset 64
    pub right_gaze: [f32; 2],// offset 72
    pub pose_ts_ns: i64,     // offset 80
    pub capture_ts_ns: i64,  // offset 88
}

/// Sent back to `driver_pico_linux.so` when VA VPP finishes reading a DMA-BUF slot (16 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct DmabufAckPacket {
    pub magic: u32,      // offset 0: DMABUF_ACK_MAGIC
    pub generation: u32, // offset 4
    pub slot: u32,       // offset 8
    pub status: u32,     // offset 12: 0 = released OK, 1 = import/encode failed
}

const _: () = assert!(std::mem::size_of::<DmabufInitPacket>() == 56);
const _: () = assert!(std::mem::offset_of!(DmabufInitPacket, modifier) == 32);
const _: () = assert!(std::mem::offset_of!(DmabufInitPacket, strides) == 40);
const _: () = assert!(std::mem::offset_of!(DmabufInitPacket, sizes) == 48);
const _: () = assert!(std::mem::size_of::<DmabufFramePacket>() == 96);
const _: () = assert!(std::mem::offset_of!(DmabufFramePacket, pose_rot) == 32);
const _: () = assert!(std::mem::offset_of!(DmabufFramePacket, pose_pos) == 48);
const _: () = assert!(std::mem::offset_of!(DmabufFramePacket, left_gaze) == 64);
const _: () = assert!(std::mem::offset_of!(DmabufFramePacket, right_gaze) == 72);
const _: () = assert!(std::mem::offset_of!(DmabufFramePacket, pose_ts_ns) == 80);
const _: () = assert!(std::mem::offset_of!(DmabufFramePacket, capture_ts_ns) == 88);
const _: () = assert!(std::mem::size_of::<DmabufAckPacket>() == 16);

/// Binary haptic feedback packet sent from C++ `driver_pico_linux.so` -> Rust server.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct BridgeHapticPacket {
    pub magic: u32,
    pub side: u32, // 1 = Left, 2 = Right
    pub amplitude: f32,
    pub duration: f32,
    pub frequency: f32,
}

pub const SHM_POSE_VALID: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShmFramePose {
    pub orientation: [f32; 4],
    pub position: [f32; 3],
    pub timestamp_ns: i64,
}

/// Shared memory header at offset 0 of `vr-frames.shm` (128 bytes, matches `driver_pico_linux.cpp`).
#[repr(C)]
pub struct ShmFrameHeader {
    pub magic: u32,
    pub version: u32,
    pub seq: AtomicU64, // Even = stable, Odd = writer in progress (seqlock)
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32, // 1 = RGBA8, 2 = BGRA8
    pub timestamp_ns: i64,
    pub left_gaze: [f32; 2],
    pub right_gaze: [f32; 2],
    pub pose_rot: [f32; 4],
    pub pose_pos: [f32; 3],
    pub pose_flags: u32,
    pub pose_ts_ns: i64,
    pub _reserved: [u8; 32],
}

/// Battery for the driver: 0.0..=1.0, or NaN when there is no valid reading (the driver then
/// reports no battery to SteamVR instead of a made-up level).
pub(crate) fn battery_fraction(percent: i32) -> f32 {
    if (0..=100).contains(&percent) {
        percent as f32 / 100.0
    } else {
        f32::NAN
    }
}
