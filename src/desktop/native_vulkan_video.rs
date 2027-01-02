//! In-process zero-copy DMA-BUF -> Vulkan Video (`h264_vulkan` / `hevc_vulkan` / `av1_vulkan`).
//! Uses `AV_PIX_FMT_DRM_PRIME -> hwmap=vulkan -> scale_vulkan` with zero CPU pixel readback.
use super::{
    capture::{DESKTOP_AU_SLAB_BYTES, package_desktop_au_slice_timed_into},
    desktop_adaptation::{DamageTracker, DesktopAbrState, SurfaceDamage},
    native_desktop::PwFrame,
    native_screencopy::Capture,
    virtual_display::PipeWireSource,
};
use crate::{
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{EncoderBackend, VideoEncoderConfig, is_desktop_keyframe_au},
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
use tracing::info;

unsafe extern "C" {
    fn pico_vkvideo_open(
        drm_node: *const c_char,
        w: u32,
        h: u32,
        pad: u32,
        rotation: u32,
        codec_id: i32,
        fps: i32,
        kbps: i32,
        p010: i32,
        error: *mut c_char,
    ) -> *mut c_void;
    fn pico_vkvideo_encode_dmabuf(
        s: *mut c_void,
        num_planes: u32,
        fds: *const i32,
        strides: *const u32,
        offsets: *const u32,
        src_w: u32,
        src_h: u32,
        drm_fourcc: u32,
        modifier: u64,
        kbps: i32,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
        damage_groups: *const u32,
    ) -> i32;
    fn pico_vkvideo_repeat_cached(
        s: *mut c_void,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    fn pico_vkvideo_using_direct_compute(s: *const c_void) -> i32;
    fn pico_vkvideo_wait_compute(s: *mut c_void, ring_slot: u32) -> i32;
    fn pico_vkvideo_last_slot(s: *const c_void) -> u32;
    fn pico_vkvideo_get_modifiers(
        s: *const c_void,
        drm_fourcc: u32,
        out: *mut u64,
        max_out: usize,
    ) -> usize;
    fn pico_vkvideo_close(s: *mut c_void);

    #[cfg(native_vk_raw)]
    fn pico_vkraw_open(
        drm_node: *const c_char,
        w: u32,
        h: u32,
        pad: u32,
        rotation: u32,
        codec_id: i32,
        fps: i32,
        kbps: i32,
        p010: i32,
        async_mode: i32,
        intra_refresh: i32,
        error: *mut c_char,
    ) -> *mut c_void;
    #[cfg(native_vk_raw)]
    fn pico_vkraw_encode_dmabuf(
        s: *mut c_void,
        num_planes: u32,
        fds: *const i32,
        strides: *const u32,
        offsets: *const u32,
        src_w: u32,
        src_h: u32,
        drm_fourcc: u32,
        modifier: u64,
        kbps: i32,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
        damage_groups: *const u32,
    ) -> i32;
    #[cfg(native_vk_raw)]
    fn pico_vkraw_repeat_cached(
        s: *mut c_void,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    #[cfg(native_vk_raw)]
    fn pico_vkraw_flush(
        s: *mut c_void,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    #[cfg(native_vk_raw)]
    fn pico_vkraw_wait_compute(s: *mut c_void, slot: u32) -> i32;
    #[cfg(native_vk_raw)]
    fn pico_vkraw_next_slot(s: *const c_void) -> u32;
    #[cfg(native_vk_raw)]
    fn pico_vkraw_last_slot(s: *const c_void) -> u32;
    #[cfg(native_vk_raw)]
    fn pico_vkraw_has_inflight(s: *const c_void) -> i32;
    #[cfg(native_vk_raw)]
    fn pico_vkraw_get_modifiers(
        s: *const c_void,
        drm_fourcc: u32,
        out: *mut u64,
        max_out: usize,
    ) -> usize;
    #[cfg(all(test, native_vk_raw))]
    fn pico_vkraw_intra_refresh_active(s: *const c_void) -> i32;
    #[cfg(native_vk_raw)]
    fn pico_vkraw_async_active(s: *const c_void) -> i32;
    #[cfg(native_vk_raw)]
    fn pico_vkraw_close(s: *mut c_void);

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
    fn pico_pw_last_damage(p: *mut c_void, x: *mut u32, y: *mut u32, w: *mut u32, h: *mut u32) -> i32;
    fn pico_pw_close(p: *mut c_void);
}

enum VkVideoEncoderInner {
    #[cfg(native_vk_raw)]
    Raw(*mut c_void),
    Ffmpeg(*mut c_void),
}

struct VkVideoEncoder {
    inner: VkVideoEncoderInner,
    dev_node: String,
}

impl Drop for VkVideoEncoder {
    fn drop(&mut self) {
        match self.inner {
            #[cfg(native_vk_raw)]
            VkVideoEncoderInner::Raw(p) if !p.is_null() => unsafe { pico_vkraw_close(p) },
            VkVideoEncoderInner::Ffmpeg(p) if !p.is_null() => unsafe { pico_vkvideo_close(p) },
            _ => {}
        }
    }
}

fn codec_id(codec: VideoCodecType) -> Result<i32> {
    match codec {
        VideoCodecType::KH264 => Ok(1),
        VideoCodecType::KH265 => Ok(2),
        VideoCodecType::KAv1 => Ok(3),
        _ => anyhow::bail!("unsupported Vulkan Video codec: {codec:?}"),
    }
}

impl VkVideoEncoder {
    fn open(cfg: &VideoEncoderConfig, pad: u32, rotation: u32) -> Result<Self> {
        let cid = codec_id(cfg.codec)?;
        ensure!(
            rotation < 4
                && cfg.width <= 8192
                && cfg.height <= 8192
                && pad <= 64
                && (15..=crate::refresh_rate::MAX_DESKTOP_FPS).contains(&cfg.fps)
                && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265),
            "unsupported Vulkan Video mode"
        );
        let dev = cfg
            .device
            .as_deref()
            .filter(|d| d.starts_with("/dev/dri/renderD"))
            .unwrap_or("/dev/dri/renderD129");
        let cdev = CString::new(dev)?;
        let kbps = cfg
            .bitrate_kbps
            .clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS);
        #[cfg(native_vk_raw)]
        if matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
            && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
            && std::env::var_os("PICO_VKVIDEO_RAW").is_none_or(|v| v != "0")
        {
            let mut raw_err = [0 as c_char; 256];
            let ptr = unsafe {
                pico_vkraw_open(
                    cdev.as_ptr(),
                    cfg.width,
                    cfg.height,
                    pad,
                    rotation,
                    cid,
                    cfg.fps as i32,
                    kbps as i32,
                    i32::from(cfg.bit_depth_10),
                    i32::from(cfg.tuning.effective_vkraw_async()),
                    i32::from(cfg.tuning.effective_intra_refresh()),
                    raw_err.as_mut_ptr(),
                )
            };
            if !ptr.is_null() {
                return Ok(Self {
                    inner: VkVideoEncoderInner::Raw(ptr),
                    dev_node: dev.to_owned(),
                });
            }
            tracing::debug!(
                codec = ?cfg.codec,
                bit_depth_10 = cfg.bit_depth_10,
                err = %unsafe { CStr::from_ptr(raw_err.as_ptr()) }.to_string_lossy(),
                "raw VK_KHR_video_encode unavailable; falling back to FFmpeg Vulkan Video"
            );
        }
        let mut error = [0 as c_char; 256];
        let ptr = unsafe {
            pico_vkvideo_open(
                cdev.as_ptr(),
                cfg.width,
                cfg.height,
                pad,
                rotation,
                cid,
                cfg.fps as i32,
                kbps as i32,
                i32::from(cfg.bit_depth_10),
                error.as_mut_ptr(),
            )
        };
        ensure!(
            !ptr.is_null(),
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(Self {
            inner: VkVideoEncoderInner::Ffmpeg(ptr),
            dev_node: dev.to_owned(),
        })
    }

    fn device_node(&self) -> &str {
        &self.dev_node
    }

    fn using_direct_compute(&self) -> bool {
        match self.inner {
            #[cfg(native_vk_raw)]
            VkVideoEncoderInner::Raw(_) => true,
            VkVideoEncoderInner::Ffmpeg(p) => unsafe { pico_vkvideo_using_direct_compute(p) != 0 },
        }
    }

    fn wait_compute(&self, slot: u32) -> Result<()> {
        let rc = match self.inner {
            #[cfg(native_vk_raw)]
            VkVideoEncoderInner::Raw(p) => unsafe { pico_vkraw_wait_compute(p, slot) },
            VkVideoEncoderInner::Ffmpeg(p) => unsafe { pico_vkvideo_wait_compute(p, slot) },
        };
        ensure!(rc >= 0, "Vulkan compute fence wait failed for slot {slot}");
        Ok(())
    }

    fn last_compute_slot(&self) -> u32 {
        match self.inner {
            #[cfg(native_vk_raw)]
            VkVideoEncoderInner::Raw(p) => unsafe { pico_vkraw_last_slot(p) },
            VkVideoEncoderInner::Ffmpeg(p) => unsafe { pico_vkvideo_last_slot(p) },
        }
    }

    fn next_raw_slot(&self) -> u32 {
        match self.inner {
            #[cfg(native_vk_raw)]
            VkVideoEncoderInner::Raw(p) => unsafe { pico_vkraw_next_slot(p) },
            VkVideoEncoderInner::Ffmpeg(_) => 0,
        }
    }

    fn has_inflight(&self) -> bool {
        match self.inner {
            #[cfg(native_vk_raw)]
            VkVideoEncoderInner::Raw(p) => unsafe { pico_vkraw_has_inflight(p) != 0 },
            VkVideoEncoderInner::Ffmpeg(_) => false,
        }
    }

    fn is_raw_async(&self) -> bool {
        match self.inner {
            #[cfg(native_vk_raw)]
            VkVideoEncoderInner::Raw(p) => unsafe { pico_vkraw_async_active(p) != 0 },
            VkVideoEncoderInner::Ffmpeg(_) => false,
        }
    }

    fn dma_modifiers(&self) -> (Vec<u64>, Vec<u64>) {
        let query = |fourcc: u32| -> Vec<u64> {
            let mut buf = [0u64; 32];
            let n = match self.inner {
                #[cfg(native_vk_raw)]
                VkVideoEncoderInner::Raw(p) => unsafe { pico_vkraw_get_modifiers(p, fourcc, buf.as_mut_ptr(), buf.len()) },
                VkVideoEncoderInner::Ffmpeg(p) => unsafe { pico_vkvideo_get_modifiers(p, fourcc, buf.as_mut_ptr(), buf.len()) },
            };
            if n == 0 {
                vec![0]
            } else {
                buf[..n.min(buf.len())].to_vec()
            }
        };
        (
            query(super::gbm::DRM_FORMAT_XRGB8888),
            query(super::gbm::DRM_FORMAT_XBGR8888),
        )
    }

    fn flush(&mut self) -> Result<Option<(i64, &[u8])>> {
        match self.inner {
            #[cfg(native_vk_raw)]
            VkVideoEncoderInner::Raw(p) => {
                let mut error = [0 as c_char; 256];
                let mut data = std::ptr::null();
                let mut pts = -1;
                let n = unsafe { pico_vkraw_flush(p, &mut data, &mut pts, error.as_mut_ptr()) };
                ensure!(n >= 0, "{}", unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy());
                if n == 0 {
                    return Ok(None);
                }
                ensure!(!data.is_null() && n <= 16 * 1024 * 1024 && pts >= 0, "invalid Vulkan Video packet");
                Ok(Some((pts, unsafe { std::slice::from_raw_parts(data, n as usize) })))
            }
            VkVideoEncoderInner::Ffmpeg(_) => Ok(None),
        }
    }

    fn encode_frame(
        &mut self,
        f: &PwFrame,
        kbps: u32,
        idr: bool,
        damage_groups: Option<[u32; 4]>,
    ) -> Result<Option<(i64, &[u8])>> {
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
        let mut data = std::ptr::null();
        let mut pts = -1;
        let damage_ptr = damage_groups.as_ref().map_or(std::ptr::null(), |g| g.as_ptr());
        let n = match self.inner {
            #[cfg(native_vk_raw)]
            VkVideoEncoderInner::Raw(p) => unsafe {
                pico_vkraw_encode_dmabuf(
                    p,
                    num_planes,
                    fds.as_ptr(),
                    strides.as_ptr(),
                    offsets.as_ptr(),
                    f.width,
                    f.height,
                    f.fourcc,
                    f.modifier,
                    kbps as i32,
                    i32::from(idr),
                    &mut data,
                    &mut pts,
                    error.as_mut_ptr(),
                    damage_ptr,
                )
            },
            VkVideoEncoderInner::Ffmpeg(p) => unsafe {
                pico_vkvideo_encode_dmabuf(
                    p,
                    num_planes,
                    fds.as_ptr(),
                    strides.as_ptr(),
                    offsets.as_ptr(),
                    f.width,
                    f.height,
                    f.fourcc,
                    f.modifier,
                    kbps as i32,
                    i32::from(idr),
                    &mut data,
                    &mut pts,
                    error.as_mut_ptr(),
                    damage_ptr,
                )
            },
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
            "invalid Vulkan Video packet"
        );
        Ok(Some((pts, unsafe { std::slice::from_raw_parts(data, n as usize) })))
    }

    fn repeat_cached(&mut self, idr: bool) -> Result<Option<(i64, &[u8])>> {
        let mut error = [0 as c_char; 256];
        let mut data = std::ptr::null();
        let mut pts = -1;
        let n = match self.inner {
            #[cfg(native_vk_raw)]
            VkVideoEncoderInner::Raw(p) => unsafe { pico_vkraw_repeat_cached(p, i32::from(idr), &mut data, &mut pts, error.as_mut_ptr()) },
            VkVideoEncoderInner::Ffmpeg(p) => unsafe { pico_vkvideo_repeat_cached(p, i32::from(idr), &mut data, &mut pts, error.as_mut_ptr()) },
        };
        ensure!(
            n >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        if n == 0 {
            return Ok(None);
        }
        ensure!(!data.is_null() && n <= 16 * 1024 * 1024 && pts >= 0, "invalid Vulkan Video packet");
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
    let _rt_guard = crate::thread_sched::enter_realtime_media_thread("desktop-vkvideo");
    let mut enc = VkVideoEncoder::open(cfg, pad, rotation)?;
    let sender = sender.for_desktop_encoder(EncoderBackend::Vulkan, Some(enc.device_node()));
    let (bgra_mods, rgba_mods) = enc.dma_modifiers();
    let mut cap = Capture::open(output, cfg.fps, bgra_mods.contains(&0), rgba_mods.contains(&0), cfg.tuning)?;
    if let Ok(enc_node) = std::fs::canonicalize(enc.device_node())
        && cap.main_device_path().and_then(|p| std::fs::canonicalize(p).ok()).as_ref() == Some(&enc_node)
    {
        let mut tiled = Vec::new();
        for m in bgra_mods.iter().chain(rgba_mods.iter()).copied() {
            if !tiled.contains(&m) {
                tiled.push(m);
            }
        }
        if tiled.iter().any(|&m| m != 0) {
            cap.set_preferred_modifiers_for_node(&tiled, &enc_node);
        }
    }
    let use_damage = sender.benchmark_origin.is_none() && cfg.tuning.effective_damage_tracking();
    if !use_damage {
        cap.set_damage(false);
    }
    let output_refresh_mhz = super::niri::Layout::query()
        .ok()
        .and_then(|l| l.output_refresh_mhz(output));
    cap.set_output_refresh_mhz(output_refresh_mhz);
    cap.enable_ring();
    let mut abr = DesktopAbrState::new(cfg.bitrate_kbps);
    let direct_compute = enc.using_direct_compute();
    info!(
        %output,
        codec = ?cfg.codec,
        bit_depth_10 = cfg.bit_depth_10,
        direct_compute,
        bgra_mods = bgra_mods.len(),
        rgba_mods = rgba_mods.len(),
        "native in-process Vulkan Video DMA-BUF active"
    );
    let mut frame = PwFrame::empty();
    let mut ring_to_slot: [Option<u32>; 3] = [None; 3];
    let mut surfaces = SurfaceDamage::default();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);
    let mut pkt_slab = bytes::BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);

    let mut idle_stop = stop.clone();
    let mut idle_runtime = tokio::runtime::Handle::try_current().ok();
    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = channel.load(Ordering::Acquire);
        if sender.defer_unbound_desktop(ch) {
            if last_ch != 0 {
                while enc.flush()?.is_some() {}
                last_ch = 0;
                started = false;
                need_idr = true;
                surfaces = SurfaceDamage::default();
            }
            continue;
        }
        if ch != last_ch {
            while enc.flush()?.is_some() {}
            last_ch = ch;
            need_idr = true;
            surfaces = SurfaceDamage::default();
            abr.reset_channel();
        }
        while keyframe.try_recv().is_ok() {
            need_idr = true;
        }
        let (kbps, _, congested) = abr.poll(&sender, "vkvideo", output, ch, &mut need_idr);
        if congested {
            abr.wait_for_writer(&sender, ch);
            continue;
        }
        if started && !need_idr && !enc.has_inflight() && cap.idle_fd().is_some() {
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
        let enc_ref = &enc;
        let got = cap.next_with_timeout_fenced(&mut frame, 15, |slot| {
            if let Some(comp_slot) = ring_to_slot[slot] {
                enc_ref.wait_compute(comp_slot)?;
                ring_to_slot[slot] = None;
            }
            Ok(())
        })?;
        let (encoded, encode_us) = if let Some(ring_slot) = got {
            ensure!(frame.fd >= 0, "native Vulkan Video requires DMA-BUF");
            let damage_rect = cap.damage_rect();
            let inverted = cap.inverted();
            let damage_groups = if use_damage
                && rotation == 0
                && !inverted
                && frame.width == cfg.width
                && frame.height == cfg.height
            {
                let raw_slot = enc.next_raw_slot() as usize;
                surfaces.plan_tiled(
                    raw_slot,
                    damage_rect,
                    cfg.width,
                    cfg.height,
                    cfg.width + pad,
                    64,
                    8,
                    Instant::now(),
                )
            } else {
                surfaces = SurfaceDamage::default();
                None
            };
            let mut kicked = false;
            if direct_compute && cap.next_copy_delay().is_some_and(|d| d.is_zero()) {
                for (other_ring, slot_opt) in ring_to_slot.iter_mut().enumerate() {
                    if other_ring != ring_slot
                        && let Some(comp_slot) = slot_opt.take()
                    {
                        enc.wait_compute(comp_slot)?;
                    }
                }
                cap.kick_next_copy_nonblocking()?;
                kicked = true;
            }
            let t0 = Instant::now();
            let res = enc.encode_frame(&frame, kbps, need_idr, damage_groups)?;
            let us = t0.elapsed().as_micros().max(1) as u64;
            let built = res.map(|(_, au)| {
                let is_key = is_desktop_keyframe_au(cfg.codec, au);
                let pkt =
                    package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, us);
                (pkt, is_key)
            });
            if direct_compute {
                ring_to_slot[ring_slot] = Some(enc.last_compute_slot());
            }
            if !kicked && cap.next_copy_delay().is_some_and(|d| d.is_zero()) {
                if direct_compute {
                    for (other_ring, slot_opt) in ring_to_slot.iter_mut().enumerate() {
                        if other_ring != ring_slot
                            && let Some(comp_slot) = slot_opt.take()
                        {
                            enc.wait_compute(comp_slot)?;
                        }
                    }
                }
                cap.kick_next_copy()?;
            }
            (built, us)
        } else {
            let t0 = Instant::now();
            let flushed = enc.flush()?;
            if let Some((_, au)) = flushed {
                let us = t0.elapsed().as_micros().max(1) as u64;
                let is_key = is_desktop_keyframe_au(cfg.codec, au);
                let pkt =
                    package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, us);
                (Some((pkt, is_key)), us)
            } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
                let t1 = Instant::now();
                let res = enc.repeat_cached(need_idr)?;
                let us = t1.elapsed().as_micros().max(1) as u64;
                let built = res.map(|(_, au)| {
                    let is_key = is_desktop_keyframe_au(cfg.codec, au);
                    let pkt =
                        package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, us);
                    (pkt, is_key)
                });
                (built, us)
            } else {
                (None, 0)
            }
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
    let _rt_guard = crate::thread_sched::enter_realtime_media_thread("desktop-vkvideo-pw");
    struct PwGuard(*mut c_void);
    impl Drop for PwGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { pico_pw_close(self.0) };
            }
        }
    }
    let mut enc = VkVideoEncoder::open(cfg, pad, rotation)?;
    let sender = sender.for_desktop_encoder(EncoderBackend::Vulkan, Some(enc.device_node()));
    let (bgra_mods, rgba_mods) = enc.dma_modifiers();
    let fd = pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
    let cap = PwGuard(unsafe {
        pico_pw_open(
            fd,
            pw.node_id,
            cfg.fps,
            bgra_mods.as_ptr(),
            bgra_mods.len(),
            rgba_mods.as_ptr(),
            rgba_mods.len(),
        )
    });
    ensure!(!cap.0.is_null(), "native PipeWire open failed for Vulkan Video");
    let mut abr = DesktopAbrState::new(cfg.bitrate_kbps);
    let node_label = format!("pw-{}", pw.node_id);
    let direct_compute = enc.using_direct_compute();
    let raw_async = enc.is_raw_async();
    info!(
        node = pw.node_id,
        codec = ?cfg.codec,
        direct_compute,
        bgra_mods = bgra_mods.len(),
        rgba_mods = rgba_mods.len(),
        "native PipeWire DMA-BUF -> Vulkan Video active"
    );
    let mut frame = PwFrame::empty();
    let mut damage = DamageTracker::default();
    let mut surfaces = SurfaceDamage::default();
    let mut held_vk_slot: [Option<u32>; 2] = [None; 2];
    let mut held_pw = [false; 2];
    let mut next_pw_slot = 0usize;
    let use_damage = cfg.tuning.effective_damage_tracking();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);
    let mut pkt_slab = bytes::BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);

    let res = (|| -> Result<()> {
        while !*stop.borrow() && stop.has_changed().is_ok() {
            let ch = channel.load(Ordering::Acquire);
            if sender.defer_unbound_desktop(ch) {
                for pw_s in 0..2 {
                    if let Some(old) = held_vk_slot[pw_s].take() {
                        let _ = enc.wait_compute(old);
                    }
                    if held_pw[pw_s] {
                        unsafe { pico_pw_release_slot(cap.0, pw_s as i32) };
                        held_pw[pw_s] = false;
                    }
                }
                if last_ch != 0 {
                    while enc.flush()?.is_some() {}
                    last_ch = 0;
                    started = false;
                    need_idr = true;
                }
                continue;
            }
            if ch != last_ch {
                while enc.flush()?.is_some() {}
                last_ch = ch;
                need_idr = true;
                abr.reset_channel();
            }
            while keyframe.try_recv().is_ok() {
                need_idr = true;
            }
            let (kbps, _, congested) = abr.poll(&sender, "vkvideo", &node_label, ch, &mut need_idr);
            if congested {
                abr.wait_for_writer(&sender, ch);
                continue;
            }
            let use_deferred = (raw_async || direct_compute) && unsafe { pico_pw_pool_buffers(cap.0) } >= 3;
            if !use_deferred && held_pw[1] {
                if let Some(old) = held_vk_slot[1].take() {
                    let _ = enc.wait_compute(old);
                }
                unsafe { pico_pw_release_slot(cap.0, 1) };
                held_pw[1] = false;
            }
            let pw_slot = if use_deferred { next_pw_slot } else { 0 };
            if let Some(old) = held_vk_slot[pw_slot].take() {
                enc.wait_compute(old)?;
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
                let damage_groups = if use_damage
                    && rotation == 0
                    && frame.width == cfg.width
                    && frame.height == cfg.height
                {
                    let (mut dx, mut dy, mut dw, mut dh) = (0u32, 0u32, 0u32, 0u32);
                    let rect = if unsafe { pico_pw_last_damage(cap.0, &mut dx, &mut dy, &mut dw, &mut dh) } == 1 {
                        super::desktop_adaptation::DamageRect::from_xywh(dx, dy, dw, dh)
                    } else {
                        None
                    };
                    let raw_slot = enc.next_raw_slot() as usize;
                    surfaces.plan_tiled(raw_slot, rect, cfg.width, cfg.height, cfg.width + pad, 64, 8, Instant::now())
                } else {
                    surfaces = SurfaceDamage::default();
                    None
                };
                let t0 = Instant::now();
                let enc_res = enc.encode_frame(&frame, kbps, need_idr, damage_groups);
                let us = t0.elapsed().as_micros().max(1) as u64;
                let built_res = enc_res.map(|opt| {
                    opt.map(|(_, au)| {
                        let is_key = is_desktop_keyframe_au(cfg.codec, au);
                        let pkt =
                            package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, us);
                        (pkt, is_key)
                    })
                });
                if !use_deferred {
                    let wait_res = if built_res.is_ok() && (raw_async || direct_compute) {
                        enc.wait_compute(enc.last_compute_slot())
                    } else {
                        Ok(())
                    };
                    unsafe { pico_pw_release_slot(cap.0, pw_slot as i32) };
                    held_pw[pw_slot] = false;
                    wait_res?;
                } else {
                    held_vk_slot[pw_slot] = Some(enc.last_compute_slot());
                    next_pw_slot ^= 1;
                }
                (built_res?, us)
            } else {
                let t0 = Instant::now();
                let flushed = enc.flush()?;
                if let Some((_, au)) = flushed {
                    let us = t0.elapsed().as_micros().max(1) as u64;
                    let is_key = is_desktop_keyframe_au(cfg.codec, au);
                    let pkt =
                        package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, us);
                    (Some((pkt, is_key)), us)
                } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
                    let t1 = Instant::now();
                    let res = enc.repeat_cached(need_idr)?;
                    let us = t1.elapsed().as_micros().max(1) as u64;
                    let built = res.map(|(_, au)| {
                        let is_key = is_desktop_keyframe_au(cfg.codec, au);
                        let pkt =
                            package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, us);
                        (pkt, is_key)
                    });
                    (built, us)
                } else {
                    (None, 0)
                }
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
        if let Some(old) = held_vk_slot[pw_s].take() {
            let _ = enc.wait_compute(old);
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

    #[cfg(native_vk_raw)]
    #[test]
    #[ignore = "requires RTX 4070m raw VK_KHR_video_encode_h264 /dev/dri/renderD129"]
    fn live_native_vk_raw_h264_rtx4070() -> Result<()> {
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        use std::io::Write;
        use std::process::{Command, Stdio};

        let node = "/dev/dri/renderD129";
        let cdev = CString::new(node)?;
        let gbm = GbmDevice::open_path(node)?;
        let bo = gbm.alloc_linear(1920, 1080, DRM_FORMAT_XRGB8888)?;
        let mut error = [0 as c_char; 256];
        let ptr = unsafe {
            pico_vkraw_open(cdev.as_ptr(), 1920, 1080, 0, 0, 1, 60, 20_000, 0, -1, -1, error.as_mut_ptr())
        };
        ensure!(
            !ptr.is_null(),
            "pico_vkraw_open failed: {}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        let enc = VkVideoEncoder {
            inner: VkVideoEncoderInner::Raw(ptr),
            dev_node: node.to_owned(),
        };
        let (bgra_mods, _) = enc.dma_modifiers();
        ensure!(bgra_mods.iter().any(|&m| m != 0), "expected tiled DRM modifiers on RTX 4070m, got {bgra_mods:?}");
        let ir = unsafe { pico_vkraw_intra_refresh_active(ptr) != 0 };
        let async_on = unsafe { pico_vkraw_async_active(ptr) != 0 };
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

        let mut bitstream = Vec::new();
        let mut enc_mut = enc;
        // Warm up 2 frames before timing steady-state throughput.
        for i in 0..2u32 {
            let _ = enc_mut.encode_frame(&frame, 20_000, i == 0, None)?;
        }
        while enc_mut.flush()?.is_some() {}
        let t0 = Instant::now();
        let mut produced = 0u32;
        for i in 0..30u32 {
            if let Some((_, au)) = enc_mut.encode_frame(&frame, 20_000, i == 0, None)? {
                if produced == 0 {
                    ensure!(is_desktop_keyframe_au(VideoCodecType::KH264, au), "frame 0 not H.264 IDR");
                }
                bitstream.extend_from_slice(au);
                produced += 1;
            }
        }
        if let Some((_, au)) = enc_mut.flush()? {
            bitstream.extend_from_slice(au);
            produced += 1;
        }
        ensure!(produced == 30, "expected 30/30 frames, got {produced}");
        let fps = f64::from(produced) / t0.elapsed().as_secs_f64();
        eprintln!(
            "raw VK_KHR_video_encode_h264 1080p: {produced}/30 frames ({fps:.1} FPS) intra_refresh={ir} async={async_on} mods={} bytes={}",
            bgra_mods.len(),
            bitstream.len()
        );
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "h264", "-i", "pipe:0", "-f", "null", "-"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        anyhow::Context::context(child.stdin.take(), "missing ffmpeg stdin")?.write_all(&bitstream)?;
        let out = child.wait_with_output()?;
        ensure!(
            out.status.success() && out.stderr.is_empty(),
            "ffmpeg decode validation failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    #[cfg(native_vk_raw)]
    #[test]
    #[ignore = "requires RTX 4070m raw VK_KHR_video_encode_h265 /dev/dri/renderD129"]
    fn live_native_vk_raw_hevc_rtx4070() -> Result<()> {
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        use std::io::Write;
        use std::process::{Command, Stdio};

        let node = "/dev/dri/renderD129";
        let cdev = CString::new(node)?;
        let gbm = GbmDevice::open_path(node)?;
        let bo = gbm.alloc_linear(1920, 1080, DRM_FORMAT_XRGB8888)?;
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

        for (label, p010) in [("HEVC 8-bit", 0i32), ("HEVC 10-bit P010", 1i32)] {
            let mut error = [0 as c_char; 256];
            let ptr = unsafe {
                pico_vkraw_open(cdev.as_ptr(), 1920, 1080, 0, 0, 2, 60, 20_000, p010, -1, -1, error.as_mut_ptr())
            };
            ensure!(
                !ptr.is_null(),
                "pico_vkraw_open({label}) failed: {}",
                unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
            );
            let mut enc = VkVideoEncoder {
                inner: VkVideoEncoderInner::Raw(ptr),
                dev_node: node.to_owned(),
            };
            let ir = unsafe { pico_vkraw_intra_refresh_active(ptr) != 0 };
            let async_on = unsafe { pico_vkraw_async_active(ptr) != 0 };
            let mut bitstream = Vec::new();
            // Warm up 2 frames before timing steady-state throughput.
            for i in 0..2u32 {
                let _ = enc.encode_frame(&frame, 20_000, i == 0, None)?;
            }
            while enc.flush()?.is_some() {}
            let mut produced = 0u32;
            let t0 = Instant::now();
            for i in 0..30u32 {
                if let Some((_, au)) = enc.encode_frame(&frame, 20_000, i == 0, None)? {
                    if produced == 0 {
                        ensure!(is_desktop_keyframe_au(VideoCodecType::KH265, au), "{label} frame 0 not HEVC IDR");
                    }
                    bitstream.extend_from_slice(au);
                    produced += 1;
                }
            }
            if let Some((_, au)) = enc.flush()? {
                bitstream.extend_from_slice(au);
                produced += 1;
            }
            ensure!(produced == 30, "{label}: expected 30/30 frames, got {produced}");
            let fps = f64::from(produced) / t0.elapsed().as_secs_f64();
            eprintln!(
                "raw VK_KHR_video_encode_h265 {label} 1080p: {produced}/30 frames ({fps:.1} FPS) intra_refresh={ir} async={async_on} bytes={}",
                bitstream.len()
            );
            let mut child = Command::new("ffmpeg")
                .args(["-v", "error", "-f", "hevc", "-i", "pipe:0", "-f", "null", "-"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            anyhow::Context::context(child.stdin.take(), "missing ffmpeg stdin")?.write_all(&bitstream)?;
            let out = child.wait_with_output()?;
            ensure!(
                out.status.success() && out.stderr.is_empty(),
                "ffmpeg HEVC decode ({label}) failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires RTX 4070m Vulkan Video /dev/dri/renderD129"]
    fn live_native_vulkan_video_dmabuf_rtx4070() -> Result<()> {
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        let node = "/dev/dri/renderD129";
        let gbm = GbmDevice::open_path(node)?;
        let bo = gbm.alloc_linear(1920, 1080, DRM_FORMAT_XRGB8888)?;
        for (codec, ten_bit) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
            (VideoCodecType::KAv1, false),
        ] {
            let cfg = VideoEncoderConfig {
                backend: EncoderBackend::Vulkan,
                device: Some(node.into()),
                codec,
                bit_depth_10: ten_bit,
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 20_000,
                ..Default::default()
            };
            let mut enc = VkVideoEncoder::open(&cfg, 0, 0)?;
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
            let t0 = Instant::now();
            let mut produced = 0u32;
            for i in 0..30 {
                if let Some((_, au)) = enc.encode_frame(&frame, 20_000, i == 0, None)? {
                    if produced == 0 {
                        ensure!(is_desktop_keyframe_au(codec, au), "{codec:?} 10bit={ten_bit} first AU not IDR");
                    }
                    produced += 1;
                }
            }
            let fps = f64::from(produced) / t0.elapsed().as_secs_f64();
            let direct = enc.using_direct_compute();
            eprintln!("native Vulkan Video {codec:?} 10bit={ten_bit} direct_compute={direct}: {produced}/30 frames ({fps:.1} FPS)");
            ensure!(direct, "expected direct Vulkan compute path for {codec:?} 10bit={ten_bit}");
            ensure!(produced == 30, "expected 30/30 frames without EAGAIN buffering, got {produced}");
        }
        Ok(())
    }

    #[cfg(native_vk_raw)]
    #[test]
    #[ignore = "benchmarks raw VK_KHR_video_encode async and intra_refresh tuning toggles on RTX 4070m"]
    fn live_native_vk_raw_tuning_toggles() -> Result<()> {
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};

        let node = "/dev/dri/renderD129";
        let cdev = CString::new(node)?;
        let gbm = GbmDevice::open_path(node)?;
        let bo = gbm.alloc_linear(1920, 1080, DRM_FORMAT_XRGB8888)?;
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

        for (label, async_mode, intra_refresh) in [
            ("sync+gdr", 0i32, 1i32),
            ("async+gdr", 1i32, 1i32),
            ("sync+no-gdr", 0i32, 0i32),
        ] {
            let mut error = [0 as c_char; 256];
            let ptr = unsafe {
                pico_vkraw_open(
                    cdev.as_ptr(),
                    1920,
                    1080,
                    0,
                    0,
                    2,
                    60,
                    20_000,
                    0,
                    async_mode,
                    intra_refresh,
                    error.as_mut_ptr(),
                )
            };
            ensure!(
                !ptr.is_null(),
                "pico_vkraw_open({label}) failed: {}",
                unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
            );
            let mut enc = VkVideoEncoder {
                inner: VkVideoEncoderInner::Raw(ptr),
                dev_node: node.to_owned(),
            };
            let ir = unsafe { pico_vkraw_intra_refresh_active(ptr) != 0 };
            let async_on = unsafe { pico_vkraw_async_active(ptr) != 0 };
            if std::env::var_os("PICO_VKRAW_ASYNC").is_none() {
                ensure!(async_on == (async_mode == 1), "{label}: async_on={async_on}");
            }
            if std::env::var_os("PICO_INTRA_REFRESH").is_none() {
                ensure!(ir == (intra_refresh == 1), "{label}: ir={ir}");
            }
            let mut produced = 0u32;
            let t0 = Instant::now();
            for i in 0..30u32 {
                if let Some((_, au)) = enc.encode_frame(&frame, 20_000, i == 0, None)? {
                    if produced == 0 {
                        ensure!(is_desktop_keyframe_au(VideoCodecType::KH265, au), "{label}: frame 0 not IDR");
                    }
                    produced += 1;
                }
            }
            if let Some((_, _au)) = enc.flush()? {
                produced += 1;
            }
            let fps = f64::from(produced) / t0.elapsed().as_secs_f64();
            eprintln!("vkraw {label}: {produced}/30 frames ({fps:.1} FPS) async={async_on} gdr={ir}");
            ensure!(produced == 30, "{label}: expected 30/30 frames, got {produced}");
        }
        Ok(())
    }
}
