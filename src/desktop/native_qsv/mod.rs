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
    pub(super) fn pico_qsv_open(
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
    pub(super) fn pico_qsv_sync_slot(s: *mut c_void, slot: i32, error: *mut c_char) -> i32;
    pub(super) fn pico_qsv_bind_slot(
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
    pub(super) fn pico_qsv_bind_slot_crop(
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
    pub(super) fn pico_qsv_bind_slot_planes(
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
    pub(super) fn pico_qsv_bind_slot_nv12(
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
    pub(super) fn pico_qsv_vpp(s: *mut c_void, slot: i32, error: *mut c_char) -> *mut c_void;
    pub(super) fn pico_qsv_surface_free(surface: *mut c_void);
    pub(super) fn pico_qsv_encode(
        s: *mut c_void,
        surface: *mut c_void,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    pub(super) fn pico_qsv_encode_rgb0(
        s: *mut c_void,
        src: *const u8,
        len: usize,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    pub(super) fn pico_qsv_close(s: *mut c_void);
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
    pub(super) fn into_raw(mut self) -> *mut c_void {
        let p = self.0;
        self.0 = std::ptr::null_mut();
        p
    }
}

const QSV_SLOTS: usize = 4;

struct Encoder {
    raw: *mut c_void,
    inputs: [Option<u64>; QSV_SLOTS],
    #[cfg(test)]
    bindings: usize,
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { pico_qsv_close(self.raw) }
    }
}

impl Encoder {
    pub(super) fn open(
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

    pub(super) fn open_at_rate(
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
            inputs: [None; QSV_SLOTS],
            #[cfg(test)]
            bindings: 0,
        })
    }

    pub(super) fn sync_slot(&mut self, slot: usize) -> Result<()> {
        ensure!(slot < QSV_SLOTS, "invalid QSV slot");
        let mut error = [0; 256];
        let rc = unsafe { pico_qsv_sync_slot(self.raw, slot as i32, error.as_mut_ptr()) };
        ensure!(
            rc == 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(())
    }

    pub(super) fn vpp(&mut self, frame: &QsvFrame<'_>) -> Result<QsvSurface> {
        ensure!(frame.slot < QSV_SLOTS, "invalid QSV slot");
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

    pub(super) fn prepare_surface(&mut self, frame: &QsvFrame<'_>) -> Result<(QsvSurface, u64, Instant)> {
        let at = Instant::now();
        let surface = self.vpp(frame)?;
        let vpp_us = at.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        Ok((surface, vpp_us, at))
    }

    // Synchronous helper used when PICO_QSV_PIPELINE=0 and in tests.
    // The returned slice belongs to this encoder until the next encode call.
    #[cfg(test)]
    pub(super) fn encode(&mut self, frame: Option<&QsvFrame<'_>>, idr: bool) -> Result<Option<&[u8]>> {
        Ok(self.encode_packet(frame, idr)?.map(|(_, bytes)| bytes))
    }

    pub(super) fn encode_packet(&mut self, frame: Option<&QsvFrame<'_>>, idr: bool) -> Result<Option<(i64, &[u8])>> {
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
        ensure!(slot < QSV_SLOTS, "invalid QSV slot");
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
        ensure!(slot < QSV_SLOTS, "invalid QSV slot");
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
        ensure!(slot < QSV_SLOTS, "invalid QSV slot");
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


mod pipeline;
#[cfg(test)]
mod tests;
use pipeline::*;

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
    pub(super) fn enter() -> Self {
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
    let mut bound = DmabufSlotCache::<QSV_SLOTS>::new();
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
            let key = DmabufPlaneKey::from_frame(&frame)?;
            let slot = if let Some(s) = bound.get(key) { s } else {
                let (n, fds, strides, offsets) = DmabufPlaneKey::plane_layout(&frame);
                let s = next_slot % QSV_SLOTS;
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
    pub(super) fn desired(&self) -> u32 {
        self.winner.unwrap_or(if self.baseline.is_some() { 0 } else { 2 })
    }

    pub(super) fn observe(&mut self, tiles: u32, cost_us: u64, budget_us: u64) {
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
    pub(super) fn new() -> Self {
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

    pub(super) fn record_fresh(&mut self, overlapped: bool) {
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

    pub(super) fn record_packet(&mut self, input: Submission, finished: Instant, accepted: bool) {
        self.last_pts = Some(input.pts);
        self.recovery += u64::from(input.idr);
        self.rejected += u64::from(!accepted);
        self.source_to_queue_max_us = self.source_to_queue_max_us.max(
            finished.saturating_duration_since(input.captured_at).as_micros() as u64,
        );
    }

    pub(super) fn maybe_report(&mut self, output: &str, tile_cols: u32, kbps: u32) {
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
pub(super) use tests::bench_qsv_stream;
