//! Wayland DMA-BUF -> VA VPP -> direct Intel oneVPL (`libvpl.so.2` via dlopen).
//! Bypasses `libavcodec` completely for desktop and SteamVR streaming.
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
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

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
    fn pico_vpl_intra_refresh_active(s: *const c_void) -> i32;
    fn pico_vpl_surface_free(surface: *mut c_void);
    fn pico_vpl_inflight(s: *const c_void) -> i32;
    fn pico_vpl_submit(
        s: *mut c_void,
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

struct Encoder {
    raw: *mut c_void,
    inputs: [Option<u64>; 2],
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
        })
    }

    #[allow(dead_code)]
    fn intra_refresh_active(&self) -> bool {
        unsafe { pico_vpl_intra_refresh_active(self.raw) != 0 }
    }

    fn set_bitrate(&mut self, kbps: u32) -> Result<()> {
        ensure!((500..=1_000_000).contains(&kbps), "invalid VPL bitrate");
        let mut error = [0; 256];
        let rc = unsafe { pico_vpl_set_bitrate(self.raw, kbps as i32, error.as_mut_ptr()) };
        ensure!(
            rc == 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(())
    }

    fn sync_slot(&mut self, slot: usize) -> Result<()> {
        ensure!(slot < 2, "invalid VPL slot");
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
        ensure!(frame.slot < 2, "invalid VPL slot");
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

    fn inflight(&self) -> usize {
        unsafe { pico_vpl_inflight(self.raw).max(0) as usize }
    }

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
        self.0.set_bitrate(kbps)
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
        ensure!(slot < 2, "invalid VPL slot");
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
        ensure!(slot < 2, "invalid VPL slot");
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
        ensure!(slot < 2, "invalid VPL slot");
        let mut error = [0; 256];
        let raw_surface = unsafe { pico_vpl_vpp(self.0.raw, slot as i32, error.as_mut_ptr()) };
        ensure!(
            !raw_surface.is_null(),
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        let surface = VplSurface(raw_surface);
        // Submit immediately so VCS encode overlaps with VPP completion/fence wait.
        let rc = unsafe {
            pico_vpl_submit(
                self.0.raw,
                surface.into_raw(),
                i32::from(idr),
                error.as_mut_ptr(),
            )
        };
        let sync_res = self.0.sync_slot(slot);
        on_vpp_done();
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

pub(super) fn waiting_for_output(err: &anyhow::Error) -> bool {
    err.is::<OutputUnavailable>() || err.is::<OutputUnknown>()
}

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
    crate::thread_sched::configure_realtime_media_thread("desktop-vpl-pw");
    use std::collections::HashMap;
    use std::os::fd::IntoRawFd;
    use super::native_desktop::PwFrame;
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
    ensure!(!cap.0.is_null(), "native PipeWire open failed for oneVPL");
    let lp = low_power_enabled(cfg);
    let vcs = cfg.device.as_deref().map_or(0, crate::media::gpu::intel_vcs_engines);
    let tile_cols = if cfg.codec == VideoCodecType::KH265 && lp && vcs >= 2 && cfg.width + pad >= 512 { 2 } else { 0 };
    let kbps = cfg.bitrate_kbps.clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS);
    let mut encoder = match Encoder::open_at_rate(cfg, pad, rotation, lp, tile_cols, kbps, 1) {
        Ok(e) => e,
        Err(err) if lp => {
            warn!(%err, "oneVPL PipeWire low_power unavailable; retrying standard");
            Encoder::open_at_rate(cfg, pad, rotation, false, 0, kbps, 1)?
        }
        Err(err) => return Err(err),
    };
    info!(node = pw.node_id, codec = ?cfg.codec, "native PipeWire DMA-BUF -> Intel oneVPL active");
    let mut abr = super::desktop_adaptation::DesktopAbrState::new(kbps);
    let node_label = format!("pw-{}", pw.node_id);
    let mut bound: HashMap<Vec<(u64, u64, u32)>, usize> = HashMap::new();
    let mut next_slot = 0usize;
    let mut frame = PwFrame::empty();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);

    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = channel.load(Ordering::Acquire);
        if sender.defer_unbound_desktop(ch) {
            if last_ch != 0 {
                last_ch = 0;
                started = false;
                need_idr = true;
            }
            continue;
        }
        if ch != last_ch {
            last_ch = ch;
            need_idr = true;
            abr.reset_channel();
        }
        while keyframe.try_recv().is_ok() { need_idr = true; }
        let (next_kbps, changed, congested) = abr.poll(&sender, "vpl", &node_label, ch, &mut need_idr);
        if changed && let Err(err) = encoder.set_bitrate(next_kbps) {
            warn!(%err, next_kbps, "oneVPL PipeWire bitrate update failed");
        }
        if congested {
            abr.wait_for_writer(&sender, ch);
            continue;
        }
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
            let mut key = Vec::with_capacity(n);
            for p in 0..n {
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                ensure!(unsafe { libc::fstat(fds[p], &mut st) } == 0, "DMA-BUF fstat failed");
                key.push((st.st_dev, st.st_ino, offsets[p]));
            }
            let slot = if let Some(&s) = bound.get(&key) { s } else {
                let s = next_slot & 1;
                next_slot = next_slot.wrapping_add(1);
                let mut err = [0 as c_char; 256];
                let brc = unsafe {
                    pico_vpl_bind_slot_planes(
                        encoder.raw, s as i32, n as u32,
                        fds.as_ptr(), strides.as_ptr(), offsets.as_ptr(),
                        frame.width, frame.height, frame.fourcc, frame.modifier,
                        0, 0, 0, 0, err.as_mut_ptr(),
                    )
                };
                ensure!(brc == 0, "{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
                if bound.len() >= 2 { bound.clear(); }
                bound.insert(key, s);
                s
            };
            let mut err = [0 as c_char; 256];
            let enc_t0 = Instant::now();
            let surf = unsafe { pico_vpl_vpp(encoder.raw, slot as i32, err.as_mut_ptr()) };
            if surf.is_null() {
                unsafe { pico_pw_release(cap.0) };
                anyhow::bail!("{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
            }
            let vpl_surf = VplSurface(surf);
            let sub = unsafe { pico_vpl_submit(encoder.raw, vpl_surf.into_raw(), i32::from(need_idr), err.as_mut_ptr()) };
            let sync_res = encoder.sync_slot(slot);
            unsafe { pico_pw_release(cap.0) };
            ensure!(sub >= 0, "{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
            sync_res?;
            let res = if sub == 0 { None } else { encoder.collect()? };
            (res, enc_t0.elapsed().as_micros().max(1) as u64)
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
    crate::thread_sched::configure_realtime_media_thread("desktop-vpl");
    if *stop.borrow() || stop.has_changed().is_err() {
        return Ok(());
    }
    let layout = active_layout(output, &stop)?;
    let output_refresh_mhz = layout.output_refresh_mhz(output);
    let transform = layout.output_transform(output).context(OutputUnknown)?;
    let rotation = super::capture::native_transform(transform).context("unsupported rotation")?;
    let lp = low_power_enabled(cfg);
    let tiled = std::env::var_os("PICO_QSV_TILED").is_none_or(|v| v != "0");
    let vcs = cfg
        .device
        .as_deref()
        .map_or(0, crate::media::gpu::intel_vcs_engines);
    let tile_cols = if cfg.codec == VideoCodecType::KH265 && lp && vcs >= 2 && cfg.width + pad >= 512 {
        2
    } else {
        0
    };
    let modes = [(lp, tile_cols, tiled), (false, 0, false)];
    let mut last_err = None;
    for (idx, (low_power, tiles, use_tiled)) in modes.into_iter().enumerate() {
        if idx > 0 && (low_power, tiles, use_tiled) == modes[0] {
            continue;
        }
        match stream(
            output,
            cfg,
            pad,
            rotation,
            output_refresh_mhz,
            low_power,
            tiles,
            use_tiled,
            &sender,
            &channel,
            package,
            &stop,
            keyframe,
            index,
        ) {
            Ok(()) => return Ok(()),
            Err(_) if *stop.borrow() || stop.has_changed().is_err() => return Ok(()),
            Err(err) if waiting_for_output(&err) => return Err(err),
            Err(err) => {
                if let Err(status) = active_layout(output, &stop) {
                    return Err(status);
                }
                if idx == 0 {
                    warn!(%output, %err, low_power, tiles, use_tiled, "retrying standard native VPL");
                }
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("native VPL failed")))
}

#[allow(clippy::too_many_arguments)]
fn stream(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    rotation: u32,
    output_refresh_mhz: Option<u32>,
    low_power: bool,
    tile_cols: u32,
    tiled: bool,
    sender: &PeerSender,
    channel: &Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: &watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    let node = cfg.device.as_deref().context("missing VPL DRM node")?;
    let measuring = sender.benchmark_origin.is_some();
    let mut cap = Capture::open_qsv(output, cfg.fps, node, measuring, tiled)?;
    cap.set_output_refresh_mhz(output_refresh_mhz);
    let kbps = cfg
        .bitrate_kbps
        .clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS);
    let async_depth = std::env::var("PICO_VPL_ASYNC_DEPTH")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(2, |d| d.clamp(1, 2));
    let mut encoder =
        Encoder::open_at_rate(cfg, pad, rotation, low_power, tile_cols, kbps, async_depth)?;
    info!(
        %output,
        %node,
        rotation,
        low_power,
        tile_cols,
        async_depth,
        tiled,
        width = cfg.width,
        height = cfg.height,
        fps = cfg.fps,
        codec = ?cfg.codec,
        "Intel oneVPL DMA-BUF -> VA VPP -> direct VPL active"
    );

    let fps = u64::from(cfg.fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS));
    let frame_interval = Duration::from_nanos(1_000_000_000 / fps);
    let heartbeat = if measuring {
        frame_interval
    } else {
        Duration::from_secs(1)
    };
    let mut abr = super::desktop_adaptation::DesktopAbrState::new(kbps);
    let mut need_idr = true;
    let mut started = false;
    let mut last_channel = 0u8;
    let mut last_encode = Instant::now();

    let mut idle_stop = stop.clone();
    let mut idle_runtime = tokio::runtime::Handle::try_current().ok();
    let emit_au = |au: &[u8],
                       ch: u8,
                       encode_us: u64,
                       index: &mut u32,
                       started: &mut bool,
                       need_idr: &mut bool,
                       last_encode: &mut Instant| {
        let key = is_desktop_keyframe_au(cfg.codec, au);
        let pkt = package_desktop_au_slice_timed(package, *index, au, encode_us);
        *index = index.wrapping_add(1);
        sender.record_desktop_encode_us(ch, encode_us);
        let accepted = sender.try_send_native_desktop_frame(ch, pkt, key, cfg.fps);
        if accepted {
            *started = true;
            *need_idr = false;
            *last_encode = Instant::now();
        } else {
            *need_idr = true;
        }
        debug!(%output, key, accepted, bytes = au.len(), "VPL desktop frame");
    };

    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = channel.load(Ordering::Acquire);
        if sender.defer_unbound_desktop(ch) {
            while encoder.inflight() > 0 { let _ = encoder.collect()?; }
            if last_channel != 0 {
                last_channel = 0;
                started = false;
                need_idr = true;
            }
            continue;
        }
        if ch != last_channel {
            last_channel = ch;
            need_idr = true;
            abr.reset_channel();
        }
        while keyframe.try_recv().is_ok() {
            need_idr = true;
        }
        let (next_kbps, changed, congested) = abr.poll(sender, "vpl", output, ch, &mut need_idr);
        if changed && let Err(err) = encoder.set_bitrate(next_kbps) {
            warn!(%output, %err, next_kbps, "oneVPL bitrate update failed");
        }
        if congested && encoder.inflight() == 0 {
            abr.wait_for_writer(sender, ch);
            continue;
        }
        if started && !need_idr && encoder.inflight() == 0 && cap.idle_fd().is_some() {
            let remaining = heartbeat.saturating_sub(last_encode.elapsed());
            if !remaining.is_zero() && idle_runtime.is_some() {
                super::native_screencopy::wait_for_idle(
                    &cap, &mut idle_runtime, &mut idle_stop, keyframe, remaining,
                    ch, &channel, &sender, &mut need_idr,
                );
                if *stop.borrow() || stop.has_changed().is_err() { break; }
                if channel.load(Ordering::Acquire) != ch { continue; }
            }
        }
        if async_depth >= 2 {
            let slot = cap.next_slot();
            encoder.sync_slot(slot)?;
            let timeout_ms = if encoder.inflight() > 0 {
                0
            } else {
                frame_interval.as_millis().clamp(1, 50) as i32
            };
            let fresh = cap.next_qsv(timeout_ms)?;
            if let Some(frame) = fresh.as_ref() {
                let enc_t0 = Instant::now();
                if encoder.inflight() >= 2
                    && let Some((_, au)) = encoder.collect()?
                {
                    let us = enc_t0.elapsed().as_micros().max(1) as u64;
                    emit_au(au, ch, us, index, &mut started, &mut need_idr, &mut last_encode);
                }
                let _ = encoder.submit(Some(frame), need_idr)?;
            } else if encoder.inflight() > 0 {
                let enc_t0 = Instant::now();
                if let Some((_, au)) = encoder.collect()? {
                    let us = enc_t0.elapsed().as_micros().max(1) as u64;
                    emit_au(au, ch, us, index, &mut started, &mut need_idr, &mut last_encode);
                }
            } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
                let _ = encoder.submit(None, need_idr)?;
            }
        } else {
            let slot = cap.next_slot();
            encoder.sync_slot(slot)?;
            let fresh = cap.next_qsv(frame_interval.as_millis().clamp(1, 50) as i32)?;
            let enc_t0 = Instant::now();
            let encoded = if let Some(frame) = fresh.as_ref() {
                encoder.encode_packet(Some(frame), need_idr)?
            } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
                encoder.encode_packet(None, need_idr)?
            } else {
                None
            };
            let us = enc_t0.elapsed().as_micros().max(1) as u64;
            if let Some((_, au)) = encoded {
                emit_au(au, ch, us, index, &mut started, &mut need_idr, &mut last_encode);
            }
        }
    }
    while encoder.inflight() > 0 {
        let ch = channel.load(Ordering::Acquire);
        let enc_t0 = Instant::now();
        if let Some((_, au)) = encoder.collect()? {
            let us = enc_t0.elapsed().as_micros().max(1) as u64;
            emit_au(au, ch, us, index, &mut started, &mut need_idr, &mut last_encode);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoder::EncoderBackend;

    #[test]
    #[ignore = "requires an Intel GPU with oneVPL runtime (libvpl.so.2)"]
    fn live_native_vpl_vr_dmabuf_stereo() {
        use super::super::gbm::{DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_LINEAR, GbmDevice};

        let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Vpl, None).unwrap();
        let node = device.as_deref().unwrap();
        let cfg = VideoEncoderConfig {
            backend: EncoderBackend::Vpl,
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
        let mut eyes = [0, 1].map(|_| VrVpl::open(&cfg).unwrap());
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
            if i == 8 {
                for encoder in &mut eyes {
                    encoder.set_bitrate(15_000).unwrap();
                }
            }
            let slot = i & 1;
            let idr = i == 0 || i == 4 || i == 8;
            for (eye, encoder) in eyes.iter_mut().enumerate() {
                if let Some((pts, au)) = encoder
                    .encode_dmabuf_slot(slot, idr, || vpp_releases += 1)
                    .unwrap()
                {
                    assert_eq!(pts, next[eye]);
                    if pts == 0 || pts == 4 || pts == 8 {
                        assert!(crate::media::encoder::is_vr_keyframe_au(cfg.codec, au));
                    }
                    next[eye] += 1;
                }
            }
        }
        assert_eq!(vpp_releases, 32);
        assert!(next.iter().all(|n| *n >= 14), "unexpected buffering: {next:?}");
    }

    #[test]
    #[ignore = "requires an Intel GPU with oneVPL runtime (libvpl.so.2)"]
    fn live_native_vpl_vr_shm_stereo() {
        let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Vpl, None).unwrap();
        let cfg = VideoEncoderConfig {
            backend: EncoderBackend::Vpl,
            device,
            codec: VideoCodecType::KH264,
            width: 1472,
            height: 1472,
            fps: 90,
            bitrate_kbps: 30_000,
            ..Default::default()
        };
        let mut eyes = [0, 1].map(|_| VrVpl::open(&cfg).unwrap());
        let mut next = [0; 2];
        for i in 0..16 {
            if i == 8 {
                for encoder in &mut eyes {
                    encoder.set_bitrate(15_000).unwrap();
                }
            }
            let rgb = vec![(i * 15) as u8; 1472 * 1472 * 4];
            let idr = i == 0 || i == 4 || i == 8;
            for (eye, encoder) in eyes.iter_mut().enumerate() {
                if let Some((pts, au)) = encoder.encode(&rgb, idr).unwrap() {
                    assert_eq!(pts, next[eye]);
                    if pts == 0 || pts == 4 || pts == 8 {
                        assert!(crate::media::encoder::is_vr_keyframe_au(cfg.codec, au));
                    }
                    next[eye] += 1;
                }
            }
        }
        assert!(next.iter().all(|n| *n >= 14), "unexpected buffering: {next:?}");
    }

    #[test]
    #[ignore = "requires Intel oneVPL /dev/dri/renderD128 and verifies stacked NV12 DMA-BUF + sync_file"]
    fn live_native_vpl_vr_dmabuf_nv12_and_sync_file() {
        use super::super::gbm::{DRM_FORMAT_ABGR8888, GbmDevice};
        let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Vpl, None).unwrap();
        let node = device.as_deref().unwrap();
        let cfg = VideoEncoderConfig {
            backend: EncoderBackend::Vpl,
            device: device.clone(),
            codec: VideoCodecType::KH265,
            width: 1472,
            height: 1472,
            fps: 90,
            bitrate_kbps: 30_000,
            ..Default::default()
        };
        let gbm = GbmDevice::open_path(node).unwrap();
        let eye_w = 1472u32;
        let eye_h = 1472u32;
        let pitch = eye_w.next_multiple_of(128);
        // Allocate a linear GBM buffer large enough for stacked stereo NV12 (pitch * eye_h * 3).
        let alloc_h = (pitch * eye_h * 3).div_ceil(eye_w * 4).max(eye_h);
        let bos = [0, 1].map(|_| gbm.alloc_linear(eye_w, alloc_h, DRM_FORMAT_ABGR8888).unwrap());
        let total_size = bos[0].stride * alloc_h;
        assert!(total_size >= pitch * eye_h * 3);
        let mut eyes = [0, 1].map(|_| VrVpl::open(&cfg).unwrap());
        for (eye, encoder) in eyes.iter_mut().enumerate() {
            let eye_offset = if eye == 0 { 0 } else { pitch * eye_h * 3 / 2 };
            for (slot, bo) in bos.iter().enumerate() {
                encoder
                    .bind_dmabuf_nv12_slot(
                        slot,
                        bo.fd.as_raw_fd(),
                        eye_w,
                        eye_h,
                        pitch,
                        eye_offset,
                        total_size,
                    )
                    .unwrap();
            }
        }
        let t0 = Instant::now();
        let mut emitted = [0u32; 2];
        for i in 0..12 {
            let slot = i & 1;
            for (eye, encoder) in eyes.iter_mut().enumerate() {
                if let Some((_pts, au)) = encoder.encode_dmabuf_slot(slot, i == 0, || {}).unwrap() {
                    if emitted[eye] == 0 {
                        assert!(crate::media::encoder::is_vr_keyframe_au(cfg.codec, au));
                    }
                    emitted[eye] += 1;
                }
            }
        }
        let elapsed = t0.elapsed().as_secs_f64();
        eprintln!(
            "oneVPL VR NV12 DMA-BUF: direct_nv12_used={} intra_refresh={} emitted={emitted:?} ({:.1} stereo FPS)",
            eyes[0].direct_nv12_used(),
            eyes[0].intra_refresh_active(),
            f64::from(emitted[0].min(emitted[1])) / elapsed
        );
        assert!(emitted.iter().all(|&n| n >= 10), "unexpected buffering: {emitted:?}");
    }

    #[test]
    #[ignore = "requires an Intel GPU with oneVPL runtime (libvpl.so.2)"]
    fn live_native_vpl_desktop_async_pipeline() {
        use super::super::gbm::{DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_LINEAR, GbmDevice};

        let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Vpl, None).unwrap();
        let node = device.as_deref().unwrap();
        let gbm = GbmDevice::open_path(node).unwrap();
        let bos = [0, 1].map(|_| gbm.alloc_linear(1920, 1080, DRM_FORMAT_ABGR8888).unwrap());
        let vcs = crate::media::gpu::intel_vcs_engines(node);

        for codec in [VideoCodecType::KH265, VideoCodecType::KH264] {
            let cfg = VideoEncoderConfig {
                backend: EncoderBackend::Vpl,
                device: device.clone(),
                codec,
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 25_000,
                ..Default::default()
            };
            let tile_cols = if codec == VideoCodecType::KH265 && vcs >= 2 {
                2
            } else {
                0
            };
            let mut enc = Encoder::open_at_rate(&cfg, 0, 0, true, tile_cols, 25_000, 2).unwrap();
            let mut last_pts = -1i64;
            let mut count = 0usize;
            for i in 0..20usize {
                let slot = i & 1;
                enc.sync_slot(slot).unwrap();
                let frame = QsvFrame {
                    slot,
                    allocation: (slot + 1) as u64,
                    fd: std::os::fd::AsFd::as_fd(&bos[slot].fd),
                    width: 1920,
                    height: 1080,
                    stride: bos[slot].stride,
                    fourcc: DRM_FORMAT_ABGR8888,
                    modifier: DRM_FORMAT_MOD_LINEAR,
                };
                if enc.inflight() >= 2
                    && let Some((pts, au)) = enc.collect().unwrap()
                {
                    assert!(pts > last_pts);
                    if pts == 0 {
                        assert!(is_desktop_keyframe_au(codec, au));
                    }
                    last_pts = pts;
                    count += 1;
                }
                let queued = enc.submit(Some(&frame), i == 0).unwrap();
                assert!(
                    queued || i == 0,
                    "{codec:?} i={i} returned MORE_DATA unexpectedly"
                );
            }
            while enc.inflight() > 0 {
                if let Some((pts, au)) = enc.collect().unwrap() {
                    assert!(pts > last_pts);
                    if pts == 0 {
                        assert!(is_desktop_keyframe_au(codec, au));
                    }
                    last_pts = pts;
                    count += 1;
                }
            }
            eprintln!(
                "oneVPL desktop {codec:?}: intra_refresh={} emitted={count}/20",
                enc.intra_refresh_active()
            );
            assert!(
                count >= 19,
                "{codec:?} async pipeline unexpected buffering: {count}/20"
            );
        }
    }
}
