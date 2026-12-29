//! Wayland DMA-BUF -> VA VPP -> direct Intel oneVPL (`libvpl.so.2` via dlopen).
//! Bypasses `libavcodec` completely for desktop and SteamVR streaming.

mod pipeline;
#[cfg(test)]
mod tests;

pub(super) use pipeline::{run, run_pipewire, waiting_for_output};

use super::native_screencopy::QsvFrame;
use crate::{
    media::encoder::VideoEncoderConfig,
    proto::ps_rpc::video_codec_config::VideoCodecType,
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::fd::AsRawFd,
};
use tracing::debug;

unsafe extern "C" {
    fn pico_vpl_open(
        node: *const c_char,
        w: u32,
        h: u32,
        pad: u32,
        rotation: u32,
        codec_id: i32,
        fps: i32,
        kbps: i32,
        bt601: i32,
        full: i32,
        p010: i32,
        low_power: i32,
        tile_cols: i32,
        async_depth: i32,
        intra_refresh: i32,
        error: *mut c_char,
    ) -> *mut c_void;
    fn pico_vpl_set_bitrate(s: *mut c_void, kbps: i32, error: *mut c_char) -> i32;
    fn pico_vpl_sync_slot(s: *mut c_void, slot: i32, error: *mut c_char) -> i32;
    fn pico_vpl_bind_slot(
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
    fn pico_vpl_bind_slot_crop(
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
    fn pico_vpl_bind_slot_planes(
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
    fn pico_vpl_bind_slot_nv12(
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
    fn pico_vpl_vpp(s: *mut c_void, slot: i32, error: *mut c_char) -> *mut c_void;
    fn pico_vpl_direct_nv12_used(s: *const c_void) -> i32;
    fn pico_vpl_slot_is_direct_nv12(s: *const c_void, slot: i32) -> i32;
    fn pico_vpl_intra_refresh_active(s: *const c_void) -> i32;
    fn pico_vpl_surface_free(surface: *mut c_void);
    #[cfg(test)]
    fn pico_vpl_inflight(s: *const c_void) -> i32;
    fn pico_vpl_submit(
        s: *mut c_void,
        surface: *mut c_void,
        idr: i32,
        error: *mut c_char,
    ) -> i32;
    fn pico_vpl_submit_slot(
        s: *mut c_void,
        bs_slot: i32,
        surface: *mut c_void,
        idr: i32,
        error: *mut c_char,
    ) -> i32;
    fn pico_vpl_collect(
        s: *mut c_void,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    fn pico_vpl_collect_slot(
        s: *mut c_void,
        bs_slot: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    #[allow(dead_code)]
    fn pico_vpl_encode(
        s: *mut c_void,
        surface: *mut c_void,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    fn pico_vpl_encode_rgb0(
        s: *mut c_void,
        src: *const u8,
        len: usize,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    fn pico_vpl_close(s: *mut c_void);
}

struct VplSurface(*mut c_void);
impl Drop for VplSurface {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { pico_vpl_surface_free(self.0) };
        }
    }
}
impl VplSurface {
    fn into_raw(mut self) -> *mut c_void {
        let p = self.0;
        self.0 = std::ptr::null_mut();
        p
    }
}

const VPL_SLOTS: usize = 4;

struct Encoder {
    raw: *mut c_void,
    inputs: [Option<u64>; VPL_SLOTS],
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { pico_vpl_close(self.raw) };
    }
}

fn codec_id(codec: VideoCodecType) -> Result<i32> {
    match codec {
        VideoCodecType::KH264 => Ok(1),
        VideoCodecType::KH265 => Ok(2),
        VideoCodecType::KAv1 => Ok(3),
        _ => anyhow::bail!("unsupported VPL codec: {codec:?}"),
    }
}

fn low_power_enabled(cfg: &VideoEncoderConfig) -> bool {
    match std::env::var_os("PICO_QSV_LOW_POWER") {
        Some(v) => v != "0",
        None => cfg.qsv_low_power,
    }
}

impl Encoder {
    fn open_at_rate(
        cfg: &VideoEncoderConfig,
        pad: u32,
        rotation: u32,
        low_power: bool,
        tile_cols: u32,
        kbps: u32,
        async_depth: u32,
    ) -> Result<Self> {
        let cid = codec_id(cfg.codec)?;
        ensure!(
            rotation < 4
                && cfg.width <= 8192
                && cfg.height <= 8192
                && pad <= 64
                && (15..=crate::refresh_rate::MAX_DESKTOP_FPS).contains(&cfg.fps)
                && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265),
            "unsupported VPL mode"
        );
        let node = CString::new(cfg.device.as_deref().context("missing VPL DRM node")?)?;
        let mut error = [0; 256];
        let ptr = unsafe {
            pico_vpl_open(
                node.as_ptr(),
                cfg.width,
                cfg.height,
                pad,
                rotation,
                cid,
                cfg.fps as i32,
                kbps as i32,
                i32::from(cfg.qsv_color.bt601),
                i32::from(cfg.qsv_color.full_range),
                i32::from(cfg.bit_depth_10),
                i32::from(low_power),
                tile_cols as i32,
                async_depth.clamp(1, 2) as i32,
                i32::from(cfg.tuning.effective_intra_refresh()),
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
            inputs: [None; VPL_SLOTS],
        })
    }

    #[allow(dead_code)]
    fn intra_refresh_active(&self) -> bool {
        unsafe { pico_vpl_intra_refresh_active(self.raw) != 0 }
    }

    fn set_bitrate(&mut self, kbps: u32) -> Result<bool> {
        ensure!((500..=1_000_000).contains(&kbps), "invalid VPL bitrate");
        let mut error = [0; 256];
        let rc = unsafe { pico_vpl_set_bitrate(self.raw, kbps as i32, error.as_mut_ptr()) };
        ensure!(
            rc >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(rc == 1)
    }

    fn sync_slot(&mut self, slot: usize) -> Result<()> {
        ensure!(slot < VPL_SLOTS, "invalid VPL slot");
        let mut error = [0; 256];
        let rc = unsafe { pico_vpl_sync_slot(self.raw, slot as i32, error.as_mut_ptr()) };
        ensure!(
            rc == 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(())
    }

    fn vpp(&mut self, frame: &QsvFrame<'_>) -> Result<VplSurface> {
        ensure!(frame.slot < VPL_SLOTS, "invalid VPL slot");
        let mut error = [0; 256];
        if self.inputs[frame.slot] != Some(frame.allocation) {
            let rc = unsafe {
                pico_vpl_bind_slot(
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
        }
        let surface = unsafe { pico_vpl_vpp(self.raw, frame.slot as i32, error.as_mut_ptr()) };
        ensure!(
            !surface.is_null(),
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(VplSurface(surface))
    }

    fn submit_slot(
        &mut self,
        bs_slot: usize,
        surface: Option<VplSurface>,
        idr: bool,
    ) -> Result<bool> {
        let mut error = [0; 256];
        let raw_surface = surface.map_or(std::ptr::null_mut(), VplSurface::into_raw);
        let rc = unsafe {
            pico_vpl_submit_slot(
                self.raw,
                bs_slot as i32,
                raw_surface,
                i32::from(idr),
                error.as_mut_ptr(),
            )
        };
        ensure!(
            rc >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(rc > 0)
    }

    #[cfg(test)]
    fn inflight(&self) -> usize {
        unsafe { pico_vpl_inflight(self.raw).max(0) as usize }
    }

    #[cfg(test)]
    fn submit(&mut self, frame: Option<&QsvFrame<'_>>, idr: bool) -> Result<bool> {
        let surface = match frame {
            Some(f) => Some(self.vpp(f)?),
            None => None,
        };
        let mut error = [0; 256];
        let raw_surface = surface.map_or(std::ptr::null_mut(), VplSurface::into_raw);
        let rc = unsafe {
            pico_vpl_submit(self.raw, raw_surface, i32::from(idr), error.as_mut_ptr())
        };
        ensure!(
            rc >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        if rc == 0
            && let Some(f) = frame
        {
            self.sync_slot(f.slot)?;
        }
        Ok(rc > 0)
    }

    fn collect(&mut self) -> Result<Option<(i64, &[u8])>> {
        let mut error = [0; 256];
        let mut data = std::ptr::null();
        let mut pts = -1;
        let n = unsafe { pico_vpl_collect(self.raw, &mut data, &mut pts, error.as_mut_ptr()) };
        ensure!(
            n >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        if n == 0 {
            return Ok(None);
        }
        ensure!(
            !data.is_null() && n <= 16 * 1024 * 1024 && pts >= 0,
            "invalid VPL packet"
        );
        Ok(Some((pts, unsafe { std::slice::from_raw_parts(data, n as usize) })))
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn encode_packet(
        &mut self,
        frame: Option<&QsvFrame<'_>>,
        idr: bool,
    ) -> Result<Option<(i64, &[u8])>> {
        let surface = match frame {
            Some(f) => Some(self.vpp(f)?),
            None => None,
        };
        let mut error = [0; 256];
        let mut data = std::ptr::null();
        let mut pts = -1;
        let raw_surface = surface.map_or(std::ptr::null_mut(), VplSurface::into_raw);
        let n = unsafe {
            pico_vpl_encode(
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
            !data.is_null() && n <= 16 * 1024 * 1024 && pts >= 0,
            "invalid VPL packet"
        );
        Ok(Some((pts, unsafe { std::slice::from_raw_parts(data, n as usize) })))
    }
}

/// Owned exclusively by one SteamVR eye worker. Direct oneVPL (no libavcodec).
pub(crate) struct VrVpl(Encoder);

impl VrVpl {
    pub(crate) fn open(cfg: &VideoEncoderConfig) -> Result<Self> {
        ensure!(
            (500..=1_000_000).contains(&cfg.bitrate_kbps),
            "invalid VR VPL rate"
        );
        let vcs = cfg
            .device
            .as_deref()
            .map_or(0, crate::media::gpu::intel_vcs_engines);
        let tile_cols = if cfg.codec == VideoCodecType::KH265 && vcs >= 2 && cfg.width >= 512 {
            2
        } else {
            0
        };
        if low_power_enabled(cfg) {
            match Encoder::open_at_rate(cfg, 0, 0, true, tile_cols, cfg.bitrate_kbps, 1) {
                Ok(enc) => return Ok(Self(enc)),
                Err(err) => {
                    debug!(%err, "VR VPL low_power unavailable; retrying standard VPL");
                }
            }
        }
        Encoder::open_at_rate(cfg, 0, 0, false, 0, cfg.bitrate_kbps, 1).map(Self)
    }

    pub(crate) fn set_bitrate(&mut self, kbps: u32) -> Result<()> {
        self.0.set_bitrate(kbps).map(|_| ())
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
        ensure!(slot < VPL_SLOTS, "invalid VPL slot");
        let mut error = [0; 256];
        let rc = unsafe {
            pico_vpl_bind_slot_crop(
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
        ensure!(slot < VPL_SLOTS, "invalid VPL slot");
        let mut error = [0; 256];
        let rc = unsafe {
            pico_vpl_bind_slot_nv12(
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

    #[allow(dead_code)]
    pub(crate) fn direct_nv12_used(&self) -> bool {
        unsafe { pico_vpl_direct_nv12_used(self.0.raw) != 0 }
    }

    #[allow(dead_code)]
    pub(crate) fn intra_refresh_active(&self) -> bool {
        self.0.intra_refresh_active()
    }

    pub(crate) fn encode_dmabuf_slot(
        &mut self,
        slot: usize,
        idr: bool,
        on_vpp_done: impl FnOnce(),
    ) -> Result<Option<(i64, &[u8])>> {
        ensure!(slot < VPL_SLOTS, "invalid VPL slot");
        let mut error = [0; 256];
        let raw_surface = unsafe { pico_vpl_vpp(self.0.raw, slot as i32, error.as_mut_ptr()) };
        ensure!(
            !raw_surface.is_null(),
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        let surface = VplSurface(raw_surface);
        let direct_nv12 =
            unsafe { pico_vpl_slot_is_direct_nv12(self.0.raw, slot as i32) != 0 };
        let mut on_vpp_done = Some(on_vpp_done);
        if !direct_nv12 {
            // RGB VPP path: sync VPP completion (~0.3 ms) and release the shared
            // DMA-BUF slot BEFORE submitting to VCS encode (2-5 ms).
            self.0.sync_slot(slot)?;
            if let Some(cb) = on_vpp_done.take() {
                cb();
            }
        }
        let rc = unsafe {
            pico_vpl_submit(
                self.0.raw,
                surface.into_raw(),
                i32::from(idr),
                error.as_mut_ptr(),
            )
        };
        let sync_res = if direct_nv12 {
            // Direct NV12 path has no VPP copy; keep the input DMA-BUF locked
            // until VCS finishes reading/encoding it.
            let res = self.0.sync_slot(slot);
            if let Some(cb) = on_vpp_done.take() {
                cb();
            }
            res
        } else {
            Ok(())
        };
        ensure!(
            rc >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        sync_res?;
        if rc == 0 {
            return Ok(None);
        }
        self.0.collect()
    }

    pub(crate) fn encode(&mut self, rgb: &[u8], idr: bool) -> Result<Option<(i64, &[u8])>> {
        let mut error = [0; 256];
        let mut data = std::ptr::null();
        let mut pts = -1;
        let n = unsafe {
            pico_vpl_encode_rgb0(
                self.0.raw,
                rgb.as_ptr(),
                rgb.len(),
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
            return Ok(None);
        }
        ensure!(
            !data.is_null() && n <= 16 * 1024 * 1024 && pts >= 0,
            "invalid VR VPL packet"
        );
        Ok(Some((pts, unsafe { std::slice::from_raw_parts(data, n as usize) })))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("niri output status unknown")]
pub(super) struct OutputUnknown;
