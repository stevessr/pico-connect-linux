//! In-process DMA-BUF -> VA VPP -> VA-API (`h264_vaapi` / `hevc_vaapi` / `av1_vaapi`).
//! Supports both Wayland `wlr-screencopy` (including hybrid cross-GPU linear PRIME)
//! and PipeWire multi-plane DMA-BUF streams without spawning `wf-recorder`.
use super::{
    capture::package_desktop_au_slice_timed,
    native_desktop::PwFrame,
    native_screencopy::Capture,
    virtual_display::PipeWireSource,
};
use crate::{
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{VideoEncoderConfig, is_desktop_keyframe_au},
    },
    proto::ps_rpc::video_codec_config::VideoCodecType,
    transport::tcp::PeerSender,
};
use anyhow::{Result, ensure};
use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_void},
    os::fd::IntoRawFd,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

unsafe extern "C" {
    fn pico_vaapi_open(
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
        error: *mut c_char,
    ) -> *mut c_void;
    fn pico_vaapi_bind_slot_planes(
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
        error: *mut c_char,
    ) -> i32;
    fn pico_vaapi_encode_slot(
        s: *mut c_void,
        slot: i32,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    fn pico_vaapi_close(s: *mut c_void);

    fn pico_pw_open(
        fd: i32,
        node: u32,
        fps: u32,
        bgra: *const u64,
        bgra_count: usize,
        rgba: *const u64,
        rgba_count: usize,
    ) -> *mut c_void;
    fn pico_pw_next(p: *mut c_void, timeout: i32, frame: *mut PwFrame) -> i32;
    fn pico_pw_release(p: *mut c_void);
    fn pico_pw_close(p: *mut c_void);
}

struct VaapiEncoder(*mut c_void);
impl Drop for VaapiEncoder {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { pico_vaapi_close(self.0) };
        }
    }
}

fn codec_id(codec: VideoCodecType) -> Result<i32> {
    match codec {
        VideoCodecType::KH264 => Ok(1),
        VideoCodecType::KH265 => Ok(2),
        VideoCodecType::KAv1 => Ok(3),
        _ => anyhow::bail!("unsupported VA-API codec: {codec:?}"),
    }
}

impl VaapiEncoder {
    fn open(cfg: &VideoEncoderConfig, pad: u32, rotation: u32, low_power: bool) -> Result<Self> {
        let cid = codec_id(cfg.codec)?;
        ensure!(
            rotation < 4
                && cfg.width <= 8192
                && cfg.height <= 8192
                && pad <= 64
                && (15..=crate::refresh_rate::MAX_DESKTOP_FPS).contains(&cfg.fps)
                && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265),
            "unsupported native VA-API mode"
        );
        let node_str = cfg.device.as_deref().unwrap_or("/dev/dri/renderD128");
        let node = CString::new(node_str)?;
        let kbps = cfg
            .bitrate_kbps
            .clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS);
        let mut error = [0 as c_char; 256];
        let ptr = unsafe {
            pico_vaapi_open(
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
                error.as_mut_ptr(),
            )
        };
        ensure!(
            !ptr.is_null(),
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(Self(ptr))
    }

    fn bind_frame(&mut self, slot: usize, f: &PwFrame) -> Result<()> {
        let num_planes = if (1..=4).contains(&f.num_planes) {
            f.num_planes
        } else {
            1
        };
        let (fds, strides, offsets) = if f.num_planes >= 1 {
            (f.plane_fds, f.plane_strides, f.plane_offsets)
        } else {
            ([f.fd, -1, -1, -1], [f.stride, 0, 0, 0], [f.offset, 0, 0, 0])
        };
        let mut error = [0 as c_char; 256];
        let rc = unsafe {
            pico_vaapi_bind_slot_planes(
                self.0,
                slot as i32,
                num_planes,
                fds.as_ptr(),
                strides.as_ptr(),
                offsets.as_ptr(),
                f.width,
                f.height,
                f.fourcc,
                f.modifier,
                error.as_mut_ptr(),
            )
        };
        ensure!(
            rc == 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(())
    }

    fn encode_slot(&mut self, slot: Option<usize>, idr: bool) -> Result<Option<(i64, &[u8])>> {
        let mut error = [0 as c_char; 256];
        let mut data = std::ptr::null();
        let mut pts = -1;
        let n = unsafe {
            pico_vaapi_encode_slot(
                self.0,
                slot.map_or(-1, |s| s as i32),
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
            "invalid native VA-API packet"
        );
        Ok(Some((pts, unsafe { std::slice::from_raw_parts(data, n as usize) })))
    }
}

fn plane_key(f: &PwFrame) -> Result<Vec<(u64, u64, u32)>> {
    let n = if (1..=4).contains(&f.num_planes) {
        f.num_planes as usize
    } else {
        1
    };
    let mut key = Vec::with_capacity(n);
    for p in 0..n {
        let (fd, off) = if f.num_planes >= 1 {
            (f.plane_fds[p], f.plane_offsets[p])
        } else {
            (f.fd, f.offset)
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        ensure!(unsafe { libc::fstat(fd, &mut st) } == 0, "DMA-BUF fstat failed");
        key.push((st.st_dev, st.st_ino, off));
    }
    Ok(key)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    rotation: u32,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    crate::thread_sched::configure_realtime_media_thread("desktop-vaapi");
    let node = cfg.device.as_deref().unwrap_or("/dev/dri/renderD128");
    let measuring = sender.benchmark_origin.is_some();
    let mut cap = Capture::open_qsv(output, cfg.fps, node, measuring, true)?;
    let low_power = cfg.codec != VideoCodecType::KAv1
        && std::env::var_os("PICO_VAAPI_LOW_POWER").is_none_or(|v| v != "0");
    let mut enc = match VaapiEncoder::open(cfg, pad, rotation, low_power) {
        Ok(e) => e,
        Err(err) if low_power => {
            warn!(%output, %err, "VA-API low_power unavailable; retrying standard entrypoint");
            VaapiEncoder::open(cfg, pad, rotation, false)?
        }
        Err(err) => return Err(err),
    };
    info!(%output, %node, codec = ?cfg.codec, bit_depth_10 = cfg.bit_depth_10, low_power, "native in-process VA-API DMA-BUF active");
    let mut abr = super::desktop_adaptation::DesktopAbrState::new(cfg.bitrate_kbps);
    let mut bound: HashMap<Vec<(u64, u64, u32)>, usize> = HashMap::new();
    let mut next_slot = 0usize;
    let mut frame = PwFrame::empty();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);

    let mut idle_stop = stop.clone();
    let mut idle_runtime = tokio::runtime::Handle::try_current().ok();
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
        while keyframe.try_recv().is_ok() {
            need_idr = true;
        }
        let (_, _, congested) = abr.poll(&sender, "vaapi", output, ch, &mut need_idr);
        if congested {
            abr.wait_for_writer(&sender, ch);
            continue;
        }
        if started && !need_idr && cap.idle_fd().is_some() {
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
        let (encoded, encode_us) = if cap.next_with_timeout(&mut frame, 15)? {
            ensure!(frame.fd >= 0, "native VA-API requires DMA-BUF");
            let key = plane_key(&frame)?;
            let slot = if let Some(&s) = bound.get(&key) {
                s
            } else {
                ensure!(next_slot < 8, "VA-API DMA-BUF pool exceeded");
                let s = next_slot;
                next_slot += 1;
                enc.bind_frame(s, &frame)?;
                bound.insert(key, s);
                s
            };
            let t0 = Instant::now();
            let res = enc.encode_slot(Some(slot), need_idr)?;
            (res, t0.elapsed().as_micros().max(1) as u64)
        } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
            let t0 = Instant::now();
            let res = enc.encode_slot(None, need_idr)?;
            (res, t0.elapsed().as_micros().max(1) as u64)
        } else {
            (None, 0)
        };
        if let Some((_, au)) = encoded {
            let is_key = is_desktop_keyframe_au(cfg.codec, au);
            let pkt = package_desktop_au_slice_timed(package, *index, au, encode_us);
            *index = index.wrapping_add(1);
            sender.record_desktop_encode_us(ch, encode_us);
            let ok = sender.try_send_native_desktop_frame(ch, pkt, is_key, cfg.fps);
            if ok {
                started = true;
                need_idr = false;
                last_encode = Instant::now();
            } else {
                need_idr = true;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_pipewire(
    mut pw: PipeWireSource,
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
    crate::thread_sched::configure_realtime_media_thread("desktop-vaapi-pw");
    struct PwGuard(*mut c_void);
    impl Drop for PwGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { pico_pw_close(self.0) };
            }
        }
    }
    let mods = [0u64];
    let fd = pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
    let cap = PwGuard(unsafe {
        pico_pw_open(fd, pw.node_id, cfg.fps, mods.as_ptr(), mods.len(), mods.as_ptr(), mods.len())
    });
    ensure!(!cap.0.is_null(), "native PipeWire open failed for VA-API");
    let low_power = cfg.codec != VideoCodecType::KAv1
        && std::env::var_os("PICO_VAAPI_LOW_POWER").is_none_or(|v| v != "0");
    let mut enc = match VaapiEncoder::open(cfg, pad, rotation, low_power) {
        Ok(e) => e,
        Err(_err) if low_power => VaapiEncoder::open(cfg, pad, rotation, false)?,
        Err(err) => return Err(err),
    };
    info!(node = pw.node_id, codec = ?cfg.codec, "native PipeWire DMA-BUF -> VA-API active");
    let mut abr = super::desktop_adaptation::DesktopAbrState::new(cfg.bitrate_kbps);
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
        while keyframe.try_recv().is_ok() {
            need_idr = true;
        }
        let (_, _, congested) = abr.poll(&sender, "vaapi", &node_label, ch, &mut need_idr);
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
            let key = plane_key(&frame)?;
            let slot = if let Some(&s) = bound.get(&key) {
                s
            } else {
                ensure!(next_slot < 8, "VA-API PipeWire DMA-BUF pool exceeded");
                let s = next_slot;
                next_slot += 1;
                enc.bind_frame(s, &frame)?;
                bound.insert(key, s);
                s
            };
            let t0 = Instant::now();
            let res = enc.encode_slot(Some(slot), need_idr);
            let us = t0.elapsed().as_micros().max(1) as u64;
            unsafe { pico_pw_release(cap.0) };
            (res?, us)
        } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
            let t0 = Instant::now();
            let res = enc.encode_slot(None, need_idr)?;
            (res, t0.elapsed().as_micros().max(1) as u64)
        } else {
            (None, 0)
        };
        if let Some((_, au)) = encoded {
            let is_key = is_desktop_keyframe_au(cfg.codec, au);
            let pkt = package_desktop_au_slice_timed(package, *index, au, encode_us);
            *index = index.wrapping_add(1);
            sender.record_desktop_encode_us(ch, encode_us);
            let ok = sender.try_send_native_desktop_frame(ch, pkt, is_key, cfg.fps);
            if ok {
                started = true;
                need_idr = false;
                last_encode = Instant::now();
            } else {
                need_idr = true;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoder::EncoderBackend;
    use std::os::fd::AsRawFd;

    #[test]
    #[ignore = "requires Intel UHD 770 VA-API /dev/dri/renderD128"]
    fn live_native_vaapi_dmabuf_intel() -> Result<()> {
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        let node = "/dev/dri/renderD128";
        let gbm = GbmDevice::open_path(node)?;
        let bo = gbm.alloc_linear(1920, 1080, DRM_FORMAT_XRGB8888)?;
        for (codec, ten_bit) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
        ] {
            let cfg = VideoEncoderConfig {
                backend: EncoderBackend::Vaapi,
                device: Some(node.into()),
                codec,
                bit_depth_10: ten_bit,
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 20_000,
                ..Default::default()
            };
            let mut enc = VaapiEncoder::open(&cfg, 0, 0, true)?;
            let mut frame = PwFrame::empty();
            frame.width = 1920;
            frame.height = 1080;
            frame.stride = bo.stride;
            frame.fourcc = DRM_FORMAT_XRGB8888;
            frame.modifier = bo.modifier;
            frame.fd = bo.fd.as_raw_fd();
            frame.num_planes = 1;
            frame.plane_fds[0] = frame.fd;
            frame.plane_strides[0] = bo.stride;
            enc.bind_frame(0, &frame)?;
            let t0 = Instant::now();
            let mut produced = 0u32;
            for i in 0..30 {
                if let Some((_, au)) = enc.encode_slot(Some(0), i == 0)? {
                    if produced == 0 {
                        ensure!(is_desktop_keyframe_au(codec, au), "{codec:?} 10bit={ten_bit} first AU not IDR");
                    }
                    produced += 1;
                }
            }
            let fps = f64::from(produced) / t0.elapsed().as_secs_f64();
            eprintln!("native VA-API {codec:?} 10bit={ten_bit}: {produced}/30 frames ({fps:.1} FPS)");
            ensure!(produced >= 25, "too few frames: {produced}");
        }
        Ok(())
    }
}
