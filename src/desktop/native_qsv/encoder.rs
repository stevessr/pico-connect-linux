use super::cadence::low_power_enabled;
use crate::{
    desktop::native_screencopy::QsvFrame,
    media::encoder::VideoEncoderConfig,
    proto::ps_rpc::video_codec_config::VideoCodecType,
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::fd::AsRawFd,
    time::Instant,
};
use tracing::debug;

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
    pub(super) fn pico_qsv_vpp(s: *mut c_void, slot: i32, error: *mut c_char) -> *mut c_void;
    fn pico_qsv_surface_free(surface: *mut c_void);
    pub(super) fn pico_qsv_encode(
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

pub(super) struct QsvSurface(pub(super) *mut c_void);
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

pub(super) const QSV_SLOTS: usize = 4;

pub(super) struct Encoder {
    pub(super) raw: *mut c_void,
    inputs: [Option<u64>; QSV_SLOTS],
    #[cfg(test)]
    pub(super) bindings: usize,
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
