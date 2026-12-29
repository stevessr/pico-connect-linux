//! Main NVENC streaming loop: allocation, refresh pacing, pipeline overlap, ABR, and stats.
use std::os::fd::IntoRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use anyhow::{Result, bail};
use tracing::{debug, info, warn};
use crate::desktop::desktop_adaptation::{GpuPacing, RefreshGovernor};
use crate::desktop::dynamic_resolution::{Pressure, network_pressure};
use crate::desktop::vulkan_nv12::{VulkanNv12Context, VulkanNv12Stream};
use crate::media::bitrate::AdaptiveBitrate;
use super::{Source, Worker};
use super::convert::{ConvertConfig, FrameConverter};
use super::ffi::{
    EncodeJob, Encoder, Pipeline, PwFrame, conversion_slot, encode_nvenc_slot_into,
    pico_nvenc_active_slices, pico_nvenc_bitrate, pico_nvenc_copy_snapshot,
    pico_nvenc_enable_snapshot, pico_nvenc_import_slot, pico_nvenc_import_timeline,
    pico_nvenc_intra_refresh_active, pico_nvenc_io_streams_bound, pico_nvenc_open,
    pico_nvenc_temporal_aq_active,
};
use super::policy::{
    ActiveCapture, IdrCadence, RecoveryPoll, StartupSample,
    gdr_suppresses_periodic_idr, nvenc_quality_tier,
};

impl Worker {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn stream(
        &mut self,
        cap: &mut ActiveCapture,
        startup: &mut StartupSample,
        abr: &mut AdaptiveBitrate,
        rgb: Option<(Encoder, [u8; 16])>,
        codec: u32,
        requested_limited: bool,
        input_override: Option<u32>,
        same_gpu_capture: bool,
    ) -> Result<()> {
        let output = match &self.source {
            Source::Wayland(name) => name.clone(),
            Source::PipeWire(pw) => format!("pipewire:{}", pw.node_id),
        };
        let mut first = startup.0.take();
        // Declared before Encoder: the imported allocation must outlive
        // CUDA/NVENC registration. Pipeline is declared after Encoder and joins first.
        let mut secondary_vk: Option<VulkanNv12Stream> = None;
        let mut primary = None;
        let mode = std::env::var("PICO_DESKTOP_PIPELINE").unwrap_or_default();
        let want_pipeline = rgb.is_none() && !matches!(mode.as_str(), "0" | "off" | "serial" | "false");
        let measuring = self.sender.benchmark_origin.is_some();
        let quality_tier = nvenc_quality_tier(
            self.cfg.tuning.nvenc_quality,
            self.cfg.fps,
            self.cfg.width,
            self.cfg.height,
            crate::desktop::capture::active_desktop_streams(),
            crate::desktop::nvidia_budget::vr_active(),
            measuring,
        );
        let (enc, uuid, limited, color_shader) = if let Some((enc, uuid)) = rgb {
            (enc, uuid, true, false)
        } else {
            anyhow::ensure!(self.cfg.nvenc_vulkan_fallback, "Vulkan conversion disabled");
            let ctx = VulkanNv12Context::shared_nvidia_tuned(
                self.cfg.device.as_deref(),
                self.cfg.tuning.effective_fp16_shader(),
                self.cfg.tuning.effective_nvenc_timeline_sync(),
            )?;
            let (mut vk, fd) = VulkanNv12Stream::new_with_format(
                ctx.clone(),
                self.cfg.width,
                self.cfg.height,
                self.pad,
                self.cfg.bit_depth_10,
            )?;
            let limited = requested_limited && ctx.color_shader;
            if requested_limited && !limited {
                warn!(%output, "{}", crate::i18n::tr("Limited range requested but baseline shader is active; retaining matched full-range conversion/VUI", "请求了有限范围，但当前使用基础着色器，保留匹配的全范围转换和 VUI"));
            }
            vk.color_flags = if limited { 2 } else { 0 };
            let mut error = [0 as std::ffi::c_char; 512];
            let enc = Encoder(unsafe { pico_nvenc_open(ctx.device_uuid.as_ptr(), fd.into_raw_fd(),
                vk.mem_alloc_size, vk.buf_size, vk.padded_w, vk.dst_h, vk.y_stride,
                self.cfg.fps, codec, abr.current, u32::from(limited),
                u32::from(self.cfg.bit_depth_10), quality_tier,
                self.cfg.tuning.effective_cuda_sched().as_ctx_flag(),
                i32::from(self.cfg.tuning.effective_nvenc_io_streams()),
                i32::from(self.cfg.tuning.effective_intra_refresh()),
                error.as_mut_ptr(), error.len()) });
            if enc.0.is_null() {
                std::mem::forget(enc);
                let detail = unsafe { std::ffi::CStr::from_ptr(error.as_ptr()) }.to_string_lossy();
                warn!(detail = %detail, "{}", crate::i18n::tr("native NVENC initialization failed", "原生 NVENC 初始化失败"));
                bail!("{}", crate::i18n::tr("native NVENC initialization failed", "原生 NVENC 初始化失败"));
            }
            // Two independent Vulkan/CUDA/NVENC allocations, no GPU snapshot
            // copy. Overlap conversion + NVENC by default for maximum throughput;
            // "0" / "off" / "serial" restores the synchronous path, and "copy"
            // permits A/B tests.
            if want_pipeline && mode != "copy" && vk.buf_size <= 64 * 1024 * 1024 {
                match VulkanNv12Stream::new_with_format(
                    ctx.clone(),
                    self.cfg.width,
                    self.cfg.height,
                    self.pad,
                    self.cfg.bit_depth_10,
                ) {
                    Ok((mut second, fd)) => {
                        if second.padded_w == vk.padded_w && second.dst_h == vk.dst_h && second.y_stride == vk.y_stride
                            && unsafe { pico_nvenc_import_slot(enc.0, fd.into_raw_fd(), second.mem_alloc_size, second.buf_size) } != 0 {
                            second.color_flags = vk.color_flags;
                            secondary_vk = Some(second);
                        } else {
                            warn!(%output, "{}", crate::i18n::tr("second external NV12 import failed; trying copied pipeline", "导入第二个外部 NV12 缓冲区失败，尝试拷贝管线"));
                        }
                    }
                    Err(e) => warn!(%output, err = %e, "{}", crate::i18n::tr("second Vulkan NV12 allocation failed; trying copied pipeline", "分配第二个 Vulkan NV12 缓冲区失败，尝试拷贝管线")),
                }
            }
            primary = Some(vk);
            (enc, ctx.device_uuid, limited, ctx.color_shader)
        };
        self.sender = self.sender.for_desktop_encoder(
            crate::media::encoder::EncoderBackend::Nvenc,
            Some(&crate::desktop::nvidia_budget::nvml_uuid(uuid)),
        );
        let external_registered = secondary_vk.is_some();
        let gdr_active = unsafe { pico_nvenc_intra_refresh_active(enc.0) != 0 };
        let temporal_aq = unsafe { pico_nvenc_temporal_aq_active(enc.0) != 0 };
        let slices = unsafe { pico_nvenc_active_slices(enc.0) };
        info!(%output, codec = ?self.cfg.codec, intra_refresh = gdr_active, temporal_aq, slices, "native desktop NVENC session initialized");
        let mut timeline_active = false;
        let pipeline = if want_pipeline && (external_registered || unsafe { pico_nvenc_enable_snapshot(enc.0) } != 0) {
            if external_registered
                && primary.as_ref().is_some_and(VulkanNv12Stream::timeline_supported)
            {
                let mut ok = false;
                if let (Some(p0), Some(p1)) = (primary.as_mut(), secondary_vk.as_mut())
                    && let Ok(fd0) = p0.export_timeline()
                    && let Ok(fd1) = p1.export_timeline()
                {
                    let r0 = unsafe { pico_nvenc_import_timeline(enc.0, 0, fd0.into_raw_fd()) } != 0;
                    let r1 = unsafe { pico_nvenc_import_timeline(enc.0, 1, fd1.into_raw_fd()) } != 0;
                    ok = r0 && r1;
                }
                timeline_active = ok;
            }
            match Pipeline::start(&enc, self.sender.clone(), self.channel.clone(), self.stop.clone(), self.package, self.cfg.codec) {
                Ok(p) => { debug!(%output, slots = 2, zero_copy = external_registered, timeline = timeline_active, "{}", crate::i18n::tr("native desktop overlapping pipeline", "原生桌面并行流水线")); Some(p) }
                Err(e) => { warn!(%output, err = %e, "{}", crate::i18n::tr("NVENC reader unavailable; serial fallback", "NVENC 读取器不可用，回退到串行处理")); None }
            }
        } else { None };
        let zero_copy = external_registered && pipeline.is_some();
        let timeline_active = timeline_active && zero_copy;
        let io_streams = unsafe { pico_nvenc_io_streams_bound(enc.0) != 0 };
        if timeline_active {
            info!(%output, io_streams, "NVENC Vulkan<->CUDA timeline sync ready");
        }
        let mut encoding_slot = 0usize;
        let mut in_flight = false;
        let mut snapshot_total_us = 0u128;
        static NVENC_STREAM_SEQ: AtomicU64 = AtomicU64::new(0);
        static NVENC_EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let epoch = *NVENC_EPOCH.get_or_init(Instant::now);
        let stream_seq = NVENC_STREAM_SEQ.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let mut last_encode = started - Duration::from_secs(2);
        let mut cadence = IdrCadence::new(epoch, stream_seq, started);
        let mut last_abr = started;
        // Default-on on Ada SM89 (after C++ self-test) for 8-bit SHM frames.
        // The first frame uses Vulkan to establish external ownership of the exported buffer.
        let ada_ptx = !self.cfg.bit_depth_10
            && std::env::var_os("PICO_DESKTOP_CUDA_PTX").is_none_or(|v| v != "0");
        let scale_enabled = std::env::var_os("PICO_DESKTOP_CUDA_SCALE").is_some_and(|v| v == "1");
        let mut converter = FrameConverter::new(last_encode, ada_ptx);
        let mut recovery = RecoveryPoll::default();
        let mut need_idr = true;
        let mut idle_stop = self.stop.clone();
        let mut idle_runtime = tokio::runtime::Handle::try_current().ok();
        // A replacement encoder opens at the live rate. Keep the same ABR
        // baseline; only a real subsequent channel rebind resets the rate.
        let mut last_channel = self.channel.load(Ordering::Relaxed);
        let mut sent: u64 = 0;
        let mut report_at = started;
        let mut preencode_skipped = 0u64;
        let mut queue_skips = 0u32;
        let mut last_channel_feedback = 0u64;
        let mut last_drop_at: Option<Instant> = None;
        let mut idrs = 0u64;
        let mut rejected = 0u64;
        let mut bytes_sent = 0u64;
        let mut capture_deferred = 0u64;
        let mut pacing_timer = None;
        let mut gpu_deferred = 0u64;
        let mut unbound_deferred = 0u64;
        let mut pacing = GpuPacing::new(self.cfg.fps);
        let mut encoded = 0u64;
        let mut cached_rgb_logged = false;
        let mut encode_us = 0u128;
        let damage_enabled = !measuring && self.cfg.tuning.effective_damage_tracking();
        let use_sync_file = std::env::var_os("PICO_DESKTOP_SYNC_FILE").is_none_or(|v| v != "0");
        let prefer_ada_dmabuf = self.cfg.tuning.effective_ada_dmabuf(same_gpu_capture);
        let abr_enabled = std::env::var_os("PICO_DESKTOP_ABR").is_none_or(|v| v != "0");
        let adaptive_gpu = !measuring && self.cfg.tuning.effective_gpu_adaptive();
        let monitor = crate::desktop::nvidia_budget::Monitor::for_gpu(uuid);
        let mut shared_cap = self.cfg.fps;
        let mut effective_fps = self.cfg.fps;
        let mut budget_percent = 100;
        let mut budget_checked = started.checked_sub(Duration::from_secs(1)).unwrap_or(started);
        let dynamic_refresh = !measuring && self.cfg.tuning.effective_dynamic_refresh();
        let (rates, vrr_supported, vrr_enabled, output_refresh_mhz) = match &self.source {
            Source::Wayland(name) => crate::desktop::niri::Layout::query()
                .ok()
                .map(|l| {
                    let (rates, vrr_sup, vrr_en) = l.refresh_capabilities(name).unwrap_or_default();
                    (rates, vrr_sup, vrr_en, l.output_refresh_mhz(name))
                })
                .unwrap_or_default(),
            Source::PipeWire(_) => (vec![], false, false, None),
        };
        if let ActiveCapture::Wayland(w) = &mut *cap {
            w.set_output_refresh_mhz(output_refresh_mhz);
        }
        let mut refresh = RefreshGovernor::new(self.cfg.fps, &rates);
        debug!(%output, ?rates, vrr_supported, vrr_enabled, dynamic_refresh, "{}", crate::i18n::tr("desktop refresh capabilities", "桌面刷新率支持情况"));
        let partial_damage = damage_enabled && std::env::var_os("PICO_DESKTOP_PARTIAL_DAMAGE").is_none_or(|v| v != "0");
        let convert_cfg = ConvertConfig {
            output: &output,
            cfg: &self.cfg,
            pad: self.pad,
            transform: self.transform,
            limited,
            color_shader,
            input_override,
            damage_enabled,
            partial_damage,
            use_sync_file,
            scale_enabled,
            prefer_ada_dmabuf,
            timeline_active,
        };
        let mut pkt_slab =
            bytes::BytesMut::with_capacity(crate::desktop::capture::DESKTOP_AU_SLAB_BYTES);
        while !*self.stop.borrow() && self.stop.has_changed().is_ok() {
            if (adaptive_gpu || dynamic_refresh) && budget_checked.elapsed() >= Duration::from_millis(250) {
                budget_checked = Instant::now();
                budget_percent = if adaptive_gpu { monitor.as_ref().map_or(100, |m| m.budget_percent()) } else { 100 };
                let gpu_cap = crate::desktop::nvidia_budget::desktop_fps_cap(self.cfg.fps, budget_percent);
                let ceiling = pacing.fps.min(gpu_cap);
                let ch = self.channel.load(Ordering::Relaxed);
                let pressure = if !dynamic_refresh || ch == 0 {
                    Pressure::Unknown
                } else if self.sender.is_usb() {
                    Pressure::Healthy
                } else {
                    network_pressure(self.sender.video_network_feedback(&[ch]), budget_checked, 18_000)
                };
                let next = if dynamic_refresh {
                    refresh.update(ceiling, pressure == Pressure::Busy, pressure == Pressure::Healthy)
                } else { ceiling };
                shared_cap = next;
                if effective_fps != next {
                    effective_fps = next;
                    if let ActiveCapture::Wayland(w) = &mut *cap { w.set_fps(next); }
                    debug!(%output, fps = next, local_fps = pacing.fps, gpu_cap, ?pressure, budget_percent, "{}", crate::i18n::tr("NVIDIA desktop shared GPU budget", "NVIDIA 桌面共享 GPU 预算"));
                }
            }
            let mut frame = PwFrame::empty();
            // If the previously converted latest frame is waiting for the sender,
            // don't spend GPU bandwidth converting yet another frame. A pending
            // screencopy buffer stays owned by the capture object until consumed.
            let channel_before = self.channel.load(Ordering::Relaxed);
            let pending_before = converter.dirty && !in_flight && channel_before != 0
                && self.sender.desktop_feedback(channel_before, false)
                .is_some_and(|f| f.pending_frames > 0);
            // Warm one frame, then wait for the actual media channel. Avoid
            // hammering the compositor/GPU while negotiation is pending.
            if channel_before == 0 && converter.cached && !in_flight {
                last_channel = 0;
                need_idr = true;
                unbound_deferred += 1;
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let pacing_at = Instant::now();
            let pacing_delay = if (adaptive_gpu || dynamic_refresh) && converter.cached && matches!(&cap, ActiveCapture::PipeWire(_)) {
                pacing.capture_delay(pacing_at.saturating_duration_since(converter.last_conversion_start), shared_cap)
            } else { Duration::ZERO };
            let mut completed_done = None;
            let held_back = converter.dirty && (in_flight || pending_before);
            let next_target_slot = conversion_slot(zero_copy, in_flight, encoding_slot, converter.latest_slot);
            let is_pw = matches!(&cap, ActiveCapture::PipeWire(_));
            let pw_deferred = is_pw && cap.pool_buffers() >= 3;
            if is_pw && !pw_deferred {
                if let Some(vk) = secondary_vk.as_ref() {
                    vk.wait_convert()?;
                }
                cap.release_slot(1);
            }
            let pw_slot = if pw_deferred {
                next_target_slot
            } else {
                0
            };
            let wait_pw_slot = |slot: usize| -> Result<()> {
                if is_pw {
                    let vk = if slot == 1 { secondary_vk.as_ref() } else { primary.as_ref() };
                    if let Some(vk) = vk {
                        vk.wait_convert()?;
                    }
                }
                Ok(())
            };
            let (ready, inverted) = if converter.dirty && in_flight {
                capture_deferred += 1;
                completed_done = pipeline.as_ref().expect("pipeline active").poll_timeout(Duration::from_millis(5))?;
                if completed_done.is_none() {
                    continue;
                }
                (false, false)
            } else if converter.dirty && pending_before {
                capture_deferred += 1;
                // No free conversion slot is needed until this AU drains.
                self.sender.wait_desktop_drain(channel_before, Duration::from_millis(5));
                (false, false)
            } else if let Some(sample) = recovery.take(|ms| {
                if converter.pending_kick {
                    converter.pending_kick = false;
                    let other = if converter.latest_slot == 1 {
                        primary.as_ref()
                    } else {
                        secondary_vk.as_ref()
                    };
                    if let Some(other) = other
                        && let Err(e) = other.wait_convert()
                    {
                        return Err(e);
                    }
                }
                wait_pw_slot(pw_slot)?;
                cap.next_slot(&mut frame, ms, pw_slot)
            }) {
                // A timeout leaves the cached conversion and dirty bit intact.
                sample?
            } else if !pacing_delay.is_zero() {
                gpu_deferred += 1;
                let budget = pacing_delay.min(Duration::from_millis(5));
                if in_flight {
                    // Account for a completed job promptly without pulling the
                    // next PipeWire buffer ahead of its pacing deadline.
                    completed_done = pipeline.as_ref().expect("pipeline active").poll_timeout(budget)?;
                    if completed_done.is_none() { continue; }
                } else {
                    pacing_timer.get_or_insert_with(crate::desktop::frame_timer::FrameTimer::new)
                        .wait_until(pacing_at + budget);
                }
                (false, false)
            } else if let Some((initial, inverted)) = first.take() {
                frame = initial;
                (true, inverted)
            } else {
                // A cached surface can repair the stream immediately. Prefer
                // fresh damage if ready, but don't wait 10 ms for a static desktop.
                let urgent = converter.cached && !in_flight && !cadence.cooling(Instant::now())
                    && (need_idr || !self.force.is_empty() || channel_before != last_channel);
                let timeout = if urgent { 0 } else if in_flight { 1 } else { 10 };
                startup.poll_unless_held(|| {
                    if converter.pending_kick {
                        converter.pending_kick = false;
                        let other = if converter.latest_slot == 1 {
                            primary.as_ref()
                        } else {
                            secondary_vk.as_ref()
                        };
                        if let Some(other) = other {
                            other.wait_convert()?;
                        }
                    }
                    wait_pw_slot(pw_slot)?;
                    cap.next_slot(&mut frame, timeout, pw_slot)
                })?
            };
            if ready {
                let target_slot = next_target_slot;
                let vk = if target_slot == 1 {
                    secondary_vk.as_mut()
                } else {
                    primary.as_mut()
                };
                converter.process_frame(
                    &convert_cfg, &enc, cap, startup, frame, inverted,
                    target_slot, pw_slot, pw_deferred, vk, in_flight, cached_rgb_logged,
                )?;
                if converter.pending_kick && (in_flight || pipeline.is_none()) {
                    if let ActiveCapture::Wayland(w) = &mut *cap {
                        match w.next_copy_delay() {
                            Some(d) if d.is_zero() => {
                                let other = if target_slot == 1 {
                                    primary.as_ref()
                                } else {
                                    secondary_vk.as_ref()
                                };
                                if let Some(other) = other {
                                    other.wait_convert()?;
                                }
                                if pipeline.is_none() {
                                    w.kick_next_copy()?;
                                } else {
                                    w.kick_next_copy_nonblocking()?;
                                }
                                converter.pending_kick = false;
                            }
                            None => {
                                converter.pending_kick = false;
                            }
                            Some(_) => {}
                        }
                    } else {
                        converter.pending_kick = false;
                    }
                }
            }
            if !converter.cached && started.elapsed() > Duration::from_secs(5) { bail!("{}", crate::i18n::tr("native desktop capture startup timed out", "原生桌面采集启动超时")); }
            if in_flight {
                let done = match completed_done.take() {
                    Some(done) => Some(done),
                    None => pipeline.as_ref().expect("pipeline active").poll()?,
                };
                let Some(done) = done else { continue; };
                in_flight = false;
                encoded += 1;
                encode_us += u128::from(done.elapsed_us);
                snapshot_total_us += u128::from(done.snapshot_us);
                if let Some(us) = done.conversion_us {
                    // Throughput budget is the slower stage plus the serialized snapshot copy.
                    // This is an estimate, not end-to-end frame latency.
                    if adaptive_gpu { let _ = pacing.sample(us.max(done.elapsed_us).saturating_add(done.snapshot_us)); }
                }
                if done.keyframe { cadence.completed(Instant::now()); idrs += 1; }
                last_encode = Instant::now();
                if !done.accepted || self.channel.load(Ordering::Relaxed) != done.channel {
                    need_idr = true;
                }
                if done.accepted { sent += 1; bytes_sent += done.bytes; } else { rejected += 1; }
                if report_at.elapsed() >= Duration::from_secs(5) {
                    debug!(%output, channel = done.channel, slots = 2, zero_copy, sent, rejected,
                        converted = converter.converted, encoded, partial_frames = converter.partial_frames,
                        ada_frames = converter.ada_frames, overlap_frames = converter.overlap_frames,
                        local_fps = pacing.fps, preencode_skipped, capture_deferred,
                        convert_max_us = converter.convert_max_us as u64,
                        converted_fps = converter.converted as f64 / report_at.elapsed().as_secs_f64(),
                        accepted_fps = sent as f64 / report_at.elapsed().as_secs_f64(),
                        snapshot_avg_us = (snapshot_total_us / u128::from(encoded.max(1))) as u64,
                        capture_fps = effective_fps, budget_percent,
                        convert_avg_us = (converter.convert_us / u128::from(converter.converted.max(1))) as u64,
                        encode_avg_us = (encode_us / u128::from(encoded.max(1))) as u64,
                        "{}", crate::i18n::tr("native desktop overlapping pipeline statistics", "原生桌面并行流水线统计"));
                    report_at = Instant::now();
                    sent = 0; rejected = 0; encoded = 0; encode_us = 0; bytes_sent = 0;
                    snapshot_total_us = 0; preencode_skipped = 0; capture_deferred = 0;
                    idrs = 0; gpu_deferred = 0; unbound_deferred = 0;
                    converter.reset_stats();
                }
            }
            let channel = self.channel.load(Ordering::Relaxed);
            if channel != last_channel {
                last_channel = channel;
                need_idr = true;
                let previous_rate = abr.current;
                *abr = AdaptiveBitrate::desktop(self.cfg.bitrate_kbps);
                last_channel_feedback = 0;
                queue_skips = 0;
                // Initial channel binding already uses the requested rate. Avoid
                // a redundant NVENC reconfigure (and possible driver stall).
                if previous_rate != abr.current && unsafe { pico_nvenc_bitrate(enc.0, abr.current) } == 0 {
                    bail!("{}", crate::i18n::tr("NVENC bitrate reset failed", "NVENC 码率重置失败"));
                }
            }
            if self.force.try_recv().is_ok() { need_idr = true; }
            // Check the actual per-channel queue before NVENC creates a reference.
            // Keep the most recent converted image, and let the previous AU drain.
            let abr_tick = channel != 0 && last_abr.elapsed() >= Duration::from_millis(250);
            let feedback = if channel != 0 { self.sender.desktop_feedback(channel, abr_tick) } else { None };
            if let Some(f) = feedback {
                if f.needs_idr || f.dropped > last_channel_feedback {
                    need_idr = true;
                    last_drop_at = Some(Instant::now());
                }
                last_channel_feedback = f.dropped;
            }
            if abr_tick {
                last_abr = Instant::now();
                if let Some(feedback) = feedback {
                    let previous = abr.current;
                    let next = if abr_enabled {
                        abr.update(feedback, queue_skips, last_abr)
                    } else {
                        abr.update_fixed(self.cfg.bitrate_kbps, feedback)
                    };
                    if let Some(next) = next {
                        if unsafe { pico_nvenc_bitrate(enc.0, next) } != 0 {
                            debug!(%output, channel, kbps = next, audio_reserve_kbps = feedback.audio_reserve_kbps, rtt_us = feedback.link.rtt_us, queue_us = feedback.queue_age_us, unsent_bytes = feedback.link.unsent_bytes, "{}", crate::i18n::tr("native desktop Wi-Fi ABR", "原生桌面 Wi-Fi 动态码率调整"));
                        } else { abr.current = previous; }
                    }
                }
                queue_skips = 0;
            }
            if !converter.cached || channel == 0 { continue; }
            if feedback.is_some_and(|f| f.pending_frames > 0) {
                if ready && converter.dirty { preencode_skipped += 1; queue_skips = queue_skips.saturating_add(1); }
                continue;
            }
            // Backpressure cleared *during* the wait: we have not polled
            // capture this iteration. With no in-flight job or queued AU
            // the next pass checks for a newer surface before submitting.
            if held_back && startup.0.is_none()
                && recovery.arm(converter.last_conversion_start.elapsed(), effective_fps)
            {
                continue;
            }
            // Avoid encoding frames that cannot repair a broken reference chain.
            // A forced IDR can use cached NV12 even when the desktop is static.
            let now = Instant::now();
            if need_idr && cadence.cooling(now) {
                if startup.0.is_some() { std::thread::sleep(Duration::from_millis(1)); }
                continue;
            }
            let healthy_link = !measuring
                && last_drop_at.is_none_or(|t| now.saturating_duration_since(t) >= IdrCadence::HEALTHY_PERIOD)
                && (self.sender.is_usb()
                    || feedback.is_some_and(|f| {
                        f.pending_frames == 0 && f.link.rtt_us > 0 && f.link.rtt_us < 15_000
                    }));
            let periodic_idr = !gdr_suppresses_periodic_idr(gdr_active, healthy_link)
                && cadence.periodic_with_health(now, healthy_link);
            let force_idr = need_idr || periodic_idr;
            if !converter.dirty && !force_idr && last_encode.elapsed() < Duration::from_secs(1) {
                if let ActiveCapture::Wayland(w) = &*cap {
                    crate::desktop::native_screencopy::wait_for_idle(
                        w, &mut idle_runtime, &mut idle_stop, &mut self.force,
                        Duration::from_secs(1).saturating_sub(last_encode.elapsed()),
                        channel, &self.channel, &self.sender, &mut need_idr,
                    );
                }
                continue;
            }
            if let Some(p) = &pipeline {
                // On the external-memory path the latest completed conversion
                // is already registered; hand it directly to the reader.
                let (slot, snapshot_us) = if zero_copy { (converter.latest_slot, 0) } else {
                    let start = Instant::now();
                    if unsafe { pico_nvenc_copy_snapshot(enc.0) } == 0 { bail!("NVENC snapshot copy failed"); }
                    (1, start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64)
                };
                let (wait_val, signal_val) = if timeline_active {
                    let w = converter.pending_timeline_ready.take().unwrap_or(0);
                    (w, if w > 0 { w + 1 } else { 0 })
                } else {
                    (0, 0)
                };
                p.submit(EncodeJob {
                    channel,
                    idr: force_idr,
                    index: self.frame_index,
                    fps: effective_fps,
                    conversion_us: converter.pending_conversion_us.take(),
                    snapshot_us,
                    slot,
                    wait_val,
                    signal_val,
                })?;
                if signal_val > 0 {
                    let slot_vk = if slot == 1 { secondary_vk.as_ref() } else { primary.as_ref() };
                    if let Some(svk) = slot_vk {
                        svk.set_timeline_wait(signal_val);
                    }
                }
                if force_idr { need_idr = false; }
                encoding_slot = slot;
                self.frame_index = self.frame_index.wrapping_add(1);
                converter.dirty = false;
                in_flight = true;
                if converter.pending_kick {
                    converter.pending_kick = false;
                    if let ActiveCapture::Wayland(w) = &mut *cap
                        && w.next_copy_delay().is_some_and(|d| d.is_zero())
                    {
                        let other = if slot == 1 {
                            primary.as_ref()
                        } else {
                            secondary_vk.as_ref()
                        };
                        if let Some(other) = other {
                            other.wait_convert()?;
                        }
                        w.kick_next_copy()?;
                    }
                }
                continue;
            }
            let encode_start = Instant::now();
            let (pkt, keyframe) = encode_nvenc_slot_into(
                &mut pkt_slab,
                enc.0,
                0,
                force_idr,
                self.package,
                self.frame_index,
                self.cfg.codec,
            )?;
            let encode_elapsed = encode_start.elapsed().as_micros();
            if startup.0.is_some() { startup.release(cap); }
            if primary.is_none() && !cached_rgb_logged {
                info!(%output, gpu = %crate::desktop::nvidia_budget::nvml_uuid(uuid), "NVENC packed RGB active (SHM → CUDA upload, no Vulkan conversion)");
                cached_rgb_logged = true;
            }
            encode_us += encode_elapsed;
            // Sample only when the encoded surface contains a new conversion,
            // including cached frames delayed by transport. Static heartbeat/IDR
            // and wait time are not processing work. Both capture backends adapt.
            if let Some(convert_us) = converter.pending_conversion_us.take()
                && adaptive_gpu
                && let Some(fps) = pacing.sample(convert_us.saturating_add(encode_elapsed.min(u128::from(u64::MAX)) as u64))
            {
                effective_fps = fps.min(shared_cap);
                if let ActiveCapture::Wayland(w) = &mut *cap { w.set_fps(effective_fps); }
                debug!(%output, fps = effective_fps, local_fps = fps, budget_percent, max_fps = self.cfg.fps, "{}", crate::i18n::tr("adaptive desktop GPU pacing", "桌面 GPU 自适应帧率调整"));
            }
            encoded += 1;
            if keyframe { cadence.completed(Instant::now()); idrs += 1; }
            last_encode = Instant::now();
            self.frame_index = self.frame_index.wrapping_add(1);
            let packet_bytes = pkt.len() as u64;
            self.sender.record_desktop_encode_us(channel, encode_elapsed.min(u128::from(u64::MAX)) as u64);
            let accepted = self.sender.try_send_native_desktop_frame(channel, pkt, keyframe, effective_fps);
            need_idr = !accepted;
            converter.dirty = false;
            if accepted { sent += 1; bytes_sent += packet_bytes; } else { rejected += 1; }
            if report_at.elapsed() >= Duration::from_secs(5) {
                debug!(%output, channel, sent, skipped = converter.skipped, preencode_skipped, capture_deferred, idrs, rejected,
                    partial_frames = converter.partial_frames, ada_frames = converter.ada_frames,
                    ada_graph_frames = converter.ada_graph_frames, ada_scaled_frames = converter.ada_scaled_frames,
                    gpu_deferred, unbound_deferred, capture_fps = effective_fps, local_fps = pacing.fps, budget_percent,
                    converted_fps = converter.converted as f64 / report_at.elapsed().as_secs_f64(),
                    accepted_fps = sent as f64 / report_at.elapsed().as_secs_f64(),
                    kbps = abr.current, target_kbps = self.cfg.bitrate_kbps,
                    actual_kbps = (bytes_sent * 8) / report_at.elapsed().as_millis().max(1) as u64,
                    convert_max_us = converter.convert_max_us as u64,
                    convert_avg_us = (converter.convert_us / u128::from(converter.converted.max(1))) as u64,
                    encode_avg_us = (encode_us / u128::from(encoded.max(1))) as u64,
                    "{}", crate::i18n::tr("native desktop capture/encode statistics (5s interval)", "原生桌面采集与编码统计（5 秒周期）"));
                report_at = Instant::now();
                sent = 0; preencode_skipped = 0; encoded = 0; encode_us = 0;
                idrs = 0; rejected = 0; bytes_sent = 0; capture_deferred = 0;
                gpu_deferred = 0; unbound_deferred = 0;
                converter.reset_stats();
            }
        }
        if matches!(&cap, ActiveCapture::PipeWire(_)) {
            if let Some(vk) = primary.as_ref() { let _ = vk.wait_convert(); }
            if let Some(vk) = secondary_vk.as_ref() { let _ = vk.wait_convert(); }
            cap.release_slot(0);
            cap.release_slot(1);
        }
        Ok(())
    }
}
