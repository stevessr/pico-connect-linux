//! SteamVR Linux OpenVR Driver (`driver_pico_linux.so`) & ALVR-style Vulkan Capture Layer
//! (`libpico_vulkan_layer.so`) IPC bridge.
//!
//! Uses `$HOME/.local/share/pico-connect-linux/` so both NixOS host processes and Steam's
//! bubblewrap FHS / `uu-netns` sandbox share the exact same path sockets and shared memory files:
//! - `vr-bridge.sock`: binary datagram/framed Unix path socket for 6DoF poses, controller inputs,
//!   FOV/IPD -> `vrserver`, and haptic vibrations <- `vrserver`.
//! - `vr-frames.shm`: mmap shared memory triple-buffer written by `libpico_vulkan_layer.so`
//!   inside `vrcompositor` and read by our NVENC encoder!

use std::fs::OpenOptions;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, info, warn};

use crate::proto::ps_rpc::{ControllerVibrationEvent, SideType};
use crate::vr::session::{
    BODY_TRACKER_JOINTS, HAND_JOINT_COUNT, HandSnapshot, PoseSnapshot, SpaceCalibration,
    TrackingOriginLevel, VrTrackingHub, VrTrackingState,
};

pub const BRIDGE_MAGIC: u32 = 0x5049_434F; // "PICO"
pub const BRIDGE_VERSION: u32 = 10;
pub const SHM_MAGIC: u32 = 0x5056_4B46; // "PVKF" (PICO Vulkan Frame)
pub const ENCODED_MAGIC: u32 = 0x5045_4E43; // "PENC" (Zero-copy NVENC encoded eye frame)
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
    pub battery_pad: u32,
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
    pub _reserved: [u8; 72],
}

/// Spawn the binary Unix socket bridge server talking to `driver_pico_linux.so` inside `vrserver`.
pub fn spawn_steamvr_driver_bridge(
    hub: Arc<VrTrackingHub>,
    haptic_tx: broadcast::Sender<ControllerVibrationEvent>,
    driver_connected_tx: watch::Sender<bool>,
    mut stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let sock_path = bridge_socket_path();
        let _ = std::fs::remove_file(&sock_path);
        let listener = match UnixListener::bind(&sock_path) {
            Ok(l) => l,
            Err(e) => {
                warn!(path = %sock_path.display(), err = %e, "{}", crate::i18n::tr("failed to bind SteamVR driver bridge socket", "绑定 SteamVR 驱动桥接套接字失败"));
                return;
            }
        };
        let bound_id = std::fs::metadata(&sock_path)
            .ok()
            .map(|m| (m.dev(), m.ino()));
        info!(path = %sock_path.display(), "{}", crate::i18n::tr("SteamVR OpenVR driver bridge socket listening", "SteamVR OpenVR 驱动桥接套接字正在监听"));

        let conn_gen = Arc::new(AtomicU64::new(0));

        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _)) => {
                            let my_gen = conn_gen.fetch_add(1, Ordering::AcqRel) + 1;
                            info!(gen = my_gen, "{}", crate::i18n::tr("SteamVR driver_pico_linux.so connected!", "SteamVR driver_pico_linux.so 已连接！"));
                            let _ = driver_connected_tx.send(true);
                            let hub_c = Arc::clone(&hub);
                            let hap_c = haptic_tx.clone();
                            let conn_tx = driver_connected_tx.clone();
                            let gen_c = Arc::clone(&conn_gen);
                            let mut conn_stop = stop_rx.clone();

                            tokio::spawn(async move {
                                let (mut reader, mut writer) = stream.into_split();
                                // Reader task: receive haptic vibration commands from SteamVR
                                let h_reader = tokio::spawn(async move {
                                    let mut buf = [0u8; std::mem::size_of::<BridgeHapticPacket>()];
                                    while reader.read_exact(&mut buf).await.is_ok() {
                                        let pkt: BridgeHapticPacket =
                                            unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const _) };
                                        if pkt.magic == BRIDGE_MAGIC {
                                            let side = if pkt.side == 1 {
                                                SideType::KSideLeft
                                            } else {
                                                SideType::KSideRight
                                            };
                                            let _ = hap_c.send(ControllerVibrationEvent {
                                                side_type: side as i32,
                                                amplitude: pkt.amplitude,
                                                duration: pkt.duration,
                                                frequency: pkt.frequency,
                                            });
                                        }
                                    }
                                });

                                // Writer task: event-driven zero-delay push on every HMD pose /
                                // controller / FOV / IDR update (50ms keepalive when idle).
                                // Eliminates 120Hz/90Hz async polling beat-frequency jitter!
                                let notify = hub_c.bridge_notify();
                                let mut first_send = true;
                                loop {
                                    if !first_send {
                                        tokio::select! {
                                            res = conn_stop.changed() => {
                                                if res.is_err() || *conn_stop.borrow() {
                                                    break;
                                                }
                                            }
                                            _ = notify.notified() => {}
                                            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                                        }
                                    } else {
                                        first_send = false;
                                    }
                                    {
                                        let model = hub_c.controller_model();
                                        let now = std::time::Instant::now();
                                        let pkt = hub_c.with_state(|st| {
                                            build_bridge_packet_from_state(st, model, now)
                                        });
                                        let bytes = unsafe {
                                            std::slice::from_raw_parts(
                                                (&pkt as *const BridgeTrackingPacket) as *const u8,
                                                std::mem::size_of::<BridgeTrackingPacket>(),
                                            )
                                        };
                                        if writer.write_all(bytes).await.is_err() {
                                            break;
                                        }
                                    }
                                }

                                h_reader.abort();
                                if gen_c.load(Ordering::Acquire) == my_gen {
                                    let _ = conn_tx.send(false);
                                }
                                info!(gen = my_gen, "{}", crate::i18n::tr("SteamVR driver_pico_linux.so disconnected", "SteamVR driver_pico_linux.so 已断开"));
                            });
                        }
                        Err(e) => {
                            debug!("SteamVR bridge accept error: {e}");
                            break;
                        }
                    }
                }
            }
        }
        let _ = driver_connected_tx.send(false);
        if let Some(id) = bound_id
            && std::fs::metadata(&sock_path)
                .ok()
                .map(|m| (m.dev(), m.ino()))
                == Some(id)
        {
            let _ = std::fs::remove_file(&sock_path);
        }
        debug!("SteamVR driver bridge stopped");
    });
}

/// Build a `BridgeTrackingPacket` directly from `&VrTrackingState` without cloning heap-owned
/// fields (`MotionTrackerSnapshot` maps, `BodyTrackingSnapshot` vectors, `FaceTrackingSnapshot`).
fn build_bridge_packet_from_state(
    st: &VrTrackingState,
    model: crate::vr::controller_offset::ControllerModel,
    now: std::time::Instant,
) -> BridgeTrackingPacket {
    let mut eff_cal = st.space_calibration;
    if st.tracking_origin == TrackingOriginLevel::EyeLevel && st.local_space_height > 0.1 {
        eff_cal.height_offset_m += st.local_space_height;
    }

    let mut hmd_pos = st.hmd.position;
    let mut hmd_rot = st.hmd.orientation;
    let mut hmd_lin_vel = st.hmd.linear_velocity;
    if st.hmd.active {
        st.hmd_adjustment.apply_to_pose(&mut hmd_pos, &mut hmd_rot);
    }
    eff_cal.apply_to_point_and_rot(&mut hmd_pos, Some(&mut hmd_rot), Some(&mut hmd_lin_vel));

    let transform_controller = |pose: &PoseSnapshot,
                                adj: &crate::vr::session::PoseAdjustment,
                                left: bool| {
        let active = pose.is_active_at(now);
        let mut pos = pose.position;
        let mut rot = pose.orientation;
        let mut lin_vel = pose.linear_velocity;
        if active {
            adj.apply_to_pose(&mut pos, &mut rot);
            eff_cal.apply_to_point_and_rot(&mut pos, Some(&mut rot), Some(&mut lin_vel));
        }
        crate::vr::controller_offset::apply(&model.offset(left), &mut pos, &mut rot);
        (active, pos, rot, lin_vel)
    };

    let (left_active, left_pos, left_rot, left_lin_vel) =
        transform_controller(&st.left_controller_pose, &st.left_ctrl_adjustment, true);
    let (right_active, right_pos, right_rot, right_lin_vel) =
        transform_controller(&st.right_controller_pose, &st.right_ctrl_adjustment, false);

    let steamvr_gaze = st.eye.steamvr_gaze_dir();
    let body_active = st.body_tracking.is_active_at(now);

    BridgeTrackingPacket {
        magic: BRIDGE_MAGIC,
        version: BRIDGE_VERSION,
        timestamp_ns: st.hmd.timestamp_ns,
        hmd_active: u32::from(st.hmd.active),
        hmd_pos,
        hmd_rot,
        hmd_lin_vel,
        hmd_ang_vel: st.hmd.angular_velocity,
        ipd: st.ipd,
        refresh_rate: st.refresh_rate.clamp(30.0, 144.0),
        eye_width: st.render_eye_width.clamp(320, 8192) & !1,
        eye_height: st.render_eye_height.clamp(320, 8192) & !1,
        dp_mode: st.dp_mode,
        dp_rotation: st.dp_rotation,
        enc_codec: st.enc_codec,
        enc_bitrate_kbps: st.enc_bitrate_kbps,
        enc_force_idr_seq: st.enc_force_idr_seq,
        enc_aadt_mode: st.enc_aadt_mode,
        left_gaze: st.eye.left_gaze_2d,
        right_gaze: st.eye.right_gaze_2d,
        left_fov: [
            st.left_fov.left,
            st.left_fov.right,
            st.left_fov.up,
            st.left_fov.down,
        ],
        right_fov: [
            st.right_fov.left,
            st.right_fov.right,
            st.right_fov.up,
            st.right_fov.down,
        ],
        left_active: u32::from(left_active),
        left_pos,
        left_rot,
        left_lin_vel,
        left_ang_vel: st.left_controller_pose.angular_velocity,
        left_buttons: if left_active { st.left_controller.state_bitmask } else { 0 },
        left_joy_x: if left_active { st.left_controller.joystick_x } else { 0.0 },
        left_joy_y: if left_active { st.left_controller.joystick_y } else { 0.0 },
        left_trigger: if left_active { st.left_controller.trigger } else { 0.0 },
        left_grip: if left_active { st.left_controller.grip } else { 0.0 },
        right_active: u32::from(right_active),
        right_pos,
        right_rot,
        right_lin_vel,
        right_ang_vel: st.right_controller_pose.angular_velocity,
        right_buttons: if right_active { st.right_controller.state_bitmask } else { 0 },
        right_joy_x: if right_active { st.right_controller.joystick_x } else { 0.0 },
        right_joy_y: if right_active { st.right_controller.joystick_y } else { 0.0 },
        right_trigger: if right_active { st.right_controller.trigger } else { 0.0 },
        right_grip: if right_active { st.right_controller.grip } else { 0.0 },
        left_hand: bridge_hand_from_state(&st.left_hand, &eff_cal, now),
        right_hand: bridge_hand_from_state(&st.right_hand, &eff_cal, now),
        eye_to_head_valid: u32::from(st.eye_to_head_valid),
        eye_to_head_pad: 0,
        left_eye_pos: st.left_eye_pos,
        left_eye_rot: st.left_eye_rot,
        right_eye_pos: st.right_eye_pos,
        right_eye_rot: st.right_eye_rot,
        tracking_origin: st.tracking_origin as u32,
        local_space_height: st.local_space_height,
        hmd_battery: if (0..=100).contains(&st.hmd_battery_percent) {
            st.hmd_battery_percent as f32 / 100.0
        } else {
            f32::NAN
        },
        left_battery: if (0..=100).contains(&st.left_controller.battery_percent) {
            st.left_controller.battery_percent as f32 / 100.0
        } else {
            f32::NAN
        },
        right_battery: if (0..=100).contains(&st.right_controller.battery_percent) {
            st.right_controller.battery_percent as f32 / 100.0
        } else {
            f32::NAN
        },
        battery_pad: 0,
        left_lin_acc: st.left_controller_pose.linear_acceleration,
        right_lin_acc: st.right_controller_pose.linear_acceleration,
        gaze_valid: u32::from(steamvr_gaze.is_some()),
        gaze_dir: steamvr_gaze.unwrap_or([0.0, 0.0, -1.0]),
        body_trackers: std::array::from_fn(|slot| {
            let j_idx = BODY_TRACKER_JOINTS[slot];
            let enabled = (st.body_tracking.enabled_tracker_mask & (1u32 << slot)) != 0;
            let mapped = st.motion_trackers.roles[slot];
            let (mut j, mapped_fresh) = if let Some(id) = mapped {
                match st.motion_trackers.pose_at(id, now) {
                    Some(p) => (p, true),
                    None => (Default::default(), false),
                }
            } else {
                (st.body_tracking.joints[j_idx], false)
            };
            if mapped_fresh || (mapped.is_none() && body_active && j.valid) {
                eff_cal.apply_to_point_and_rot(&mut j.pos, Some(&mut j.rot), Some(&mut j.lin_vel));
            }
            let valid = j.valid && (mapped.is_some() || body_active);
            let active = enabled && valid;
            BridgeBodyTrackerData {
                active: u32::from(active),
                joint_type: j_idx as u32,
                pos: j.pos,
                rot: j.rot,
                lin_vel: j.lin_vel,
                ang_vel: j.ang_vel,
                pad: 0,
            }
        }),
    }
}

fn bridge_hand_from_state(
    h: &HandSnapshot,
    eff_cal: &SpaceCalibration,
    now: std::time::Instant,
) -> BridgeHandData {
    if !h.is_active_at(now) {
        return BridgeHandData {
            active: 0,
            aim_valid: 0,
            aim_pos: h.aim_pos,
            aim_rot: h.aim_rot,
            ..Default::default()
        };
    }
    let mut aim_pos = h.aim_pos;
    let mut aim_rot = h.aim_rot;
    if h.aim_valid {
        eff_cal.apply_to_point_and_rot(&mut aim_pos, Some(&mut aim_rot), None);
    }
    let mut out = BridgeHandData {
        active: 1,
        aim_valid: u32::from(h.aim_valid) | (u32::from(h.menu_pressed) << 1),
        aim_pos,
        aim_rot,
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
            let mut pos = j.pos;
            let mut rot = j.rot;
            eff_cal.apply_to_point_and_rot(&mut pos, Some(&mut rot), None);
            out.joint_valid_mask |= 1u32 << i;
            out.joint_pos[i] = pos;
            out.joint_rot[i] = rot;
        }
    }
    out
}

/// Memory-mapped reader for Vulkan captured SteamVR stereo frames (`vr-frames.shm`).
pub struct SteamVrShmReader {
    ptr: *mut u8,
    len: usize,
    last_seq: u64,
}

unsafe impl Send for SteamVrShmReader {}

/// Left eye RGBA, right eye RGBA, frame timestamp (ns), left and right 2D gaze.
pub type StereoRgba = (Vec<u8>, Vec<u8>, i64, [f32; 2], [f32; 2]);

impl SteamVrShmReader {
    pub fn open_or_create() -> anyhow::Result<Self> {
        let path = shm_frame_path();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.set_len(SHM_TOTAL_SIZE as u64)?;
        use std::os::fd::AsRawFd;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                SHM_TOTAL_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self {
            ptr: ptr as *mut u8,
            len: SHM_TOTAL_SIZE,
            last_seq: 0,
        })
    }

    /// Fast path: read a newly presented stereo side-by-side frame from `vrcompositor`
    /// directly as `(left_rgba, right_rgba, timestamp_ns, left_gaze, right_gaze)` of size
    /// `dst_w x dst_h` (4 bytes/px).
    /// When dimensions match (`eye_src_w == dst_w && src_h == dst_h && !is_bgra`),
    /// uses contiguous row `copy_from_slice` memcpys (~50x faster than pixel-wise RGB24).
    pub fn try_read_stereo_rgba(&mut self, dst_w: usize, dst_h: usize) -> Option<StereoRgba> {
        if dst_w == 0 || dst_h == 0 {
            return None;
        }
        let hdr_ptr = self.ptr as *const ShmFrameHeader;
        let magic = unsafe { std::ptr::read_volatile(&(*hdr_ptr).magic) };
        if magic != SHM_MAGIC {
            return None;
        }
        let hdr = unsafe { &*hdr_ptr };
        for _attempt in 0..8 {
            let seq1 = hdr.seq.load(Ordering::Acquire);
            if seq1 == 0 || seq1 == self.last_seq {
                return None;
            }
            if (seq1 & 1) == 1 {
                std::thread::sleep(Duration::from_micros(500));
                continue;
            }
            let src_w = unsafe { std::ptr::read_volatile(&(*hdr_ptr).width) } as usize;
            let src_h = unsafe { std::ptr::read_volatile(&(*hdr_ptr).height) } as usize;
            let stride = unsafe { std::ptr::read_volatile(&(*hdr_ptr).stride) } as usize;
            let format = unsafe { std::ptr::read_volatile(&(*hdr_ptr).format) };
            let ts = unsafe { std::ptr::read_volatile(&(*hdr_ptr).timestamp_ns) };
            let left_gaze = unsafe { std::ptr::read_volatile(&(*hdr_ptr).left_gaze) };
            let right_gaze = unsafe { std::ptr::read_volatile(&(*hdr_ptr).right_gaze) };
            let is_bgra = format == 2;

            if src_w < 4
                || src_h < 4
                || stride < src_w.saturating_mul(4)
                || stride
                    .checked_mul(src_h)
                    .map(|n| n > SHM_SLOT_CAPACITY)
                    .unwrap_or(true)
            {
                return None;
            }

            let pixels = unsafe {
                std::slice::from_raw_parts(self.ptr.add(SHM_HEADER_SIZE), stride * src_h)
            };
            let eye_src_w = src_w / 2;
            let row_bytes = dst_w * 4;
            let mut left = vec![0u8; row_bytes * dst_h];
            let mut right = vec![0u8; row_bytes * dst_h];

            if eye_src_w == dst_w && src_h == dst_h && !is_bgra {
                for y in 0..dst_h {
                    let s_off = y * stride;
                    let d_off = y * row_bytes;
                    left[d_off..d_off + row_bytes]
                        .copy_from_slice(&pixels[s_off..s_off + row_bytes]);
                    right[d_off..d_off + row_bytes]
                        .copy_from_slice(&pixels[s_off + row_bytes..s_off + row_bytes * 2]);
                }
            } else {
                for dy in 0..dst_h {
                    let sy = (dy * src_h) / dst_h;
                    let row = &pixels[sy * stride..sy * stride + src_w * 4];
                    let d_row = dy * row_bytes;
                    for dx in 0..dst_w {
                        let sx_l = (dx * eye_src_w) / dst_w;
                        let sx_r = eye_src_w + sx_l;
                        let pl = sx_l * 4;
                        let pr = sx_r * 4;
                        let d = d_row + dx * 4;
                        if is_bgra {
                            left[d] = row[pl + 2];
                            left[d + 1] = row[pl + 1];
                            left[d + 2] = row[pl];
                            left[d + 3] = 255;
                            right[d] = row[pr + 2];
                            right[d + 1] = row[pr + 1];
                            right[d + 2] = row[pr];
                            right[d + 3] = 255;
                        } else {
                            left[d..d + 4].copy_from_slice(&row[pl..pl + 4]);
                            right[d..d + 4].copy_from_slice(&row[pr..pr + 4]);
                        }
                    }
                }
            }

            std::sync::atomic::fence(Ordering::Acquire);
            let seq2 = hdr.seq.load(Ordering::Acquire);
            if seq1 == seq2 {
                self.last_seq = seq1;
                return Some((left, right, ts, left_gaze, right_gaze));
            }
        }
        None
    }

    /// Try to read a newly presented stereo side-by-side frame from `vrcompositor`,
    /// splitting and scaling it into `(left_rgb24, right_rgb24)` of size `dst_w x dst_h`.
    pub fn try_read_stereo_rgb(
        &mut self,
        dst_w: usize,
        dst_h: usize,
    ) -> Option<(Vec<u8>, Vec<u8>, i64)> {
        if dst_w == 0 || dst_h == 0 {
            return None;
        }
        let hdr_ptr = self.ptr as *const ShmFrameHeader;
        let magic = unsafe { std::ptr::read_volatile(&(*hdr_ptr).magic) };
        if magic != SHM_MAGIC {
            return None;
        }
        let hdr = unsafe { &*hdr_ptr };
        let seq1 = hdr.seq.load(Ordering::Acquire);
        if seq1 == 0 || (seq1 & 1) == 1 || seq1 == self.last_seq {
            return None;
        }
        let src_w = unsafe { std::ptr::read_volatile(&(*hdr_ptr).width) } as usize;
        let src_h = unsafe { std::ptr::read_volatile(&(*hdr_ptr).height) } as usize;
        let stride = unsafe { std::ptr::read_volatile(&(*hdr_ptr).stride) } as usize;
        let format = unsafe { std::ptr::read_volatile(&(*hdr_ptr).format) };
        let ts = unsafe { std::ptr::read_volatile(&(*hdr_ptr).timestamp_ns) };
        let is_bgra = format == 2;

        if src_w < 4
            || src_h < 4
            || stride < src_w.saturating_mul(4)
            || stride
                .checked_mul(src_h)
                .map(|n| n > SHM_SLOT_CAPACITY)
                .unwrap_or(true)
        {
            return None;
        }

        let pixels =
            unsafe { std::slice::from_raw_parts(self.ptr.add(SHM_HEADER_SIZE), stride * src_h) };
        let eye_src_w = src_w / 2;
        let mut left = vec![0u8; dst_w * dst_h * 3];
        let mut right = vec![0u8; dst_w * dst_h * 3];

        for dy in 0..dst_h {
            let sy = (dy * src_h) / dst_h;
            let row = &pixels[sy * stride..sy * stride + src_w * 4];
            let l_row_off = dy * dst_w * 3;
            let r_row_off = dy * dst_w * 3;
            for dx in 0..dst_w {
                let sx_l = (dx * eye_src_w) / dst_w;
                let sx_r = eye_src_w + sx_l;
                let pl = sx_l * 4;
                let pr = sx_r * 4;
                let dl = l_row_off + dx * 3;
                let dr = r_row_off + dx * 3;
                if is_bgra {
                    left[dl] = row[pl + 2];
                    left[dl + 1] = row[pl + 1];
                    left[dl + 2] = row[pl];
                    right[dr] = row[pr + 2];
                    right[dr + 1] = row[pr + 1];
                    right[dr + 2] = row[pr];
                } else {
                    left[dl] = row[pl];
                    left[dl + 1] = row[pl + 1];
                    left[dl + 2] = row[pl + 2];
                    right[dr] = row[pr];
                    right[dr + 1] = row[pr + 1];
                    right[dr + 2] = row[pr + 2];
                }
            }
        }

        std::sync::atomic::fence(Ordering::Acquire);
        let seq2 = hdr.seq.load(Ordering::Acquire);
        if seq1 != seq2 {
            return None; // Writer updated mid-copy, retry next tick
        }
        self.last_seq = seq1;
        Some((left, right, ts))
    }
}

impl Drop for SteamVrShmReader {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

/// Helper channel type for pushing SteamVR stereo frames into the two eye encoders.
pub struct StereoFrameChannels {
    pub left_tx: mpsc::Sender<Vec<u8>>,
    pub right_tx: mpsc::Sender<Vec<u8>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_abi_struct_sizes_match_cpp() {
        assert_eq!(std::mem::size_of::<BridgeHandData>(), 792);
        assert_eq!(std::mem::size_of::<BridgeBodyTrackerData>(), 64);
        assert_eq!(std::mem::size_of::<BridgeTrackingPacket>(), 2536);
        assert_eq!(std::mem::size_of::<EncodedEyePacketHeader>(), 104);
        assert_eq!(std::mem::size_of::<BridgeHapticPacket>(), 20);
        assert_eq!(std::mem::size_of::<ShmFrameHeader>(), 128);
    }

    #[test]
    fn zero_alloc_bridge_packet_matches_snapshot_path() {
        use std::time::{Duration, Instant};

        let hub = VrTrackingHub::new();
        let now = Instant::now();
        let fresh = Some(now);
        let stale = now.checked_sub(Duration::from_secs(2));

        let pkt = {
            let mut st = VrTrackingState::default();
            st.hmd.active = true;
            st.hmd.timestamp_ns = 123_456_789;
            st.hmd.position = [0.2, 1.5, -0.3];
            st.hmd.orientation = [0.0, 0.1, 0.0, 0.9949874];
            st.hmd.linear_velocity = [0.1, 0.2, 0.3];
            st.hmd.angular_velocity = [0.4, 0.5, 0.6];
            st.hmd_adjustment.x = 0.05;
            st.hmd_adjustment.yaw = 10.0;

            // Fresh left controller vs stale right controller
            st.left_controller_pose.active = true;
            st.left_controller_pose.last_updated = fresh;
            st.left_controller_pose.position = [-0.2, 1.1, -0.4];
            st.left_controller_pose.linear_velocity = [0.2, -0.1, 0.0];
            st.left_ctrl_adjustment.z = -0.02;
            st.left_controller.state_bitmask = 0x15;
            st.left_controller.trigger = 0.8;
            st.left_controller.battery_percent = 75;

            st.right_controller_pose.active = true;
            st.right_controller_pose.last_updated = stale;
            st.right_controller_pose.position = [0.3, 1.1, -0.4];
            st.right_controller.state_bitmask = 0xFF;
            st.right_controller.trigger = 1.0;
            st.right_controller.battery_percent = 50;

            // Active hand + calibration
            st.left_hand.active = true;
            st.left_hand.last_updated = fresh;
            st.left_hand.aim_valid = true;
            st.left_hand.aim_pos = [0.1, 1.2, -0.3];
            st.left_hand.joints[0].valid = true;
            st.left_hand.joints[0].pos = [0.11, 1.21, -0.31];
            st.right_hand.active = true;
            st.right_hand.last_updated = stale;

            st.tracking_origin = TrackingOriginLevel::EyeLevel;
            st.local_space_height = 0.4;
            st.space_calibration = SpaceCalibration {
                yaw_offset_rad: 0.25,
                pos_offset: [0.1, -0.05, 0.2],
                height_offset_m: 0.15,
            };

            st.body_tracking.active = true;
            st.body_tracking.last_updated = fresh;
            st.body_tracking.joints[BODY_TRACKER_JOINTS[0]].valid = true;
            st.body_tracking.joints[BODY_TRACKER_JOINTS[0]].pos = [0.0, 1.0, 0.0];
            st.motion_trackers.roles[1] = Some(42);
            st.motion_trackers.poses.insert(
                42,
                crate::vr::session::BodyJointSnapshot {
                    valid: true,
                    pos: [0.3, 0.4, 0.5],
                    ..Default::default()
                },
            );
            st.motion_trackers.updated.insert(42, now);

            let model = hub.controller_model();
            let direct = build_bridge_packet_from_state(&st, model, now);

            // Reference: clone via snapshot logic
            let mut snap = st;
            if snap.left_controller_pose.expire_if_stale(now) {
                snap.left_controller.clear_inputs();
            }
            if snap.right_controller_pose.expire_if_stale(now) {
                snap.right_controller.clear_inputs();
            }
            snap.left_hand.expire_if_stale(now);
            snap.right_hand.expire_if_stale(now);
            snap.body_tracking.expire_if_stale(now);
            snap.motion_trackers.expire(now);
            snap.hmd_adjustment
                .apply_to_pose(&mut snap.hmd.position, &mut snap.hmd.orientation);
            snap.left_ctrl_adjustment.apply_to_pose(
                &mut snap.left_controller_pose.position,
                &mut snap.left_controller_pose.orientation,
            );
            let mut eff_cal = snap.space_calibration;
            eff_cal.height_offset_m += snap.local_space_height;
            eff_cal.apply_to_point_and_rot(
                &mut snap.hmd.position,
                Some(&mut snap.hmd.orientation),
                Some(&mut snap.hmd.linear_velocity),
            );
            eff_cal.apply_to_point_and_rot(
                &mut snap.left_controller_pose.position,
                Some(&mut snap.left_controller_pose.orientation),
                Some(&mut snap.left_controller_pose.linear_velocity),
            );
            eff_cal.apply_to_point_and_rot(
                &mut snap.left_hand.aim_pos,
                Some(&mut snap.left_hand.aim_rot),
                None,
            );
            eff_cal.apply_to_point_and_rot(
                &mut snap.left_hand.joints[0].pos,
                Some(&mut snap.left_hand.joints[0].rot),
                None,
            );
            if let Some(j) = snap.motion_trackers.poses.get_mut(&42) {
                eff_cal.apply_to_point_and_rot(&mut j.pos, Some(&mut j.rot), Some(&mut j.lin_vel));
            }
            eff_cal.apply_to_point_and_rot(
                &mut snap.body_tracking.joints[BODY_TRACKER_JOINTS[0]].pos,
                Some(&mut snap.body_tracking.joints[BODY_TRACKER_JOINTS[0]].rot),
                Some(&mut snap.body_tracking.joints[BODY_TRACKER_JOINTS[0]].lin_vel),
            );
            let (mut lpos, mut lrot) = (snap.left_controller_pose.position, snap.left_controller_pose.orientation);
            let (mut rpos, mut rrot) = (snap.right_controller_pose.position, snap.right_controller_pose.orientation);
            crate::vr::controller_offset::apply(&model.offset(true), &mut lpos, &mut lrot);
            crate::vr::controller_offset::apply(&model.offset(false), &mut rpos, &mut rrot);
            assert_eq!(direct.hmd_pos, snap.hmd.position);
            assert_eq!(direct.hmd_rot, snap.hmd.orientation);
            assert_eq!(direct.left_pos, lpos);
            assert_eq!(direct.left_rot, lrot);
            assert_eq!(direct.right_active, 0);
            assert_eq!(direct.right_pos, rpos);
            assert_eq!(direct.right_buttons, 0);
            assert_eq!(direct.left_hand.active, 1);
            assert_eq!(direct.right_hand.active, 0);
            assert_eq!(direct.left_hand.joint_pos[0], snap.left_hand.joints[0].pos);
            assert_eq!(
                direct.body_trackers[0].pos,
                snap.body_tracking.joints[BODY_TRACKER_JOINTS[0]].pos
            );
            assert_eq!(
                direct.body_trackers[1].pos,
                snap.motion_trackers.poses[&42].pos
            );
            direct
        };
        assert_eq!(pkt.magic, BRIDGE_MAGIC);
    }
}
