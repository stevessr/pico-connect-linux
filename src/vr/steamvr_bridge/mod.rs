//! SteamVR Linux OpenVR Driver (`driver_pico_linux.so`) & ALVR-style Vulkan Capture Layer
//! (`libpico_vulkan_layer.so`) IPC bridge.
//!
//! Uses `$HOME/.local/share/pico-connect-linux/` so both NixOS host processes and Steam's
//! bubblewrap FHS / `uu-netns` sandbox share the exact same path sockets and shared memory files:
//! - `vr-bridge.sock`: binary datagram/framed Unix path socket for 6DoF poses, controller inputs,
//!   FOV/IPD -> `vrserver`, and haptic vibrations <- `vrserver`.
//! - `vr-frames.shm`: mmap shared memory triple-buffer written by `libpico_vulkan_layer.so`
//!   inside `vrcompositor` and read by our NVENC encoder!

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};

use crate::proto::ps_rpc::{ControllerVibrationEvent, SideType};
use crate::vr::session::VrTrackingHub;

#[cfg(any(native_qsv, native_vpl, test))]
mod dmabuf;
mod protocol;
mod shm;

#[cfg(any(native_qsv, native_vpl))]
pub(crate) use dmabuf::{DmabufSlotLease, DmabufSlotSet, import_dmabuf_write_sync_fd};
#[cfg(any(native_qsv, native_vpl, test))]
pub(crate) use dmabuf::SteamVrDmabufReceiver;
pub(crate) use protocol::battery_fraction;
pub use protocol::{
    BODY_TRACKER_COUNT, BRIDGE_MAGIC, BRIDGE_VERSION, BridgeBodyTrackerData, BridgeHandData,
    BridgeHapticPacket, BridgeTrackingPacket, DMABUF_ACK_MAGIC, DMABUF_FRAME_MAGIC,
    DMABUF_INIT_FLAG_STACKED_NV12, DMABUF_INIT_FLAG_SYNC_FD, DMABUF_INIT_MAGIC,
    DMABUF_PROTOCOL_VERSION, DMABUF_SLOTS, DP_STATUS_MAGIC, DRM_FORMAT_NV12, DmabufAckPacket,
    DmabufFramePacket, DmabufInitPacket, ENCODED_MAGIC, EncodedEyePacketHeader, SHM_HEADER_SIZE,
    SHM_MAGIC, SHM_MAX_H, SHM_MAX_W, SHM_POSE_VALID, SHM_SLOT_CAPACITY, SHM_TOTAL_SIZE,
    ShmFrameHeader, ShmFramePose, bridge_socket_path, dmabuf_socket_path, encoded_socket_path,
    pico_data_dir, shm_frame_path,
};
pub use shm::{SteamVrShmReader, StereoFrameChannels, StereoRgba};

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
                                let keepalive = tokio::time::sleep(Duration::from_millis(50));
                                tokio::pin!(keepalive);
                                let mut first_send = true;
                                loop {
                                    if !first_send {
                                        keepalive.as_mut().reset(
                                            tokio::time::Instant::now() + Duration::from_millis(50),
                                        );
                                        tokio::select! {
                                            res = conn_stop.changed() => {
                                                if res.is_err() || *conn_stop.borrow() {
                                                    break;
                                                }
                                            }
                                            _ = notify.notified() => {}
                                            _ = &mut keepalive => {}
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

#[cfg(test)]
mod tests;
