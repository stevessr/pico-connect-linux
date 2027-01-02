//! In-process DMA-BUF -> VA VPP -> VA-API (`h264_vaapi` / `hevc_vaapi` / `av1_vaapi`).
//! Supports both Wayland `wlr-screencopy` (including hybrid cross-GPU linear PRIME)
//! and PipeWire multi-plane DMA-BUF streams without spawning `wf-recorder`.
use super::{
    capture::{DESKTOP_AU_SLAB_BYTES, package_desktop_au_slice_timed_into},
    native_desktop::{DmabufPlaneKey, DmabufSlotCache, PwFrame},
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
    fn pico_vaapi_sync_slot(s: *mut c_void, slot: i32, error: *mut c_char) -> i32;
    fn pico_vaapi_vpp_slot(s: *mut c_void, slot: i32, error: *mut c_char) -> i32;
    fn pico_vaapi_submit_cached(s: *mut c_void, idr: i32, error: *mut c_char) -> i32;
    fn pico_vaapi_poll_packet(
        s: *mut c_void,
        wait: i32,
        data: *mut *const u8,
        pts: *mut i64,
        encode_us: *mut u64,
        error: *mut c_char,
    ) -> i32;
    #[cfg(test)]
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
    fn pico_pw_pool_buffers(p: *mut c_void) -> u32;
    fn pico_pw_next_slot(p: *mut c_void, timeout: i32, slot: i32, frame: *mut PwFrame) -> i32;
    fn pico_pw_release_slot(p: *mut c_void, slot: i32);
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

    fn sync_slot(&mut self, slot: usize) -> Result<()> {
        let mut error = [0 as c_char; 256];
        let rc = unsafe { pico_vaapi_sync_slot(self.0, slot as i32, error.as_mut_ptr()) };
        ensure!(
            rc == 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(())
    }

    fn vpp_slot(&mut self, slot: usize) -> Result<()> {
        let mut error = [0 as c_char; 256];
        let rc = unsafe { pico_vaapi_vpp_slot(self.0, slot as i32, error.as_mut_ptr()) };
        ensure!(
            rc == 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(())
    }

    fn submit_cached(&mut self, idr: bool) -> Result<()> {
        let mut error = [0 as c_char; 256];
        let rc = unsafe { pico_vaapi_submit_cached(self.0, i32::from(idr), error.as_mut_ptr()) };
        ensure!(
            rc == 0,
            "{}",
            if rc > 0 {
                "VA-API async output queue full".into()
            } else {
                unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
            }
        );
        Ok(())
    }

    fn poll_packet(&mut self, wait: bool) -> Result<Option<(i64, u64, &[u8])>> {
        let mut error = [0 as c_char; 256];
        let mut data = std::ptr::null();
        let mut pts = -1;
        let mut encode_us = 0u64;
        let n = unsafe {
            pico_vaapi_poll_packet(
                self.0,
                i32::from(wait),
                &mut data,
                &mut pts,
                &mut encode_us,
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
        Ok(Some((pts, encode_us.max(1), unsafe {
            std::slice::from_raw_parts(data, n as usize)
        })))
    }

    #[cfg(test)]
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
    let _rt_guard = crate::thread_sched::enter_realtime_media_thread("desktop-vaapi");
    let node = cfg.device.as_deref().unwrap_or("/dev/dri/renderD128");
    let measuring = sender.benchmark_origin.is_some();
    let mut cap = Capture::open_qsv(
        output,
        cfg.fps,
        node,
        measuring || !cfg.tuning.effective_damage_tracking(),
        cfg.tuning.effective_intel_tiled_dmabuf(),
        cfg.tuning,
    )?;
    let output_refresh_mhz = super::niri::Layout::query()
        .ok()
        .and_then(|l| l.output_refresh_mhz(output));
    cap.set_output_refresh_mhz(output_refresh_mhz);
    let capture_budget = Duration::from_nanos(
        1_000_000_000 / u64::from(cfg.fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS)),
    )
    .min(Duration::from_millis(50));
    let low_power = cfg.codec != VideoCodecType::KAv1 && cfg.tuning.effective_vaapi_low_power();
    let mut enc = match VaapiEncoder::open(cfg, pad, rotation, low_power) {
        Ok(e) => e,
        Err(err) if low_power => {
            warn!(%output, %err, "VA-API low_power unavailable; retrying standard entrypoint");
            VaapiEncoder::open(cfg, pad, rotation, false)?
        }
        Err(err) => return Err(err),
    };
    info!(%output, %node, codec = ?cfg.codec, bit_depth_10 = cfg.bit_depth_10, low_power, "native in-process VA-API DMA-BUF active");
    let mut bound = DmabufSlotCache::<8>::new();
    let mut next_slot = 0usize;
    let mut ring_to_va: [Option<usize>; 3] = [None; 3];
    let mut frame = PwFrame::empty();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_dropped = 0u64;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);
    let mut pkt_slab = bytes::BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);

    let mut idle_stop = stop.clone();
    let mut idle_runtime = tokio::runtime::Handle::try_current().ok();
    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = channel.load(Ordering::Acquire);
        if sender.defer_unbound_desktop(ch) {
            if last_ch != 0 {
                last_ch = 0;
                started = false;
                need_idr = true;
                last_dropped = 0;
            }
            continue;
        }
        if ch != last_ch {
            last_ch = ch;
            need_idr = true;
            last_dropped = 0;
        }
        while keyframe.try_recv().is_ok() {
            need_idr = true;
        }
        if let Some(f) = sender.desktop_feedback(ch, false) {
            need_idr |= f.needs_idr || f.dropped > last_dropped;
            last_dropped = f.dropped;
            if f.pending_frames > 0 {
                sender.wait_desktop_drain(ch, Duration::from_millis(5));
                continue;
            }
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
        let got_frame = {
            use std::os::fd::AsRawFd;
            cap.next_qsv_fenced(capture_budget, |ring_slot| {
                if let Some(va_slot) = ring_to_va[ring_slot] {
                    enc.sync_slot(va_slot)?;
                }
                Ok(())
            })?
            .map(|qf| {
                let raw_fd = qf.fd.as_raw_fd();
                frame.width = qf.width;
                frame.height = qf.height;
                frame.stride = qf.stride;
                frame.fourcc = qf.fourcc;
                frame.modifier = qf.modifier;
                frame.offset = 0;
                frame.fd = raw_fd;
                frame.num_planes = 1;
                frame.plane_fds = [raw_fd, -1, -1, -1];
                frame.plane_strides = [qf.stride, 0, 0, 0];
                frame.plane_offsets = [0; 4];
                (qf.slot, qf.allocation)
            })
        };
        let (encoded, encode_us) = if let Some((ring_slot, allocation)) = got_frame {
            let key = DmabufPlaneKey::from_allocation(allocation);
            let va_slot = if let Some(s) = bound.get(key) {
                s
            } else {
                let mut s = next_slot % 8;
                while ring_to_va
                    .iter()
                    .enumerate()
                    .any(|(idx, v)| idx != ring_slot && *v == Some(s))
                {
                    next_slot = next_slot.wrapping_add(1);
                    s = next_slot % 8;
                }
                next_slot = next_slot.wrapping_add(1);
                enc.bind_frame(s, &frame)?;
                bound.insert(key, s);
                s
            };
            ring_to_va[ring_slot] = Some(va_slot);
            let mut others_synced = false;
            if cap.next_copy_delay().is_some_and(|d| d.is_zero()) {
                for (idx, other_va) in ring_to_va.iter().enumerate() {
                    if idx != ring_slot
                        && let Some(va) = *other_va
                    {
                        enc.sync_slot(va)?;
                    }
                }
                others_synced = true;
                cap.kick_next_copy_nonblocking()?;
            }
            // Reap any completed packet from the previous frame, run VPP for this frame,
            // then hand off encoding to the worker thread to overlap VPP(N+1) with encode(N).
            let mut packaged = enc.poll_packet(false)?.map(|(_, enc_us, au)| {
                let is_key = is_desktop_keyframe_au(cfg.codec, au);
                let pkt = package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, enc_us);
                (pkt, is_key, enc_us)
            });
            enc.vpp_slot(va_slot)?;
            enc.submit_cached(need_idr)?;
            if packaged.is_none() {
                packaged = enc.poll_packet(false)?.map(|(_, enc_us, au)| {
                    let is_key = is_desktop_keyframe_au(cfg.codec, au);
                    let pkt = package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, enc_us);
                    (pkt, is_key, enc_us)
                });
            }
            if cap.next_copy_delay().is_some_and(|d| d.is_zero()) {
                if !others_synced {
                    for (idx, other_va) in ring_to_va.iter().enumerate() {
                        if idx != ring_slot
                            && let Some(va) = *other_va
                        {
                            enc.sync_slot(va)?;
                        }
                    }
                }
                cap.kick_next_copy()?;
            }
            match packaged {
                Some((pkt, is_key, us)) => (Some((pkt, is_key)), us),
                None => (None, 0),
            }
        } else if started && let Some((_, enc_us, au)) = enc.poll_packet(false)? {
            let is_key = is_desktop_keyframe_au(cfg.codec, au);
            let pkt = package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, enc_us);
            (Some((pkt, is_key)), enc_us)
        } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
            enc.submit_cached(need_idr)?;
            let packaged = enc.poll_packet(false)?.map(|(_, enc_us, au)| {
                let is_key = is_desktop_keyframe_au(cfg.codec, au);
                let pkt = package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, enc_us);
                (pkt, is_key, enc_us)
            });
            match packaged {
                Some((pkt, is_key, us)) => (Some((pkt, is_key)), us),
                None => (None, 0),
            }
        } else {
            (None, 0)
        };
        if let Some((pkt, is_key)) = encoded {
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
    let _rt_guard = crate::thread_sched::enter_realtime_media_thread("desktop-vaapi-pw");
    struct PwGuard(*mut c_void);
    impl Drop for PwGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { pico_pw_close(self.0) };
            }
        }
    }
    let tiled = cfg.tuning.effective_intel_tiled_dmabuf();
    let tiled_mods = [
        super::gbm::I915_FORMAT_MOD_4_TILED,
        super::gbm::I915_FORMAT_MOD_Y_TILED,
        super::gbm::DRM_FORMAT_MOD_LINEAR,
    ];
    let linear_mods = [super::gbm::DRM_FORMAT_MOD_LINEAR];
    let mods: &[u64] = if tiled { &tiled_mods } else { &linear_mods };
    let fd = pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
    let cap = PwGuard(unsafe {
        pico_pw_open(fd, pw.node_id, cfg.fps, mods.as_ptr(), mods.len(), mods.as_ptr(), mods.len())
    });
    ensure!(!cap.0.is_null(), "native PipeWire open failed for VA-API");
    let low_power = cfg.codec != VideoCodecType::KAv1 && cfg.tuning.effective_vaapi_low_power();
    let mut enc = match VaapiEncoder::open(cfg, pad, rotation, low_power) {
        Ok(e) => e,
        Err(_err) if low_power => VaapiEncoder::open(cfg, pad, rotation, false)?,
        Err(err) => return Err(err),
    };
    info!(node = pw.node_id, codec = ?cfg.codec, "native PipeWire DMA-BUF -> VA-API active");
    let mut bound = DmabufSlotCache::<8>::new();
    let mut next_slot = 0usize;
    let mut held_pw = [false; 2];
    let mut held_va_slot: [Option<usize>; 2] = [None; 2];
    let mut next_pw_slot = 0usize;
    let mut frame = PwFrame::empty();
    let mut damage = crate::desktop::desktop_adaptation::DamageTracker::default();
    let use_damage = cfg.tuning.effective_damage_tracking();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_dropped = 0u64;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);
    let mut pkt_slab = bytes::BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);

    let res = (|| -> Result<()> {
        while !*stop.borrow() && stop.has_changed().is_ok() {
            let ch = channel.load(Ordering::Acquire);
            if ch == 0 && sender.benchmark_origin.is_none() {
                for pw_s in 0..2 {
                    if let Some(old) = held_va_slot[pw_s].take() {
                        enc.sync_slot(old)?;
                    }
                    if held_pw[pw_s] {
                        unsafe { pico_pw_release_slot(cap.0, pw_s as i32) };
                        held_pw[pw_s] = false;
                    }
                }
                if sender.defer_unbound_desktop(ch) {
                    if last_ch != 0 {
                        last_ch = 0;
                        started = false;
                        need_idr = true;
                        last_dropped = 0;
                    }
                    continue;
                }
            }
            if ch != last_ch {
                last_ch = ch;
                need_idr = true;
                last_dropped = 0;
            }
            while keyframe.try_recv().is_ok() {
                need_idr = true;
            }
            if let Some(f) = sender.desktop_feedback(ch, false) {
                need_idr |= f.needs_idr || f.dropped > last_dropped;
                last_dropped = f.dropped;
                if f.pending_frames > 0 {
                    sender.wait_desktop_drain(ch, Duration::from_millis(5));
                    continue;
                }
            }
            let use_deferred = unsafe { pico_pw_pool_buffers(cap.0) } >= 3;
            if !use_deferred && held_pw[1] {
                if let Some(old) = held_va_slot[1].take() {
                    enc.sync_slot(old)?;
                }
                unsafe { pico_pw_release_slot(cap.0, 1) };
                held_pw[1] = false;
            }
            let pw_slot = if use_deferred { next_pw_slot } else { 0 };
            if let Some(old) = held_va_slot[pw_slot].take() {
                enc.sync_slot(old)?;
            }
            held_pw[pw_slot] = false;
            let rc = unsafe { pico_pw_next_slot(cap.0, 15, pw_slot as i32, &mut frame) };
            ensure!(rc >= 0, "native PipeWire capture failed");
            let (encoded, encode_us) = if rc > 0 {
                held_pw[pw_slot] = true;
                if frame.fd < 0 {
                    unsafe { pico_pw_release_slot(cap.0, pw_slot as i32) };
                    held_pw[pw_slot] = false;
                    anyhow::bail!("PipeWire did not negotiate DMA-BUF");
                }
                let changed = damage.changed(frame.damage);
                if use_damage && started && !need_idr && !changed && last_encode.elapsed() < heartbeat {
                    unsafe { pico_pw_release_slot(cap.0, pw_slot as i32) };
                    held_pw[pw_slot] = false;
                    continue;
                }
                let key = DmabufPlaneKey::from_frame(&frame)?;
                let protected = if use_deferred {
                    held_va_slot[1 - pw_slot]
                } else {
                    None
                };
                let va_slot = if let Some(s) = bound.get(key) {
                    s
                } else {
                    let mut s = next_slot % 8;
                    if protected == Some(s) {
                        next_slot = next_slot.wrapping_add(1);
                        s = next_slot % 8;
                    }
                    next_slot = next_slot.wrapping_add(1);
                    if let Err(err) = enc.bind_frame(s, &frame) {
                        if !use_deferred {
                            unsafe { pico_pw_release_slot(cap.0, 0) };
                            held_pw[0] = false;
                        }
                        return Err(err);
                    }
                    bound.insert(key, s);
                    s
                };
                let mut packaged = enc.poll_packet(false)?.map(|(_, enc_us, au)| {
                    let is_key = is_desktop_keyframe_au(cfg.codec, au);
                    let pkt = package_desktop_au_slice_timed_into(
                        &mut pkt_slab, package, *index, au, enc_us,
                    );
                    (pkt, is_key, enc_us)
                });
                if let Err(err) = enc.vpp_slot(va_slot) {
                    if !use_deferred {
                        unsafe { pico_pw_release_slot(cap.0, 0) };
                        held_pw[0] = false;
                    }
                    return Err(err);
                }
                if !use_deferred {
                    let sync_res = enc.sync_slot(va_slot);
                    unsafe { pico_pw_release_slot(cap.0, 0) };
                    held_pw[0] = false;
                    held_va_slot[0] = None;
                    sync_res?;
                } else {
                    held_va_slot[pw_slot] = Some(va_slot);
                }
                enc.submit_cached(need_idr)?;
                if packaged.is_none() {
                    packaged = enc.poll_packet(false)?.map(|(_, enc_us, au)| {
                        let is_key = is_desktop_keyframe_au(cfg.codec, au);
                        let pkt = package_desktop_au_slice_timed_into(
                            &mut pkt_slab, package, *index, au, enc_us,
                        );
                        (pkt, is_key, enc_us)
                    });
                }
                if use_deferred {
                    next_pw_slot ^= 1;
                }
                match packaged {
                    Some((pkt, is_key, us)) => (Some((pkt, is_key)), us),
                    None => (None, 0),
                }
            } else if started && let Some((_, enc_us, au)) = enc.poll_packet(false)? {
                let is_key = is_desktop_keyframe_au(cfg.codec, au);
                let pkt = package_desktop_au_slice_timed_into(
                    &mut pkt_slab, package, *index, au, enc_us,
                );
                (Some((pkt, is_key)), enc_us)
            } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
                enc.submit_cached(need_idr)?;
                let packaged = enc.poll_packet(false)?.map(|(_, enc_us, au)| {
                    let is_key = is_desktop_keyframe_au(cfg.codec, au);
                    let pkt = package_desktop_au_slice_timed_into(
                        &mut pkt_slab, package, *index, au, enc_us,
                    );
                    (pkt, is_key, enc_us)
                });
                match packaged {
                    Some((pkt, is_key, us)) => (Some((pkt, is_key)), us),
                    None => (None, 0),
                }
            } else {
                (None, 0)
            };
            if let Some((pkt, is_key)) = encoded {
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
    })();
    for pw_s in 0..2 {
        if let Some(old) = held_va_slot[pw_s].take() {
            let _ = enc.sync_slot(old);
        }
        if held_pw[pw_s] {
            unsafe { pico_pw_release_slot(cap.0, pw_s as i32) };
            held_pw[pw_s] = false;
        }
    }
    res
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

    #[test]
    #[ignore = "requires Intel UHD 770 VA-API /dev/dri/renderD128"]
    fn live_native_vaapi_async_overlap_intel() -> Result<()> {
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        let node = "/dev/dri/renderD128";
        let gbm = GbmDevice::open_path(node)?;
        let bo0 = gbm.alloc_linear(1920, 1080, DRM_FORMAT_XRGB8888)?;
        let bo1 = gbm.alloc_linear(1920, 1080, DRM_FORMAT_XRGB8888)?;
        let cfg = VideoEncoderConfig {
            backend: EncoderBackend::Vaapi,
            device: Some(node.into()),
            codec: VideoCodecType::KH265,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            ..Default::default()
        };
        let mut enc = VaapiEncoder::open(&cfg, 0, 0, true)?;
        for (slot, bo) in [(0, &bo0), (1, &bo1)] {
            let mut f = PwFrame::empty();
            f.width = 1920;
            f.height = 1080;
            f.stride = bo.stride;
            f.fourcc = DRM_FORMAT_XRGB8888;
            f.modifier = bo.modifier;
            f.fd = bo.fd.as_raw_fd();
            f.num_planes = 1;
            f.plane_fds[0] = f.fd;
            f.plane_strides[0] = bo.stride;
            enc.bind_frame(slot, &f)?;
        }
        let t0 = Instant::now();
        let mut produced = 0u32;
        for i in 0..30 {
            while let Some((_, _, au)) = enc.poll_packet(false)? {
                if produced == 0 {
                    ensure!(is_desktop_keyframe_au(VideoCodecType::KH265, au), "first async AU not IDR");
                }
                produced += 1;
            }
            enc.vpp_slot(i & 1)?;
            enc.submit_cached(i == 0)?;
        }
        while let Some((_, _, au)) = enc.poll_packet(true)? {
            if produced == 0 {
                ensure!(is_desktop_keyframe_au(VideoCodecType::KH265, au), "first async AU not IDR");
            }
            produced += 1;
        }
        let fps = f64::from(produced) / t0.elapsed().as_secs_f64();
        eprintln!("native VA-API async overlap HEVC: {produced}/30 frames ({fps:.1} FPS)");
        ensure!(produced >= 25, "too few async frames: {produced}");
        Ok(())
    }
}
