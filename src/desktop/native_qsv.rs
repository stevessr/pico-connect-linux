//! Wayland GBM -> VA VPP -> QSV. All live GPU handles belong to one worker.
use super::{
    capture::package_desktop_au_slice_timed,
    native_screencopy::{Capture, OutputUnavailable, QsvFrame},
};
use crate::{
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{VideoEncoderConfig, is_desktop_keyframe_au},
    },
    proto::ps_rpc::video_codec_config::VideoCodecType,
    transport::tcp::PeerSender,
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::fd::AsRawFd,
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info};

unsafe extern "C" {
    fn pico_qsv_open(
        node: *const c_char,
        w: u32,
        h: u32,
        pad: u32,
        rotation: u32,
        hevc: i32,
        fps: i32,
        kbps: i32,
        bt601: i32,
        full: i32,
        p010: i32,
        low_power: i32,
        tile_cols: i32,
        error: *mut c_char,
    ) -> *mut c_void;
    fn pico_qsv_sync_slot(s: *mut c_void, slot: i32, error: *mut c_char) -> i32;
    fn pico_qsv_bind_slot(
        s: *mut c_void,
        slot: i32,
        fd: i32,
        w: u32,
        h: u32,
        stride: u32,
        drm: u32,
        modifier: u64,
        error: *mut c_char,
    ) -> i32;
    fn pico_qsv_bind_slot_crop(
        s: *mut c_void,
        slot: i32,
        fd: i32,
        w: u32,
        h: u32,
        stride: u32,
        drm: u32,
        modifier: u64,
        src_x: u32,
        src_y: u32,
        src_w: u32,
        src_h: u32,
        error: *mut c_char,
    ) -> i32;
    fn pico_qsv_bind_slot_planes(
        s: *mut c_void,
        slot: i32,
        num_planes: u32,
        fds: *const i32,
        strides: *const u32,
        offsets: *const u32,
        w: u32,
        h: u32,
        drm: u32,
        modifier: u64,
        src_x: u32,
        src_y: u32,
        src_w: u32,
        src_h: u32,
        error: *mut c_char,
    ) -> i32;
    fn pico_qsv_bind_slot_nv12(
        s: *mut c_void,
        slot: i32,
        fd: i32,
        eye_w: u32,
        eye_h: u32,
        pitch: u32,
        eye_offset: u32,
        total_size: u32,
        error: *mut c_char,
    ) -> i32;
    fn pico_qsv_vpp(s: *mut c_void, slot: i32, error: *mut c_char) -> *mut c_void;
    fn pico_qsv_surface_free(surface: *mut c_void);
    fn pico_qsv_encode(
        s: *mut c_void,
        surface: *mut c_void,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    fn pico_qsv_encode_rgb0(
        s: *mut c_void,
        src: *const u8,
        len: usize,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    fn pico_qsv_close(s: *mut c_void);
}

struct QsvSurface(*mut c_void);
// SAFETY: AVFrame GPU surface references are ref-counted and thread-safe to pass
// from the VA VPP producer thread to the QSV encoder thread.
unsafe impl Send for QsvSurface {}
impl Drop for QsvSurface {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { pico_qsv_surface_free(self.0) };
        }
    }
}
impl QsvSurface {
    fn into_raw(mut self) -> *mut c_void {
        let p = self.0;
        self.0 = std::ptr::null_mut();
        p
    }
}

struct Encoder {
    raw: *mut c_void,
    inputs: [Option<u64>; 2],
    #[cfg(test)]
    bindings: usize,
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { pico_qsv_close(self.raw) }
    }
}

impl Encoder {
    fn open(
        cfg: &VideoEncoderConfig,
        pad: u32,
        rotation: u32,
        low_power: bool,
        tile_cols: u32,
    ) -> Result<Self> {
        Self::open_at_rate(
            cfg, pad, rotation, low_power, tile_cols,
            cfg.bitrate_kbps.clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS),
        )
    }

    fn open_at_rate(
        cfg: &VideoEncoderConfig,
        pad: u32,
        rotation: u32,
        low_power: bool,
        tile_cols: u32,
        kbps: u32,
    ) -> Result<Self> {
        ensure!(
            rotation < 4
                && cfg.width <= 8192
                && cfg.height <= 8192
                && pad <= 64
                && (15..=crate::refresh_rate::MAX_DESKTOP_FPS).contains(&cfg.fps)
                && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
                && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265),
            "unsupported QSV mode"
        );
        let node = CString::new(cfg.device.as_deref().context("missing QSV node")?)?;
        let mut error = [0; 256];
        let ptr = unsafe {
            pico_qsv_open(
                node.as_ptr(),
                cfg.width,
                cfg.height,
                pad,
                rotation,
                i32::from(cfg.codec == VideoCodecType::KH265),
                cfg.fps as i32,
                kbps as i32,
                i32::from(cfg.qsv_color.bt601),
                i32::from(cfg.qsv_color.full_range),
                i32::from(cfg.bit_depth_10),
                i32::from(low_power),
                tile_cols as i32,
                error.as_mut_ptr(),
            )
        };
        ensure!(
            !ptr.is_null(),
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(Self {
            raw: ptr,
            inputs: [None, None],
            #[cfg(test)]
            bindings: 0,
        })
    }

    fn sync_slot(&mut self, slot: usize) -> Result<()> {
        ensure!(slot < 2, "invalid QSV slot");
        let mut error = [0; 256];
        let rc = unsafe { pico_qsv_sync_slot(self.raw, slot as i32, error.as_mut_ptr()) };
        ensure!(
            rc == 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(())
    }

    fn vpp(&mut self, frame: &QsvFrame<'_>) -> Result<QsvSurface> {
        ensure!(frame.slot < 2, "invalid QSV slot");
        let mut error = [0; 256];
        // Rebind only when capture has replaced its backing allocation in this slot.
        if self.inputs[frame.slot] != Some(frame.allocation) {
            let rc = unsafe {
                pico_qsv_bind_slot(
                    self.raw,
                    frame.slot as i32,
                    frame.fd.as_raw_fd(),
                    frame.width,
                    frame.height,
                    frame.stride,
                    frame.fourcc,
                    frame.modifier,
                    error.as_mut_ptr(),
                )
            };
            ensure!(
                rc == 0,
                "{}",
                unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
            );
            self.inputs[frame.slot] = Some(frame.allocation);
            #[cfg(test)]
            {
                self.bindings += 1;
            }
        }
        let surface = unsafe { pico_qsv_vpp(self.raw, frame.slot as i32, error.as_mut_ptr()) };
        ensure!(
            !surface.is_null(),
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(QsvSurface(surface))
    }

    fn prepare_surface(&mut self, frame: &QsvFrame<'_>) -> Result<(QsvSurface, u64, Instant)> {
        let at = Instant::now();
        let surface = self.vpp(frame)?;
        let vpp_us = at.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        Ok((surface, vpp_us, at))
    }

    // Synchronous helper used when PICO_QSV_PIPELINE=0 and in tests.
    // The returned slice belongs to this encoder until the next encode call.
    #[cfg(test)]
    fn encode(&mut self, frame: Option<&QsvFrame<'_>>, idr: bool) -> Result<Option<&[u8]>> {
        Ok(self.encode_packet(frame, idr)?.map(|(_, bytes)| bytes))
    }

    fn encode_packet(&mut self, frame: Option<&QsvFrame<'_>>, idr: bool) -> Result<Option<(i64, &[u8])>> {
        let surface = match frame {
            Some(f) => Some(self.vpp(f)?),
            None => None,
        };
        let mut error = [0; 256];
        let mut data = std::ptr::null();
        let mut pts = -1;
        let raw_surface = surface.map_or(std::ptr::null_mut(), QsvSurface::into_raw);
        let n = unsafe {
            pico_qsv_encode(
                self.raw,
                raw_surface,
                i32::from(idr),
                &mut data,
                &mut pts,
                error.as_mut_ptr(),
            )
        };
        ensure!(
            n >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        if n == 0 {
            if let Some(f) = frame {
                self.sync_slot(f.slot)?;
            }
            return Ok(None);
        }
        ensure!(
            !data.is_null() && n <= 16 * 1024 * 1024,
            "invalid QSV packet"
        );
        Ok(Some((pts, unsafe { std::slice::from_raw_parts(data, n as usize) })))
    }
}

/// Owned exclusively by one SteamVR eye worker. No GBM capture handles.
pub(crate) struct VrQsv(Encoder);

impl VrQsv {
    pub(crate) fn open(cfg: &VideoEncoderConfig) -> Result<Self> {
        ensure!((500..=1_000_000).contains(&cfg.bitrate_kbps), "invalid VR QSV rate");
        if low_power_enabled(cfg) {
            match Encoder::open_at_rate(cfg, 0, 0, true, 0, cfg.bitrate_kbps) {
                Ok(enc) => return Ok(Self(enc)),
                Err(err) => {
                    debug!(%err, "VR QSV low_power unavailable; retrying standard QSV");
                }
            }
        }
        Encoder::open_at_rate(cfg, 0, 0, false, 0, cfg.bitrate_kbps).map(Self)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bind_dmabuf_slot(
        &mut self,
        slot: usize,
        fd: std::os::fd::RawFd,
        width: u32,
        height: u32,
        stride: u32,
        drm_fourcc: u32,
        modifier: u64,
        crop: (u32, u32, u32, u32),
    ) -> Result<()> {
        ensure!(slot < 2, "invalid QSV slot");
        let mut error = [0; 256];
        let rc = unsafe {
            pico_qsv_bind_slot_crop(
                self.0.raw,
                slot as i32,
                fd,
                width,
                height,
                stride,
                drm_fourcc,
                modifier,
                crop.0,
                crop.1,
                crop.2,
                crop.3,
                error.as_mut_ptr(),
            )
        };
        ensure!(
            rc == 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        self.0.inputs[slot] = None;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bind_dmabuf_nv12_slot(
        &mut self,
        slot: usize,
        fd: std::os::fd::RawFd,
        eye_w: u32,
        eye_h: u32,
        pitch: u32,
        eye_offset: u32,
        total_size: u32,
    ) -> Result<()> {
        ensure!(slot < 2, "invalid QSV slot");
        let mut error = [0; 256];
        let rc = unsafe {
            pico_qsv_bind_slot_nv12(
                self.0.raw,
                slot as i32,
                fd,
                eye_w,
                eye_h,
                pitch,
                eye_offset,
                total_size,
                error.as_mut_ptr(),
            )
        };
        ensure!(
            rc == 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        self.0.inputs[slot] = None;
        Ok(())
    }

    pub(crate) fn encode_dmabuf_slot(
        &mut self,
        slot: usize,
        idr: bool,
        on_vpp_done: impl FnOnce(),
    ) -> Result<Option<(i64, &[u8])>> {
        ensure!(slot < 2, "invalid QSV slot");
        let mut error = [0; 256];
        let raw_surface = unsafe { pico_qsv_vpp(self.0.raw, slot as i32, error.as_mut_ptr()) };
        ensure!(
            !raw_surface.is_null(),
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        let surface = QsvSurface(raw_surface);
        // Fence Intel VA VPP reads of the shared DMA-BUF slot before releasing the lease.
        self.0.sync_slot(slot)?;
        on_vpp_done();
        let mut data = std::ptr::null();
        let mut pts = -1;
        let n = unsafe {
            pico_qsv_encode(
                self.0.raw,
                surface.into_raw(),
                i32::from(idr),
                &mut data,
                &mut pts,
                error.as_mut_ptr(),
            )
        };
        ensure!(n >= 0, "{}", unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy());
        if n == 0 {
            return Ok(None);
        }
        ensure!(!data.is_null() && n <= 16 * 1024 * 1024 && pts >= 0, "invalid VR QSV packet");
        Ok(Some((pts, unsafe { std::slice::from_raw_parts(data, n as usize) })))
    }

    pub(crate) fn encode(&mut self, rgb: &[u8], idr: bool) -> Result<Option<(i64, &[u8])>> {
        let mut error = [0; 256];
        let mut data = std::ptr::null();
        let mut pts = -1;
        // SAFETY: upload is synchronous and checks len; the packet is borrowed
        // from the codec until its next mutable call, never across a worker hop.
        let n = unsafe {
            pico_qsv_encode_rgb0(
                self.0.raw, rgb.as_ptr(), rgb.len(), i32::from(idr),
                &mut data, &mut pts, error.as_mut_ptr(),
            )
        };
        ensure!(n >= 0, "{}", unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy());
        if n == 0 {
            return Ok(None);
        }
        ensure!(!data.is_null() && n <= 16 * 1024 * 1024 && pts >= 0, "invalid VR QSV packet");
        Ok(Some((pts, unsafe { std::slice::from_raw_parts(data, n as usize) })))
    }
}

// No B frames: a returned AU must belong to the oldest outstanding input.
// Keep the original channel, IDR contract and capture time across EAGAIN.
// Rebinding or requesting recovery invalidates *older* delayed outputs.
#[derive(Clone, Copy, Debug)]
struct Submission {
    pts: i64,
    channel: u8,
    idr: bool,
    captured_at: Instant,
}

#[derive(Default)]
struct PacketOrder {
    next: i64,
    pending: std::collections::VecDeque<Submission>,
    recovery: Option<(u8, i64)>,
}

impl PacketOrder {
    fn submit(&mut self, channel: u8, idr: bool, captured_at: Instant) -> Result<()> {
        ensure!(self.pending.len() <= 8, "QSV exceeded eight buffered inputs");
        let pts = self.next;
        self.next += 1;
        // Repeated network feedback must not move the barrier indefinitely.
        if idr && self.recovery.is_none_or(|(ch, _)| ch != channel) {
            self.recovery = Some((channel, pts));
        }
        self.pending.push_back(Submission { pts, channel, idr, captured_at });
        Ok(())
    }

    fn complete(&mut self, pts: i64, key: bool) -> Result<Option<Submission>> {
        let input = self.pending.pop_front().context("unexpected QSV packet")?;
        ensure!(pts == input.pts, "QSV packet PTS mismatch: expected {}, got {pts}", input.pts);
        if let Some((_, first)) = self.recovery {
            if pts < first {
                return Ok(None);
            }
            self.recovery = None;
        }
        ensure!(!input.idr || key, "QSV did not honor forced IDR at PTS {pts}");
        Ok(Some(input))
    }
}

struct EncodeJob {
    captured_at: Instant,
    surface: Option<QsvSurface>,
    channel: u8,
    idr: bool,
    fps: u32,
    vpp_us: u64,
}

struct EncodeDone {
    submission: Option<Submission>,
    channel: u8,
    accepted: bool,
    produced: bool,
    stopped: bool,
    encode_us: u64,
    vpp_us: u64,
    finished_at: Instant,
}

struct Pipeline {
    jobs: Option<std::sync::mpsc::SyncSender<EncodeJob>>,
    done: std::sync::mpsc::Receiver<Result<EncodeDone>>,
    thread: Option<std::thread::JoinHandle<u32>>,
    fallback_index: u32,
}

impl Pipeline {
    fn start(
        encoder: &Encoder,
        sender: PeerSender,
        channel: Arc<AtomicU8>,
        stop: watch::Receiver<bool>,
        package: VideoPacketFormat,
        codec: VideoCodecType,
        initial_index: u32,
    ) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<EncodeJob>(1);
        let (done_tx, done) = std::sync::mpsc::channel();
        let raw_addr = encoder.raw as usize;
        let thread = std::thread::Builder::new()
            .name("pico-qsv-encode".into())
            .spawn(move || {
                let ptr = raw_addr as *mut c_void;
                let mut frame_index = initial_index;
                let mut order = PacketOrder::default();
                while let Ok(job) = rx.recv() {
                    let start = Instant::now();
                    let mut error = [0; 256];
                    let mut data = std::ptr::null();
                    if let Err(err) = order.submit(job.channel, job.idr, job.captured_at) {
                        let _ = done_tx.send(Err(err));
                        break;
                    }
                    let mut pts = -1;
                    let raw_surface = job.surface.map_or(std::ptr::null_mut(), QsvSurface::into_raw);
                    let n = unsafe {
                        pico_qsv_encode(
                            ptr,
                            raw_surface,
                            i32::from(job.idr),
                            &mut data,
                            &mut pts,
                            error.as_mut_ptr(),
                        )
                    };
                    let encode_us = start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                    if n < 0 {
                        let msg = unsafe { CStr::from_ptr(error.as_ptr()) }
                            .to_string_lossy()
                            .into_owned();
                        let _ = done_tx.send(Err(anyhow::anyhow!("{msg}")));
                        break;
                    }
                    let mut done = EncodeDone {
                        submission: None,
                        channel: job.channel,
                        accepted: false,
                        produced: false,
                        stopped: *stop.borrow() || stop.has_changed().is_err(),
                        encode_us,
                        vpp_us: job.vpp_us,
                        finished_at: Instant::now(),
                    };
                    if n > 0 && !done.stopped {
                        if data.is_null() || n > 16 * 1024 * 1024 {
                            let _ = done_tx.send(Err(anyhow::anyhow!("invalid QSV packet")));
                            break;
                        }
                        let au = unsafe { std::slice::from_raw_parts(data, n as usize) };
                        let keyframe = is_desktop_keyframe_au(codec, au);
                        match order.complete(pts, keyframe) {
                            Err(err) => {
                                let _ = done_tx.send(Err(err));
                                break;
                            }
                            Ok(None) => debug!(pts, "discarding pre-recovery QSV packet"),
                            Ok(Some(input)) => {
                                done.submission = Some(input);
                                done.channel = input.channel;
                                done.produced = true;
                                if channel.load(Ordering::Acquire) == input.channel {
                                    let pkt = package_desktop_au_slice_timed(package, frame_index, au, encode_us);
                                    frame_index = frame_index.wrapping_add(1);
                                    sender.record_desktop_encode_us(input.channel, encode_us);
                                    done.accepted = sender.try_send_native_desktop_frame(
                                        input.channel, pkt, keyframe, job.fps,
                                    );
                                    tracing::trace!(target: "pico_connect_linux::wire_video",
                                        channel = input.channel, frame_index = frame_index.wrapping_sub(1),
                                        pts, accepted = done.accepted, encode_us,
                                        source_to_admission_us = input.captured_at.elapsed().as_micros() as u64,
                                        "QSV frame admission");
                                }
                            }
                        }
                    }
                    done.finished_at = Instant::now();
                    let stopped = done.stopped;
                    if done_tx.send(Ok(done)).is_err() || stopped {
                        break;
                    }
                }
                frame_index
            })?;
        Ok(Self {
            jobs: Some(tx),
            done,
            thread: Some(thread),
            fallback_index: initial_index,
        })
    }

    fn submit(&self, job: EncodeJob) -> Result<()> {
        self.jobs
            .as_ref()
            .context("QSV encode pipeline closed")?
            .send(job)
            .map_err(|_| anyhow::anyhow!("QSV encode worker stopped"))
    }

    fn poll(&self) -> Result<Option<EncodeDone>> {
        match self.done.try_recv() {
            Ok(res) => res.map(Some),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                anyhow::bail!("QSV encode worker disconnected")
            }
        }
    }

    fn wait_for(&self, budget: Duration) -> Result<Option<EncodeDone>> {
        match self.done.recv_timeout(budget) {
            Ok(res) => res.map(Some),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("QSV encode worker disconnected")
            }
        }
    }

    fn wait(&self) -> Result<EncodeDone> {
        self.done
            .recv()
            .map_err(|_| anyhow::anyhow!("QSV encode worker disconnected"))?
    }

    fn finish(mut self) -> u32 {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            return thread.join().unwrap_or(self.fallback_index);
        }
        self.fallback_index
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FastMode {
    low_power: bool,
    tile_cols: u32,
    tiled: bool,
}

static ACTIVE_QSV_STREAMS: AtomicUsize = AtomicUsize::new(0);
static QSV_STREAM_SEQ: AtomicUsize = AtomicUsize::new(0);

struct ActiveQsvGuard;
impl ActiveQsvGuard {
    fn enter() -> Self {
        ACTIVE_QSV_STREAMS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for ActiveQsvGuard {
    fn drop(&mut self) {
        ACTIVE_QSV_STREAMS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, thiserror::Error)]
#[error("niri output status unknown")]
pub(super) struct OutputUnknown;

pub(super) fn waiting_for_output(err: &anyhow::Error) -> bool {
    err.is::<OutputUnavailable>() || err.is::<OutputUnknown>()
}

// A failed query is not evidence of an encoder failure or a missing connector.
// Use a single snapshot for availability, transform and refresh.
fn active_layout(output: &str, stop: &watch::Receiver<bool>) -> Result<super::niri::Layout> {
    let layout = tokio::runtime::Handle::current()
        .block_on(super::niri::Layout::query_for_capture(stop))
        .context(OutputUnknown)?;
    ensure!(layout.output_enabled(output), OutputUnavailable);
    Ok(layout)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_pipewire(
    mut pw: super::virtual_display::PipeWireSource,
    cfg: &VideoEncoderConfig,
    pad: u32,
    rotation: u32,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: &watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    use std::os::fd::IntoRawFd;
    use super::native_desktop::{DmabufPlaneKey, DmabufSlotCache, PwFrame};
    unsafe extern "C" {
        fn pico_pw_open(
            fd: i32, node: u32, fps: u32,
            bgra: *const u64, bgra_count: usize,
            rgba: *const u64, rgba_count: usize,
        ) -> *mut c_void;
        fn pico_pw_next(p: *mut c_void, timeout: i32, frame: *mut PwFrame) -> i32;
        fn pico_pw_release(p: *mut c_void);
        fn pico_pw_close(p: *mut c_void);
    }
    struct PwGuard(*mut c_void);
    impl Drop for PwGuard {
        fn drop(&mut self) {
            if !self.0.is_null() { unsafe { pico_pw_close(self.0) }; }
        }
    }
    let mods = [0u64];
    let fd = pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
    let cap = PwGuard(unsafe {
        pico_pw_open(fd, pw.node_id, cfg.fps, mods.as_ptr(), mods.len(), mods.as_ptr(), mods.len())
    });
    ensure!(!cap.0.is_null(), "native PipeWire open failed for QSV");
    let _guard = ActiveQsvGuard::enter();
    let mode = fast_mode(cfg, pad);
    let mut encoder = Encoder::open(cfg, pad, rotation, mode.low_power, mode.tile_cols)?;
    info!(node = pw.node_id, codec = ?cfg.codec, "native PipeWire DMA-BUF -> QSV active");
    let mut bound = DmabufSlotCache::<2>::new();
    let mut next_slot = 0usize;
    let mut frame = PwFrame::empty();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);

    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = channel.load(Ordering::Acquire);
        if ch != last_ch { last_ch = ch; need_idr = true; }
        while keyframe.try_recv().is_ok() { need_idr = true; }
        let rc = unsafe { pico_pw_next(cap.0, 15, &mut frame) };
        ensure!(rc >= 0, "native PipeWire capture failed");
        let (encoded, encode_us) = if rc > 0 {
            if frame.fd < 0 {
                unsafe { pico_pw_release(cap.0) };
                anyhow::bail!("PipeWire did not negotiate DMA-BUF");
            }
            let n = if (1..=4).contains(&frame.num_planes) { frame.num_planes as usize } else { 1 };
            let (fds, strides, offsets) = if frame.num_planes >= 1 {
                (frame.plane_fds, frame.plane_strides, frame.plane_offsets)
            } else {
                ([frame.fd, -1, -1, -1], [frame.stride, 0, 0, 0], [frame.offset, 0, 0, 0])
            };
            let key = DmabufPlaneKey::from_frame(&frame)?;
            let slot = if let Some(s) = bound.get(key) { s } else {
                let s = next_slot & 1;
                next_slot = next_slot.wrapping_add(1);
                let mut err = [0 as c_char; 256];
                let brc = unsafe {
                    pico_qsv_bind_slot_planes(
                        encoder.raw, s as i32, n as u32,
                        fds.as_ptr(), strides.as_ptr(), offsets.as_ptr(),
                        frame.width, frame.height, frame.fourcc, frame.modifier,
                        0, 0, 0, 0, err.as_mut_ptr(),
                    )
                };
                ensure!(brc == 0, "{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
                bound.insert(key, s);
                s
            };
            let mut err = [0 as c_char; 256];
            let surf = unsafe { pico_qsv_vpp(encoder.raw, slot as i32, err.as_mut_ptr()) };
            if surf.is_null() {
                unsafe { pico_pw_release(cap.0) };
                anyhow::bail!("{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
            }
            let surf = QsvSurface(surf);
            let sync_res = encoder.sync_slot(slot);
            unsafe { pico_pw_release(cap.0) };
            sync_res?;
            let mut data = std::ptr::null();
            let mut pts = -1;
            let enc_t0 = Instant::now();
            let bytes = unsafe { pico_qsv_encode(encoder.raw, surf.into_raw(), i32::from(need_idr), &mut data, &mut pts, err.as_mut_ptr()) };
            let encode_us = enc_t0.elapsed().as_micros().max(1) as u64;
            ensure!(bytes >= 0, "{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
            if bytes == 0 { (None, encode_us) } else { (Some((pts, unsafe { std::slice::from_raw_parts(data, bytes as usize) })), encode_us) }
        } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
            let enc_t0 = Instant::now();
            let res = encoder.encode_packet(None, need_idr)?;
            (res, enc_t0.elapsed().as_micros().max(1) as u64)
        } else { (None, 0) };
        if let Some((_, au)) = encoded {
            let is_key = is_desktop_keyframe_au(cfg.codec, au);
            let pkt = package_desktop_au_slice_timed(package, *index, au, encode_us);
            *index = index.wrapping_add(1);
            sender.record_desktop_encode_us(ch, encode_us);
            let ok = sender.try_send_native_desktop_frame(ch, pkt, is_key, cfg.fps);
            if ok { started = true; need_idr = false; last_encode = Instant::now(); }
            else { need_idr = true; }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    if *stop.borrow() || stop.has_changed().is_err() {
        return Ok(());
    }
    let layout = active_layout(output, &stop)?;
    let _guard = ActiveQsvGuard::enter();
    let output_refresh_mhz = layout.output_refresh_mhz(output);
    let transform = layout.output_transform(output).context(OutputUnknown)?;
    let rotation = super::capture::native_transform(transform).context("unsupported rotation")?;
    with_native_retry(output, fast_mode(cfg, pad), &stop, |mode| {
        stream(
            output,
            cfg,
            pad,
            rotation,
            output_refresh_mhz,
            mode,
            &sender,
            &channel,
            package,
            &stop,
            keyframe,
            index,
        ).map_err(|err| {
            // A generic screencopy failure can precede the Wayland removal.
            // Retry another encoder only with positive evidence of a live output.
            if waiting_for_output(&err) || *stop.borrow() || stop.has_changed().is_err() {
                return err;
            }
            match active_layout(output, &stop) {
                Ok(_) => err,
                Err(status) => status,
            }
        })
    })
}

fn with_native_retry(
    output: &str,
    mode: FastMode,
    stop: &watch::Receiver<bool>,
    mut attempt: impl FnMut(FastMode) -> Result<()>,
) -> Result<()> {
    // Some drivers accept low_power/tiled modes at open but reject a later GOP.
    // Recreate the capture too: an idle display needs a fresh RGB frame for the
    // IDR. Preserve the transport index and retry once on standard linear QSV.
    let fallback = FastMode {
        low_power: false,
        tile_cols: 0,
        tiled: false,
    };
    if mode != fallback {
        match attempt(mode) {
            Ok(()) => return Ok(()),
            Err(_) if *stop.borrow() || stop.has_changed().is_err() => return Ok(()),
            Err(err) if waiting_for_output(&err) => return Err(err),
            Err(err) => {
                tracing::warn!(%output, %err, ?mode, "retrying standard native QSV")
            }
        }
    }
    attempt(fallback)
}

fn prefer_low_power(cfg: &VideoEncoderConfig) -> bool {
    matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
}

fn low_power_enabled(cfg: &VideoEncoderConfig) -> bool {
    if !prefer_low_power(cfg) {
        return false;
    }
    match std::env::var_os("PICO_QSV_LOW_POWER") {
        Some(v) => v != "0",
        None => cfg.qsv_low_power,
    }
}

fn tile_cols_for(
    cfg: &VideoEncoderConfig,
    pad: u32,
    low_power: bool,
    vcs_engines: usize,
    active_streams: usize,
) -> u32 {
    if cfg.codec != VideoCodecType::KH265 {
        return 0;
    }
    if let Ok(val) = std::env::var("PICO_QSV_TILE_COLS")
        && let Ok(n) = val.trim().parse::<u32>()
    {
        let n = n.clamp(0, 4);
        return if n <= 1 || cfg.width + pad < n * 256 {
            0
        } else {
            n
        };
    }
    if !low_power || vcs_engines < 2 || cfg.width + pad < 512 {
        return 0;
    }
    // Single stream or 4K-class gets full dual-VDBOX tiling; 2+ sub-4K streams run
    // independently across vcs0/vcs1 to eliminate cross-VDBOX barrier spikes.
    if active_streams <= 1 || cfg.width + pad >= 3840 {
        2
    } else {
        0
    }
}

fn fast_mode_for(cfg: &VideoEncoderConfig, pad: u32, active_streams: usize) -> FastMode {
    let low_power = low_power_enabled(cfg);
    let vcs_engines = cfg
        .device
        .as_deref()
        .map_or(0, crate::media::gpu::intel_vcs_engines);
    FastMode {
        low_power,
        tile_cols: tile_cols_for(cfg, pad, low_power, vcs_engines, active_streams),
        tiled: std::env::var_os("PICO_QSV_TILED").is_none_or(|v| v != "0"),
    }
}

fn fast_mode(cfg: &VideoEncoderConfig, pad: u32) -> FastMode {
    fast_mode_for(cfg, pad, ACTIVE_QSV_STREAMS.load(Ordering::Acquire).max(1))
}

use super::native_screencopy::wait_for_idle;
#[cfg(test)]
use super::native_screencopy::wait_idle;

fn log_active(
    output: &str,
    node: &str,
    rotation: u32,
    mode: FastMode,
    pipeline: bool,
    cfg: &VideoEncoderConfig,
    pad: u32,
) {
    info!(
        %output,
        %node,
        rotation,
        low_power = mode.low_power,
        tile_cols = mode.tile_cols,
        tiled = mode.tiled,
        pipeline,
        width = cfg.width,
        height = cfg.height,
        pad,
        fps = cfg.fps,
        codec = ?cfg.codec,
        format = if cfg.bit_depth_10 { "P010" } else { "NV12" },
        matrix = if cfg.qsv_color.bt601 { "BT.601" } else { "BT.709" },
        full_range = cfg.qsv_color.full_range,
        "QSV DMA-BUF -> VA VPP -> direct QSV surface active"
    );
}

// If no surface is queued, let encode completion interrupt frame pacing.
// A pending Wayland request has no next_due delay: service its fd immediately.
fn completion_budget(pending_age: Option<Duration>, period: Duration, next_copy: Option<Duration>) -> Duration {
    match pending_age {
        Some(age) => period.saturating_sub(age),
        None => next_copy.unwrap_or_default().min(Duration::from_millis(5)),
    }
}

// A compositor copy may have finished while we waited for the encoder
// or writer. Sample once, without waiting for another refresh. Never
// loop on continuous motion or lose the last edit on a static screen.
fn select_for_submit<T>(
    stats: &mut CadenceStats,
    pending: T,
    copy_in_progress: bool,
    poll: impl FnOnce(i32) -> Result<Option<T>>,
) -> Result<T> {
    if copy_in_progress && let Some(latest) = poll(0)? {
        stats.record_fresh(false);
        stats.replaced += 1;
        stats.replaced_at_submit += 1;
        return Ok(latest);
    }
    Ok(pending)
}

// Limit the experiment to one comparison per single-display session.
// A mode switch requires a new encoder and IDR, so never chase isolated spikes.
#[derive(Default)]
struct TileTrial {
    samples: Vec<u64>,
    previous: Option<u64>,
    baseline: Option<u64>,
    winner: Option<u32>,
}

impl TileTrial {
    fn desired(&self) -> u32 {
        self.winner.unwrap_or(if self.baseline.is_some() { 0 } else { 2 })
    }

    fn observe(&mut self, tiles: u32, cost_us: u64, budget_us: u64) {
        if self.winner.is_some() || tiles != self.desired() { return; }
        const WINDOW: usize = 128;
        if self.samples.capacity() == 0 { self.samples.reserve_exact(WINDOW); }
        self.samples.push(cost_us);
        if self.samples.len() < WINDOW { return; }
        let rank = (WINDOW * 99).div_ceil(100) - 1;
        let p99 = *self.samples.select_nth_unstable(rank).1;
        self.samples.clear();
        if self.baseline.is_none() && p99 < budget_us * 4 / 5 {
            self.previous = None;
            return;
        }
        let Some(first) = self.previous.take() else {
            self.previous = Some(p99);
            return;
        };
        let score = first.saturating_add(p99) / 2;
        if let Some(baseline) = self.baseline {
            // Prefer the existing dual-tile policy unless the trial wins by 10%.
            let winner = if score <= baseline * 9 / 10 { 0 } else { 2 };
            self.winner = Some(winner);
            info!(baseline, trial_us = score, winner, "QSV Main10 tile trial finished");
        } else {
            self.baseline = Some(score);
            info!(baseline_us = score, budget_us, "QSV Main10 testing driver-default tiling");
        }
    }
}

struct CadenceStats {
    trial: Option<TileTrial>,
    report: Instant,
    sent: u64,
    deferred: u64,
    over_budget: u64,
    encode_max_us: u64,
    vpp_max_us: u64,
    fresh: u64,
    overlap: u64,
    gap_max_us: u64,
    last_fresh: Option<Instant>,
    last_pts: Option<i64>,
    source_to_queue_max_us: u64,
    writer_queue_max_us: u32,
    replaced: u64,
    replaced_at_submit: u64,
    rejected: u64,
    recovery: u64,
}

impl CadenceStats {
    fn new() -> Self {
        Self {
            trial: None,
            report: Instant::now(),
            sent: 0,
            deferred: 0,
            over_budget: 0,
            encode_max_us: 0,
            vpp_max_us: 0,
            fresh: 0,
            overlap: 0,
            gap_max_us: 0,
            last_fresh: None,
            last_pts: None,
            source_to_queue_max_us: 0,
            writer_queue_max_us: 0,
            replaced: 0,
            replaced_at_submit: 0,
            rejected: 0,
            recovery: 0,
        }
    }

    fn record_fresh(&mut self, overlapped: bool) {
        let now = Instant::now();
        self.fresh += 1;
        if overlapped {
            self.overlap += 1;
        }
        if let Some(prev) = self.last_fresh.replace(now) {
            self.gap_max_us = self
                .gap_max_us
                .max(now.duration_since(prev).as_micros() as u64);
        }
    }

    fn record_packet(&mut self, input: Submission, finished: Instant, accepted: bool) {
        self.last_pts = Some(input.pts);
        self.recovery += u64::from(input.idr);
        self.rejected += u64::from(!accepted);
        self.source_to_queue_max_us = self.source_to_queue_max_us.max(
            finished.saturating_duration_since(input.captured_at).as_micros() as u64,
        );
    }

    fn maybe_report(&mut self, output: &str, tile_cols: u32, kbps: u32) {
        let elapsed = self.report.elapsed();
        if elapsed < Duration::from_secs(5) {
            return;
        }
        debug!(
            %output,
            tile_cols,
            kbps,
            accepted_fps = self.sent as f64 / elapsed.as_secs_f64(),
            fresh = self.fresh,
            overlap = self.overlap,
            gap_max_us = self.gap_max_us,
            vpp_max_us = self.vpp_max_us,
            encode_max_us = self.encode_max_us,
            over_budget = self.over_budget,
            deferred = self.deferred,
            last_pts = ?self.last_pts,
            source_to_queue_max_us = self.source_to_queue_max_us,
            writer_queue_max_us = self.writer_queue_max_us,
            replaced = self.replaced,
            replaced_at_submit = self.replaced_at_submit,
            rejected = self.rejected,
            forced_idr = self.recovery,
            "QSV desktop cadence"
        );
        self.source_to_queue_max_us = 0;
        self.writer_queue_max_us = 0;
        self.replaced = 0;
        self.replaced_at_submit = 0;
        self.rejected = 0;
        self.recovery = 0;
        self.report = Instant::now();
        self.sent = 0;
        self.deferred = 0;
        self.over_budget = 0;
        self.fresh = 0;
        self.overlap = 0;
        self.gap_max_us = 0;
        self.vpp_max_us = 0;
        self.encode_max_us = 0;
    }
}

#[allow(clippy::too_many_arguments)]
fn stream(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    rotation: u32,
    output_refresh_mhz: Option<u32>,
    mode: FastMode,
    sender: &PeerSender,
    channel: &Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: &watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    let node = cfg.device.as_deref().context("missing QSV device")?;
    let vcs_engines = crate::media::gpu::intel_vcs_engines(node);
    let mut current_mode = mode;
    let mut cap = Capture::open_qsv(
        output,
        cfg.fps,
        node,
        sender.benchmark_origin.is_some(),
        current_mode.tiled,
    )?;
    cap.set_output_refresh_mhz(output_refresh_mhz);
    // Declare encoder before pipeline so pipeline always joins before pico_qsv_close.
    let mut encoder = Encoder::open(
        cfg,
        pad,
        rotation,
        current_mode.low_power,
        current_mode.tile_cols,
    )?;
    let use_pipeline = std::env::var_os("PICO_QSV_PIPELINE").is_none_or(|v| v != "0");
    let mut pipeline = if use_pipeline {
        Some(Pipeline::start(
            &encoder,
            sender.clone(),
            channel.clone(),
            stop.clone(),
            package,
            cfg.codec,
            *index,
        )?)
    } else {
        None
    };
    let mut sync_order = PacketOrder::default();
    let mut last_channel = 0;
    let mut need_idr = true;
    let mut stats = CadenceStats::new();
    let tune_tiles = use_pipeline && cfg.bit_depth_10 && mode.low_power
        && cfg.codec == VideoCodecType::KH265 && cfg.width + pad < 3840
        && sender.benchmark_origin.is_none()
        && std::env::var_os("PICO_QSV_TILE_COLS").is_none()
        && std::env::var_os("PICO_QSV_AUTOTUNE").is_some_and(|v| v == "1");
    let mut started = false;
    let mut buffered = 0;
    let mut last_encode = Instant::now();
    let mut waiting = false;
    let mut in_flight = false;
    let mut pending: Option<(QsvSurface, u64, Instant)> = None;
    let fps = u64::from(cfg.fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS));
    let frame_interval = Duration::from_nanos(1_000_000_000 / fps);
    let frame_budget_us = 1_000_000 / fps;
    let stream_slot = QSV_STREAM_SEQ.fetch_add(1, Ordering::Relaxed) % 3;
    let mut stagger_idr_at: Option<Instant> = None;
    let mut tile_check_at = Instant::now();
    let mut solo_since: Option<Instant> = None;
    let mut idle_stop = stop.clone();
    let mut idle_runtime = tokio::runtime::Handle::try_current().ok();

    let apply_done = |done: EncodeDone,
                      started: &mut bool,
                      buffered: &mut usize,
                      need_idr: &mut bool,
                      stagger_idr_at: &mut Option<Instant>,
                      stats: &mut CadenceStats,
                      current_mode: FastMode|
     -> Result<bool> {
        if done.stopped {
            return Ok(true);
        }
        stats.vpp_max_us = stats.vpp_max_us.max(done.vpp_us);
        if let Some(input) = done.submission {
            stats.record_packet(input, done.finished_at, done.accepted);
            if done.accepted && !input.idr && done.vpp_us > 0
                && let Some(trial) = stats.trial.as_mut()
            {
                trial.observe(current_mode.tile_cols, done.vpp_us.saturating_add(done.encode_us), frame_budget_us);
            }
        }
        if !done.produced {
            *buffered += 1;
            ensure!(*buffered <= 8, "QSV returned no packets");
        } else {
            stats.encode_max_us = stats.encode_max_us.max(done.encode_us);
            if done.vpp_us.saturating_add(done.encode_us) > frame_budget_us {
                stats.over_budget += 1;
            }
            *buffered = 0;
            if !*started {
                log_active(output, node, rotation, current_mode, true, cfg, pad);
                *started = true;
                if stream_slot > 0 && stagger_idr_at.is_none() {
                    *stagger_idr_at =
                        Some(Instant::now() + Duration::from_millis(650 * stream_slot as u64));
                }
            }
            if !done.accepted || channel.load(Ordering::Acquire) != done.channel {
                *need_idr = true;
            }
            if done.accepted {
                stats.sent += 1;
            }
        }
        stats.maybe_report(output, current_mode.tile_cols, cfg.bitrate_kbps);
        Ok(false)
    };

    let res = (|| -> Result<()> {
        while !*stop.borrow() && stop.has_changed().is_ok() {
            if in_flight
                && let Some(p) = &pipeline
                && let Some(done) = p.poll()?
            {
                in_flight = false;
                if apply_done(
                    done,
                    &mut started,
                    &mut buffered,
                    &mut need_idr,
                    &mut stagger_idr_at,
                    &mut stats,
                    current_mode,
                )? {
                    break;
                }
            }

            if tile_check_at.elapsed() >= Duration::from_millis(100) {
                tile_check_at = Instant::now();
                let active = ACTIVE_QSV_STREAMS.load(Ordering::Acquire).max(1);
                let policy = tile_cols_for(cfg, pad, current_mode.low_power, vcs_engines, active);
                let desired_tiles = if tune_tiles && active == 1 && policy == 2 {
                    stats.trial.get_or_insert_with(TileTrial::default).desired()
                } else {
                    stats.trial = None;
                    policy
                };
                let switch_now = if desired_tiles < current_mode.tile_cols {
                    solo_since = None;
                    true
                } else if desired_tiles > current_mode.tile_cols {
                    let since = solo_since.get_or_insert(tile_check_at);
                    since.elapsed() >= Duration::from_secs(1)
                } else {
                    solo_since = None;
                    false
                };
                if switch_now {
                    if in_flight
                        && let Some(p) = &pipeline
                    {
                        let done = p.wait()?;
                        in_flight = false;
                        if apply_done(
                            done,
                            &mut started,
                            &mut buffered,
                            &mut need_idr,
                            &mut stagger_idr_at,
                            &mut stats,
                            current_mode,
                        )? {
                            break;
                        }
                    }
                    // Probe before discarding the working pipeline. On a trial
                    // failure keep the current mode, pending surface and index.
                    let replacement = match Encoder::open(
                        cfg, pad, rotation, current_mode.low_power, desired_tiles,
                    ) {
                        Ok(enc) => enc,
                        Err(err) if stats.trial.is_some() => {
                            tracing::warn!(%output, %err, "keeping current QSV tiling");
                            if let Some(trial) = &mut stats.trial {
                                trial.winner = Some(current_mode.tile_cols);
                            }
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    pending = None;
                    if let Some(p) = pipeline.take() {
                        *index = p.finish();
                    }
                    encoder = replacement;
                    pipeline = if use_pipeline {
                        Some(Pipeline::start(
                            &encoder,
                            sender.clone(),
                            channel.clone(),
                            stop.clone(),
                            package,
                            cfg.codec,
                            *index,
                        )?)
                    } else {
                        None
                    };
                    sync_order = PacketOrder::default();
                    current_mode.tile_cols = desired_tiles;
                    need_idr = true;
                    started = false;
                    buffered = 0;
                    stagger_idr_at = None;
                    solo_since = None;
                    info!(
                        %output,
                        tile_cols = desired_tiles,
                        active_streams = active,
                        "reconfigured QSV VDBOX tiling"
                    );
                }
            }

            if stagger_idr_at.is_some_and(|at| Instant::now() >= at) {
                stagger_idr_at = None;
                if ACTIVE_QSV_STREAMS.load(Ordering::Acquire) >= 2 {
                    need_idr = true;
                }
            }

            let ch = channel.load(Ordering::Acquire);
            if ch != last_channel {
                need_idr = true;
                last_channel = ch;
            }
            if ch == 0 {
                if in_flight
                    && let Some(p) = &pipeline
                {
                    let done = p.wait()?;
                    in_flight = false;
                    if apply_done(
                        done,
                        &mut started,
                        &mut buffered,
                        &mut need_idr,
                        &mut stagger_idr_at,
                        &mut stats,
                        current_mode,
                    )? {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if keyframe.try_recv().is_ok() {
                need_idr = true;
            }
            let feedback = sender.desktop_feedback(ch, false);
            if let Some(f) = feedback {
                stats.writer_queue_max_us = stats.writer_queue_max_us.max(f.queue_age_us);
                need_idr |= f.needs_idr;
            }
            let backlog = feedback.is_some_and(|f| f.pending_frames > 0);

            if let Some(p) = &pipeline {
                if !in_flight && !backlog {
                    if let Some(queued) = pending.take() {
                        let (surface, vpp_us, captured_at) = select_for_submit(
                            &mut stats,
                            queued,
                            cap.copy_in_progress(),
                            |timeout| {
                                cap.next_qsv(timeout)?
                                    .map(|frame| encoder.prepare_surface(&frame))
                                    .transpose()
                            },
                        )?;
                        waiting = false;
                        last_encode = Instant::now();
                        let idr = std::mem::take(&mut need_idr);
                        p.submit(EncodeJob {
                            captured_at,
                            surface: Some(surface),
                            channel: ch,
                            idr,
                            fps: cfg.fps,
                            vpp_us,
                        })?;
                        in_flight = true;
                        continue;
                    }
                    let urgent =
                        started && (need_idr || last_encode.elapsed() >= Duration::from_secs(1));
                    if urgent {
                        waiting = false;
                        let fresh = cap.next_qsv_fenced(Duration::ZERO, |slot| encoder.sync_slot(slot))?;
                        let (surface, vpp_us) = if let Some(frame) = fresh {
                            stats.record_fresh(false);
                            let vpp_start = Instant::now();
                            let surf = encoder.vpp(&frame)?;
                            (
                                Some(surf),
                                vpp_start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
                            )
                        } else {
                            (None, 0)
                        };
                        last_encode = Instant::now();
                        let idr = std::mem::take(&mut need_idr);
                        p.submit(EncodeJob {
                            captured_at: last_encode,
                            surface,
                            channel: ch,
                            idr,
                            fps: cfg.fps,
                            vpp_us,
                        })?;
                        in_flight = true;
                        continue;
                    }
                }
                if backlog && let Some((_, _, captured_at)) = &pending {
                    if !waiting {
                        stats.deferred += 1;
                    }
                    waiting = true;
                    // Never throw away the final edit on a now-static display.
                    // Replace only an unencoded surface and only when fresher
                    // damage is available, never an AU in the prediction chain.
                    // Wake for writer progress or the next replacement deadline.
                    // On drain re-read the IDR gate before touching another slot.
                    let remaining = frame_interval.saturating_sub(captured_at.elapsed());
                    let budget = if remaining.is_zero() { Duration::from_millis(1) } else { remaining };
                    if sender.wait_desktop_drain(ch, budget) || captured_at.elapsed() < frame_interval {
                        continue;
                    }
                }
                // Bound head-of-line waiting to a display period. During a
                // long encode, keep sampling into the same single pending slot.
                if in_flight && !backlog
                    && let budget = completion_budget(
                        pending.as_ref().map(|(_, _, at)| at.elapsed()), frame_interval, cap.next_copy_delay(),
                    )
                    && !budget.is_zero()
                    && let Some(done) = p.wait_for(budget)?
                {
                    in_flight = false;
                    if apply_done(
                        done,
                        &mut started,
                        &mut buffered,
                        &mut need_idr,
                        &mut stagger_idr_at,
                        &mut stats,
                        current_mode,
                    )? {
                        break;
                    }
                    continue;
                }
                waiting = backlog;
                let timeout = if backlog {
                    Duration::ZERO
                } else if in_flight {
                    Duration::from_millis(1)
                } else {
                    Duration::from_millis(10)
                };
                if let Some(frame) = cap.next_qsv_fenced(timeout, |slot| encoder.sync_slot(slot))? {
                    stats.record_fresh(in_flight);
                    stats.replaced += u64::from(pending.is_some());
                    pending = Some(encoder.prepare_surface(&frame)?);
                    continue;
                }
                if backlog {
                    if pending.is_none() {
                        sender.wait_desktop_drain(ch, Duration::from_millis(1));
                    }
                    continue;
                }
                if in_flight {
                    if cap.idle_fd().is_some() {
                        let done = p.wait()?;
                        in_flight = false;
                        if apply_done(
                            done,
                            &mut started,
                            &mut buffered,
                            &mut need_idr,
                            &mut stagger_idr_at,
                            &mut stats,
                            current_mode,
                        )? {
                            break;
                        }
                    }
                    continue;
                }
                if !started && buffered == 0 {
                    continue;
                }
                let remaining = Duration::from_secs(1).saturating_sub(last_encode.elapsed());
                if !need_idr && !remaining.is_zero() {
                    wait_for_idle(
                        &cap,
                        &mut idle_runtime,
                        &mut idle_stop,
                        keyframe,
                        remaining,
                        ch,
                        channel,
                        sender,
                        &mut need_idr,
                    );
                }
                continue;
            }

            // Synchronous fallback (PICO_QSV_PIPELINE=0)
            if backlog {
                if !waiting {
                    stats.deferred += 1;
                }
                waiting = true;
                sender.wait_desktop_drain(ch, frame_interval);
                continue;
            }
            waiting = false;
            let urgent = started && (need_idr || last_encode.elapsed() >= Duration::from_secs(1));
            let timeout = if urgent { Duration::ZERO } else { Duration::from_millis(10) };
            let frame = cap.next_qsv_fenced(timeout, |slot| encoder.sync_slot(slot))?;
            if frame.is_none() {
                if !started && buffered == 0 {
                    continue;
                }
                let remaining = Duration::from_secs(1).saturating_sub(last_encode.elapsed());
                if !need_idr && !remaining.is_zero() {
                    wait_for_idle(
                        &cap,
                        &mut idle_runtime,
                        &mut idle_stop,
                        keyframe,
                        remaining,
                        ch,
                        channel,
                        sender,
                        &mut need_idr,
                    );
                    continue;
                }
            }
            last_encode = Instant::now();
            if frame.is_some() {
                stats.record_fresh(false);
            }
            let idr = std::mem::take(&mut need_idr);
            sync_order.submit(ch, idr, last_encode)?;
            let Some((pts, au)) = encoder.encode_packet(frame.as_ref(), idr)? else {
                buffered += 1;
                ensure!(buffered <= 8, "QSV returned no packets");
                continue;
            };
            let encode_us = last_encode.elapsed().as_micros() as u64;
            stats.encode_max_us = stats.encode_max_us.max(encode_us);
            if encode_us > frame_budget_us {
                stats.over_budget += 1;
            }
            buffered = 0;
            let key = is_desktop_keyframe_au(cfg.codec, au);
            let Some(input) = sync_order.complete(pts, key)? else {
                debug!(pts, "discarding pre-recovery QSV packet");
                continue;
            };
            if !started {
                log_active(output, node, rotation, current_mode, false, cfg, pad);
                started = true;
                if stream_slot > 0 && stagger_idr_at.is_none() {
                    stagger_idr_at =
                        Some(Instant::now() + Duration::from_millis(650 * stream_slot as u64));
                }
            }
            if *stop.borrow() || stop.has_changed().is_err() {
                break;
            }
            if channel.load(Ordering::Acquire) != input.channel {
                need_idr = true;
                continue;
            }
            let pkt = package_desktop_au_slice_timed(package, *index, au, encode_us);
            *index = index.wrapping_add(1);
            sender.record_desktop_encode_us(input.channel, encode_us);
            let accepted = sender.try_send_native_desktop_frame(input.channel, pkt, key, cfg.fps);
            stats.record_packet(input, Instant::now(), accepted);
            if !accepted {
                need_idr = true;
            } else {
                stats.sent += 1;
            }
            stats.maybe_report(output, current_mode.tile_cols, cfg.bitrate_kbps);
        }
        Ok(())
    })();
    if let Some(p) = pipeline.take() {
        *index = p.finish();
    }
    res
}

#[cfg(test)]
mod tests {
    #[test]
    fn main10_trial_requires_sustained_pressure_and_a_clear_win() {
        for (trial_cost, winner) in [(7000, 0), (8500, 2), (11000, 2)] {
            let mut trial = TileTrial::default();
            for cost in [9000, 2000, 9000] {
                for _ in 0..128 { trial.observe(2, cost, 10000); }
                assert_eq!(trial.desired(), 2);
            }
            for _ in 0..128 { trial.observe(2, 9000, 10000); }
            assert_eq!(trial.desired(), 0);
            for _ in 0..256 { trial.observe(2, 100, 10000); }
            assert_eq!(trial.winner, None);
            for _ in 0..256 { trial.observe(0, trial_cost, 10000); }
            assert_eq!(trial.winner, Some(winner));
            for _ in 0..512 { trial.observe(winner, 20000, 10000); }
            assert_eq!(trial.desired(), winner);
        }
    }

    #[test]
    fn completion_wait_preserves_capture_and_replacement_deadlines() {
        let period = Duration::from_nanos(6_060_606);
        assert_eq!(completion_budget(None, period, None), Duration::ZERO);
        assert_eq!(completion_budget(None, period, Some(period)), Duration::from_millis(5));
        assert_eq!(completion_budget(None, period, Some(Duration::from_micros(477))), Duration::from_micros(477));
        assert_eq!(completion_budget(Some(period), period, None), Duration::ZERO);
        assert_eq!(completion_budget(Some(Duration::from_millis(6)), period, None), Duration::from_nanos(60_606));
    }

    use super::*;

    #[test]
    fn qsv_165hz_submit_prefers_completed_copy_without_waiting_for_damage() -> Result<()> {
        let start = Instant::now();
        let period = Duration::from_nanos(1_000_000_000 / 165);
        let mut stats = CadenceStats::new();
        // Writer stalls for two refreshes. A newer copy is already ready.
        let old = (1, 80, start);
        let latest = (3, 90, start + 2 * period);
        let selected = select_for_submit(&mut stats, old, true, |timeout| {
            assert_eq!(timeout, 0);
            Ok(Some(latest))
        })?;
        assert_eq!(selected, latest);
        // Queue clears on a static display: retain the final edit.
        let last = (4, 100, start + 3 * period);
        let retained = select_for_submit(&mut stats, last, true, |timeout| {
            assert_eq!(timeout, 0);
            Ok(None)
        })?;
        assert_eq!(retained, last);
        let unpolled = select_for_submit(&mut stats, last, false, |_| panic!("no copy issued"))?;
        assert_eq!(unpolled, last);
        assert_eq!((stats.replaced_at_submit, stats.replaced, stats.fresh), (1, 1, 1));
        // The recovery barrier and PTS continue to apply to the selected input.
        let mut order = PacketOrder::default();
        order.submit(7, true, selected.2)?;
        order.submit(7, false, retained.2)?;
        assert_eq!(order.complete(0, true)?.unwrap().captured_at, latest.2);
        assert_eq!(order.complete(1, false)?.unwrap().captured_at, last.2);
        Ok(())
    }

    #[test]
    fn delayed_qsv_recovery_keeps_original_capture_and_blocks_stale_aus() -> Result<()> {
        let t = Instant::now();
        let mut order = PacketOrder::default();
        order.submit(3, true, t).unwrap(); // EAGAIN
        order.submit(3, false, t + Duration::from_millis(8)).unwrap();
        let first = order.complete(0, true)?.unwrap();
        assert_eq!((first.channel, first.captured_at, first.idr), (3, t, true));
        let mut stats = CadenceStats::new();
        stats.record_packet(first, t + Duration::from_millis(12), true);
        assert_eq!(stats.source_to_queue_max_us, 12_000);
        order.submit(5, true, t + Duration::from_millis(16)).unwrap();
        // Old P returned from the forced-IDR call: neither mislabel nor fail.
        assert!(order.complete(1, false)?.is_none());
        order.submit(5, true, t + Duration::from_millis(24)).unwrap();
        let recovery = order.complete(2, true)?.unwrap();
        assert_eq!((recovery.channel, recovery.pts), (5, 2));
        assert!(order.complete(3, false).is_err());
        Ok(())
    }

    #[test]
    fn delayed_qsv_recovery_rejects_missing_reordered_and_duplicate_pts() {
        for pts in [i64::MIN, 0, 2] {
            let mut order = PacketOrder::default();
            order.submit(3, true, Instant::now()).unwrap();
            order.complete(0, true).unwrap().unwrap();
            order.submit(3, false, Instant::now()).unwrap();
            assert!(order.complete(pts, false).is_err());
        }
    }

    #[tokio::test]
    async fn idle_wait_wakes_for_input_idr_stop_and_timer() {
        use std::{
            io::{Read, Write},
            os::{fd::AsFd, unix::net::UnixStream},
        };
        let (mut socket, mut peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let (quit, mut stop) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(1);
        let wait = Duration::from_secs(1);
        let (wake, ()) = tokio::join!(
            wait_idle(socket.as_fd(), &mut stop, &mut rx, wait, || false),
            async {
                tokio::task::yield_now().await;
                peer.write_all(b"x").unwrap();
            }
        );
        assert!(!wake.unwrap());
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"x");
        tx.send(()).await.unwrap();
        assert!(
            wait_idle(socket.as_fd(), &mut stop, &mut rx, wait, || false)
                .await
                .unwrap()
        );
        assert!(rx.try_recv().is_err());
        drop(tx);
        assert!(
            !wait_idle(
                socket.as_fd(),
                &mut stop,
                &mut rx,
                Duration::from_millis(1),
                || false
            )
            .await
            .unwrap()
        );
        quit.send(true).unwrap();
        assert!(
            !wait_idle(socket.as_fd(), &mut stop, &mut rx, wait, || false)
                .await
                .unwrap()
        );
        assert!(!stop.has_changed().unwrap());
    }

    #[test]
    fn failed_fast_mode_retries_once_unless_stopped() {
        let (tx, stop) = watch::channel(false);
        let fast = FastMode {
            low_power: true,
            tile_cols: 2,
            tiled: true,
        };
        let fallback = FastMode {
            low_power: false,
            tile_cols: 0,
            tiled: false,
        };
        let mut modes = Vec::new();
        let result = with_native_retry("test", fast, &stop, |mode| {
            modes.push(mode);
            anyhow::bail!("encoder failure")
        });
        assert!(result.is_err());
        assert_eq!(modes, [fast, fallback]);
        modes.clear();
        let missing = with_native_retry("test", fast, &stop, |mode| {
            modes.push(mode);
            Err(OutputUnavailable.into())
        });
        assert!(missing.unwrap_err().is::<OutputUnavailable>());
        assert_eq!(modes, [fast]);
        modes.clear();
        with_native_retry("test", fast, &stop, |mode| {
            modes.push(mode);
            tx.send(true).unwrap();
            anyhow::bail!("stopped")
        })
        .unwrap();
        assert_eq!(modes, [fast]);
    }

    #[test]
    fn hevc_prefers_low_power_and_dual_vdbox_tiling() {
        let mut cfg = VideoEncoderConfig {
            width: 1728,
            height: 1080,
            fps: 120,
            codec: VideoCodecType::KH265,
            ..Default::default()
        };
        assert!(prefer_low_power(&cfg));
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 1), 2);
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 2), 0);
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 3), 0);
        assert_eq!(tile_cols_for(&cfg, 0, true, 1, 1), 0);
        assert_eq!(tile_cols_for(&cfg, 0, false, 2, 1), 0);

        cfg.width = 480;
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 1), 0);
        assert_eq!(tile_cols_for(&cfg, 32, true, 2, 1), 2);

        cfg.width = 3840;
        cfg.height = 2160;
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 3), 2);

        cfg.width = 900;
        cfg.height = 1440;
        cfg.fps = 60;
        assert!(prefer_low_power(&cfg));
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 1), 2);
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 3), 0);

        cfg.codec = VideoCodecType::KH264;
        assert!(prefer_low_power(&cfg));
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 1), 0);

        if std::env::var_os("PICO_QSV_LOW_POWER").is_none() {
            cfg.codec = VideoCodecType::KH265;
            cfg.qsv_low_power = true;
            assert!(low_power_enabled(&cfg));
            assert_eq!(fast_mode_for(&cfg, 0, 1).low_power, true);
            cfg.qsv_low_power = false;
            assert!(!low_power_enabled(&cfg));
            let mode = fast_mode_for(&cfg, 0, 1);
            assert!(!mode.low_power);
            assert_eq!(mode.tile_cols, 0);
        }
    }

    #[test]
    fn accepts_240hz_and_rejects_unsupported_modes_before_device_open() {
        let mut cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            fps: 240,
            codec: VideoCodecType::KH264,
            device: Some("/not-a-device".into()),
            ..Default::default()
        };
        // Reaches device open instead of failing FPS validation
        let err = Encoder::open(&cfg, 0, 0, true, 0).err().unwrap().to_string();
        assert_ne!(err, "unsupported QSV mode");
        cfg.fps = 241;
        assert_eq!(
            Encoder::open(&cfg, 0, 0, true, 0).err().unwrap().to_string(),
            "unsupported QSV mode"
        );
        cfg.fps = 60;
        for (rotation, depth, codec) in [
            (4, false, VideoCodecType::KH264),
            (0, true, VideoCodecType::KH264),
            (0, false, VideoCodecType::KAv1),
        ] {
            cfg.bit_depth_10 = depth;
            cfg.codec = codec;
            assert_eq!(
                Encoder::open(&cfg, 0, rotation, false, 0)
                    .err()
                    .unwrap()
                    .to_string(),
                "unsupported QSV mode"
            );
        }
    }

    /// A real capture/encode/TCP writer and receiver, no headset or frame files.
    /// Compare the same static display with PICO_DESKTOP_DAMAGE=0 and =1.
    #[tokio::test]
    #[ignore = "needs Intel QSV and an active named Wayland output"]
    async fn live_qsv_loopback_profile() -> Result<()> {
        use crate::proto::ps_rpc::package_config::PackageType;
        use crate::transport::tcp::spawn_tcp_transport;
        use tokio::net::{TcpListener, TcpStream};

        let output = std::env::var("PICO_PROBE_OUTPUT")?;
        let (backend, device) = crate::media::gpu::resolve_gpu(
            crate::media::encoder::EncoderBackend::Qsv, None,
        )?;
        let cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            device,
            backend,
            fps: 60,
            bitrate_kbps: 4000,
            codec: VideoCodecType::KH265,
            bit_depth_10: true,
            ..Default::default()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let client = TcpStream::connect(addr).await?;
        let (socket, peer) = listener.accept().await?;
        let (sender, _incoming) = spawn_tcp_transport(socket, peer);
        let (_receiver, mut rx) = spawn_tcp_transport(client, addr);
        let (quit, stop) = watch::channel(false);
        let (_force, mut keys) = mpsc::channel(1);
        let worker = tokio::task::spawn_blocking(move || {
            let mut index = 1;
            run(&output, &cfg, 0, sender, Arc::new(AtomicU8::new(3)),
                VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: false },
                stop, &mut keys, &mut index)
        });
        let mut gaps = Vec::with_capacity(800);
        let mut last = None;
        let mut bytes = 0usize;
        let warm = Instant::now() + Duration::from_secs(2);
        let end = warm + Duration::from_secs(10);
        while let Ok(Some(pkt)) = tokio::time::timeout_at(end.into(), rx.recv()).await {
            let now = Instant::now();
            if pkt.channel != 3 || now < warm { continue; }
            bytes += pkt.payload.len();
            if let Some(prev) = last.replace(now) {
                gaps.push(now.duration_since(prev).as_micros());
            }
            if now >= end { break; }
        }
        let _ = quit.send(true);
        worker.await??;
        ensure!(!gaps.is_empty(), "no sustained loopback packets");
        gaps.sort_unstable();
        let pct = |n: usize| gaps[(gaps.len() * n).div_ceil(100) - 1];
        eprintln!("loopback 10s packets={} bytes={bytes} gap_us p50={} p95={} p99={} max={} over25ms={}",
            gaps.len() + 1, pct(50usize), pct(95), pct(99), gaps.last().unwrap(),
            gaps.iter().filter(|&&v| v > 25_000).count());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Intel QSV and an active named Wayland output"]
    async fn live_qsv_worker() -> Result<()> {
        use crate::proto::ps_rpc::package_config::PackageType;
        let output = std::env::var("PICO_PROBE_OUTPUT")?;
        let (backend, device) =
            crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
        let cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            device,
            backend,
            fps: 60,
            bitrate_kbps: 4000,
            codec: VideoCodecType::KH264,
            ..Default::default()
        };
        let (ctrl, _) = mpsc::channel(1);
        let (tx, mut rx) = mpsc::channel(8);
        let sender = PeerSender::new(ctrl, tx, "local probe".into(), false);
        let (quit, stop) = watch::channel(false);
        let (force, mut keyframes) = mpsc::channel(1);
        let worker = tokio::task::spawn_blocking(move || {
            let mut index = 1;
            run(
                &output,
                &cfg,
                0,
                sender,
                Arc::new(AtomicU8::new(3)),
                VideoPacketFormat {
                    kind: PackageType::KRaw,
                    legacy_dynamic: false,
                },
                stop,
                &mut keyframes,
                &mut index,
            )
        });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            let mut count = 0;
            while let Some(packet) = rx.recv().await {
                ensure!(packet.channel == 3, "wrong QSV channel");
                let key = is_desktop_keyframe_au(VideoCodecType::KH264, &packet.payload);
                if count == 0 {
                    ensure!(key, "missing initial IDR");
                }
                if count == 1 {
                    // Let a static screen enter the event-driven wait before
                    // requesting recovery. Drain already delivered packets.
                    let until = tokio::time::Instant::now() + Duration::from_millis(450);
                    while let Ok(Some(_)) = tokio::time::timeout_at(until, rx.recv()).await {}
                    force.send(()).await?;
                }
                if count >= 2 && key {
                    return Ok(());
                }
                count += 1;
            }
            anyhow::bail!("QSV stopped before recovery")
        })
        .await;
        let _ = quit.send(true);
        worker.await??;
        received?
    }

    #[test]
    #[ignore = "needs a named Wayland output and matching Intel render node"]
    fn live_qsv_dmabuf() -> Result<()> {
        let output = std::env::var("PICO_PROBE_OUTPUT")?;
        let fps = std::env::var("PICO_PROBE_FPS").map_or(Ok(60), |value| value.parse::<u32>())?;
        ensure!((15..=crate::refresh_rate::MAX_DESKTOP_FPS).contains(&fps), "probe fps outside QSV range");
        let (_, device) =
            crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
        let rotation = super::super::capture::native_transform(
            &super::super::backend::primary()
                .output_transform(&output)
                .context("transform")?,
        )
        .context("rotation")?;
        for (codec, bit_depth_10) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
        ] {
            let (width, height) = if rotation % 2 == 1 {
                (900, 1440)
            } else {
                (1728, 1080)
            };
            let cfg = VideoEncoderConfig {
                width,
                height,
                device: device.clone(),
                fps,
                bitrate_kbps: 4000,
                codec,
                bit_depth_10,
                ..Default::default()
            };
            let pad = 0;
            let mode = fast_mode(&cfg, pad);
            let mut cap =
                Capture::open_qsv(&output, fps, device.as_deref().unwrap(), true, mode.tiled)?;
            let mut encoder = Encoder::open(&cfg, pad, rotation, mode.low_power, mode.tile_cols)?;
            let start = Instant::now();
            let mut arrivals = Vec::new();
            let mut encode_times = Vec::new();
            let mut keys = 0;
            let mut requested = false;
            while start.elapsed() < Duration::from_secs(8) {
                let Some(frame) = cap.next_qsv_fenced(Duration::from_millis(10), |slot| encoder.sync_slot(slot))? else {
                    continue;
                };
                let force = !requested && arrivals.len() >= 75;
                requested |= force;
                let encode_start = Instant::now();
                if let Some(au) = encoder.encode(if force { None } else { Some(&frame) }, force)? {
                    encode_times.push(encode_start.elapsed().as_micros());
                    let key = is_desktop_keyframe_au(codec, au);
                    if arrivals.is_empty() || force {
                        assert!(key);
                    }
                    keys += usize::from(key);
                    arrivals.push(Instant::now());
                }
            }
            ensure!(
                (1..=2).contains(&encoder.bindings),
                "unexpected QSV rebinds: {}",
                encoder.bindings
            );
            ensure!(arrivals.len() > 80 && keys >= 2, "no sustained QSV stream");
            let mut gaps: Vec<_> = arrivals
                .windows(2)
                .map(|w| (w[1] - w[0]).as_micros())
                .collect();
            gaps.sort_unstable();
            encode_times.sort_unstable();
            eprintln!(
                "{output} {codec:?} ten_bit={bit_depth_10} {width}x{height}+{pad} DMA-BUF mode={mode:?} target={fps} fps={:.2} p95_us={} encode_p95_us={} encode_p99_us={} over_budget={}/{} over25ms={}/{} keys={keys}",
                arrivals.len() as f64 / start.elapsed().as_secs_f64(),
                gaps[gaps.len() * 95 / 100],
                encode_times[encode_times.len() * 95 / 100],
                encode_times[(encode_times.len() * 99).div_ceil(100) - 1],
                encode_times
                    .iter()
                    .filter(|&&n| n * u128::from(fps) > 1_000_000)
                    .count(),
                encode_times.len(),
                gaps.iter().filter(|&&n| n > 25000).count(),
                gaps.len()
            );
            // Recreate the capture with the same geometry and encoder. A reused
            // fd must not leave VPP sampling the retired desktop allocation.
            let initial_bindings = encoder.bindings;
            drop(cap);
            let mut replacement =
                Capture::open_qsv(&output, fps, device.as_deref().unwrap(), true, mode.tiled)?;
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                ensure!(Instant::now() < deadline, "replacement capture timed out");
                encoder.sync_slot(replacement.next_slot())?;
                if let Some(frame) = replacement.next_qsv(10)? {
                    let au = encoder
                        .encode(Some(&frame), true)?
                        .context("missing rebind IDR")?;
                    ensure!(is_desktop_keyframe_au(codec, au), "rebind did not produce an IDR");
                    assert!(encoder.bindings > initial_bindings);
                    break;
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "benchmarks native Intel QSV VPP+encode throughput directly on local GPU"]
    fn live_qsv_throughput() -> Result<()> {
        use super::super::gbm::{
            DRM_FORMAT_XRGB8888, GbmDevice, I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED,
        };
        use crate::proto::ps_rpc::package_config::PackageType;
        use std::os::fd::AsFd;

        let (_, device) =
            crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
        let node = device.as_deref().context("missing Intel render node")?;
        let gbm = GbmDevice::open_path(node)?;

        let cases = [
            ("1080p h264 nv12", 1920, 1080, 1920, 1080, 0, VideoCodecType::KH264, false, 120, 20_000),
            ("1080p hevc nv12", 1920, 1080, 1920, 1080, 0, VideoCodecType::KH265, false, 120, 20_000),
            ("1080p hevc p010", 1920, 1080, 1920, 1080, 0, VideoCodecType::KH265, true, 120, 20_000),
            ("rot90 900x1440 hevc", 1440, 900, 900, 1440, 1, VideoCodecType::KH265, false, 120, 4_000),
            ("1440p hevc nv12", 2560, 1440, 2560, 1440, 0, VideoCodecType::KH265, false, 120, 20_000),
            ("4k hevc nv12", 3840, 2160, 3840, 2160, 0, VideoCodecType::KH265, false, 120, 20_000),
        ];

        for (label, src_w, src_h, width, height, rotation, codec, bit_depth_10, fps, bitrate_kbps) in
            cases
        {
            let cfg = VideoEncoderConfig {
                width,
                height,
                device: device.clone(),
                fps,
                bitrate_kbps,
                codec,
                bit_depth_10,
                ..Default::default()
            };
            let mode = fast_mode(&cfg, 0);
            let bos = [0u64, 1].map(|_| {
                if mode.tiled {
                    gbm.alloc_with_modifiers(
                        src_w,
                        src_h,
                        DRM_FORMAT_XRGB8888,
                        &[I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED],
                    )
                    .or_else(|_| gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888))
                } else {
                    gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888)
                }
            });
            let bo0 = bos[0].as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
            let bo1 = bos[1].as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
            let bos_ref = [bo0, bo1];

            // 1. Synchronous VPP + Encode (160 frames, forced IDR on cached repeat @75)
            let mut encoder = Encoder::open(&cfg, 0, rotation, mode.low_power, mode.tile_cols)?;
            let mut sync_times = Vec::with_capacity(160);
            let sync_start = Instant::now();
            for i in 0..160usize {
                let slot = i & 1;
                let fresh = i != 75;
                let idr = i == 0 || i == 75;
                let t0 = Instant::now();
                let au = if fresh {
                    encoder.sync_slot(slot)?;
                    let bo = bos_ref[slot];
                    let frame = QsvFrame {
                        slot,
                        allocation: (slot as u64) + 1,
                        fd: bo.fd.as_fd(),
                        width: src_w,
                        height: src_h,
                        stride: bo.stride,
                        fourcc: DRM_FORMAT_XRGB8888,
                        modifier: bo.modifier,
                    };
                    encoder.encode(Some(&frame), idr)?
                } else {
                    encoder.encode(None, idr)?
                }
                .context("missing sync AU")?;
                if idr {
                    ensure!(is_desktop_keyframe_au(codec, au), "{label}: sync forced IDR failed @ {i}");
                }
                sync_times.push(t0.elapsed().as_micros());
            }
            let sync_fps = 160.0 / sync_start.elapsed().as_secs_f64();
            sync_times.sort_unstable();

            // 2. Overlapped 2-thread VPP || QSV Encode (240 frames, forced IDR on cached repeat @120)
            let (ctrl, _) = mpsc::channel(1);
            let (tx, mut rx) = mpsc::channel(32);
            let sender = PeerSender::new(ctrl, tx, "bench".into(), false);
            let ch = Arc::new(AtomicU8::new(3));
            let (_quit, stop) = watch::channel(false);
            let mut enc2 = Encoder::open(&cfg, 0, rotation, mode.low_power, mode.tile_cols)?;
            let mut pipeline = Some(Pipeline::start(
                &enc2,
                sender,
                ch,
                stop,
                VideoPacketFormat {
                    kind: PackageType::KRaw,
                    legacy_dynamic: false,
                },
                codec,
                1,
            )?);
            let ovlp_start = Instant::now();
            let mut in_flight = false;
            let mut received = 0usize;
            for i in 0..240usize {
                let slot = i & 1;
                let fresh = i != 120;
                let idr = i == 0 || i == 120;
                let surf = if fresh {
                    enc2.sync_slot(slot)?;
                    let bo = bos_ref[slot];
                    let frame = QsvFrame {
                        slot,
                        allocation: (slot as u64) + 10,
                        fd: bo.fd.as_fd(),
                        width: src_w,
                        height: src_h,
                        stride: bo.stride,
                        fourcc: DRM_FORMAT_XRGB8888,
                        modifier: bo.modifier,
                    };
                    Some(enc2.vpp(&frame)?)
                } else {
                    None
                };
                if in_flight {
                    let done = pipeline.as_ref().unwrap().wait()?;
                    ensure!(done.produced, "{label}: missing overlapped packet");
                    received += 1;
                }
                pipeline.as_ref().unwrap().submit(EncodeJob {
                    captured_at: Instant::now(),
                    surface: surf,
                    channel: 3,
                    idr,
                    fps,
                    vpp_us: 0,
                })?;
                in_flight = true;
                while rx.try_recv().is_ok() {}
            }
            if in_flight {
                let done = pipeline.as_ref().unwrap().wait()?;
                ensure!(done.produced, "{label}: missing final overlapped packet");
                received += 1;
            }
            while rx.try_recv().is_ok() {}
            let next_idx = pipeline.take().unwrap().finish();
            ensure!(received == 240 && next_idx == 241, "{label}: packet count {received}");
            let ovlp_fps = 240.0 / ovlp_start.elapsed().as_secs_f64();

            eprintln!(
                "{label:22} mod=0x{:x} lp={} tile={} | sync={:6.1} fps (p95={:5} us) | overlap={:6.1} fps",
                bo0.modifier,
                mode.low_power,
                mode.tile_cols,
                sync_fps,
                sync_times[sync_times.len() * 95 / 100],
                ovlp_fps,
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "benchmarks 3 concurrent native Intel QSV desktop streams at full display rates"]
    fn live_qsv_three_display_full_speed() -> Result<()> {
        use super::super::gbm::{
            DRM_FORMAT_XRGB8888, GbmDevice, I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED,
        };
        use crate::proto::ps_rpc::package_config::PackageType;
        use std::os::fd::AsFd;

        struct DispSpec {
            name: &'static str,
            src_w: u32,
            src_h: u32,
            dst_w: u32,
            dst_h: u32,
            rot: u32,
            fps: u32,
            kbps: u32,
            ten_bit: bool,
        }
        struct DispStat {
            name: &'static str,
            target_fps: u32,
            tile_cols: u32,
            fps: f64,
            p50_us: u128,
            p95_us: u128,
            p99_us: u128,
            max_us: u128,
            vpp_p95_us: u128,
            enc_p95_us: u128,
            over_budget: usize,
            over_25ms: usize,
        }

        let (_, device) =
            crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
        let node = device.as_deref().context("missing Intel render node")?;

        let scenarios: [(&str, bool, [DispSpec; 3]); 4] = [
            (
                "PICO-RES HEVC 8-bit (60/120/165)",
                true,
                [
                    DispSpec { name: "DP-1", src_w: 1920, src_h: 1200, dst_w: 900, dst_h: 1440, rot: 1, fps: 60, kbps: 15_000, ten_bit: false },
                    DispSpec { name: "HDMI-A-1", src_w: 2560, src_h: 1600, dst_w: 1728, dst_h: 1080, rot: 0, fps: 120, kbps: 20_000, ten_bit: false },
                    DispSpec { name: "eDP-1", src_w: 2560, src_h: 1600, dst_w: 1728, dst_h: 1080, rot: 0, fps: 165, kbps: 20_000, ten_bit: false },
                ],
            ),
            (
                "PICO-RES HEVC 10-bit P010 (60/120/165)",
                true,
                [
                    DispSpec { name: "DP-1", src_w: 1920, src_h: 1200, dst_w: 900, dst_h: 1440, rot: 1, fps: 60, kbps: 15_000, ten_bit: true },
                    DispSpec { name: "HDMI-A-1", src_w: 2560, src_h: 1600, dst_w: 1728, dst_h: 1080, rot: 0, fps: 120, kbps: 20_000, ten_bit: true },
                    DispSpec { name: "eDP-1", src_w: 2560, src_h: 1600, dst_w: 1728, dst_h: 1080, rot: 0, fps: 165, kbps: 20_000, ten_bit: true },
                ],
            ),
            (
                "FULL-RES HEVC 8-bit (60/120/90)",
                true,
                [
                    DispSpec { name: "DP-1", src_w: 1920, src_h: 1200, dst_w: 1200, dst_h: 1920, rot: 1, fps: 60, kbps: 15_000, ten_bit: false },
                    DispSpec { name: "HDMI-A-1", src_w: 2560, src_h: 1600, dst_w: 2560, dst_h: 1600, rot: 0, fps: 120, kbps: 25_000, ten_bit: false },
                    DispSpec { name: "eDP-1", src_w: 2560, src_h: 1600, dst_w: 2560, dst_h: 1600, rot: 0, fps: 90, kbps: 20_000, ten_bit: false },
                ],
            ),
            (
                "FULL-RES HEVC 8-bit max (60/120/165)",
                false,
                [
                    DispSpec { name: "DP-1", src_w: 1920, src_h: 1200, dst_w: 1200, dst_h: 1920, rot: 1, fps: 60, kbps: 15_000, ten_bit: false },
                    DispSpec { name: "HDMI-A-1", src_w: 2560, src_h: 1600, dst_w: 2560, dst_h: 1600, rot: 0, fps: 120, kbps: 25_000, ten_bit: false },
                    DispSpec { name: "eDP-1", src_w: 2560, src_h: 1600, dst_w: 2560, dst_h: 1600, rot: 0, fps: 165, kbps: 25_000, ten_bit: false },
                ],
            ),
        ];

        let prev_active = ACTIVE_QSV_STREAMS.load(Ordering::Acquire);
        let _active_guards = [
            ActiveQsvGuard::enter(),
            ActiveQsvGuard::enter(),
            ActiveQsvGuard::enter(),
        ];
        let active_count = ACTIVE_QSV_STREAMS.load(Ordering::Acquire);
        assert_eq!(active_count, prev_active + 3);

        for (label, enforce, specs) in scenarios {
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let stats: Vec<DispStat> = std::thread::scope(|scope| {
                let handles: Vec<_> = specs
                    .iter()
                    .enumerate()
                    .map(|(ch_idx, sp)| {
                        let barrier = Arc::clone(&barrier);
                        let dev = device.clone();
                        scope.spawn(move || -> Result<DispStat> {
                            let gbm = GbmDevice::open_path(node)?;
                            let cfg = VideoEncoderConfig {
                                width: sp.dst_w,
                                height: sp.dst_h,
                                device: dev,
                                fps: sp.fps,
                                bitrate_kbps: sp.kbps,
                                codec: VideoCodecType::KH265,
                                bit_depth_10: sp.ten_bit,
                                ..Default::default()
                            };
                            let mode = fast_mode_for(&cfg, 0, active_count);
                            let bos = [0u64, 1].map(|_| {
                                if mode.tiled {
                                    gbm.alloc_with_modifiers(
                                        sp.src_w,
                                        sp.src_h,
                                        DRM_FORMAT_XRGB8888,
                                        &[I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED],
                                    )
                                    .or_else(|_| gbm.alloc_linear(sp.src_w, sp.src_h, DRM_FORMAT_XRGB8888))
                                } else {
                                    gbm.alloc_linear(sp.src_w, sp.src_h, DRM_FORMAT_XRGB8888)
                                }
                            });
                            let bo0 = bos[0].as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
                            let bo1 = bos[1].as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
                            let bos_ref = [bo0, bo1];

                            let mut encoder = Encoder::open(
                                &cfg,
                                0,
                                sp.rot,
                                mode.low_power,
                                mode.tile_cols,
                            )?;
                            let (ctrl, _) = mpsc::channel(1);
                            let (tx, mut rx) = mpsc::channel(32);
                            let sender = PeerSender::new(ctrl, tx, "bench".into(), false);
                            let ch = Arc::new(AtomicU8::new((ch_idx + 3) as u8));
                            let (_quit, stop) = watch::channel(false);
                            let mut pipeline = Some(Pipeline::start(
                                &encoder,
                                sender,
                                ch,
                                stop,
                                VideoPacketFormat {
                                    kind: PackageType::KRaw,
                                    legacy_dynamic: false,
                                },
                                VideoCodecType::KH265,
                                1,
                            )?);

                            let interval =
                                Duration::from_nanos(1_000_000_000 / u64::from(sp.fps));
                            let budget_us = 1_000_000 / u128::from(sp.fps);
                            let duration = Duration::from_secs(3);
                            let mut lats = Vec::with_capacity((sp.fps as usize) * 4);
                            let mut vpps = Vec::with_capacity((sp.fps as usize) * 4);
                            let mut encs = Vec::with_capacity((sp.fps as usize) * 4);
                            let mut in_flight_submit: Option<Instant> = None;
                            let mut seen_keyframe = false;

                            barrier.wait();
                            let start = Instant::now();
                            let mut idx = 0u64;
                            while start.elapsed() < duration {
                                let due = start + interval.mul_f64(idx as f64);
                                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                                    std::thread::sleep(wait);
                                }
                                let f_start = Instant::now();
                                let slot = (idx & 1) as usize;
                                encoder.sync_slot(slot)?;
                                let bo = bos_ref[slot];
                                let frame = QsvFrame {
                                    slot,
                                    allocation: (slot as u64) + 1,
                                    fd: bo.fd.as_fd(),
                                    width: sp.src_w,
                                    height: sp.src_h,
                                    stride: bo.stride,
                                    fourcc: DRM_FORMAT_XRGB8888,
                                    modifier: bo.modifier,
                                };
                                let vpp_t0 = Instant::now();
                                let surf = encoder.vpp(&frame)?;
                                let vpp_us = vpp_t0.elapsed().as_micros();

                                if let Some(prev_t0) = in_flight_submit.take() {
                                    let done = pipeline.as_ref().unwrap().wait()?;
                                    ensure!(done.produced, "{} dropped frame", sp.name);
                                    lats.push(done.finished_at.saturating_duration_since(prev_t0).as_micros());
                                    encs.push(u128::from(done.encode_us));
                                }
                                vpps.push(vpp_us);
                                pipeline.as_ref().unwrap().submit(EncodeJob {
                                    captured_at: Instant::now(),
                                    surface: Some(surf),
                                    channel: (ch_idx + 3) as u8,
                                    idr: idx == 0,
                                    fps: sp.fps,
                                    vpp_us: vpp_us as u64,
                                })?;
                                in_flight_submit = Some(f_start);
                                while let Ok(pkt) = rx.try_recv() {
                                    if is_desktop_keyframe_au(VideoCodecType::KH265, &pkt.payload) {
                                        seen_keyframe = true;
                                    }
                                }
                                idx += 1;
                            }
                            if let Some(prev_t0) = in_flight_submit.take() {
                                let done = pipeline.as_ref().unwrap().wait()?;
                                ensure!(done.produced, "{} dropped final frame", sp.name);
                                lats.push(done.finished_at.saturating_duration_since(prev_t0).as_micros());
                                encs.push(u128::from(done.encode_us));
                            }
                            while let Ok(pkt) = rx.try_recv() {
                                if is_desktop_keyframe_au(VideoCodecType::KH265, &pkt.payload) {
                                    seen_keyframe = true;
                                }
                            }
                            ensure!(seen_keyframe, "{} produced no keyframe", sp.name);
                            let elapsed = start.elapsed().as_secs_f64();
                            let _ = pipeline.take().unwrap().finish();

                            let frames = lats.len();
                            let over_budget = lats.iter().filter(|&&us| us > budget_us).count();
                            let over_25ms = lats.iter().filter(|&&us| us > 25_000).count();
                            lats.sort_unstable();
                            vpps.sort_unstable();
                            encs.sort_unstable();
                            Ok(DispStat {
                                name: sp.name,
                                target_fps: sp.fps,
                                tile_cols: mode.tile_cols,
                                fps: frames as f64 / elapsed,
                                p50_us: lats[frames * 50 / 100],
                                p95_us: lats[frames * 95 / 100],
                                p99_us: lats[frames * 99 / 100],
                                max_us: lats[frames - 1],
                                vpp_p95_us: vpps[vpps.len() * 95 / 100],
                                enc_p95_us: encs[encs.len() * 95 / 100],
                                over_budget,
                                over_25ms,
                            })
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap())
                    .collect::<Result<Vec<_>>>()
            })?;

            let strict = std::env::var_os("PICO_QSV_STRICT_LATENCY").is_some_and(|v| v == "1");
            eprintln!("\n=== {label} ===");
            for st in &stats {
                eprintln!(
                    "  {:8} tgt={:3} tile={} | fps={:6.2} | lat(ms) p50={:.2} p95={:.2} p99={:.2} max={:.2} | vpp95={:.2} enc95={:.2} | >bgt={} >25ms={}",
                    st.name,
                    st.target_fps,
                    st.tile_cols,
                    st.fps,
                    st.p50_us as f64 / 1000.0,
                    st.p95_us as f64 / 1000.0,
                    st.p99_us as f64 / 1000.0,
                    st.max_us as f64 / 1000.0,
                    st.vpp_p95_us as f64 / 1000.0,
                    st.enc_p95_us as f64 / 1000.0,
                    st.over_budget,
                    st.over_25ms,
                );
            }
            for st in &stats {
                ensure!(
                    st.tile_cols == 0,
                    "{label} {}: expected multi-display tile_cols=0, got {}",
                    st.name,
                    st.tile_cols
                );
                ensure!(
                    st.max_us <= 60_000,
                    "{label} {}: max_us {} > 60000",
                    st.name,
                    st.max_us
                );
                if enforce {
                    let ratio = if strict {
                        0.98
                    } else if st.target_fps >= 165 {
                        0.85
                    } else {
                        0.95
                    };
                    let min_fps = f64::from(st.target_fps) * ratio;
                    ensure!(
                        st.fps >= min_fps,
                        "{label} {}: fps {:.2} < {:.2}",
                        st.name,
                        st.fps,
                        min_fps
                    );
                    if strict {
                        ensure!(
                            st.p95_us <= 12_000,
                            "{label} {}: p95_us {} > 12000",
                            st.name,
                            st.p95_us
                        );
                        ensure!(
                            st.max_us <= 25_000,
                            "{label} {}: max_us {} > 25000",
                            st.name,
                            st.max_us
                        );
                    }
                }
            }
        }
        Ok(())
    }
    #[test]
    #[ignore = "requires an Intel GPU with two HEVC Main QSV sessions"]
    fn live_native_vr_qsv_dmabuf_stereo() {
        use super::super::gbm::{DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_LINEAR, GbmDevice};
        use crate::media::encoder::EncoderBackend;
        use std::os::fd::AsRawFd;

        let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Qsv, None).unwrap();
        let node = device.as_deref().unwrap();
        let cfg = VideoEncoderConfig {
            backend: EncoderBackend::Qsv,
            device: device.clone(),
            codec: VideoCodecType::KH265,
            width: 1472,
            height: 1472,
            fps: 90,
            bitrate_kbps: 30_000,
            ..Default::default()
        };

        let gbm = GbmDevice::open_path(node).unwrap();
        let bos = [0, 1].map(|_| gbm.alloc_linear(2944, 1472, DRM_FORMAT_ABGR8888).unwrap());
        let mut eyes = [0, 1].map(|_| VrQsv::open(&cfg).unwrap());
        for (eye, encoder) in eyes.iter_mut().enumerate() {
            let crop = if eye == 0 {
                (0, 0, 1472, 1472)
            } else {
                (1472, 0, 1472, 1472)
            };
            for (slot, bo) in bos.iter().enumerate() {
                encoder
                    .bind_dmabuf_slot(
                        slot,
                        bo.fd.as_raw_fd(),
                        2944,
                        1472,
                        bo.stride,
                        DRM_FORMAT_ABGR8888,
                        DRM_FORMAT_MOD_LINEAR,
                        crop,
                    )
                    .unwrap();
            }
        }
        let mut next = [0; 2];
        let mut vpp_releases = 0usize;
        for i in 0..16 {
            let slot = i & 1;
            let idr = i == 0 || i == 4;
            for (eye, encoder) in eyes.iter_mut().enumerate() {
                if let Some((pts, au)) = encoder
                    .encode_dmabuf_slot(slot, idr, || vpp_releases += 1)
                    .unwrap()
                {
                    assert_eq!(pts, next[eye]);
                    if pts == 0 || pts == 4 {
                        assert!(crate::media::encoder::is_vr_keyframe_au(cfg.codec, au));
                    }
                    next[eye] += 1;
                }
            }
        }
        assert_eq!(vpp_releases, 32);
        assert!(
            next.iter().all(|n| *n >= 9),
            "excessive buffering: {next:?}"
        );
    }
}

#[cfg(test)]
pub(super) fn bench_qsv_stream(
    label: &str,
    src_w: u32,
    src_h: u32,
    width: u32,
    height: u32,
    fps: u32,
    duration: Duration,
) -> Result<(f64, u64, u64, u64)> {
    use super::gbm::{
        DRM_FORMAT_XRGB8888, GbmDevice, I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED,
    };
    use crate::proto::ps_rpc::package_config::PackageType;
    use std::os::fd::AsFd;

    let (_, device) =
        crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
    let node = device.as_deref().context("missing Intel render node")?;
    let gbm = GbmDevice::open_path(node)?;
    let cfg = VideoEncoderConfig {
        width,
        height,
        device: device.clone(),
        fps,
        bitrate_kbps: 20_000,
        codec: VideoCodecType::KH265,
        bit_depth_10: false,
        ..Default::default()
    };
    let mode = fast_mode(&cfg, 0);
    let bo0 = if mode.tiled {
        gbm.alloc_with_modifiers(src_w, src_h, DRM_FORMAT_XRGB8888, &[I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED])
            .or_else(|_| gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888))?
    } else {
        gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888)?
    };
    let bo1 = if mode.tiled {
        gbm.alloc_with_modifiers(src_w, src_h, DRM_FORMAT_XRGB8888, &[I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED])
            .or_else(|_| gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888))?
    } else {
        gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888)?
    };
    let bos_ref = [&bo0, &bo1];

    let (ctrl, _) = mpsc::channel(1);
    let (tx, mut rx) = mpsc::channel(32);
    let sender = PeerSender::new(ctrl, tx, "qsv-hybrid-bench".into(), false);
    let (_quit, stop) = watch::channel(false);
    let mut index = 1u32;
    let mut encoder = Encoder::open(&cfg, 0, 0, mode.low_power, mode.tile_cols)?;
    let mut pipeline = Some(Pipeline::start(
        &encoder,
        sender,
        Arc::new(AtomicU8::new(5)),
        stop,
        VideoPacketFormat {
            kind: PackageType::KDynamicExtension,
            legacy_dynamic: false,
        },
        VideoCodecType::KH265,
        index,
    )?);

    let interval = Duration::from_nanos(1_000_000_000 / u64::from(fps));
    let mut lats = Vec::with_capacity((fps as usize) * 4);
    let mut in_flight_submit: Option<Instant> = None;
    let start = Instant::now();
    let mut idx = 0u64;
    while start.elapsed() < duration {
        let due = start + interval.mul_f64(idx as f64);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let f_start = Instant::now();
        let slot = (idx & 1) as usize;
        encoder.sync_slot(slot)?;
        let bo = bos_ref[slot];
        let frame = QsvFrame {
            slot,
            allocation: (slot as u64) + 1,
            fd: bo.fd.as_fd(),
            width: src_w,
            height: src_h,
            stride: bo.stride,
            fourcc: DRM_FORMAT_XRGB8888,
            modifier: bo.modifier,
        };
        let vpp_t0 = Instant::now();
        let surf = encoder.vpp(&frame)?;
        let vpp_us = vpp_t0.elapsed().as_micros();
        if let Some(prev_t0) = in_flight_submit.take() {
            let done = pipeline.as_ref().unwrap().wait()?;
            anyhow::ensure!(done.produced, "{label} dropped frame");
            lats.push(done.finished_at.saturating_duration_since(prev_t0).as_micros() as u64);
        }
        pipeline.as_ref().unwrap().submit(EncodeJob {
            captured_at: Instant::now(),
            surface: Some(surf),
            channel: 5,
            idr: idx == 0,
            fps,
            vpp_us: vpp_us as u64,
        })?;
        in_flight_submit = Some(f_start);
        while rx.try_recv().is_ok() {}
        idx += 1;
    }
    if let Some(prev_t0) = in_flight_submit.take() {
        let done = pipeline.as_ref().unwrap().wait()?;
        anyhow::ensure!(done.produced, "{label} dropped final frame");
        lats.push(done.finished_at.saturating_duration_since(prev_t0).as_micros() as u64);
    }
    while rx.try_recv().is_ok() {}
    let elapsed = start.elapsed().as_secs_f64();
    index = pipeline.take().unwrap().finish();
    let _ = index;
    lats.sort_unstable();
    let achieved = lats.len() as f64 / elapsed;
    let avg = lats.iter().sum::<u64>() / lats.len().max(1) as u64;
    let p95 = lats[lats.len() * 95 / 100];
    let max = *lats.last().unwrap_or(&0);
    eprintln!("{label} QSV: fps={achieved:.2} lat_avg_us={avg} p95_us={p95} max_us={max}");
    Ok((achieved, avg, p95, max))
}
