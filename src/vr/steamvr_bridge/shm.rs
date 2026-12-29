use std::fs::OpenOptions;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::mpsc;

use super::protocol::{
    SHM_HEADER_SIZE, SHM_MAGIC, SHM_POSE_VALID, SHM_SLOT_CAPACITY, SHM_TOTAL_SIZE, ShmFrameHeader,
    ShmFramePose, shm_frame_path,
};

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

    pub(in crate::vr) fn open_path(path: &std::path::Path) -> anyhow::Result<Self> {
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

    /// Fast check whether the SHM header holds a sequence number we have not yet consumed.
    pub(in crate::vr) fn has_new_frame(&self) -> bool {
        let hdr_ptr = self.ptr as *const ShmFrameHeader;
        let magic = unsafe { std::ptr::read_volatile(&(*hdr_ptr).magic) };
        if magic != SHM_MAGIC {
            return false;
        }
        let seq = unsafe { (*hdr_ptr).seq.load(Ordering::Acquire) };
        seq != 0 && seq != self.last_seq
    }

    /// Fully overwrites both caller-owned buffers on a successful seqlock read.
    /// Keeping the Vec length between frames avoids reallocation/zero-fill.
    pub(in crate::vr) fn try_read_stereo_rgba_into(
        &mut self, dst_w: usize, dst_h: usize, left: &mut Vec<u8>, right: &mut Vec<u8>,
    ) -> Option<(i64, [f32; 2], [f32; 2], Option<ShmFramePose>)> {
        const ODD_SPIN_ITERS: usize = 48;
        const ODD_YIELD_ITERS: usize = 6;
        const ODD_SLEEP_ITERS: usize = 20;
        const ODD_SLEEP_DURATION: Duration = Duration::from_micros(75);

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
            let mut seq1 = hdr.seq.load(Ordering::Acquire);
            if seq1 == 0 || seq1 == self.last_seq {
                return None;
            }
            if (seq1 & 1) == 1 {
                let mut spins = 0;
                let mut yields = 0;
                let mut sleeps = 0;
                while (seq1 & 1) == 1 {
                    if spins < ODD_SPIN_ITERS {
                        std::hint::spin_loop();
                        spins += 1;
                    } else if yields < ODD_YIELD_ITERS {
                        std::thread::yield_now();
                        yields += 1;
                    } else if sleeps < ODD_SLEEP_ITERS {
                        std::thread::sleep(ODD_SLEEP_DURATION);
                        sleeps += 1;
                    } else {
                        return None;
                    }
                    seq1 = hdr.seq.load(Ordering::Acquire);
                    if seq1 == 0 || seq1 == self.last_seq {
                        return None;
                    }
                }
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

            if eye_src_w == dst_w && src_h == dst_h {
                if !is_bgra {
                    for y in 0..dst_h {
                        let s_off = y * stride;
                        let d_off = y * row_bytes;
                        left[d_off..d_off + row_bytes]
                            .copy_from_slice(&pixels[s_off..s_off + row_bytes]);
                        right[d_off..d_off + row_bytes]
                            .copy_from_slice(&pixels[s_off + row_bytes..s_off + row_bytes * 2]);
                    }
                } else {
                    #[inline]
                    fn bgra_to_rgba_opaque_row(src: &[u8], dst: &mut [u8]) {
                        let s_chunks = src.chunks_exact(16);
                        let d_chunks = dst.chunks_exact_mut(16);
                        let s_rem = s_chunks.remainder();
                        for (sc, dc) in s_chunks.zip(d_chunks) {
                            for k in 0..4 {
                                let off = k * 4;
                                let p = u32::from_le_bytes([sc[off], sc[off + 1], sc[off + 2], sc[off + 3]]);
                                let out = (p & 0x0000_FF00)
                                    | ((p >> 16) & 0x0000_00FF)
                                    | ((p & 0x0000_00FF) << 16)
                                    | 0xFF00_0000;
                                dc[off..off + 4].copy_from_slice(&out.to_le_bytes());
                            }
                        }
                        let done = src.len() - s_rem.len();
                        for (s, d) in s_rem.chunks_exact(4).zip(dst[done..].chunks_exact_mut(4)) {
                            d[0] = s[2];
                            d[1] = s[1];
                            d[2] = s[0];
                            d[3] = 255;
                        }
                    }
                    for y in 0..dst_h {
                        let s_off = y * stride;
                        let d_off = y * row_bytes;
                        let src_l = &pixels[s_off..s_off + row_bytes];
                        let src_r = &pixels[s_off + row_bytes..s_off + row_bytes * 2];
                        bgra_to_rgba_opaque_row(src_l, &mut left[d_off..d_off + row_bytes]);
                        bgra_to_rgba_opaque_row(src_r, &mut right[d_off..d_off + row_bytes]);
                    }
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
