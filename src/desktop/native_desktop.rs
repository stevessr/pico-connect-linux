//! In-process PipeWire -> Vulkan NV12 -> CUDA/NVENC desktop path.
//! A dedicated blocking worker owns every FFI object. No raw frames cross a
//! Tokio channel, no encoder child process or Annex-B splitting is needed.
use std::ffi::c_void;
use std::os::fd::IntoRawFd;
use std::sync::{Arc, atomic::{AtomicBool, AtomicU8, Ordering}};
use std::time::{Duration, Instant};
use anyhow::{Result, bail};
use bytes::Bytes;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};
use crate::media::{dynamic_packet::VideoPacketFormat, encoder::{VideoEncoderConfig, is_keyframe_au}};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;
use super::{capture::package_desktop_au, desktop_adaptation::{DesktopAbr, DamageTracker},
    virtual_display::PipeWireSource, vulkan_nv12::{VulkanNv12Context, VulkanNv12Stream, drm_fourcc_to_vk}};

#[repr(C)]
struct PwFrame {
    pixels: *const u8, len: usize, width: u32, height: u32,
    stride: u32, fourcc: u32, damage: i32,
}
unsafe extern "C" {
    fn pico_pw_open(fd: i32, node: u32, fps: u32) -> *mut c_void;
    fn pico_pw_next(p: *mut c_void, timeout: i32, frame: *mut PwFrame) -> i32;
    fn pico_pw_release(p: *mut c_void);
    fn pico_pw_close(p: *mut c_void);
    fn pico_nvenc_open(uuid: *const u8, fd: i32, alloc: u64, size: u64,
        width: u32, height: u32, pitch: u32, fps: u32, codec: u32, kbps: u32) -> *mut c_void;
    fn pico_nvenc_bitrate(p: *mut c_void, kbps: u32) -> i32;
    fn pico_nvenc_frame(p: *mut c_void, idr: i32, data: *mut *const u8, len: *mut usize) -> i32;
    fn pico_nvenc_close(p: *mut c_void);
}
struct Capture(*mut c_void);
impl Drop for Capture { fn drop(&mut self) { unsafe { pico_pw_close(self.0) } } }
struct Encoder(*mut c_void);
impl Drop for Encoder { fn drop(&mut self) { unsafe { pico_nvenc_close(self.0) } } }

struct Worker {
    pw: PipeWireSource, cfg: VideoEncoderConfig, sender: PeerSender,
    channel: Arc<AtomicU8>, package: VideoPacketFormat, stop: watch::Receiver<bool>,
    force: Arc<AtomicBool>, frame_index: u32,
}
impl Worker {
    fn run(&mut self) -> Result<()> {
        let ctx = VulkanNv12Context::shared_nvidia()?;
        let (mut vk, fd) = VulkanNv12Stream::new(ctx.clone(), self.cfg.width, self.cfg.height, 0)?;
        let codec = match self.cfg.codec { VideoCodecType::KH264 => 1, VideoCodecType::KH265 => 2,
            _ => bail!("native desktop supports H.264/HEVC") };
        let mut abr = DesktopAbr::new(self.cfg.bitrate_kbps);
        let enc = Encoder(unsafe { pico_nvenc_open(ctx.device_uuid.as_ptr(), fd.into_raw_fd(),
            vk.mem_alloc_size, vk.buf_size, vk.padded_w, vk.dst_h, vk.y_stride,
            self.cfg.fps, codec, abr.current) });
        if enc.0.is_null() { std::mem::forget(enc); bail!("native NVENC initialization failed"); }
        let fd = self.pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
        let cap = Capture(unsafe { pico_pw_open(fd, self.pw.node_id, self.cfg.fps) });
        if cap.0.is_null() { bail!("native PipeWire connection failed"); }
        let started = Instant::now();
        let mut last_encode = started - Duration::from_secs(2);
        let mut last_idr = last_encode;
        let mut last_abr = started;
        let mut damage = DamageTracker::default();
        let mut cached = false;
        let mut dirty = false;
        let mut need_idr = true;
        let mut last_channel = 0;
        let mut format = None;
        let mut skipped: u64 = 0;
        let mut sent: u64 = 0;
        let mut report_at = started;
        let damage_enabled = std::env::var_os("PICO_DESKTOP_DAMAGE").is_none_or(|v| v != "0");
        let abr_enabled = std::env::var_os("PICO_DESKTOP_ABR").is_none_or(|v| v != "0");
        while !*self.stop.borrow() && self.stop.has_changed().is_ok() {
            let mut frame = PwFrame { pixels: std::ptr::null(), len: 0, width: 0,
                height: 0, stride: 0, fourcc: 0, damage: -1 };
            let rc = unsafe { pico_pw_next(cap.0, 10, &mut frame) };
            if rc < 0 { bail!("native PipeWire stopped or negotiated unsupported buffer"); }
            if rc == 1 {
                let shape = (frame.width, frame.height, frame.stride, frame.fourcc);
                if format.is_some_and(|f| f != shape) { bail!("native capture format changed"); }
                format = Some(shape);
                let changed = damage.changed(frame.damage);
                if !cached || !damage_enabled || changed {
                    let (fmt, swap) = drm_fourcc_to_vk(frame.fourcc).ok_or_else(|| anyhow::anyhow!("unsupported RGB format"))?;
                    if frame.pixels.is_null() { bail!("null PipeWire buffer"); }
                    let pixels = unsafe { std::slice::from_raw_parts(frame.pixels, frame.len) };
                    vk.convert_shm(pixels, frame.width, frame.height, frame.stride, fmt, 0, false, swap)?;
                    cached = true;
                    dirty = true;
                } else { skipped += 1; }
                // Release source immediately after conversion, before encode or network send.
                unsafe { pico_pw_release(cap.0) };
            }
            if !cached && started.elapsed() > Duration::from_secs(5) { bail!("native PipeWire startup timed out"); }
            let channel = self.channel.load(Ordering::Relaxed);
            if channel != last_channel {
                last_channel = channel;
                need_idr = true;
                abr = DesktopAbr::new(self.cfg.bitrate_kbps);
                // Reapply the current rate on channel changes to avoid stale controller state.
                if unsafe { pico_nvenc_bitrate(enc.0, abr.current) } == 0 { bail!("NVENC bitrate reset failed"); }
            }
            if self.force.swap(false, Ordering::AcqRel) { need_idr = true; }
            if abr_enabled && channel != 0 && last_abr.elapsed() >= Duration::from_millis(250) {
                last_abr = Instant::now();
                if let Some(feedback) = self.sender.desktop_network_feedback(channel) {
                    let previous = abr.current;
                    if let Some(next) = abr.update(feedback) {
                        if unsafe { pico_nvenc_bitrate(enc.0, next) } != 0 {
                            info!(channel, kbps = next, rtt_us = feedback.rtt_us, queue_us = feedback.queue_age_us, "native desktop Wi-Fi ABR");
                        } else { abr.applied(previous); }
                    }
                }
            }
            if !cached || channel == 0 { continue; }
            // Avoid encoding frames that cannot repair a broken reference chain.
            // A forced IDR can use cached NV12 even when the desktop is static.
            if need_idr && last_idr.elapsed() < Duration::from_millis(100) { continue; }
            if !dirty && !need_idr && last_encode.elapsed() < Duration::from_secs(1) { continue; }
            let force_idr = need_idr || last_idr.elapsed() >= Duration::from_secs(1);
            let mut ptr = std::ptr::null();
            let mut len = 0;
            if unsafe { pico_nvenc_frame(enc.0, i32::from(force_idr), &mut ptr, &mut len) } == 0 ||
                ptr.is_null() || len == 0 || len > 16 * 1024 * 1024 {
                bail!("native NVENC failed to produce a complete access unit");
            }
            let au = Bytes::copy_from_slice(unsafe { std::slice::from_raw_parts(ptr, len) });
            let keyframe = is_keyframe_au(self.cfg.codec, &au);
            if force_idr && !keyframe { bail!("NVENC failed forced IDR"); }
            if keyframe { last_idr = Instant::now(); }
            last_encode = Instant::now();
            let pkt = package_desktop_au(self.package, self.frame_index, au);
            self.frame_index = self.frame_index.wrapping_add(1);
            let accepted = self.sender.try_send_desktop_frame(channel, pkt, keyframe, self.cfg.fps);
            need_idr = !accepted;
            dirty = false;
            if accepted { sent += 1; }
            if report_at.elapsed() >= Duration::from_secs(5) {
                info!(channel, sent, skipped, kbps = abr.current, "native desktop capture/encode statistics");
                report_at = Instant::now();
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(pw: PipeWireSource, cfg: VideoEncoderConfig, sender: PeerSender,
    channel: Arc<AtomicU8>, package: VideoPacketFormat, stop: &mut watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>, index: u32) -> u32 {
    let force = Arc::new(AtomicBool::new(true));
    let mut worker = Worker { pw, cfg, sender, channel, package, stop: stop.clone(),
        force: force.clone(), frame_index: index };
    let mut join = tokio::task::spawn_blocking(move || {
        let res = worker.run();
        (worker.frame_index, res)
    });
    loop {
        tokio::select! {
            result = &mut join => {
                return match result {
                    Ok((next, res)) => {
                        if let Err(e) = res { warn!(err = %e, "native desktop failed; falling back"); }
                        next
                    }
                    Err(e) => { warn!(err = %e, "native desktop worker failed"); index }
                };
            }
            Some(()) = keyframe.recv() => { force.store(true, Ordering::Release); }
        }
    }
}
