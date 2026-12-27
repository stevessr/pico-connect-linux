//! In-process zero-copy DMA-BUF -> Vulkan Video (`h264_vulkan` / `hevc_vulkan` / `av1_vulkan`).
//! Uses `AV_PIX_FMT_DRM_PRIME -> hwmap=vulkan -> scale_vulkan` with zero CPU pixel readback.
use super::{
    capture::package_desktop_au_slice,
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
    ) -> i32;
    fn pico_vkvideo_repeat_cached(
        s: *mut c_void,
        idr: i32,
        data: *mut *const u8,
        pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    fn pico_vkvideo_using_direct_compute(s: *const c_void) -> i32;
    fn pico_vkvideo_close(s: *mut c_void);

    #[cfg(native_vk_raw)]
    fn pico_vkraw_open(
        drm_node: *const c_char,
        w: u32,
        h: u32,
        pad: u32,
        rotation: u32,
        fps: i32,
        kbps: i32,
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
    fn pico_vkraw_intra_refresh_active(s: *const c_void) -> i32;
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
    fn pico_pw_next(p: *mut c_void, timeout: i32, frame: *mut PwFrame) -> i32;
    fn pico_pw_release(p: *mut c_void);
    fn pico_pw_close(p: *mut c_void);
}

enum VkVideoEncoder {
    #[cfg(native_vk_raw)]
    Raw(*mut c_void),
    Ffmpeg(*mut c_void),
}
impl Drop for VkVideoEncoder {
    fn drop(&mut self) {
        match *self {
            #[cfg(native_vk_raw)]
            Self::Raw(p) if !p.is_null() => unsafe { pico_vkraw_close(p) },
            Self::Ffmpeg(p) if !p.is_null() => unsafe { pico_vkvideo_close(p) },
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
        if cfg.codec == VideoCodecType::KH264
            && !cfg.bit_depth_10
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
                    cfg.fps as i32,
                    kbps as i32,
                    raw_err.as_mut_ptr(),
                )
            };
            if !ptr.is_null() {
                return Ok(Self::Raw(ptr));
            }
            tracing::debug!(
                err = %unsafe { CStr::from_ptr(raw_err.as_ptr()) }.to_string_lossy(),
                "raw VK_KHR_video_encode_h264 unavailable; falling back to FFmpeg Vulkan Video"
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
        Ok(Self::Ffmpeg(ptr))
    }

    fn using_direct_compute(&self) -> bool {
        match *self {
            #[cfg(native_vk_raw)]
            Self::Raw(_) => true,
            Self::Ffmpeg(p) => unsafe { pico_vkvideo_using_direct_compute(p) != 0 },
        }
    }

    fn encode_frame(&mut self, f: &PwFrame, kbps: u32, idr: bool) -> Result<Option<(i64, &[u8])>> {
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
        let n = match *self {
            #[cfg(native_vk_raw)]
            Self::Raw(p) => unsafe {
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
                )
            },
            Self::Ffmpeg(p) => unsafe {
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
        let n = match *self {
            #[cfg(native_vk_raw)]
            Self::Raw(p) => unsafe { pico_vkraw_repeat_cached(p, i32::from(idr), &mut data, &mut pts, error.as_mut_ptr()) },
            Self::Ffmpeg(p) => unsafe { pico_vkvideo_repeat_cached(p, i32::from(idr), &mut data, &mut pts, error.as_mut_ptr()) },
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
    crate::thread_sched::configure_realtime_media_thread("desktop-vkvideo");
    let mut cap = Capture::open(output, cfg.fps, true, true)?;
    if sender.benchmark_origin.is_some() {
        cap.set_damage(false);
    }
    let output_refresh_mhz = super::niri::Layout::query()
        .ok()
        .and_then(|l| l.output_refresh_mhz(output));
    cap.set_output_refresh_mhz(output_refresh_mhz);
    cap.enable_ring();
    let mut enc = VkVideoEncoder::open(cfg, pad, rotation)?;
    let kbps = cfg
        .bitrate_kbps
        .clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS);
    info!(
        %output,
        codec = ?cfg.codec,
        bit_depth_10 = cfg.bit_depth_10,
        direct_compute = enc.using_direct_compute(),
        "native in-process Vulkan Video DMA-BUF active"
    );
    let mut frame = PwFrame::empty();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);

    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = channel.load(Ordering::Acquire);
        if ch != last_ch {
            last_ch = ch;
            need_idr = true;
        }
        while keyframe.try_recv().is_ok() {
            need_idr = true;
        }
        if sender.video_network_feedback(&[ch]).is_some_and(|f| f.needs_idr) {
            need_idr = true;
        }
        let encoded = if cap.next_with_timeout(&mut frame, 15)? {
            ensure!(frame.fd >= 0, "native Vulkan Video requires DMA-BUF");
            let res = enc.encode_frame(&frame, kbps, need_idr)?;
            if cap.next_copy_delay().is_some_and(|d| d.is_zero()) {
                cap.kick_next_copy()?;
            }
            res
        } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
            enc.repeat_cached(need_idr)?
        } else {
            None
        };
        if let Some((_, au)) = encoded {
            let is_key = is_desktop_keyframe_au(cfg.codec, au);
            let pkt = package_desktop_au_slice(package, *index, au);
            *index = index.wrapping_add(1);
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
    crate::thread_sched::configure_realtime_media_thread("desktop-vkvideo-pw");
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
    ensure!(!cap.0.is_null(), "native PipeWire open failed for Vulkan Video");
    let mut enc = VkVideoEncoder::open(cfg, pad, rotation)?;
    let kbps = cfg
        .bitrate_kbps
        .clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS);
    info!(
        node = pw.node_id,
        codec = ?cfg.codec,
        direct_compute = enc.using_direct_compute(),
        "native PipeWire DMA-BUF -> Vulkan Video active"
    );
    let mut frame = PwFrame::empty();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);

    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = channel.load(Ordering::Acquire);
        if ch != last_ch {
            last_ch = ch;
            need_idr = true;
        }
        while keyframe.try_recv().is_ok() {
            need_idr = true;
        }
        let rc = unsafe { pico_pw_next(cap.0, 15, &mut frame) };
        ensure!(rc >= 0, "native PipeWire capture failed");
        let encoded = if rc > 0 {
            if frame.fd < 0 {
                unsafe { pico_pw_release(cap.0) };
                anyhow::bail!("PipeWire did not negotiate DMA-BUF");
            }
            let res = enc.encode_frame(&frame, kbps, need_idr);
            unsafe { pico_pw_release(cap.0) };
            res?
        } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
            enc.repeat_cached(need_idr)?
        } else {
            None
        };
        if let Some((_, au)) = encoded {
            let is_key = is_desktop_keyframe_au(cfg.codec, au);
            let pkt = package_desktop_au_slice(package, *index, au);
            *index = index.wrapping_add(1);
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
            pico_vkraw_open(cdev.as_ptr(), 1920, 1080, 0, 0, 60, 20_000, error.as_mut_ptr())
        };
        ensure!(
            !ptr.is_null(),
            "pico_vkraw_open failed: {}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        let enc = VkVideoEncoder::Raw(ptr);
        let ir = unsafe { pico_vkraw_intra_refresh_active(ptr) != 0 };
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
        let t0 = Instant::now();
        let mut enc_mut = enc;
        for i in 0..30u32 {
            let (_, au) = enc_mut.encode_frame(&frame, 20_000, i == 0)?.expect("raw vk h264 AU");
            if i == 0 {
                ensure!(is_desktop_keyframe_au(VideoCodecType::KH264, au), "frame 0 not H.264 IDR");
            }
            bitstream.extend_from_slice(au);
        }
        let fps = 30.0 / t0.elapsed().as_secs_f64();
        eprintln!(
            "raw VK_KHR_video_encode_h264 1080p: 30/30 frames ({fps:.1} FPS) intra_refresh={ir} bytes={}",
            bitstream.len()
        );
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "h264", "-i", "pipe:0", "-f", "null", "-"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(&bitstream)?;
        let out = child.wait_with_output()?;
        ensure!(
            out.status.success() && out.stderr.is_empty(),
            "ffmpeg decode validation failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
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
                if let Some((_, au)) = enc.encode_frame(&frame, 20_000, i == 0)? {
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
}
