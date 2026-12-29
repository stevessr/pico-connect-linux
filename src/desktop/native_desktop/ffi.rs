//! PipeWire frame descriptors, DMA-BUF slot cache, native FFI bindings, and NVENC reader pipeline.
use std::ffi::c_void;
use std::sync::{Arc, atomic::{AtomicU8, Ordering}};
use std::time::{Duration, Instant};
use anyhow::{Result, bail};
use tokio::sync::watch;
use bytes::BytesMut;
use crate::desktop::capture::{DESKTOP_AU_SLAB_BYTES, package_desktop_au_slice_into};
use crate::media::{dynamic_packet::VideoPacketFormat, encoder::is_desktop_keyframe_au};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;

#[repr(C)]
#[derive(Clone, Copy)]
pub(in crate::desktop) struct PwFrame {
    pub(in crate::desktop) pixels: *const u8,
    pub(in crate::desktop) len: usize,
    pub(in crate::desktop) width: u32,
    pub(in crate::desktop) height: u32,
    pub(in crate::desktop) stride: u32,
    pub(in crate::desktop) fourcc: u32,
    pub(in crate::desktop) modifier: u64,
    pub(in crate::desktop) offset: u32,
    pub(in crate::desktop) fd: i32,
    pub(in crate::desktop) damage: i32,
    pub(in crate::desktop) num_planes: u32,
    pub(in crate::desktop) plane_fds: [i32; 4],
    pub(in crate::desktop) plane_strides: [u32; 4],
    pub(in crate::desktop) plane_offsets: [u32; 4],
}

impl PwFrame {
    pub(in crate::desktop) fn empty() -> Self {
        Self {
            pixels: std::ptr::null(),
            len: 0,
            width: 0,
            height: 0,
            stride: 0,
            fourcc: 0,
            modifier: 0,
            offset: 0,
            fd: -1,
            damage: -1,
            num_planes: 0,
            plane_fds: [-1; 4],
            plane_strides: [0; 4],
            plane_offsets: [0; 4],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::desktop) struct DmabufPlaneKey {
    pub(super) len: u8,
    pub(super) planes: [(u64, u64, u32); 4],
}

impl DmabufPlaneKey {
    pub(in crate::desktop) fn plane_layout(f: &PwFrame) -> (usize, [i32; 4], [u32; 4], [u32; 4]) {
        if f.num_planes >= 1 {
            let n = (f.num_planes as usize).min(4);
            (n, f.plane_fds, f.plane_strides, f.plane_offsets)
        } else {
            (1, [f.fd, -1, -1, -1], [f.stride, 0, 0, 0], [f.offset, 0, 0, 0])
        }
    }

    pub(in crate::desktop) fn from_frame(f: &PwFrame) -> Result<Self> {
        let (n, fds, _, offsets) = Self::plane_layout(f);
        let mut planes = [(0u64, 0u64, 0u32); 4];
        for (p, entry) in planes.iter_mut().take(n).enumerate() {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fds[p], &mut st) } != 0 {
                bail!("{}", crate::i18n::tr("DMA-BUF fstat failed", "DMA-BUF fstat 调用失败"));
            }
            *entry = (st.st_dev, st.st_ino, offsets[p]);
        }
        Ok(Self { len: n as u8, planes })
    }

    /// Allocation-ID key for owned Wayland screencopy ring buffers (avoids per-frame `fstat`).
    /// Sentinel `len = 0x80` cannot collide with `from_frame` keys (`len` in `1..=4`).
    #[inline]
    pub(in crate::desktop) const fn from_allocation(allocation: u64) -> Self {
        Self {
            len: 0x80,
            planes: [(allocation, 0, 0), (0, 0, 0), (0, 0, 0), (0, 0, 0)],
        }
    }
}

pub(in crate::desktop) struct DmabufSlotCache<const N: usize> {
    entries: [(DmabufPlaneKey, usize); N],
    len: usize,
}

impl<const N: usize> DmabufSlotCache<N> {
    pub(in crate::desktop) const fn new() -> Self {
        Self {
            entries: [(DmabufPlaneKey { len: 0, planes: [(0, 0, 0); 4] }, 0); N],
            len: 0,
        }
    }

    pub(in crate::desktop) fn len(&self) -> usize {
        self.len
    }

    pub(in crate::desktop) fn get(&self, key: DmabufPlaneKey) -> Option<usize> {
        self.entries[..self.len]
            .iter()
            .find_map(|&(k, slot)| (k == key).then_some(slot))
    }

    pub(in crate::desktop) fn insert(&mut self, key: DmabufPlaneKey, slot: usize) {
        for entry in &mut self.entries[..self.len] {
            if entry.1 == slot {
                entry.0 = key;
                return;
            }
        }
        if self.len < N {
            self.entries[self.len] = (key, slot);
            self.len += 1;
        }
    }
}

type PicoNvencBitstreamCb = unsafe extern "C" fn(*const u8, usize, i32, *mut c_void);

unsafe extern "C" {
    pub(super) fn pico_pw_open(fd: i32, node: u32, fps: u32,
        bgra: *const u64, bgra_count: usize, rgba: *const u64, rgba_count: usize) -> *mut c_void;
    pub(super) fn pico_pw_pool_buffers(p: *mut c_void) -> u32;
    pub(super) fn pico_pw_next_slot(p: *mut c_void, timeout: i32, slot: i32, frame: *mut PwFrame) -> i32;
    pub(super) fn pico_pw_release_slot(p: *mut c_void, slot: i32);
    pub(super) fn pico_pw_last_damage(p: *mut c_void, x: *mut u32, y: *mut u32, w: *mut u32, h: *mut u32) -> i32;
    pub(super) fn pico_pw_input_color(p: *mut c_void) -> u32;
    fn pico_pw_close(p: *mut c_void);
    pub(super) fn pico_nvenc_open_rgb(uuid: *const u8, width: u32, height: u32, stride: u32,
        fps: u32, codec: u32, kbps: u32, abgr: u32) -> *mut c_void;
    pub(super) fn pico_nvenc_upload_rgb(p: *mut c_void, pixels: *const u8, len: usize) -> i32;
    pub(super) fn pico_nvenc_open(uuid: *const u8, fd: i32, alloc: u64, size: u64,
        width: u32, height: u32, pitch: u32, fps: u32, codec: u32, kbps: u32, limited: u32,
        bit_depth_10: u32, quality_tier: u32, cuda_sched: i32, io_streams: i32, intra_refresh: i32,
        error: *mut std::ffi::c_char, error_len: usize) -> *mut c_void;
    #[allow(dead_code)]
    pub(super) fn pico_nvenc_ada_convert(p: *mut c_void, pixels: *const u8, len: usize,
        active_w: u32, src_w: u32, src_h: u32, src_pitch: u32, transform: u32,
        is_rgb: u32, invert_y: u32, slot: u32) -> i32;
    pub(super) fn pico_nvenc_ada_convert_band(p: *mut c_void, pixels: *const u8, len: usize,
        active_w: u32, src_w: u32, src_h: u32, src_pitch: u32, transform: u32,
        is_rgb: u32, invert_y: u32, slot: u32, dirty_y0: u32, dirty_y1: u32) -> i32;
    #[cfg(test)]
    pub(super) fn pico_nvenc_ada_convert_dmabuf(p: *mut c_void, dmabuf_fd: i32, dmabuf_len: usize, offset: u32,
        active_w: u32, src_w: u32, src_h: u32, src_pitch: u32, transform: u32,
        is_rgb: u32, invert_y: u32, slot: u32) -> i32;
    pub(super) fn pico_nvenc_ada_convert_dmabuf_band(p: *mut c_void, dmabuf_fd: i32, dmabuf_len: usize, offset: u32,
        active_w: u32, src_w: u32, src_h: u32, src_pitch: u32, transform: u32,
        is_rgb: u32, invert_y: u32, slot: u32, dirty_y0: u32, dirty_y1: u32) -> i32;
    pub(super) fn pico_nvenc_ada_sync_slot(p: *mut c_void, slot: u32) -> i32;
    #[cfg(test)]
    pub(super) fn pico_nvenc_wc_memcpy(dst: *mut c_void, src: *const c_void, len: usize);
    pub(super) fn pico_nvenc_bitrate(p: *mut c_void, kbps: u32) -> i32;
    pub(super) fn pico_nvenc_intra_refresh_active(p: *mut c_void) -> i32;
    pub(super) fn pico_nvenc_temporal_aq_active(p: *mut c_void) -> i32;
    pub(super) fn pico_nvenc_active_slices(p: *mut c_void) -> u32;
    pub(super) fn pico_nvenc_io_streams_bound(p: *mut c_void) -> i32;
    pub(super) fn pico_nvenc_import_slot(p: *mut c_void, fd: i32, allocation: u64, bytes: u64) -> i32;
    pub(super) fn pico_nvenc_import_timeline(p: *mut c_void, slot: u32, fd: i32) -> i32;
    pub(super) fn pico_nvenc_enable_snapshot(p: *mut c_void) -> i32;
    pub(super) fn pico_nvenc_copy_snapshot(p: *mut c_void) -> i32;
    fn pico_nvenc_encode_cb(p: *mut c_void, slot: u32, idr: i32, cb: PicoNvencBitstreamCb, user: *mut c_void) -> i32;
    fn pico_nvenc_encode_cb_timeline(p: *mut c_void, slot: u32, idr: i32, wait_val: u64, signal_val: u64, cb: PicoNvencBitstreamCb, user: *mut c_void) -> i32;
    #[cfg(test)]
    pub(super) fn pico_nvenc_slot_frame(p: *mut c_void, slot: u32, idr: i32, data: *mut *const u8, len: *mut usize) -> i32;
    fn pico_nvenc_close(p: *mut c_void);
}

struct EncodedAuState<'a> {
    slab: &'a mut BytesMut,
    package: VideoPacketFormat,
    frame_index: u32,
    codec: VideoCodecType,
    pkt: Option<bytes::Bytes>,
    keyframe: bool,
    too_large: bool,
}

unsafe extern "C" fn on_nvenc_bitstream(
    data: *const u8,
    len: usize,
    _nv_idr: i32,
    user: *mut c_void,
) {
    let state = unsafe { &mut *(user.cast::<EncodedAuState<'_>>()) };
    if data.is_null() || len == 0 || len > 16 * 1024 * 1024 {
        state.too_large = len > 16 * 1024 * 1024;
        return;
    }
    let au = unsafe { std::slice::from_raw_parts(data, len) };
    state.keyframe = is_desktop_keyframe_au(state.codec, au);
    state.pkt = Some(package_desktop_au_slice_into(
        state.slab,
        state.package,
        state.frame_index,
        au,
    ));
}

#[cfg(test)]
pub(super) fn encode_nvenc_slot(
    ptr: *mut c_void,
    slot: u32,
    idr: bool,
    package: VideoPacketFormat,
    frame_index: u32,
    codec: VideoCodecType,
) -> Result<(bytes::Bytes, bool)> {
    let mut slab = BytesMut::new();
    encode_nvenc_slot_into(&mut slab, ptr, slot, idr, package, frame_index, codec)
}

pub(super) fn encode_nvenc_slot_into(
    slab: &mut BytesMut,
    ptr: *mut c_void,
    slot: u32,
    idr: bool,
    package: VideoPacketFormat,
    frame_index: u32,
    codec: VideoCodecType,
) -> Result<(bytes::Bytes, bool)> {
    encode_nvenc_slot_timeline_into(slab, ptr, slot, idr, 0, 0, package, frame_index, codec)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn encode_nvenc_slot_timeline(
    ptr: *mut c_void,
    slot: u32,
    idr: bool,
    wait_val: u64,
    signal_val: u64,
    package: VideoPacketFormat,
    frame_index: u32,
    codec: VideoCodecType,
) -> Result<(bytes::Bytes, bool)> {
    let mut slab = BytesMut::new();
    encode_nvenc_slot_timeline_into(
        &mut slab,
        ptr,
        slot,
        idr,
        wait_val,
        signal_val,
        package,
        frame_index,
        codec,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn encode_nvenc_slot_timeline_into(
    slab: &mut BytesMut,
    ptr: *mut c_void,
    slot: u32,
    idr: bool,
    wait_val: u64,
    signal_val: u64,
    package: VideoPacketFormat,
    frame_index: u32,
    codec: VideoCodecType,
) -> Result<(bytes::Bytes, bool)> {
    let mut state = EncodedAuState {
        slab,
        package,
        frame_index,
        codec,
        pkt: None,
        keyframe: false,
        too_large: false,
    };
    let rc = unsafe {
        if wait_val > 0 || signal_val > 0 {
            pico_nvenc_encode_cb_timeline(
                ptr,
                slot,
                i32::from(idr),
                wait_val,
                signal_val,
                on_nvenc_bitstream,
                (&raw mut state).cast(),
            )
        } else {
            pico_nvenc_encode_cb(
                ptr,
                slot,
                i32::from(idr),
                on_nvenc_bitstream,
                (&raw mut state).cast(),
            )
        }
    };
    if rc == 0 || state.too_large {
        bail!("{}", crate::i18n::tr("native NVENC failed to produce a complete access unit", "原生 NVENC 未能生成完整访问单元"));
    }
    let pkt = state.pkt.ok_or_else(|| {
        anyhow::anyhow!("{}", crate::i18n::tr("native NVENC failed to produce a complete access unit", "原生 NVENC 未能生成完整访问单元"))
    })?;
    if idr && !state.keyframe {
        bail!("{}", crate::i18n::tr("NVENC failed forced IDR", "NVENC 未能生成强制 IDR 帧"));
    }
    Ok((pkt, state.keyframe))
}

pub(super) struct Capture(pub(super) *mut c_void);
impl Drop for Capture { fn drop(&mut self) { unsafe { pico_pw_close(self.0) } } }

pub(super) struct Encoder(pub(super) *mut c_void);
impl Drop for Encoder { fn drop(&mut self) { unsafe { pico_nvenc_close(self.0) } } }

// One job and one completion per active screen. In zero-copy mode the
// reader owns the selected shared surface until completion; the capture
// worker may write only the other surface. Join before releasing GPU memory.
pub(super) struct EncodeJob {
    pub(super) channel: u8,
    pub(super) idr: bool,
    pub(super) index: u32,
    pub(super) fps: u32,
    pub(super) conversion_us: Option<u64>,
    pub(super) snapshot_us: u64,
    pub(super) slot: usize,
    pub(super) wait_val: u64,
    pub(super) signal_val: u64,
}

pub(super) fn conversion_slot(zero_copy: bool, in_flight: bool, encoding_slot: usize, latest_slot: usize) -> usize {
    if !zero_copy { 0 } else if in_flight { 1 - encoding_slot } else { latest_slot }
}

pub(super) struct EncodeDone {
    pub(super) channel: u8,
    pub(super) keyframe: bool,
    pub(super) accepted: bool,
    pub(super) bytes: u64,
    pub(super) elapsed_us: u64,
    pub(super) conversion_us: Option<u64>,
    pub(super) snapshot_us: u64,
}

pub(super) struct Pipeline {
    jobs: Option<std::sync::mpsc::SyncSender<EncodeJob>>,
    done: std::sync::mpsc::Receiver<Result<EncodeDone>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Pipeline {
    pub(super) fn start(
        enc: &Encoder,
        sender: PeerSender,
        channel: Arc<AtomicU8>,
        stop: watch::Receiver<bool>,
        package: VideoPacketFormat,
        codec: VideoCodecType,
    ) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<EncodeJob>(1);
        // At most one pending job, so completion never blocks teardown.
        let (done_tx, done) = std::sync::mpsc::channel();
        let address = enc.0 as usize;
        let thread = std::thread::Builder::new().name("pico-nvenc-reader".into()).spawn(move || {
            crate::thread_sched::configure_realtime_media_thread("nvenc-reader");
            let ptr = address as *mut c_void;
            let mut pkt_slab = BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);
            while let Ok(job) = rx.recv() {
                let start = Instant::now();
                let encoded = encode_nvenc_slot_timeline_into(&mut pkt_slab, ptr, job.slot as u32, job.idr, job.wait_val, job.signal_val, package, job.index, codec);
                let elapsed_us = start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                let result = encoded.map(|(pkt, keyframe)| {
                    let bytes = pkt.len() as u64;
                    sender.record_desktop_encode_us(job.channel, elapsed_us);
                    let accepted = !*stop.borrow() && channel.load(Ordering::Acquire) == job.channel &&
                        sender.try_send_native_desktop_frame(job.channel, pkt, keyframe, job.fps);
                    EncodeDone {
                        channel: job.channel,
                        keyframe,
                        accepted,
                        bytes,
                        elapsed_us,
                        conversion_us: job.conversion_us,
                        snapshot_us: job.snapshot_us,
                    }
                });
                if done_tx.send(result).is_err() { break; }
            }
        })?;
        Ok(Self { jobs: Some(tx), done, thread: Some(thread) })
    }

    pub(super) fn submit(&self, job: EncodeJob) -> Result<()> {
        self.jobs.as_ref().ok_or_else(|| anyhow::anyhow!("pipeline closed"))?
            .try_send(job).map_err(|_| anyhow::anyhow!("pipeline slot occupied"))
    }

    pub(super) fn poll(&self) -> Result<Option<EncodeDone>> {
        match self.done.try_recv() {
            Ok(r) => r.map(Some),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => bail!("NVENC reader stopped"),
        }
    }

    pub(super) fn poll_timeout(&self, timeout: Duration) -> Result<Option<EncodeDone>> {
        match self.done.recv_timeout(timeout) {
            Ok(r) => r.map(Some),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => bail!("NVENC reader stopped"),
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}
