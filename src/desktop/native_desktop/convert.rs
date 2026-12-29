//! DMA-BUF, SHM, Ada PTX, and packed RGB frame conversion into registered NV12 slots.
use std::os::fd::BorrowedFd;
use std::time::Instant;
use anyhow::{Result, bail};
use tracing::{debug, info};
use crate::desktop::desktop_adaptation::{DamageTracker, SurfaceDamage};
use crate::desktop::gbm::{DRM_FORMAT_ABGR8888, DRM_FORMAT_XBGR8888};
use crate::desktop::vulkan_nv12::{VulkanNv12Stream, drm_fourcc_to_vk};
use crate::media::encoder::VideoEncoderConfig;
use super::ffi::{
    DmabufPlaneKey, DmabufSlotCache, Encoder, PwFrame, pico_nvenc_ada_convert_band,
    pico_nvenc_ada_convert_dmabuf_band, pico_nvenc_ada_sync_slot, pico_nvenc_upload_rgb,
};
use super::policy::{ActiveCapture, StartupSample, rgb_input, wait_convert_and_pump};

pub(super) struct ConvertConfig<'a> {
    pub(super) output: &'a str,
    pub(super) cfg: &'a VideoEncoderConfig,
    pub(super) pad: u32,
    pub(super) transform: u32,
    pub(super) limited: bool,
    pub(super) color_shader: bool,
    pub(super) input_override: Option<u32>,
    pub(super) damage_enabled: bool,
    pub(super) partial_damage: bool,
    pub(super) use_sync_file: bool,
    pub(super) scale_enabled: bool,
    pub(super) prefer_ada_dmabuf: bool,
    pub(super) timeline_active: bool,
}

pub(super) struct FrameConverter {
    input_color: Option<u32>,
    format: Option<(u32, u32, u32, u32, u64, bool)>,
    damage: DamageTracker,
    imported: [DmabufSlotCache<8>; 2],
    surfaces: SurfaceDamage,
    ada_ptx: bool,
    ada_logged: bool,
    ada_slot_used: [bool; 2],
    slot_cached: [bool; 2],
    pub(super) pending_timeline_ready: Option<u64>,
    pub(super) pending_kick: bool,
    pub(super) pending_conversion_us: Option<u64>,
    pub(super) last_conversion_start: Instant,
    pub(super) latest_slot: usize,
    pub(super) cached: bool,
    pub(super) dirty: bool,
    pub(super) skipped: u64,
    pub(super) converted: u64,
    pub(super) convert_us: u128,
    pub(super) convert_max_us: u128,
    pub(super) partial_frames: u64,
    pub(super) ada_frames: u64,
    pub(super) ada_graph_frames: u64,
    pub(super) ada_scaled_frames: u64,
    pub(super) overlap_frames: u64,
}

fn poll_dmabuf_cpu(fd: i32) -> Result<()> {
    // Implicit DMA-BUF CPU poll (also required before Ada CPU mmap reads).
    let mut pollfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    if unsafe { libc::poll(&mut pollfd, 1, 20) } != 1 ||
        pollfd.revents & libc::POLLIN == 0 ||
        pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        bail!("{}", crate::i18n::tr("DMA-BUF acquire fence not ready", "DMA-BUF 获取同步栅栏未就绪"));
    }
    Ok(())
}

fn finish_vulkan_submit(
    vk: &VulkanNv12Stream,
    cap: &mut ActiveCapture,
    async_timeline: bool,
    pending_timeline_ready: &mut Option<u64>,
    pending_kick: &mut bool,
) -> Result<()> {
    if async_timeline {
        *pending_timeline_ready = Some(vk.last_timeline_value());
        // Defer waiting on the sibling Vulkan slot and kicking the next Wayland
        // screencopy until after `p.submit(EncodeJob)` so NVENC starts immediately.
        *pending_kick = matches!(&*cap, ActiveCapture::Wayland(_));
    } else {
        *pending_timeline_ready = None;
        *pending_kick = false;
        wait_convert_and_pump(vk, cap)?;
    }
    Ok(())
}

impl FrameConverter {
    pub(super) fn new(last_conversion_start: Instant, ada_ptx: bool) -> Self {
        Self {
            input_color: None,
            format: None,
            damage: DamageTracker::default(),
            imported: [DmabufSlotCache::<8>::new(), DmabufSlotCache::<8>::new()],
            surfaces: SurfaceDamage::default(),
            ada_ptx,
            ada_logged: false,
            ada_slot_used: [false; 2],
            slot_cached: [false; 2],
            pending_timeline_ready: None,
            pending_kick: false,
            pending_conversion_us: None,
            last_conversion_start,
            latest_slot: 0,
            cached: false,
            dirty: false,
            skipped: 0,
            converted: 0,
            convert_us: 0,
            convert_max_us: 0,
            partial_frames: 0,
            ada_frames: 0,
            ada_graph_frames: 0,
            ada_scaled_frames: 0,
            overlap_frames: 0,
        }
    }

    pub(super) fn reset_stats(&mut self) {
        self.converted = 0;
        self.convert_us = 0;
        self.convert_max_us = 0;
        self.partial_frames = 0;
        self.ada_frames = 0;
        self.ada_graph_frames = 0;
        self.ada_scaled_frames = 0;
        self.overlap_frames = 0;
        self.skipped = 0;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn process_frame(
        &mut self,
        config: &ConvertConfig<'_>,
        enc: &Encoder,
        cap: &mut ActiveCapture,
        startup: &mut StartupSample,
        frame: PwFrame,
        inverted: bool,
        target_slot: usize,
        pw_slot: usize,
        pw_deferred: bool,
        vk: Option<&mut VulkanNv12Stream>,
        in_flight: bool,
        cached_rgb_logged: bool,
    ) -> Result<()> {
        let output = config.output;
        let detected = cap.color();
        if vk.is_none() && rgb_input(&frame, config.cfg, config.pad, config.transform, inverted, detected, config.limited).is_none() {
            bail!("incompatible RGB surface change");
        }
        let color = config.input_override.unwrap_or(detected & 3);
        let input_limited = detected & 4 != 0;
        let color_flags = (color << 2) | (u32::from(input_limited) << 4);
        if color > 2 || (color_flags != 0 && !config.color_shader) {
            bail!("HDR capture requires supported BT.2020 primaries and the compiled color shader");
        }
        let color_changed = self.input_color != Some(color_flags);

        if color_changed {
            self.input_color = Some(color_flags);
            debug!(%output, limited = config.limited, input_limited, input_color = color, detected_color = detected,
                "{}", crate::i18n::tr("Desktop color pipeline (0=SDR, 1=PQ, 2=HLG)", "桌面色彩管线（0=SDR，1=PQ，2=HLG）"));
        }
        let shape = (frame.width, frame.height, frame.stride, frame.fourcc, frame.modifier, frame.fd >= 0);
        if self.format.is_some_and(|f| f != shape) { bail!("{}", crate::i18n::tr("native capture format changed", "原生采集格式已变更")); }
        if self.format.is_none() {
            info!(%output, path = if frame.fd >= 0 { "DMA-BUF" } else { "SHM" }, modifier = frame.modifier,
                width = frame.width, height = frame.height, input_stride = frame.stride,
                active_width = config.cfg.width, coded_width = config.cfg.width + config.pad, coded_height = config.cfg.height,
                nv12_pitch = vk.as_ref().map_or(0, |v| v.y_stride), transform = config.transform, y_invert = inverted,
                "{}", crate::i18n::tr("native desktop input negotiated", "原生桌面采集格式协商完成"));
        }
        self.format = Some(shape);
        let changed = self.damage.changed(frame.damage);
        let mut hold_pw_slot = false;
        if !self.cached || !config.damage_enabled || changed || color_changed {
            let convert_start = Instant::now();
            self.last_conversion_start = convert_start;
            if let Some(vk) = vk {
                vk.color_flags = (if config.limited { 2 } else { 0 }) | color_flags;
                let (fmt, swap) = drm_fourcc_to_vk(frame.fourcc).ok_or_else(|| anyhow::anyhow!("{}", crate::i18n::tr("unsupported RGB format", "不支持的 RGB 格式")))?;
                if frame.fd >= 0 {
                    hold_pw_slot = self.convert_dmabuf(
                        config, enc, cap, &frame, inverted, target_slot, pw_deferred, vk,
                        fmt, swap, color_flags, color_changed, convert_start,
                    )?;
                } else {
                    self.convert_shm(
                        config, enc, cap, &frame, inverted, target_slot, vk,
                        fmt, swap, color_flags, color_changed, convert_start,
                    )?;
                }
            } else {
                // NVENC consumes packed RGB; there is still one host-to-device upload.
                startup.upload(frame, inverted, !cached_rgb_logged && config.cfg.nvenc_vulkan_fallback,
                    |f| unsafe { pico_nvenc_upload_rgb(enc.0, f.pixels, f.len) != 0 })?;
            }
            let elapsed = convert_start.elapsed().as_micros();
            self.pending_conversion_us = Some(elapsed.min(u128::from(u64::MAX)) as u64);
            self.convert_us += elapsed;
            self.convert_max_us = self.convert_max_us.max(elapsed);
            self.converted += 1;
            if in_flight { self.overlap_frames += 1; }
            self.slot_cached[target_slot] = true;
            self.latest_slot = target_slot;
            self.cached = true;
            self.dirty = true;
        } else {
            self.skipped += 1;
        }
        // Only the first packed encode needs a rollback sample.
        // On PipeWire 2-slot async DMA-BUF timeline handoff, keep `pw_slot`
        // held until the next capture reuses it (or teardown).
        if startup.0.is_none() && !hold_pw_slot {
            startup.release_slot(cap, pw_slot);
        }
        Ok(())
    }

    fn sync_ada_before_vulkan(&mut self, enc: &Encoder, target_slot: usize) -> Result<()> {
        if self.ada_slot_used[target_slot] {
            if unsafe { pico_nvenc_ada_sync_slot(enc.0, target_slot as u32) } != 1 {
                bail!("Ada PTX slot sync failed before Vulkan conversion");
            }
            self.ada_slot_used[target_slot] = false;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_ada_band(
        &mut self,
        config: &ConvertConfig<'_>,
        cap: &ActiveCapture,
        frame: &PwFrame,
        vk_dst_w: u32,
        vk_dst_h: u32,
        exact: bool,
        inverted: bool,
        target_slot: usize,
        color_changed: bool,
        now: Instant,
    ) -> (u32, u32) {
        if config.partial_damage
            && config.transform == 0
            && !inverted
            && exact
            && frame.stride % 16 == 0
        {
            let rect = if color_changed { None } else { cap.damage_rect() };
            self.surfaces
                .plan_rows(target_slot, rect, vk_dst_w, vk_dst_h, now)
                .unwrap_or((0, 0))
        } else {
            self.surfaces = SurfaceDamage::default();
            (0, 0)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_ada_dmabuf(
        &mut self,
        config: &ConvertConfig<'_>,
        enc: &Encoder,
        cap: &ActiveCapture,
        vk: &VulkanNv12Stream,
        f: &PwFrame,
        exact: bool,
        rgb: bool,
        inverted: bool,
        target_slot: usize,
        color_changed: bool,
        convert_start: Instant,
    ) -> Result<bool> {
        let output = config.output;
        vk.wait_convert()?;
        let (dirty_y0, dirty_y1) = self.plan_ada_band(
            config, cap, f, vk.dst_w, vk.dst_h, exact, inverted, target_slot, color_changed, convert_start,
        );
        let (dfd, dstride, doff) = if f.num_planes >= 1 {
            (f.plane_fds[0], f.plane_strides[0], f.plane_offsets[0])
        } else {
            (f.fd, f.stride, f.offset)
        };
        let dlen = (doff as usize)
            .saturating_add((dstride as usize).saturating_mul(f.height as usize));
        let rc = unsafe {
            pico_nvenc_ada_convert_dmabuf_band(
                enc.0,
                dfd,
                dlen,
                doff,
                vk.dst_w,
                f.width,
                f.height,
                dstride,
                config.transform,
                u32::from(rgb) | (u32::from(config.limited) << 1),
                u32::from(inverted),
                target_slot as u32,
                dirty_y0,
                dirty_y1,
            )
        };
        if rc < 0 {
            bail!("Ada PTX linear DMA-BUF conversion failed rc={rc}");
        }
        if rc == 0 {
            self.surfaces = SurfaceDamage::default();
            return Ok(false);
        }
        self.ada_slot_used[target_slot] = true;
        self.ada_frames += 1;
        if rc == 2 { self.ada_graph_frames += 1; }
        if rc == 3 { self.ada_scaled_frames += 1; }
        if rc == 4 { self.partial_frames += 1; }
        if !self.ada_logged {
            self.ada_logged = true;
            info!(%output, graph = rc == 2, scaled = rc == 3, partial = rc == 4, transform = config.transform, "Ada SM 8.9 PTX linear DMA-BUF converter active");
        }
        self.pending_timeline_ready = None;
        self.pending_kick = matches!(cap, ActiveCapture::Wayland(_));
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_dmabuf(
        &mut self,
        config: &ConvertConfig<'_>,
        enc: &Encoder,
        cap: &mut ActiveCapture,
        frame: &PwFrame,
        inverted: bool,
        target_slot: usize,
        pw_deferred: bool,
        vk: &mut VulkanNv12Stream,
        fmt: u32,
        swap: bool,
        color_flags: u32,
        color_changed: bool,
        convert_start: Instant,
    ) -> Result<bool> {
        let output = config.output;
        let plane_count = if (1..=4).contains(&frame.num_planes) {
            frame.num_planes as usize
        } else {
            1
        };
        let rgb = matches!(frame.fourcc, DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888);
        let exact = if config.transform & 1 != 0 {
            frame.width == vk.dst_h && frame.height == vk.dst_w
        } else {
            frame.width == vk.dst_w && frame.height == vk.dst_h
        };
        let ada_dmabuf_eligible = plane_count == 1 && frame.modifier == 0
            && self.ada_ptx && self.slot_cached[target_slot] && color_flags == 0
            && config.transform <= 7 && !swap && (exact || config.scale_enabled)
            && vk.dst_w % 4 == 0 && frame.stride % 4 == 0;
        let prefer_ada_dmabuf = ada_dmabuf_eligible && config.prefer_ada_dmabuf;
        let converted_dmabuf_ada = if prefer_ada_dmabuf {
            poll_dmabuf_cpu(frame.fd)?;
            self.try_ada_dmabuf(
                config, enc, cap, vk, frame, exact, rgb, inverted, target_slot, color_changed, convert_start,
            )?
        } else {
            false
        };
        if !converted_dmabuf_ada {
            let key = match cap.last_allocation() {
                Some(alloc) => DmabufPlaneKey::from_allocation(alloc),
                None => DmabufPlaneKey::from_frame(frame)?,
            };
            let slot_res = {
                let imported = &mut self.imported[target_slot];
                if let Some(slot) = imported.get(key) {
                    Ok(slot)
                } else {
                    if imported.len() >= 8 {
                        bail!("{}", crate::i18n::tr("PipeWire DMA-BUF pool changed", "PipeWire DMA-BUF 缓冲池已变更"));
                    }
                    let (n, fds, strides, offsets) = DmabufPlaneKey::plane_layout(frame);
                    let mut raw_planes = [(unsafe { BorrowedFd::borrow_raw(frame.fd) }, 0u32, 0u32); 4];
                    for p in 0..n {
                        raw_planes[p] = (unsafe { BorrowedFd::borrow_raw(fds[p]) }, strides[p], offsets[p]);
                    }
                    vk.add_dmabuf_slot_planes(&raw_planes[..n], frame.width, frame.height, frame.modifier, fmt)
                        .inspect(|&slot| imported.insert(key, slot))
                }
            };
            let slot = match slot_res {
                Ok(s) => Some(s),
                Err(e) if ada_dmabuf_eligible => {
                    poll_dmabuf_cpu(frame.fd)?;
                    if self.try_ada_dmabuf(
                        config, enc, cap, vk, frame, exact, rgb, inverted, target_slot, color_changed, convert_start,
                    )? {
                        debug!(%output, err = %e, "Vulkan DMA-BUF import failed; used Ada PTX linear DMA-BUF fallback");
                        None
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            };
            if let Some(slot) = slot {
                self.sync_ada_before_vulkan(enc, target_slot)?;
                // Import the acquire sync_file only when submitting to Vulkan so
                // Ada CPU mmap paths never leave acquire_sem_armed dangling.
                let gpu_synced = config.use_sync_file && vk.import_dmabuf_sync_fd(frame.fd);
                if !gpu_synced {
                    poll_dmabuf_cpu(frame.fd)?;
                }
                // Only upright 1:1 DMA-BUFs use buffer damage directly.
                let groups = if config.partial_damage && config.transform == 0 && !inverted
                    && frame.width == vk.dst_w && frame.height == vk.dst_h {
                    let rect = if color_changed { None } else { cap.damage_rect() };
                    self.surfaces.plan(target_slot, rect, vk.dst_w, vk.dst_h, vk.padded_w, convert_start)
                } else {
                    self.surfaces = SurfaceDamage::default();
                    None
                };
                if groups.is_some() { self.partial_frames += 1; }
                vk.submit_dmabuf(slot, config.transform, inverted, swap, groups)?;
                // Defer CPU wait on Wayland ring or 3+-buffer PipeWire pools.
                let async_timeline = config.timeline_active
                    && (matches!(&cap, ActiveCapture::Wayland(_)) || pw_deferred);
                finish_vulkan_submit(
                    vk,
                    cap,
                    async_timeline,
                    &mut self.pending_timeline_ready,
                    &mut self.pending_kick,
                )?;
                return Ok(async_timeline && pw_deferred);
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_shm(
        &mut self,
        config: &ConvertConfig<'_>,
        enc: &Encoder,
        cap: &mut ActiveCapture,
        frame: &PwFrame,
        inverted: bool,
        target_slot: usize,
        vk: &mut VulkanNv12Stream,
        fmt: u32,
        swap: bool,
        color_flags: u32,
        color_changed: bool,
        convert_start: Instant,
    ) -> Result<()> {
        let output = config.output;
        if frame.pixels.is_null() { bail!("{}", crate::i18n::tr("null PipeWire buffer", "PipeWire 缓冲区为空")); }
        let pixels = unsafe { std::slice::from_raw_parts(frame.pixels, frame.len) };
        // DMA-BUF stays on its zero-copy Vulkan import path. Use
        // CUDA handles exact transforms and opt-in bilinear
        // scaling. Preserve portrait geometry and black bars.
        let rgb = matches!(frame.fourcc, DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888);
        let exact = if config.transform & 1 != 0 {
            frame.width == vk.dst_h && frame.height == vk.dst_w
        } else {
            frame.width == vk.dst_w && frame.height == vk.dst_h
        };
        let eligible = self.ada_ptx && self.slot_cached[target_slot] && color_flags == 0 && config.transform <= 7 && !swap && (exact || config.scale_enabled)
            && vk.dst_w % 4 == 0 && frame.stride % 4 == 0;
        let converted_by_ada = if eligible {
            vk.wait_convert()?;
            let (dirty_y0, dirty_y1) = self.plan_ada_band(
                config, cap, frame, vk.dst_w, vk.dst_h, exact, inverted, target_slot, color_changed, convert_start,
            );
            let rc = unsafe { pico_nvenc_ada_convert_band(enc.0, pixels.as_ptr(), pixels.len(),
                vk.dst_w, frame.width, frame.height, frame.stride, config.transform,
                u32::from(rgb) | (u32::from(config.limited) << 1), u32::from(inverted),
                target_slot as u32, dirty_y0, dirty_y1) };
            if rc < 0 { bail!("Ada PTX conversion failed; restart on a fallback capture path"); }
            if rc == 0 {
                self.ada_ptx = false;
                self.surfaces = SurfaceDamage::default();
                debug!(%output, "{}", crate::i18n::tr("Ada PTX unavailable; retaining Vulkan conversion", "Ada PTX 不可用，继续使用 Vulkan 转换"));
                false
            } else {
                self.ada_slot_used[target_slot] = true;
                self.ada_frames += 1;
                if rc == 2 { self.ada_graph_frames += 1; }
                if rc == 3 { self.ada_scaled_frames += 1; }
                if rc == 4 { self.partial_frames += 1; }
                if !self.ada_logged {
                    self.ada_logged = true;
                    info!(%output, graph = rc == 2, scaled = rc == 3, partial = rc == 4, transform = config.transform, "{}", crate::i18n::tr("Ada SM 8.9 PTX NV12 converter active (GPU self-test passed)", "已启用 Ada SM 8.9 PTX NV12 转换器（GPU 自检通过）"));
                }
                true
            }
        } else { false };
        if !converted_by_ada {
            self.sync_ada_before_vulkan(enc, target_slot)?;
            vk.submit_shm(pixels, frame.width, frame.height, frame.stride, fmt, config.transform, inverted, swap)?;
            finish_vulkan_submit(
                vk,
                cap,
                config.timeline_active,
                &mut self.pending_timeline_ready,
                &mut self.pending_kick,
            )?;
        } else {
            self.pending_timeline_ready = None;
            self.pending_kick = matches!(&*cap, ActiveCapture::Wayland(_));
        }
        Ok(())
    }
}
