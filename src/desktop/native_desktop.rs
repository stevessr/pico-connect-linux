//! In-process PipeWire -> Vulkan NV12 -> CUDA/NVENC desktop path.
//! A dedicated blocking worker owns every FFI object. No raw frames cross a
//! Tokio channel, no encoder child process or Annex-B splitting is needed.
use std::ffi::c_void;
use std::os::fd::{IntoRawFd, BorrowedFd};
use std::collections::HashMap;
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
pub(super) struct PwFrame {
    pub(super) pixels: *const u8, pub(super) len: usize, pub(super) width: u32, pub(super) height: u32,
    pub(super) stride: u32, pub(super) fourcc: u32, pub(super) modifier: u64, pub(super) offset: u32,
    pub(super) fd: i32, pub(super) damage: i32,
}
unsafe extern "C" {
    fn pico_pw_open(fd: i32, node: u32, fps: u32,
        bgra: *const u64, bgra_count: usize, rgba: *const u64, rgba_count: usize) -> *mut c_void;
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

pub(super) enum Source { PipeWire(PipeWireSource), Wayland(String) }
enum ActiveCapture { PipeWire(Capture), Wayland(super::native_screencopy::Capture) }
struct Worker {
    source: Source, cfg: VideoEncoderConfig, sender: PeerSender,
    channel: Arc<AtomicU8>, package: VideoPacketFormat, stop: watch::Receiver<bool>,
    force: Arc<AtomicBool>, frame_index: u32, dma: bool, pad: u32, transform: u32,
}
impl Worker {
    fn run(&mut self) -> Result<()> {
        let ctx = VulkanNv12Context::shared_nvidia()?;
        let (mut vk, fd) = VulkanNv12Stream::new(ctx.clone(), self.cfg.width, self.cfg.height, self.pad)?;
        let codec = match self.cfg.codec { VideoCodecType::KH264 => 1, VideoCodecType::KH265 => 2,
            _ => bail!("native desktop supports H.264/HEVC") };
        let mut abr = DesktopAbr::new(self.cfg.bitrate_kbps);
        let enc = Encoder(unsafe { pico_nvenc_open(ctx.device_uuid.as_ptr(), fd.into_raw_fd(),
            vk.mem_alloc_size, vk.buf_size, vk.padded_w, vk.dst_h, vk.y_stride,
            self.cfg.fps, codec, abr.current) });
        if enc.0.is_null() { std::mem::forget(enc); bail!("native NVENC initialization failed"); }
        let mut cap = match &mut self.source {
            Source::PipeWire(pw) => {
                let fd = pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
                let (bgra, rgba) = if self.dma { ctx.dma_modifiers() } else { (&[][..], &[][..]) };
                let cap = Capture(unsafe { pico_pw_open(fd, pw.node_id, self.cfg.fps,
                    bgra.as_ptr(), bgra.len(), rgba.as_ptr(), rgba.len()) });
                if cap.0.is_null() { bail!("native PipeWire connection failed"); }
                ActiveCapture::PipeWire(cap)
            }
            Source::Wayland(output) => {
                let (bgra, rgba) = ctx.dma_modifiers();
                ActiveCapture::Wayland(super::native_screencopy::Capture::open(output, self.cfg.fps,
                    self.dma && bgra.contains(&0), self.dma && rgba.contains(&0))?)
            }
        };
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
        let mut imported = HashMap::new();
        let mut skipped: u64 = 0;
        let mut sent: u64 = 0;
        let mut report_at = started;
        let mut preencode_skipped = 0u64;
        let mut queue_skips = 0u32;
        let mut last_channel_feedback = 0u64;
        let mut converted = 0u64;
        let mut convert_us = 0u128;
        let mut encoded = 0u64;
        let mut encode_us = 0u128;
        let damage_enabled = std::env::var_os("PICO_DESKTOP_DAMAGE").is_none_or(|v| v != "0");
        let abr_enabled = std::env::var_os("PICO_DESKTOP_ABR").is_none_or(|v| v != "0");
        while !*self.stop.borrow() && self.stop.has_changed().is_ok() {
            let mut frame = PwFrame { pixels: std::ptr::null(), len: 0, width: 0,
                height: 0, stride: 0, fourcc: 0, modifier: 0, offset: 0, fd: -1, damage: -1 };
            let (ready, inverted) = match &mut cap {
                ActiveCapture::PipeWire(p) => {
                    let rc = unsafe { pico_pw_next(p.0, 10, &mut frame) };
                    if rc < 0 { bail!("native PipeWire stopped or negotiated unsupported buffer"); }
                    (rc == 1, false)
                }
                ActiveCapture::Wayland(w) => (w.next(&mut frame)?, w.inverted()),
            };
            if ready {
                let shape = (frame.width, frame.height, frame.stride, frame.fourcc, frame.modifier, frame.fd >= 0);
                if format.is_some_and(|f| f != shape) { bail!("native capture format changed"); }
                if format.is_none() {
                    info!(path = if frame.fd >= 0 { "DMA-BUF" } else { "SHM" }, modifier = frame.modifier,
                        width = frame.width, height = frame.height, "native desktop input negotiated");
                }
                format = Some(shape);
                let changed = damage.changed(frame.damage);
                if !cached || !damage_enabled || changed {
                    let convert_start = Instant::now();
                    let (fmt, swap) = drm_fourcc_to_vk(frame.fourcc).ok_or_else(|| anyhow::anyhow!("unsupported RGB format"))?;
                    if frame.fd >= 0 {
                        // Without SyncTimeline negotiation this is implicit DMA-BUF
                        // fencing. Hold the PipeWire buffer until Vulkan has finished.
                        let mut pollfd = libc::pollfd { fd: frame.fd, events: libc::POLLIN, revents: 0 };
                        if unsafe { libc::poll(&mut pollfd, 1, 20) } != 1 ||
                            pollfd.revents & libc::POLLIN == 0 ||
                            pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                            bail!("DMA-BUF acquire fence not ready");
                        }
                        let mut st: libc::stat = unsafe { std::mem::zeroed() };
                        if unsafe { libc::fstat(frame.fd, &mut st) } != 0 { bail!("DMA-BUF fstat failed"); }
                        let key = (st.st_dev, st.st_ino, frame.offset);
                        let slot = if let Some(&slot) = imported.get(&key) { slot } else {
                            if imported.len() >= 8 { bail!("PipeWire DMA-BUF pool changed"); }
                            let fd = unsafe { BorrowedFd::borrow_raw(frame.fd) };
                            let slot = vk.add_dmabuf_slot(fd, frame.width, frame.height,
                                frame.stride, frame.offset, frame.modifier, fmt)?;
                            imported.insert(key, slot);
                            slot
                        };
                        vk.convert_dmabuf(slot, self.transform, inverted, swap)?;
                    } else {
                        if frame.pixels.is_null() { bail!("null PipeWire buffer"); }
                        let pixels = unsafe { std::slice::from_raw_parts(frame.pixels, frame.len) };
                        vk.convert_shm(pixels, frame.width, frame.height, frame.stride, fmt, self.transform, inverted, swap)?;
                    }
                    convert_us += convert_start.elapsed().as_micros();
                    converted += 1;
                    cached = true;
                    dirty = true;
                } else { skipped += 1; }
                // Release source immediately after conversion, before encode or network send.
                if let ActiveCapture::PipeWire(p) = &cap { unsafe { pico_pw_release(p.0) }; }
            }
            if !cached && started.elapsed() > Duration::from_secs(5) { bail!("native desktop capture startup timed out"); }
            let channel = self.channel.load(Ordering::Relaxed);
            if channel != last_channel {
                last_channel = channel;
                need_idr = true;
                abr = DesktopAbr::new(self.cfg.bitrate_kbps);
                last_channel_feedback = 0;
                queue_skips = 0;
                // Reapply the current rate on channel changes to avoid stale controller state.
                if unsafe { pico_nvenc_bitrate(enc.0, abr.current) } == 0 { bail!("NVENC bitrate reset failed"); }
            }
            if self.force.swap(false, Ordering::AcqRel) { need_idr = true; }
            // Check the actual per-channel queue before NVENC creates a reference.
            // Keep the most recent converted image, and let the previous AU drain.
            let feedback = if channel != 0 { self.sender.desktop_network_feedback(channel) } else { None };
            if let Some(f) = feedback {
                if f.needs_idr || f.dropped > last_channel_feedback { need_idr = true; }
                last_channel_feedback = f.dropped;
            }
            if abr_enabled && channel != 0 && last_abr.elapsed() >= Duration::from_millis(250) {
                last_abr = Instant::now();
                if let Some(feedback) = feedback {
                    let previous = abr.current;
                    if let Some(next) = abr.update_with_pressure(feedback, queue_skips) {
                        if unsafe { pico_nvenc_bitrate(enc.0, next) } != 0 {
                            info!(channel, kbps = next, rtt_us = feedback.rtt_us, queue_us = feedback.queue_age_us, unsent_bytes = feedback.unsent_bytes, "native desktop Wi-Fi ABR");
                        } else { abr.applied(previous); }
                    }
                }
                queue_skips = 0;
            }
            if !cached || channel == 0 { continue; }
            if feedback.is_some_and(|f| f.pending_frames > 0) {
                if ready && dirty { preencode_skipped += 1; queue_skips = queue_skips.saturating_add(1); }
                continue;
            }
            // Avoid encoding frames that cannot repair a broken reference chain.
            // A forced IDR can use cached NV12 even when the desktop is static.
            if need_idr && last_idr.elapsed() < Duration::from_millis(100) { continue; }
            if !dirty && !need_idr && last_encode.elapsed() < Duration::from_secs(1) { continue; }
            let force_idr = need_idr || last_idr.elapsed() >= Duration::from_secs(4);
            let encode_start = Instant::now();
            let mut ptr = std::ptr::null();
            let mut len = 0;
            if unsafe { pico_nvenc_frame(enc.0, i32::from(force_idr), &mut ptr, &mut len) } == 0 ||
                ptr.is_null() || len == 0 || len > 16 * 1024 * 1024 {
                bail!("native NVENC failed to produce a complete access unit");
            }
            encode_us += encode_start.elapsed().as_micros();
            encoded += 1;
            let au = Bytes::copy_from_slice(unsafe { std::slice::from_raw_parts(ptr, len) });
            let keyframe = is_keyframe_au(self.cfg.codec, &au);
            if force_idr && !keyframe { bail!("NVENC failed forced IDR"); }
            if keyframe { last_idr = Instant::now(); }
            last_encode = Instant::now();
            let pkt = package_desktop_au(self.package, self.frame_index, au);
            self.frame_index = self.frame_index.wrapping_add(1);
            let accepted = self.sender.try_send_native_desktop_frame(channel, pkt, keyframe, self.cfg.fps);
            need_idr = !accepted;
            dirty = false;
            if accepted { sent += 1; }
            if report_at.elapsed() >= Duration::from_secs(5) {
                info!(channel, sent, skipped, preencode_skipped, kbps = abr.current,
                    convert_avg_us = (convert_us / u128::from(converted.max(1))) as u64,
                    encode_avg_us = (encode_us / u128::from(encoded.max(1))) as u64,
                    "native desktop capture/encode statistics (5s interval)");
                report_at = Instant::now();
                sent = 0; skipped = 0; preencode_skipped = 0; converted = 0; convert_us = 0; encoded = 0; encode_us = 0;
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(pw: PipeWireSource, cfg: VideoEncoderConfig, sender: PeerSender,
    channel: Arc<AtomicU8>, package: VideoPacketFormat, stop: &mut watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>, index: u32, dma: bool) -> u32 {
    run_source(Source::PipeWire(pw), cfg, sender, channel, package, stop, keyframe, index, dma, 0, 0).await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_source(source: Source, cfg: VideoEncoderConfig, sender: PeerSender,
    channel: Arc<AtomicU8>, package: VideoPacketFormat, stop: &mut watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>, index: u32, dma: bool, pad: u32, transform: u32) -> u32 {
    let force = Arc::new(AtomicBool::new(true));
    let mut worker = Worker { source, cfg, sender, channel, package, stop: stop.clone(),
        force: force.clone(), frame_index: index, dma, pad, transform };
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

#[cfg(test)]
mod tests {
    use super::*;
    unsafe extern "C" { fn pico_pw_frame_size() -> usize; }
    #[test]
    fn pipewire_frame_ffi_layout() {
        assert_eq!(std::mem::size_of::<PwFrame>(), unsafe { pico_pw_frame_size() });
    }
}
