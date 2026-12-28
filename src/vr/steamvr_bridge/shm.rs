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

    /// Fully overwrites both caller-owned buffers on a successful seqlock read.
    /// Keeping the Vec length between frames avoids reallocation/zero-fill.
    pub(in crate::vr) fn try_read_stereo_rgba_into(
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
