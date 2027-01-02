//! Native desktop capture -> packed SHM upload or Vulkan NV12 -> CUDA/NVENC.
//! A dedicated blocking worker owns every FFI object. No raw frames cross a
//! Tokio channel, no encoder child process or Annex-B splitting is needed.
mod convert;
mod ffi;
mod policy;
mod stream;

use std::os::fd::IntoRawFd;
use std::sync::{Arc, atomic::AtomicU8};
use std::time::{Duration, Instant};
use anyhow::{Result, bail};
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};
use crate::media::bitrate::AdaptiveBitrate;
use crate::media::{dynamic_packet::VideoPacketFormat, encoder::VideoEncoderConfig};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;
use super::{virtual_display::PipeWireSource, vulkan_nv12::VulkanNv12Context};

pub(super) use ffi::{DmabufPlaneKey, DmabufSlotCache, PwFrame};
use ffi::{Capture, Encoder, pico_nvenc_open_rgb, pico_pw_open};
use policy::{ActiveCapture, StartupSample, rgb_device, rgb_input};
#[cfg(test)]
use super::vulkan_nv12::{VulkanNv12Stream, drm_fourcc_to_vk};
#[cfg(test)]
use ffi::{
    EncodeJob, Pipeline, conversion_slot, encode_nvenc_slot, encode_nvenc_slot_timeline,
    pico_nvenc_active_slices, pico_nvenc_ada_convert_dmabuf, pico_nvenc_ada_convert_dmabuf_band,
    pico_nvenc_import_slot, pico_nvenc_import_timeline, pico_nvenc_intra_refresh_active,
    pico_nvenc_io_streams_bound, pico_nvenc_open, pico_nvenc_slot_frame,
    pico_nvenc_temporal_aq_active, pico_nvenc_wc_memcpy,
};
#[cfg(test)]
use policy::{IdrCadence, RecoveryPoll, gdr_suppresses_periodic_idr, nvenc_quality_tier};

pub(super) enum Source { PipeWire(PipeWireSource), Wayland(String) }

struct Worker {
    source: Source,
    cfg: VideoEncoderConfig,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: watch::Receiver<bool>,
    force: mpsc::Receiver<()>,
    frame_index: u32,
    dma: bool,
    pad: u32,
    transform: u32,
}

impl Worker {
    fn run(&mut self) -> Result<()> {
        let _rt_guard = crate::thread_sched::enter_realtime_media_thread("desktop-capture");
        let codec = match self.cfg.codec {
            VideoCodecType::KH264 => 1,
            VideoCodecType::KH265 => 2,
            VideoCodecType::KAv1 => 3,
            _ => bail!("{}", crate::i18n::tr("native desktop supports H.264/HEVC/AV1", "原生桌面仅支持 H.264/HEVC/AV1")),
        };
        if self.cfg.bit_depth_10
            && (!cfg!(desktop_color_shader) || self.cfg.codec != VideoCodecType::KH265)
        {
            bail!("native desktop 10-bit requires compiled color shader and HEVC");
        }
        // Prefer legal-range SDR for 10.x; the old full-range path can be
        // forced for comparison. Baseline SPIR-V only supports full range.
        let requested_limited = match std::env::var("PICO_DESKTOP_COLOR_RANGE").as_deref() {
            Ok("limited") => true,
            Ok("full") => false,
            _ => self.package.legacy_dynamic,
        };
        let input_override = match std::env::var("PICO_DESKTOP_INPUT_COLOR").as_deref() {
            Ok("sdr") => Some(0u32), Ok("pq") => Some(1), Ok("hlg") => Some(2), _ => None,
        };
        let allow_vk = self.cfg.nvenc_vulkan_fallback;
        let prefer_packed_rgb = !allow_vk
            || std::env::var_os("PICO_DESKTOP_RGB").is_some_and(|v| v == "1");
        let dma_ctx = if allow_vk && self.dma {
            Some(VulkanNv12Context::shared_nvidia_tuned(
                self.cfg.device.as_deref(),
                self.cfg.tuning.effective_fp16_shader(),
                self.cfg.tuning.effective_nvenc_timeline_sync(),
            )?)
        } else { None };
        let modifiers = dma_ctx.as_ref().map_or((&[][..], &[][..]), |ctx| ctx.dma_modifiers());
        let measuring = self.sender.benchmark_origin.is_some();
        let mut same_gpu_capture = false;
        let mut cap = match &mut self.source {
            Source::PipeWire(pw) => {
                let fd = pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
                let (bgra, rgba) = modifiers;
                let cap = Capture(unsafe { pico_pw_open(fd, pw.node_id, self.cfg.fps,
                    bgra.as_ptr(), bgra.len(), rgba.as_ptr(), rgba.len()) });
                if cap.0.is_null() { bail!("{}", crate::i18n::tr("native PipeWire connection failed", "原生 PipeWire 连接失败")); }
                ActiveCapture::PipeWire(cap)
            }
            Source::Wayland(output) => {
                let (bgra, rgba) = modifiers;
                let mut w = super::native_screencopy::Capture::open(output, self.cfg.fps,
                    self.dma && bgra.contains(&0), self.dma && rgba.contains(&0), self.cfg.tuning)?;
                if self.dma && !prefer_packed_rgb {
                    let nv_node = crate::media::gpu::encoder_gpus()
                        .into_iter()
                        .find(|g| g.supports(crate::media::encoder::EncoderBackend::Nvenc))
                        .map(|g| std::fs::canonicalize(&g.node).ok())
                        .flatten();
                    let main_node = w.main_device_path().and_then(|p| std::fs::canonicalize(p).ok());
                    if let Some(nv) = nv_node.as_deref()
                        && main_node.as_deref() == Some(nv)
                    {
                        same_gpu_capture = true;
                        let mut tiled = Vec::new();
                        tiled.extend_from_slice(bgra);
                        tiled.extend_from_slice(rgba);
                        w.set_preferred_modifiers_for_node(&tiled, nv);
                        debug!(%output, "same-GPU NVENC screencopy; tiled modifiers enabled");
                    }
                }
                if measuring || !self.cfg.tuning.effective_damage_tracking() { w.set_damage(false); }
                if !prefer_packed_rgb { w.enable_ring(); }
                ActiveCapture::Wayland(w)
            }
        };
        // Look at the *negotiated* surface. Never force a compositor readback
        // for RGB when a working DMA-BUF path was negotiated.
        let mut first = StartupSample::default();
        let mut abr = AdaptiveBitrate::desktop(self.cfg.bitrate_kbps);
        if prefer_packed_rgb && requested_limited && self.transform == 0 && self.pad == 0
            && input_override.unwrap_or(0) == 0 {
            let start = Instant::now();
            let mut frame = PwFrame::empty();
            while !*self.stop.borrow() && self.stop.has_changed().is_ok() {
                let (ready, inverted) = cap.next(&mut frame, 10)?;
                if !ready {
                    if start.elapsed() > Duration::from_secs(5) { bail!("desktop capture startup timed out"); }
                    continue;
                }
                let abgr = rgb_input(&frame, &self.cfg, self.pad, self.transform, inverted,
                    cap.color(), requested_limited);
                let pitch = frame.stride;
                first.0 = Some((frame, inverted));
                if let Some(abgr) = abgr
                    && let Some(uuid) = dma_ctx.as_ref().map(|ctx| ctx.device_uuid)
                        .or_else(|| rgb_device(self.cfg.device.as_deref())) {
                    let enc = Encoder(unsafe { pico_nvenc_open_rgb(uuid.as_ptr(), self.cfg.width,
                        self.cfg.height, pitch, self.cfg.fps, codec, abr.current, abgr.into()) });
                    if !enc.0.is_null() {
                        let result = self.stream(&mut cap, &mut first, &mut abr, Some((enc, uuid)), codec,
                            requested_limited, input_override, same_gpu_capture);
                        if result.is_ok() || !allow_vk || *self.stop.borrow() { return result; }
                        warn!(error = ?result, "NVENC packed input failed; retrying with Vulkan NV12");
                        // If the startup sample was already returned, re-open the same
                        // output for an unconditional copy, not copy_with_damage.
                        if first.0.is_none() && let Source::Wayland(name) = &self.source {
                            let mut w = super::native_screencopy::Capture::open(
                                name, self.cfg.fps, false, false, self.cfg.tuning)?;
                            if measuring || !self.cfg.tuning.effective_damage_tracking() { w.set_damage(false); }
                            cap = ActiveCapture::Wayland(w);
                        }
                    } else {
                        debug!(abgr, "NVENC declined packed input on selected GPU");
                    }
                }
                break;
            }
        }
        if *self.stop.borrow() || self.stop.has_changed().is_err() { return Ok(()); }
        if !allow_vk { bail!("native NVENC RGB unavailable; Vulkan conversion disabled"); }
        self.stream(&mut cap, &mut first, &mut abr, None, codec, requested_limited, input_override, same_gpu_capture)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_source(source: Source, cfg: VideoEncoderConfig, sender: PeerSender,
    channel: Arc<AtomicU8>, package: VideoPacketFormat, stop: &mut watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>, index: u32, dma: bool, pad: u32, transform: u32) -> u32 {
    let (force_tx, force) = mpsc::channel(1);
    let mut worker = Worker { source, cfg, sender, channel, package, stop: stop.clone(),
        force, frame_index: index, dma, pad, transform };
    let mut join = tokio::task::spawn_blocking(move || {
        let res = worker.run();
        (worker.frame_index, res)
    });
    loop {
        tokio::select! {
            result = &mut join => {
                return match result {
                    Ok((next, res)) => {
                        if let Err(e) = res { warn!(err = %e, "{}", crate::i18n::tr("native desktop failed; falling back", "原生桌面串流失败；正在切换备用路径")); }
                        next
                    }
                    Err(e) => { warn!(err = %e, "{}", crate::i18n::tr("native desktop worker failed", "原生桌面工作线程失败")); index }
                };
            }
            Some(()) = keyframe.recv() => { let _ = force_tx.try_send(()); }
        }
    }
}

#[cfg(test)]
mod tests;
