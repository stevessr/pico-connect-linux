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
use crate::vr::session::{HAND_JOINT_COUNT, HandSnapshot, VrTrackingHub};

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

/// Attach an explicit writer `sync_file` onto a DMA-BUF so Intel i915/xe waits
/// GPU-to-GPU before reading. Falls back to a bounded CPU `poll()` if ioctl fails.
#[cfg(any(native_qsv, native_vpl, test))]
pub(crate) fn import_dmabuf_write_sync_fd(dmabuf_fd: std::os::fd::RawFd, sync_fd: std::os::fd::RawFd) {
    const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: libc::c_ulong = 0x4008_6203;
    const DMA_BUF_SYNC_WRITE: u32 = 2;
    #[repr(C)]
    struct DmaBufImportSyncFile {
        flags: u32,
        fd: i32,
    }
    let info = DmaBufImportSyncFile {
        flags: DMA_BUF_SYNC_WRITE,
        fd: sync_fd,
    };
    let rc = unsafe { libc::ioctl(dmabuf_fd, DMA_BUF_IOCTL_IMPORT_SYNC_FILE, &info) };
    if rc != 0 {
        let mut pfd = libc::pollfd {
            fd: sync_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let _ = unsafe { libc::poll(&mut pfd, 1, 50) };
    }
}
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

/// Spawn the binary Unix socket bridge server talking to `driver_pico_linux.so` inside `vrserver`.
pub fn spawn_steamvr_driver_bridge(
    hub: Arc<VrTrackingHub>,
    haptic_tx: broadcast::Sender<ControllerVibrationEvent>,
    driver_connected_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    spawn_bridge_at(bridge_socket_path(), hub, haptic_tx, driver_connected_tx, stop_rx)
}

pub(crate) fn spawn_bridge_at(
    sock_path: PathBuf,
    hub: Arc<VrTrackingHub>,
    haptic_tx: broadcast::Sender<ControllerVibrationEvent>,
    driver_connected_tx: watch::Sender<bool>,
    mut stop_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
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
        let mut clients = tokio::task::JoinSet::new();
        let (stop_clients, _) = watch::channel(false);

        loop {
            tokio::select! {
                Some(_) = clients.join_next(), if !clients.is_empty() => {}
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
                            let mut conn_stop = stop_clients.subscribe();

                            clients.spawn(async move {
                                let (mut reader, mut writer) = stream.into_split();
                                // Reader task: receive haptic vibration commands from SteamVR
                                let hub_status = Arc::clone(&hub_c);
                                let h_reader = tokio::spawn(async move {
                                    let mut buf = [0u8; std::mem::size_of::<BridgeHapticPacket>()];
                                    while reader.read_exact(&mut buf).await.is_ok() {
                                        let word = |i: usize| u32::from_ne_bytes(buf[i * 4..i * 4 + 4].try_into().unwrap());
                                        if word(0) == DP_STATUS_MAGIC {
                                            hub_status.set_dp_driver_status(Some((word(1), word(2))));
                                            continue;
                                        }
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
                                        let pkt = hub_c.build_bridge_packet();
                                        let bytes = unsafe {
                                            std::slice::from_raw_parts(
                                                (&pkt as *const BridgeTrackingPacket) as *const u8,
                                                std::mem::size_of::<BridgeTrackingPacket>(),
                                            )
                                        };
                                        tokio::select! {
                                            _ = conn_stop.wait_for(|stop| *stop) => break,
                                            res = writer.write_all(bytes) => if res.is_err() { break; },
                                        }
                                    }
                                }

                                h_reader.abort();
                                let _ = h_reader.await;
                                if gen_c.load(Ordering::Acquire) == my_gen {
                                    let _ = conn_tx.send(false);
                                    hub_c.set_dp_driver_status(None);
                                }
                                info!(gen = my_gen, "{}", crate::i18n::tr("SteamVR driver_pico_linux.so disconnected", "SteamVR driver_pico_linux.so 已断开"));
                            });
                        }
                        Err(e) => {
                            debug!("{}", crate::tr_fmt!("SteamVR bridge accept error: {e}", "SteamVR 桥接服务接受连接失败：{e}"));
                            break;
                        }
                    }
                }
            }
        }
        // Even an accept error must retire clients before the shared hub is reused.
        stop_clients.send_replace(true);
        while clients.join_next().await.is_some() {}
        let _ = driver_connected_tx.send(false);
        if let Some(id) = bound_id
            && std::fs::metadata(&sock_path)
                .ok()
                .map(|m| (m.dev(), m.ino()))
                == Some(id)
        {
            let _ = std::fs::remove_file(&sock_path);
        }
        debug!("{}", crate::i18n::tr("SteamVR driver bridge stopped", "SteamVR 驱动桥接服务已停止"));
    })
}

/// Memory-mapped reader for Vulkan captured SteamVR stereo frames (`vr-frames.shm`).
pub struct SteamVrShmReader {
    ptr: *mut u8,
    len: usize,
    last_seq: u64,
}

unsafe impl Send for SteamVrShmReader {}

/// Left eye RGBA, right eye RGBA, frame timestamp (ns), left and right 2D gaze, optional render-time pose.
pub type StereoRgba = (Vec<u8>, Vec<u8>, i64, [f32; 2], [f32; 2], Option<ShmFramePose>);

impl SteamVrShmReader {
    pub fn open_or_create() -> anyhow::Result<Self> {
        Self::open_path(&shm_frame_path())
    }

    pub(super) fn open_path(path: &std::path::Path) -> anyhow::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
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
        let mut left = Vec::new();
        let mut right = Vec::new();
        let (ts, lg, rg, pose) = self.try_read_stereo_rgba_into(dst_w, dst_h, &mut left, &mut right)?;
        Some((left, right, ts, lg, rg, pose))
    }

    /// Fully overwrites both caller-owned buffers on a successful seqlock read.
    /// Keeping the Vec length between frames avoids reallocation/zero-fill.
    pub(super) fn try_read_stereo_rgba_into(
        &mut self, dst_w: usize, dst_h: usize, left: &mut Vec<u8>, right: &mut Vec<u8>,
    ) -> Option<(i64, [f32; 2], [f32; 2], Option<ShmFramePose>)> {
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
            let version = unsafe { std::ptr::read_volatile(&(*hdr_ptr).version) };
            let src_w = unsafe { std::ptr::read_volatile(&(*hdr_ptr).width) } as usize;
            let src_h = unsafe { std::ptr::read_volatile(&(*hdr_ptr).height) } as usize;
            let stride = unsafe { std::ptr::read_volatile(&(*hdr_ptr).stride) } as usize;
            let format = unsafe { std::ptr::read_volatile(&(*hdr_ptr).format) };
            let ts = unsafe { std::ptr::read_volatile(&(*hdr_ptr).timestamp_ns) };
            let left_gaze = unsafe { std::ptr::read_volatile(&(*hdr_ptr).left_gaze) };
            let right_gaze = unsafe { std::ptr::read_volatile(&(*hdr_ptr).right_gaze) };
            let pose_rot = unsafe { std::ptr::read_volatile(&(*hdr_ptr).pose_rot) };
            let pose_pos = unsafe { std::ptr::read_volatile(&(*hdr_ptr).pose_pos) };
            let pose_flags = unsafe { std::ptr::read_volatile(&(*hdr_ptr).pose_flags) };
            let pose_ts_ns = unsafe { std::ptr::read_volatile(&(*hdr_ptr).pose_ts_ns) };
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
            left.resize(row_bytes * dst_h, 0);
            right.resize(row_bytes * dst_h, 0);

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
                let q2 = pose_rot[0] * pose_rot[0]
                    + pose_rot[1] * pose_rot[1]
                    + pose_rot[2] * pose_rot[2]
                    + pose_rot[3] * pose_rot[3];
                let pose_valid = version >= 2
                    && (pose_flags & SHM_POSE_VALID) != 0
                    && q2.is_finite()
                    && (0.5..1.5).contains(&q2)
                    && pose_pos.iter().all(|v| v.is_finite());
                let pose = pose_valid.then_some(ShmFramePose {
                    orientation: pose_rot,
                    position: pose_pos,
                    timestamp_ns: pose_ts_ns,
                });
                return Some((ts, left_gaze, right_gaze, pose));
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

#[cfg(any(native_qsv, native_vpl, test))]
#[allow(dead_code)]
pub(crate) struct DmabufSlotSet {
    pub generation: u32,
    pub width: u32,
    pub height: u32,
    pub drm_fourcc: u32,
    pub flags: u32,
    pub modifier: u64,
    pub strides: [u32; DMABUF_SLOTS],
    pub sizes: [u32; DMABUF_SLOTS],
    pub fds: [std::os::fd::OwnedFd; DMABUF_SLOTS],
}

#[cfg(any(native_qsv, native_vpl, test))]
pub(crate) struct DmabufAckChannel {
    fd: std::os::fd::OwnedFd,
    rejected: std::sync::atomic::AtomicBool,
}

#[cfg(any(native_qsv, native_vpl, test))]
impl DmabufAckChannel {
    fn new(fd: std::os::fd::OwnedFd) -> Self {
        Self {
            fd,
            rejected: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn send_ack(&self, generation: u32, slot: u32, status: u32) {
        use std::os::fd::AsRawFd;
        let pkt = DmabufAckPacket {
            magic: DMABUF_ACK_MAGIC,
            generation,
            slot,
            status,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&pkt as *const DmabufAckPacket).cast::<u8>(),
                std::mem::size_of::<DmabufAckPacket>(),
            )
        };
        let _ = unsafe {
            libc::send(
                self.fd.as_raw_fd(),
                bytes.as_ptr().cast::<libc::c_void>(),
                bytes.len(),
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
    }

    pub(crate) fn reject(&self, generation: u32, slot: u32) {
        self.rejected.store(true, Ordering::Release);
        self.send_ack(generation, slot, 1);
    }

    pub(crate) fn is_rejected(&self) -> bool {
        self.rejected.load(Ordering::Acquire)
    }
}

#[cfg(any(native_qsv, native_vpl, test))]
pub(crate) struct DmabufSlotLease {
    ack: Arc<DmabufAckChannel>,
    generation: u32,
    slot: u32,
    failed: std::sync::atomic::AtomicBool,
}

#[cfg(any(native_qsv, native_vpl, test))]
impl DmabufSlotLease {
    pub(crate) fn mark_failed(&self) {
        self.failed.store(true, Ordering::Release);
        self.ack.reject(self.generation, self.slot);
    }
}

#[cfg(any(native_qsv, native_vpl, test))]
impl Drop for DmabufSlotLease {
    fn drop(&mut self) {
        let status = u32::from(self.failed.load(Ordering::Acquire));
        if status == 0 {
            self.ack.send_ack(self.generation, self.slot, 0);
        }
    }
}

#[cfg(any(native_qsv, native_vpl, test))]
pub(crate) struct DmabufFrame {
    pub set: Arc<DmabufSlotSet>,
    pub slot: usize,
    pub lease: Arc<DmabufSlotLease>,
    pub frame_index: u32,
    pub timestamp_ns: i64,
    pub left_gaze: [f32; 2],
    pub right_gaze: [f32; 2],
    pub pose: Option<ShmFramePose>,
    pub sync_fd: Option<std::os::fd::OwnedFd>,
}

#[cfg(any(native_qsv, native_vpl, test))]
pub(crate) struct SteamVrDmabufReceiver {
    listener: std::os::fd::OwnedFd,
    path: PathBuf,
    bound_id: Option<(u64, u64)>,
    client: Option<std::os::fd::OwnedFd>,
    ack: Option<Arc<DmabufAckChannel>>,
    current_set: Option<Arc<DmabufSlotSet>>,
    rejected: bool,
}

#[cfg(any(native_qsv, native_vpl, test))]
impl SteamVrDmabufReceiver {
    pub(crate) fn bind(path: PathBuf) -> anyhow::Result<Self> {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        let path_bytes = path.as_os_str().as_bytes();
        let mut sun: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        anyhow::ensure!(
            !path_bytes.is_empty() && path_bytes.len() < sun.sun_path.len(),
            "DMA-BUF socket path too long: {}",
            path.display()
        );
        let c_path = CString::new(path_bytes)?;
        let _ = std::fs::remove_file(&path);

        let raw_fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )
        };
        if raw_fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let listener = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        sun.sun_family = libc::AF_UNIX as libc::sa_family_t;
        unsafe {
            std::ptr::copy_nonoverlapping(
                c_path.as_ptr(),
                sun.sun_path.as_mut_ptr(),
                c_path.as_bytes_with_nul().len(),
            );
        }
        let rc = unsafe {
            libc::bind(
                listener.as_raw_fd(),
                (&sun as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let bound_id = std::fs::metadata(&path).ok().map(|m| (m.dev(), m.ino()));
        if unsafe { libc::listen(listener.as_raw_fd(), 2) } < 0 {
            let err = std::io::Error::last_os_error();
            if let Some(id) = bound_id
                && std::fs::metadata(&path)
                    .ok()
                    .map(|m| (m.dev(), m.ino()))
                    == Some(id)
            {
                let _ = std::fs::remove_file(&path);
            }
            return Err(err.into());
        }
        Ok(Self {
            listener,
            path,
            bound_id,
            client: None,
            ack: None,
            current_set: None,
            rejected: false,
        })
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.client.is_some()
    }

    pub(crate) fn was_rejected(&self) -> bool {
        self.rejected
    }

    fn close_client(&mut self) {
        self.current_set = None;
        self.ack = None;
        self.client = None;
    }

    pub(crate) fn poll_next(&mut self, timeout_ms: i32) -> Option<DmabufFrame> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        if self.ack.as_ref().is_some_and(|a| a.is_rejected()) {
            self.rejected = true;
            self.close_client();
            return None;
        }

        let deadline = (timeout_ms > 0)
            .then(|| std::time::Instant::now() + Duration::from_millis(timeout_ms as u64));

        loop {
            let wait_ms = match deadline {
                Some(dl) => dl
                    .saturating_duration_since(std::time::Instant::now())
                    .as_millis()
                    .min(i32::MAX as u128) as i32,
                None => 0,
            };

            let mut fds = [
                libc::pollfd {
                    fd: self.listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.client.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let nfds = if self.client.is_some() { 2 } else { 1 };
            let pr = unsafe { libc::poll(fds.as_mut_ptr(), nfds, wait_ms) };
            if pr < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return None;
            }
            if pr == 0 {
                return None;
            }

            if (fds[0].revents & libc::POLLIN) != 0 {
                let cfd = unsafe {
                    libc::accept4(
                        self.listener.as_raw_fd(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                    )
                };
                if cfd >= 0 {
                    let client = unsafe { OwnedFd::from_raw_fd(cfd) };
                    let ack_fd = match client.try_clone() {
                        Ok(f) => f,
                        Err(_) => {
                            drop(client);
                            continue;
                        }
                    };
                    self.close_client();
                    self.client = Some(client);
                    self.ack = Some(Arc::new(DmabufAckChannel::new(ack_fd)));
                    debug!("driver_pico_linux.so connected to vr-dmabuf.sock");
                    // Continue loop to read any immediately queued init/frame packet.
                    if (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) == 0 {
                        continue;
                    }
                }
            }

            if self.client.is_none() || fds[1].revents == 0 {
                if deadline.is_none() {
                    return None;
                }
                continue;
            }

            let cfd = self.client.as_ref()?.as_raw_fd();
            let mut payload = [0u8; 128];
            let mut iov = libc::iovec {
                iov_base: payload.as_mut_ptr().cast::<libc::c_void>(),
                iov_len: payload.len(),
            };
            const CMSG_CAP: usize = unsafe {
                libc::CMSG_SPACE((DMABUF_SLOTS * std::mem::size_of::<libc::c_int>()) as u32)
            } as usize;
            #[repr(C, align(8))]
            struct CmsgBuf([u8; CMSG_CAP]);
            let mut cmsg_buf = CmsgBuf([0u8; CMSG_CAP]);
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cmsg_buf.0.as_mut_ptr().cast::<libc::c_void>();
            msg.msg_controllen = cmsg_buf.0.len();

            let n = unsafe { libc::recvmsg(cfd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EAGAIN) => {
                        if deadline.is_none() {
                            return None;
                        }
                        continue;
                    }
                    Some(libc::EINTR) => continue,
                    _ => {
                        self.close_client();
                        return None;
                    }
                }
            }
            if n == 0 {
                debug!("driver_pico_linux.so disconnected from vr-dmabuf.sock");
                self.close_client();
                return None;
            }

            // Always drain all received SCM_RIGHTS fds so none can ever leak.
            let mut rx_fds: [Option<OwnedFd>; DMABUF_SLOTS] = std::array::from_fn(|_| None);
            let mut rx_fd_count = 0usize;
            unsafe {
                let mut chdr = libc::CMSG_FIRSTHDR(&msg);
                while !chdr.is_null() {
                    if (*chdr).cmsg_level == libc::SOL_SOCKET
                        && (*chdr).cmsg_type == libc::SCM_RIGHTS
                    {
                        let hdr_len = libc::CMSG_LEN(0) as usize;
                        let data_len = (*chdr).cmsg_len.saturating_sub(hdr_len);
                        let fd_count = data_len / std::mem::size_of::<libc::c_int>();
                        let data_ptr = libc::CMSG_DATA(chdr);
                        for i in 0..fd_count {
                            let mut raw = -1i32;
                            std::ptr::copy_nonoverlapping(
                                data_ptr.add(i * std::mem::size_of::<libc::c_int>()),
                                (&mut raw as *mut i32).cast::<u8>(),
                                std::mem::size_of::<libc::c_int>(),
                            );
                            if raw >= 0 {
                                let fd = OwnedFd::from_raw_fd(raw);
                                if rx_fd_count < DMABUF_SLOTS {
                                    rx_fds[rx_fd_count] = Some(fd);
                                }
                                rx_fd_count += 1;
                            }
                        }
                    }
                    chdr = libc::CMSG_NXTHDR(&msg, chdr);
                }
            }

            let n = n as usize;
            if n >= 4 {
                let magic = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                if magic == DMABUF_INIT_MAGIC && n == std::mem::size_of::<DmabufInitPacket>() {
                    let pkt: DmabufInitPacket =
                        unsafe { std::ptr::read_unaligned(payload.as_ptr().cast()) };
                    let is_stacked_nv12 = pkt.drm_fourcc == DRM_FORMAT_NV12
                        && (pkt.pad & DMABUF_INIT_FLAG_STACKED_NV12) != 0;
                    let geometry_ok = if is_stacked_nv12 {
                        let min_pitch = pkt.width / 2;
                        let min_size = min_pitch as u64 * pkt.height as u64 * 3;
                        pkt.strides.iter().all(|&s| s >= min_pitch)
                            && pkt.sizes.iter().zip(pkt.strides.iter()).all(|(&sz, &st)| {
                                sz as u64 >= st as u64 * pkt.height as u64 * 3 && sz as u64 >= min_size
                            })
                    } else {
                        pkt.strides.iter().all(|&s| s >= pkt.width.saturating_mul(4))
                    };
                    let valid = pkt.version == DMABUF_PROTOCOL_VERSION
                        && pkt.slot_count as usize == DMABUF_SLOTS
                        && pkt.width >= 8
                        && pkt.width % 2 == 0
                        && pkt.height >= 4
                        && rx_fd_count == DMABUF_SLOTS
                        && geometry_ok;
                    if valid {
                        let fds: [OwnedFd; DMABUF_SLOTS] =
                            std::array::from_fn(|i| rx_fds[i].take().expect("validated fd count"));
                        self.current_set = Some(Arc::new(DmabufSlotSet {
                            generation: pkt.generation,
                            width: pkt.width,
                            height: pkt.height,
                            drm_fourcc: pkt.drm_fourcc,
                            flags: pkt.pad,
                            modifier: pkt.modifier,
                            strides: pkt.strides,
                            sizes: pkt.sizes,
                            fds,
                        }));
                        continue;
                    }
                    warn!(
                        version = pkt.version,
                        slots = pkt.slot_count,
                        rx_fd_count,
                        width = pkt.width,
                        height = pkt.height,
                        "invalid DmabufInitPacket on vr-dmabuf.sock"
                    );
                    continue;
                }
                if magic == DMABUF_FRAME_MAGIC && n == std::mem::size_of::<DmabufFramePacket>() {
                    let sync_fd = rx_fds[0].take();
                    let pkt: DmabufFramePacket =
                        unsafe { std::ptr::read_unaligned(payload.as_ptr().cast()) };
                    let Some(set) = self.current_set.as_ref() else {
                        continue;
                    };
                    let Some(ack) = self.ack.as_ref() else {
                        continue;
                    };
                    if pkt.generation != set.generation
                        || (pkt.slot as usize) >= DMABUF_SLOTS
                        || pkt.width != set.width
                        || pkt.height != set.height
                    {
                        continue;
                    }
                    let q2 = pkt.pose_rot[0] * pkt.pose_rot[0]
                        + pkt.pose_rot[1] * pkt.pose_rot[1]
                        + pkt.pose_rot[2] * pkt.pose_rot[2]
                        + pkt.pose_rot[3] * pkt.pose_rot[3];
                    let pose_valid = (pkt.pose_flags & SHM_POSE_VALID) != 0
                        && q2.is_finite()
                        && (0.5..1.5).contains(&q2)
                        && pkt.pose_pos.iter().all(|v| v.is_finite());
                    let pose = pose_valid.then_some(ShmFramePose {
                        orientation: pkt.pose_rot,
                        position: pkt.pose_pos,
                        timestamp_ns: pkt.pose_ts_ns,
                    });
                    let lease = Arc::new(DmabufSlotLease {
                        ack: Arc::clone(ack),
                        generation: pkt.generation,
                        slot: pkt.slot,
                        failed: std::sync::atomic::AtomicBool::new(false),
                    });
                    return Some(DmabufFrame {
                        set: Arc::clone(set),
                        slot: pkt.slot as usize,
                        lease,
                        frame_index: pkt.frame_index,
                        timestamp_ns: pkt.capture_ts_ns,
                        left_gaze: pkt.left_gaze,
                        right_gaze: pkt.right_gaze,
                        pose,
                        sync_fd,
                    });
                }
            }
            drop(rx_fds);
            if deadline.is_none() {
                return None;
            }
        }
    }
}

#[cfg(any(native_qsv, native_vpl, test))]
impl Drop for SteamVrDmabufReceiver {
    fn drop(&mut self) {
        self.close_client();
        if let Some(id) = self.bound_id
            && std::fs::metadata(&self.path)
                .ok()
                .map(|m| (m.dev(), m.ino()))
                == Some(id)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_abi_struct_sizes_match_cpp() {
        assert_eq!(std::mem::size_of::<BridgeHandData>(), 792);
        assert_eq!(std::mem::size_of::<BridgeBodyTrackerData>(), 64);
        assert_eq!(std::mem::size_of::<BridgeTrackingPacket>(), 2536);
        assert_eq!(BRIDGE_VERSION, 10);
        assert_eq!(std::mem::offset_of!(BridgeTrackingPacket, dp_relink_seq), 1980);
        assert_eq!(BridgeTrackingPacket::default().dp_relink_seq, 0);
        assert_eq!(std::mem::size_of::<EncodedEyePacketHeader>(), 104);
        assert_eq!(std::mem::size_of::<BridgeHapticPacket>(), 20);
        assert_eq!(std::mem::size_of::<ShmFrameHeader>(), 128);
        assert_eq!(std::mem::offset_of!(ShmFrameHeader, pose_rot), 56);
        assert_eq!(std::mem::offset_of!(ShmFrameHeader, pose_pos), 72);
        assert_eq!(std::mem::offset_of!(ShmFrameHeader, pose_flags), 84);
        assert_eq!(std::mem::offset_of!(ShmFrameHeader, pose_ts_ns), 88);
        assert_eq!(std::mem::size_of::<DmabufInitPacket>(), 56);
        assert_eq!(std::mem::offset_of!(DmabufInitPacket, modifier), 32);
        assert_eq!(std::mem::offset_of!(DmabufInitPacket, strides), 40);
        assert_eq!(std::mem::offset_of!(DmabufInitPacket, sizes), 48);
        assert_eq!(std::mem::size_of::<DmabufFramePacket>(), 96);
        assert_eq!(std::mem::offset_of!(DmabufFramePacket, pose_rot), 32);
        assert_eq!(std::mem::offset_of!(DmabufFramePacket, pose_pos), 48);
        assert_eq!(std::mem::offset_of!(DmabufFramePacket, left_gaze), 64);
        assert_eq!(std::mem::offset_of!(DmabufFramePacket, right_gaze), 72);
        assert_eq!(std::mem::offset_of!(DmabufFramePacket, pose_ts_ns), 80);
        assert_eq!(std::mem::offset_of!(DmabufFramePacket, capture_ts_ns), 88);
        assert_eq!(std::mem::size_of::<DmabufAckPacket>(), 16);
    }

    #[test]
    fn dmabuf_seqpacket_init_frame_and_lease_ack_roundtrip() {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        let path = std::env::temp_dir().join(format!(
            "pico-dmabuf-test-{}.sock",
            uuid::Uuid::new_v4()
        ));
        let mut rx = SteamVrDmabufReceiver::bind(path.clone()).unwrap();
        assert!(path.exists());

        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        let client_raw = unsafe {
            libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0)
        };
        assert!(client_raw >= 0);
        let client = unsafe { OwnedFd::from_raw_fd(client_raw) };
        let mut sun: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        sun.sun_family = libc::AF_UNIX as libc::sa_family_t;
        unsafe {
            std::ptr::copy_nonoverlapping(
                c_path.as_ptr(),
                sun.sun_path.as_mut_ptr(),
                c_path.as_bytes_with_nul().len(),
            );
            assert_eq!(
                libc::connect(
                    client.as_raw_fd(),
                    (&sun as *const libc::sockaddr_un).cast(),
                    std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
                ),
                0
            );
        }

        // Create two memfds simulating DMA-BUF slot fds
        let fds = [0, 1].map(|_| {
            let fd = unsafe { libc::memfd_create(c"pico-dmabuf-test".as_ptr(), libc::MFD_CLOEXEC) };
            assert!(fd >= 0);
            unsafe { OwnedFd::from_raw_fd(fd) }
        });
        let raw_fds = [fds[0].as_raw_fd(), fds[1].as_raw_fd()];
        let init = DmabufInitPacket {
            magic: DMABUF_INIT_MAGIC,
            version: DMABUF_PROTOCOL_VERSION,
            generation: 7,
            slot_count: 2,
            width: 16,
            height: 8,
            drm_fourcc: u32::from_le_bytes(*b"AB24"),
            pad: 0,
            modifier: 0,
            strides: [64, 64],
            sizes: [512, 512],
        };
        let mut iov = libc::iovec {
            iov_base: (&init as *const DmabufInitPacket).cast_mut().cast(),
            iov_len: std::mem::size_of::<DmabufInitPacket>(),
        };
        const CTRL_LEN: usize = unsafe {
            libc::CMSG_SPACE((2 * std::mem::size_of::<libc::c_int>()) as u32)
        } as usize;
        #[repr(C, align(8))]
        struct Ctrl([u8; CTRL_LEN]);
        let mut ctrl = Ctrl([0u8; CTRL_LEN]);
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctrl.0.as_mut_ptr().cast();
        msg.msg_controllen = ctrl.0.len();
        unsafe {
            let chdr = libc::CMSG_FIRSTHDR(&msg);
            (*chdr).cmsg_level = libc::SOL_SOCKET;
            (*chdr).cmsg_type = libc::SCM_RIGHTS;
            (*chdr).cmsg_len = libc::CMSG_LEN((2 * std::mem::size_of::<libc::c_int>()) as u32) as usize;
            std::ptr::copy_nonoverlapping(
                raw_fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(chdr),
                2 * std::mem::size_of::<libc::c_int>(),
            );
            assert_eq!(
                libc::sendmsg(client.as_raw_fd(), &msg, libc::MSG_NOSIGNAL),
                std::mem::size_of::<DmabufInitPacket>() as isize
            );
        }

        let rot = [0.0, 0.70710677, 0.0, 0.70710677];
        let pos = [0.2, 1.5, -0.3];
        let send_frame = |slot: u32, idx: u32| {
            let frame = DmabufFramePacket {
                magic: DMABUF_FRAME_MAGIC,
                generation: 7,
                slot,
                frame_index: idx,
                width: 16,
                height: 8,
                pose_flags: SHM_POSE_VALID,
                pad: 0,
                pose_rot: rot,
                pose_pos: pos,
                pad2: 0.0,
                left_gaze: [0.4, 0.6],
                right_gaze: [0.5, 0.5],
                pose_ts_ns: 123_456,
                capture_ts_ns: 789_012,
            };
            let rc = unsafe {
                libc::send(
                    client.as_raw_fd(),
                    (&frame as *const DmabufFramePacket).cast(),
                    std::mem::size_of::<DmabufFramePacket>(),
                    libc::MSG_NOSIGNAL,
                )
            };
            assert_eq!(rc, std::mem::size_of::<DmabufFramePacket>() as isize);
        };
        let recv_ack = || {
            let mut ack = DmabufAckPacket::default();
            let rc = unsafe {
                libc::recv(
                    client.as_raw_fd(),
                    (&mut ack as *mut DmabufAckPacket).cast(),
                    std::mem::size_of::<DmabufAckPacket>(),
                    0,
                )
            };
            assert_eq!(rc, std::mem::size_of::<DmabufAckPacket>() as isize);
            ack
        };

        // Frame 0: normal drop sends status = 0
        send_frame(0, 10);
        let f0 = rx.poll_next(500).expect("expected DMA-BUF frame 0");
        assert_eq!(f0.slot, 0);
        assert_eq!(f0.frame_index, 10);
        assert_eq!(f0.timestamp_ns, 789_012);
        assert_eq!(f0.left_gaze, [0.4, 0.6]);
        assert_eq!(
            f0.pose,
            Some(ShmFramePose {
                orientation: rot,
                position: pos,
                timestamp_ns: 123_456,
            })
        );
        drop(f0);
        let a0 = recv_ack();
        assert_eq!((a0.magic, a0.generation, a0.slot, a0.status), (DMABUF_ACK_MAGIC, 7, 0, 0));

        // Frame 1: mark_failed() sends status = 1 and marks receiver rejected
        send_frame(1, 11);
        let f1 = rx.poll_next(500).expect("expected DMA-BUF frame 1");
        f1.lease.mark_failed();
        drop(f1);
        let a1 = recv_ack();
        assert_eq!((a1.magic, a1.generation, a1.slot, a1.status), (DMABUF_ACK_MAGIC, 7, 1, 1));
        assert!(rx.poll_next(50).is_none());
        assert!(rx.was_rejected());

        drop(rx);
        assert!(!path.exists());
    }

    #[test]
    fn dmabuf_seqpacket_stacked_nv12_and_sync_fd_roundtrip() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        let path = std::env::temp_dir().join(format!(
            "pico-dmabuf-nv12-test-{}.sock",
            uuid::Uuid::new_v4()
        ));
        let mut rx = SteamVrDmabufReceiver::bind(path.clone()).unwrap();
        let client_raw = unsafe {
            libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0)
        };
        assert!(client_raw >= 0);
        let client = unsafe { OwnedFd::from_raw_fd(client_raw) };
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as u16;
        let bytes = path.as_os_str().as_encoded_bytes();
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr.sun_path.as_mut_ptr().cast(), bytes.len());
            assert_eq!(
                libc::connect(
                    client.as_raw_fd(),
                    (&addr as *const libc::sockaddr_un).cast(),
                    std::mem::size_of::<libc::sockaddr_un>() as u32
                ),
                0
            );
        }
        let slot_fds = [0, 1].map(|_| unsafe {
            OwnedFd::from_raw_fd(libc::memfd_create(c"pico-nv12-slot".as_ptr(), libc::MFD_CLOEXEC))
        });
        let init = DmabufInitPacket {
            magic: DMABUF_INIT_MAGIC,
            version: DMABUF_PROTOCOL_VERSION,
            generation: 9,
            slot_count: 2,
            width: 256,
            height: 64,
            drm_fourcc: DRM_FORMAT_NV12,
            pad: DMABUF_INIT_FLAG_STACKED_NV12 | DMABUF_INIT_FLAG_SYNC_FD,
            modifier: 0,
            strides: [128, 128],
            sizes: [128 * 64 * 3, 128 * 64 * 3],
        };
        let send_with_fds = |ptr: *const u8, len: usize, fds: &[i32]| {
            let mut iov = libc::iovec { iov_base: ptr.cast_mut().cast(), iov_len: len };
            let cmsg_len = unsafe { libc::CMSG_SPACE((fds.len() * std::mem::size_of::<libc::c_int>()) as u32) } as usize;
            let mut ctrl = vec![0u8; cmsg_len];
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = ctrl.as_mut_ptr().cast();
            msg.msg_controllen = ctrl.len();
            unsafe {
                let chdr = libc::CMSG_FIRSTHDR(&msg);
                (*chdr).cmsg_level = libc::SOL_SOCKET;
                (*chdr).cmsg_type = libc::SCM_RIGHTS;
                (*chdr).cmsg_len = libc::CMSG_LEN((fds.len() * std::mem::size_of::<libc::c_int>()) as u32) as usize;
                std::ptr::copy_nonoverlapping(
                    fds.as_ptr().cast::<u8>(),
                    libc::CMSG_DATA(chdr),
                    fds.len() * std::mem::size_of::<libc::c_int>(),
                );
                assert_eq!(libc::sendmsg(client.as_raw_fd(), &msg, libc::MSG_NOSIGNAL), len as isize);
            }
        };
        send_with_fds(
            (&init as *const DmabufInitPacket).cast(),
            std::mem::size_of::<DmabufInitPacket>(),
            &[slot_fds[0].as_raw_fd(), slot_fds[1].as_raw_fd()],
        );
        let fake_sync = unsafe {
            OwnedFd::from_raw_fd(libc::memfd_create(c"pico-sync-fd".as_ptr(), libc::MFD_CLOEXEC))
        };
        let frame = DmabufFramePacket {
            magic: DMABUF_FRAME_MAGIC,
            generation: 9,
            slot: 1,
            frame_index: 42,
            width: 256,
            height: 64,
            ..Default::default()
        };
        send_with_fds(
            (&frame as *const DmabufFramePacket).cast(),
            std::mem::size_of::<DmabufFramePacket>(),
            &[fake_sync.as_raw_fd()],
        );
        let got = rx.poll_next(500).expect("expected NV12 DMA-BUF frame");
        assert_eq!(got.set.drm_fourcc, DRM_FORMAT_NV12);
        assert_eq!(got.set.flags, DMABUF_INIT_FLAG_STACKED_NV12 | DMABUF_INIT_FLAG_SYNC_FD);
        assert!(got.sync_fd.is_some());
        drop(got);
        drop(rx);
        assert!(!path.exists());
    }

    #[test]
    fn shm_reader_extracts_render_time_pose_and_falls_back_on_v1() {
        use std::os::unix::fs::FileExt;
        let path = std::env::temp_dir().join(format!(
            "pico-shm-pose-test-{}.bin",
            uuid::Uuid::new_v4()
        ));
        let mut reader = SteamVrShmReader::open_path(&path).unwrap();
        let writer = OpenOptions::new().write(true).open(&path).unwrap();

        let write_header = |seq: u64, version: u32, rot: [f32; 4], pos: [f32; 3], flags: u32, ts: i64| {
            writer.write_all_at(&SHM_MAGIC.to_ne_bytes(), 0).unwrap();
            writer.write_all_at(&version.to_ne_bytes(), 4).unwrap();
            writer.write_all_at(&8u32.to_ne_bytes(), 16).unwrap(); // width
            writer.write_all_at(&4u32.to_ne_bytes(), 20).unwrap(); // height
            writer.write_all_at(&32u32.to_ne_bytes(), 24).unwrap(); // stride
            writer.write_all_at(&1u32.to_ne_bytes(), 28).unwrap(); // RGBA8
            for (i, v) in rot.iter().enumerate() {
                writer.write_all_at(&v.to_ne_bytes(), 56 + (i as u64) * 4).unwrap();
            }
            for (i, v) in pos.iter().enumerate() {
                writer.write_all_at(&v.to_ne_bytes(), 72 + (i as u64) * 4).unwrap();
            }
            writer.write_all_at(&flags.to_ne_bytes(), 84).unwrap();
            writer.write_all_at(&ts.to_ne_bytes(), 88).unwrap();
            writer.write_all_at(&seq.to_ne_bytes(), 8).unwrap();
        };

        // v2 valid pose
        let rot = [0.0, 0.70710677, 0.0, 0.70710677];
        let pos = [0.1, 1.65, -0.25];
        write_header(2, 2, rot, pos, SHM_POSE_VALID, 987_654_321);
        let (_, _, _, _, _, pose) = reader.try_read_stereo_rgba(4, 4).unwrap();
        assert_eq!(
            pose,
            Some(ShmFramePose {
                orientation: rot,
                position: pos,
                timestamp_ns: 987_654_321,
            })
        );

        // v2 with flag cleared -> None
        write_header(4, 2, rot, pos, 0, 987_654_321);
        assert_eq!(reader.try_read_stereo_rgba(4, 4).unwrap().5, None);

        // v2 with invalid quaternion norm -> None
        write_header(6, 2, [0.0; 4], pos, SHM_POSE_VALID, 987_654_321);
        assert_eq!(reader.try_read_stereo_rgba(4, 4).unwrap().5, None);

        // v1 legacy header -> None
        write_header(8, 1, rot, pos, SHM_POSE_VALID, 987_654_321);
        assert_eq!(reader.try_read_stereo_rgba(4, 4).unwrap().5, None);

        // Reuse the same two allocations across exact-size RGBA and scaled BGRA,
        // and ensure an unconsumed/duplicate sequence does not modify them.
        let mut left = vec![0xaau8; 64];
        let mut right = vec![0xbbu8; 64];
        let (lp, rp) = (left.as_ptr(), right.as_ptr());
        let mut pixels = Vec::new();
        for y in 0..4u8 {
            for x in 0..8u8 { pixels.extend_from_slice(&[x, y, 50, 90]); }
        }
        writer.write_all_at(&pixels, SHM_HEADER_SIZE as u64).unwrap();
        write_header(10, 2, rot, pos, SHM_POSE_VALID, 987_654_321);
        assert!(reader.try_read_stereo_rgba_into(4, 4, &mut left, &mut right).is_some());
        for y in 0..4usize {
            assert_eq!(&left[y*16..(y+1)*16], &pixels[y*32..y*32+16]);
            assert_eq!(&right[y*16..(y+1)*16], &pixels[y*32+16..(y+1)*32]);
        }
        assert_eq!((lp, rp), (left.as_ptr(), right.as_ptr()));
        let last = left.clone();
        assert!(reader.try_read_stereo_rgba_into(4, 4, &mut left, &mut right).is_none());
        assert_eq!(left, last);
        write_header(12, 2, rot, pos, SHM_POSE_VALID, 987_654_321);
        writer.write_all_at(&2u32.to_ne_bytes(), 28).unwrap(); // BGRA8
        assert!(reader.try_read_stereo_rgba_into(2, 2, &mut left, &mut right).is_some());
        assert_eq!(left, [50,0,0,255, 50,0,2,255, 50,2,0,255, 50,2,2,255]);
        assert_eq!(right, [50,0,4,255, 50,0,6,255, 50,2,4,255, 50,2,6,255]);
        assert_eq!((lp, rp), (left.as_ptr(), right.as_ptr()));

        drop(writer);
        drop(reader);
        let _ = std::fs::remove_file(&path);
    }
}
