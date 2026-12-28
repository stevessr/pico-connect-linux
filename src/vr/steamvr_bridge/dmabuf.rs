use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tracing::{debug, warn};

use super::protocol::{
    DMABUF_ACK_MAGIC, DMABUF_FRAME_MAGIC, DMABUF_INIT_FLAG_STACKED_NV12, DMABUF_INIT_MAGIC,
    DMABUF_PROTOCOL_VERSION, DMABUF_SLOTS, DRM_FORMAT_NV12, DmabufAckPacket, DmabufFramePacket,
    DmabufInitPacket, SHM_POSE_VALID, ShmFramePose,
};

/// Attach an explicit writer `sync_file` onto a DMA-BUF so Intel i915/xe waits
/// GPU-to-GPU before reading. Falls back to a bounded CPU `poll()` if ioctl fails.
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

struct DmabufAckChannel {
    fd: std::os::fd::OwnedFd,
    rejected: std::sync::atomic::AtomicBool,
}

impl DmabufAckChannel {
    fn new(fd: std::os::fd::OwnedFd) -> Self {
        Self {
            fd,
            rejected: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn send_ack(&self, generation: u32, slot: u32, status: u32) {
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

    fn reject(&self, generation: u32, slot: u32) {
        self.rejected.store(true, Ordering::Release);
        self.send_ack(generation, slot, 1);
    }

    fn is_rejected(&self) -> bool {
        self.rejected.load(Ordering::Acquire)
    }
}

pub(crate) struct DmabufSlotLease {
    ack: Arc<DmabufAckChannel>,
    generation: u32,
    slot: u32,
    failed: std::sync::atomic::AtomicBool,
}

impl DmabufSlotLease {
    pub(crate) fn mark_failed(&self) {
        self.failed.store(true, Ordering::Release);
        self.ack.reject(self.generation, self.slot);
    }
}

impl Drop for DmabufSlotLease {
    fn drop(&mut self) {
        let status = u32::from(self.failed.load(Ordering::Acquire));
        if status == 0 {
            self.ack.send_ack(self.generation, self.slot, 0);
        }
    }
}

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

pub(crate) struct SteamVrDmabufReceiver {
    listener: std::os::fd::OwnedFd,
    path: PathBuf,
    bound_id: Option<(u64, u64)>,
    client: Option<std::os::fd::OwnedFd>,
    ack: Option<Arc<DmabufAckChannel>>,
    current_set: Option<Arc<DmabufSlotSet>>,
    rejected: bool,
}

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
