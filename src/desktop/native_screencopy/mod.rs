//! Portal-free native capture via ext-image-copy-capture v1 or wlr-screencopy v3.
//! A single reusable buffer and at most one outstanding capture. The worker
//! waits for Ready before reading and waits for Vulkan before reusing it.

mod ext;
mod pacing;
mod state;
#[cfg(test)]
mod tests;

use crate::media::encoder::PerformanceTuning;
use anyhow::{Context, Result, bail};
use std::{
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, EventQueue, Proxy,
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use super::{
    desktop_adaptation::DamageRect,
    gbm::{self, GbmBo, GbmDevice},
    native_desktop::PwFrame,
};
use pacing::{
    DamageLead, advance_ring_slot, advance_slot, frame_interval, monotonic_ns,
    native_vblank_guard, poll_budget, presentation_instant, shm_same_mode, vblank_anchor,
    wait_for_damage, will_wait_for_damage,
};
pub(super) use pacing::wait_for_idle;
#[cfg(test)]
pub(super) use pacing::wait_idle;
pub(super) use state::OutputUnavailable;
#[cfg(native_qsv)]
pub(super) use state::QsvFrame;
use state::{Buffer, Dma, DmaSpec, Shm, ShmSpec, State, fourcc, valid_size};

pub(super) struct Capture {
    timer: super::frame_timer::FrameTimer,
    timing: [crate::media::timing::Samples; 2],
    output_name: String,
    conn: Connection, queue: EventQueue<State>, state: State,
    ext: Option<ext::Ext>, manager: Option<ZwlrScreencopyManagerV1>, output: wl_output::WlOutput,
    shm: wl_shm::WlShm, dmabuf: Option<ZwpLinuxDmabufV1>,
    buffers: [Option<Buffer>; 3], ring_len: usize, ring_requested: usize, slot: usize,
    next_submit: usize, held_slot: Option<usize>, prefer_tiled: bool,
    preferred_modifiers: Vec<u64>,
    device: Option<GbmDevice>,
    device_path: Option<std::path::PathBuf>,
    pinned_render_node: bool,
    encoder_node: Option<std::path::PathBuf>,
    prefetched: Option<ZwlrScreencopyFrameV1>,
    pending: Option<ZwlrScreencopyFrameV1>, copied: bool, previous: bool,
    damage: bool, request_slot: Instant, pending_since: Instant, interval: Duration,
    lead: Option<DamageLead>,
    fps: u32, output_refresh_mhz: Option<u32>, last_ready: Option<Instant>,
    last_present: Option<Instant>,
    linear_bgra: bool, linear_rgba: bool,
    partial_damage: bool,
    damage_copy: bool,
    followups: Option<u8>,
    last_allocation: Option<u64>,
}

impl Capture {
    pub(super) fn open(name: &str, fps: u32, linear_bgra: bool, linear_rgba: bool, tuning: PerformanceTuning) -> Result<Self> {
        let dma = linear_bgra || linear_rgba;
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let manager = globals.bind::<ZwlrScreencopyManagerV1, _, _>(&qh, 3..=3, ())
            .ok();
        let shm = globals.bind::<wl_shm::WlShm, _, _>(&qh, 1..=1, ())?;
        let dmabuf = if dma { globals.bind::<ZwpLinuxDmabufV1, _, _>(&qh, 2..=4, ()).ok() } else { None };
        // Explicit output names, never guess from size or select another display.
        for g in globals.contents().clone_list() {
            if g.interface == "wl_output" && g.version >= 4 {
                globals.registry().bind::<wl_output::WlOutput, _, _>(g.name, 4, &qh, ());
            }
        }
        let feedback = dmabuf.as_ref().filter(|d| d.version() >= 4)
            .map(|d| d.get_default_feedback(&qh, ()));
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        if let Some(feedback) = feedback { feedback.destroy(); }
        let output = state.outputs.get(name).cloned().context(OutputUnavailable)?;
        let ext = if !tuning.desktop_ext_capture || std::env::var_os("PICO_EXT_CAPTURE").is_some_and(|v| v == "0") {
            None
        } else { ext::Ext::bind(&globals, &qh, &output, &mut state) };
        anyhow::ensure!(ext.is_some() || manager.is_some(), "no usable ext-image-copy-capture v1 or wlr-screencopy v3");
        tracing::info!(output=name, protocol=if ext.is_some() { "ext-image-copy-capture-v1" } else { "wlr-screencopy-v3" }, "native output capture");
        let pinned_node = std::env::var("PICO_SCREENCOPY_RENDER_NODE").ok();
        let pinned_render_node = pinned_node.is_some();
        let (device, device_path) = if dmabuf.is_some() {
            let initial_path = pinned_node
                .clone()
                .map(std::path::PathBuf::from)
                .or_else(|| state.main_device.and_then(gbm::drm_path_from_dev_t))
                .unwrap_or_else(|| std::path::PathBuf::from("/dev/dri/renderD128"));
            let dev = pinned_node
                .map_or_else(|| GbmDevice::open_for_dev(state.main_device), |p| GbmDevice::open_path(&p))
                .ok();
            let path = dev.as_ref().map(|_| std::fs::canonicalize(&initial_path).unwrap_or(initial_path));
            (dev, path)
        } else { (None, None) };
        let interval = frame_interval(fps);
        Ok(Self { conn, queue, state, ext, manager, output, shm, dmabuf,
            timer: super::frame_timer::FrameTimer::new(),
            timing: Default::default(), output_name: name.to_owned(),
            buffers: [None, None, None], ring_len: 1, ring_requested: 1, slot: 0,
            next_submit: 0, held_slot: None, prefer_tiled: false,
            preferred_modifiers: Vec::new(), device, device_path, pinned_render_node,
            encoder_node: None,
            prefetched: None, pending: None, copied: false, previous: false,
            partial_damage: tuning.effective_partial_damage(),
            damage: tuning.effective_damage_tracking(),
            request_slot: Instant::now() - interval, pending_since: Instant::now(), interval,
            lead: std::env::var_os("PICO_DESKTOP_ADAPTIVE_LEAD")
                .is_none_or(|v| v != "0").then(DamageLead::default),
            fps: fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS), output_refresh_mhz: None,
            last_ready: None, last_present: None,
            linear_bgra, linear_rgba, damage_copy: false, followups: None, last_allocation: None })
    }
    #[cfg(native_qsv)]
    pub(super) fn open_qsv(name: &str, fps: u32, node: &str, continuous: bool, prefer_tiled: bool, tuning: PerformanceTuning) -> Result<Self> {
        let mut capture = Self::open(name, fps, true, false, tuning)?;
        let selected = std::fs::canonicalize(node)?;
        let same_gpu = capture
            .state
            .main_device
            .and_then(gbm::drm_path_from_dev_t)
            .and_then(|p| std::fs::canonicalize(p).ok())
            .is_some_and(|main| main == selected);
        if !same_gpu {
            // Hybrid dual-GPU (e.g. niri on NVIDIA renderD129, Intel renderD128 QSV/VPL/VAAPI):
            // force linear PRIME DMA-BUF allocation on the compositor's DRM device.
            tracing::debug!(node, same_gpu, "cross-GPU QSV/VPL screencopy; using linear PRIME DMA-BUF");
        }
        anyhow::ensure!(capture.device.is_some(), "missing GBM device for QSV/VPL DMA-BUF");
        capture.encoder_node = Some(selected);
        capture.ring_requested = 2;
        capture.prefer_tiled = same_gpu && prefer_tiled && std::env::var_os("PICO_QSV_TILED").is_none_or(|v| v != "0");
        if continuous { capture.damage = false; }
        else if capture.damage { capture.followups = Some(0); }
        capture.sync_ring_len();
        Ok(capture)
    }

    pub(super) fn main_device_path(&self) -> Option<std::path::PathBuf> {
        self.state.main_device.and_then(gbm::drm_path_from_dev_t)
    }

    fn set_preferred_modifiers(&mut self, mods: &[u64]) {
        self.preferred_modifiers.clear();
        for &m in mods {
            if m != gbm::DRM_FORMAT_MOD_LINEAR && m != gbm::DRM_FORMAT_MOD_INVALID && !self.preferred_modifiers.contains(&m) {
                self.preferred_modifiers.push(m);
            }
        }
        self.prefer_tiled = !self.preferred_modifiers.is_empty();
    }

    pub(super) fn set_preferred_modifiers_for_node(&mut self, mods: &[u64], node: &std::path::Path) {
        self.encoder_node = std::fs::canonicalize(node).ok();
        self.set_preferred_modifiers(mods);
    }

    pub(super) fn sync_ring_len(&mut self) {
        let want = if self.ring_requested >= 2
            && !self.damage
            && self.ext_concurrent_available()
            && self.state.ext.can_pipeline
        {
            3
        } else {
            self.ring_requested.min(2)
        };
        if want == self.ring_len {
            return;
        }
        if self.ext.as_ref().is_some_and(|e| !e.inflight.is_empty()) {
            return;
        }
        if want < self.ring_len {
            self.buffers[2] = None;
            if self.held_slot == Some(2) {
                self.held_slot = None;
            }
            self.slot %= want.max(1);
            self.next_submit %= want.max(1);
        }
        self.ring_len = want;
    }

    pub(super) fn set_damage(&mut self, enabled: bool) {
        self.damage = enabled;
        self.sync_ring_len();
    }

    pub(super) fn enable_ring(&mut self) {
        self.ring_requested = 2;
        self.sync_ring_len();
    }

    #[cfg(all(test, native_qsv))]
    pub(super) fn next_slot(&self) -> usize {
        self.slot
    }

    // The slot was fenced before copy(_with_damage) was issued. A format
    // prefetch alone must not start a new copy on the encode submission path.
    #[cfg(native_qsv)]
    pub(super) fn copy_in_progress(&self) -> bool {
        if let Some(ext) = &self.ext {
            ext.inflight.iter().any(|j| j.copied)
        } else {
            self.pending.is_some() && self.copied
        }
    }

    fn dispatch(&mut self, deadline: Instant) -> Result<()> {
        let dispatched = self.queue.dispatch_pending(&mut self.state)?;
        self.conn.flush()?;
        if dispatched > 0 { return Ok(()); }
        if let Some(guard) = self.queue.prepare_read() {
            let mut fd = libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // Dispatch and flush above also consume the caller's frame budget.
            let timeout = poll_budget(deadline.saturating_duration_since(Instant::now()));
            let rc = unsafe { libc::ppoll(&mut fd, 1, &timeout, std::ptr::null()) };
            if rc < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted { return Ok(()); }
                bail!("{}", crate::i18n::tr("Wayland poll failed", "Wayland 事件轮询失败"));
            }
            if fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 { bail!("{}", crate::i18n::tr("Wayland connection closed", "Wayland 连接已关闭")); }
            if rc > 0 && fd.revents & libc::POLLIN != 0 { guard.read()?; }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }
    fn make_shm(&self, spec: ShmSpec) -> Result<Shm> {
        fourcc(spec.format).context(crate::i18n::tr("unsupported Wayland SHM format", "不支持的 Wayland 共享内存格式"))?;
        let len = valid_size(spec.width, spec.height, spec.stride).context(crate::i18n::tr("invalid Wayland SHM dimensions", "Wayland 共享内存尺寸无效"))?;
        let raw = unsafe { libc::memfd_create(c"pico-desktop".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 { bail!("{}", crate::i18n::tr("memfd_create failed", "memfd_create 调用失败")); }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        if unsafe { libc::ftruncate(raw, len as libc::off_t) } != 0 { bail!("{}", crate::i18n::tr("ftruncate failed", "ftruncate 调用失败")); }
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED, raw, 0) };
        if ptr == libc::MAP_FAILED { bail!("{}", crate::i18n::tr("mmap failed", "mmap 调用失败")); }
        let qh = self.queue.handle();
        let pool = self.shm.create_pool(fd.as_fd(), len as i32, &qh, ());
        let buffer = pool.create_buffer(0, spec.width as i32, spec.height as i32,
            spec.stride as i32, spec.format, &qh, ());
        pool.destroy();
        Ok(Shm { ptr, len, spec, buffer })
    }
    fn import_dmabuf(&mut self, bo: GbmBo, spec: DmaSpec) -> Result<Dma> {
        let qh = self.queue.handle();
        let params = self.dmabuf.as_ref().context(crate::i18n::tr("linux-dmabuf unavailable", "linux-dmabuf 不可用"))?.create_params(&qh, ());
        params.add(bo.fd.as_fd(), 0, 0, bo.stride, (bo.modifier >> 32) as u32, bo.modifier as u32);
        self.state.created = None;
        self.state.create_failed = false;
        // Async creation is important: an unsupported import must not kill the Wayland connection.
        params.create(spec.width as i32, spec.height as i32, spec.fourcc, zwp_linux_buffer_params_v1::Flags::empty());
        let start = Instant::now();
        while self.state.created.is_none() && !self.state.create_failed && start.elapsed() < Duration::from_millis(500) {
            self.dispatch(Instant::now() + Duration::from_millis(10))?;
        }
        params.destroy();
        let buffer = self.state.created.take().context(crate::i18n::tr("compositor rejected GBM DMA-BUF", "合成器拒绝 GBM DMA-BUF"))?;
        // Numeric fds can be reused, and Wayland object IDs are scoped to a
        // single connection. Assign once per GBM allocation, never per frame.
        #[cfg(native_qsv)]
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Ok(Dma { buffer, bo, spec,
            #[cfg(native_qsv)]
            allocation: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        })
    }
    fn make_dma(&mut self, spec: DmaSpec) -> Result<Dma> {
        if spec.width == 0 || spec.height == 0 || spec.width > 8192 || spec.height > 8192 ||
            super::vulkan_nv12::drm_fourcc_to_vk(spec.fourcc).is_none() { bail!("{}", crate::i18n::tr("unsupported DMA-BUF dimensions/format", "不支持的 DMA-BUF 尺寸或格式")); }
        if self.prefer_tiled {
            let mut candidates: Vec<u64> = if !self.preferred_modifiers.is_empty() {
                if self.ext.is_some() { self.preferred_modifiers.clone() } else if let Some(comp_mods) = self.state.main_modifiers.get(&spec.fourcc) {
                    let inter: Vec<u64> = self
                        .preferred_modifiers
                        .iter()
                        .copied()
                        .filter(|m| comp_mods.contains(m))
                        .collect();
                    if !inter.is_empty() { inter } else { self.preferred_modifiers.clone() }
                } else {
                    self.preferred_modifiers.clone()
                }
            } else {
                vec![gbm::I915_FORMAT_MOD_4_TILED, gbm::I915_FORMAT_MOD_Y_TILED]
            };
            candidates.retain(|&m| self.advertised(spec.fourcc, m));
            let tiled = if candidates.is_empty() { Err(anyhow::anyhow!("no compatible tiled modifier")) } else {
                let dev = self.device.as_ref().context(crate::i18n::tr("no GBM device", "没有可用的 GBM 设备"))?;
                dev.alloc_with_modifiers(spec.width, spec.height, spec.fourcc, &candidates)
            };
            match tiled {
                Ok(bo) if bo.planes == 1 && bo.offset == 0
                    && bo.modifier != gbm::DRM_FORMAT_MOD_INVALID
                    && valid_size(spec.width, spec.height, bo.stride).is_some() =>
                {
                    match self.import_dmabuf(bo, spec) {
                        Ok(dma) => return Ok(dma),
                        Err(err) => {
                            tracing::debug!(%err, "tiled GBM DMA-BUF import rejected; falling back to linear");
                            self.prefer_tiled = false;
                        }
                    }
                }
                Ok(_) | Err(_) => {
                    self.prefer_tiled = false;
                }
            }
        }
        anyhow::ensure!(self.advertised(spec.fourcc, 0), "linear DMA-BUF not advertised");
        let bo = {
            let dev = self.device.as_ref().context(crate::i18n::tr("no GBM device", "没有可用的 GBM 设备"))?;
            dev.alloc_linear(spec.width, spec.height, spec.fourcc)?
        };
        if bo.modifier != 0 || bo.offset != 0 || bo.planes != 1 || valid_size(spec.width, spec.height, bo.stride).is_none() {
            bail!("{}", crate::i18n::tr("GBM buffer is not a single-plane linear RGB image", "GBM 缓冲区不是单平面线性 RGB 图像"));
        }
        self.import_dmabuf(bo, spec)
    }
    fn select_buffer_for(&mut self, slot: usize) -> Result<()> {
        if let Some(spec) = self.state.dma && self.device.is_some()
            && match spec.fourcc {
                gbm::DRM_FORMAT_XRGB8888 | gbm::DRM_FORMAT_ARGB8888 => self.linear_bgra,
                gbm::DRM_FORMAT_XBGR8888 | gbm::DRM_FORMAT_ABGR8888 => self.linear_rgba,
                _ => false,
            } {
            if matches!(&self.buffers[slot], Some(Buffer::Dma(b)) if b.spec == spec && self.advertised(spec.fourcc, b.bo.modifier)) { return Ok(()); }
            let same_mode = self.buffers.iter().any(|b| matches!(b, Some(Buffer::Dma(d)) if d.spec == spec));
            match self.make_dma(spec) {
                Ok(b) => {
                    if !same_mode {
                        for (idx, buf) in self.buffers.iter_mut().enumerate() {
                            if idx != slot { *buf = None; }
                        }
                        self.previous = false;
                    }
                    self.buffers[slot] = Some(Buffer::Dma(b));
                    return Ok(());
                }
                Err(e) if self.ext.is_some() && self.manager.is_some() => return Err(e),
                Err(e) => { tracing::warn!(err=%e, "{}", crate::i18n::tr("native screencopy DMA-BUF allocation failed; using SHM", "原生屏幕采集 DMA-BUF 分配失败；正在使用共享内存")); self.device = None; }
            }
        }
        let spec = self.state.shm.context(crate::i18n::tr("compositor did not offer SHM capture", "合成器未提供共享内存采集"))?;
        if !matches!(&self.buffers[slot], Some(Buffer::Shm(b)) if b.spec == spec) {
            let same_mode = shm_same_mode(&self.buffers, spec);
            let shm = self.make_shm(spec)?;
            if !same_mode {
                for (idx, buf) in self.buffers.iter_mut().enumerate() {
                    if idx != slot { *buf = None; }
                }
                self.previous = false;
            }
            self.buffers[slot] = Some(Buffer::Shm(shm));
        }
        Ok(())
    }
    fn select_buffer(&mut self) -> Result<()> {
        self.select_buffer_for(self.slot)
    }
    // Overlap only the format negotiation round trip with encode. No wl_buffer
    // is submitted until the next paced call. Events stay on this private queue
    // until the previous frame's state is reset.
    fn prefetch_formats(&mut self) -> Result<()> {
        if let Some(ext) = self.ext.as_mut() {
            let wait = self.damage && will_wait_for_damage(self.previous, self.followups);
            if !wait
                && !ext.can_speculative_pipeline(&self.state)
                && ext.inflight.is_empty()
                && ext.prefetch_session(&mut self.state, &self.queue.handle())
            {
                self.conn.flush()?;
            }
            return Ok(());
        }
        debug_assert!(self.pending.is_none() && self.prefetched.is_none());
        self.prefetched = Some(self.manager.as_ref().unwrap().capture_output(1, &self.output, &self.queue.handle(), ()));
        self.conn.flush()?;
        Ok(())
    }
    pub(super) fn inverted(&self) -> bool { self.state.inverted }
    pub(super) fn damage_rect(&self) -> Option<DamageRect> {
        if let Some(ext) = &self.ext {
            ext.last_damage_rect
        } else if self.partial_damage && self.damage_copy && !self.state.invalid_damage {
            self.state.damage_rect
        } else {
            None
        }
    }
    pub(super) fn set_fps(&mut self, fps: u32) {
        self.fps = fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS);
        self.interval = frame_interval(fps);
        self.last_present = None;
        if let Some(lead) = &mut self.lead { *lead = DamageLead::default(); }
    }
    pub(super) fn set_output_refresh_mhz(&mut self, mhz: Option<u32>) {
        self.output_refresh_mhz = mhz;
        self.last_present = None;
        if let Some(lead) = &mut self.lead { *lead = DamageLead::default(); }
    }
    // Format events are normally already in the socket after encoding the
    // previous QSV frame. A read guard performs a nonblocking read, so avoid
    // the extra poll(2) and the return through the transport feedback loop.
    fn read_prefetched(&mut self) -> Result<()> {
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => (),
                Err(wayland_client::backend::WaylandError::Io(e))
                    if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) => (),
                Err(e) => return Err(e.into()),
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }

    pub(super) fn idle_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        let idle = if let Some(ext) = &self.ext {
            ext.inflight.front().is_some_and(|j| {
                j.copied && j.damage_copy && j.pending_since.elapsed() >= Duration::from_millis(100)
            })
        } else {
            self.pending.is_some()
                && self.copied
                && self.damage_copy
                && self.pending_since.elapsed() >= Duration::from_millis(100)
        };
        idle.then(|| self.conn.as_fd())
    }

    fn next_due(&self) -> Instant {
        let upcoming_damage = self.damage && will_wait_for_damage(self.previous, self.followups);
        if upcoming_damage
            && let Some(guard) = native_vblank_guard(self.fps, self.output_refresh_mhz)
            && let Some(anchor) = vblank_anchor(self.last_present, self.last_ready, guard)
        {
            anchor + self.lead.as_ref().map_or(guard, |lead| lead.guard(guard))
        } else {
            self.request_slot + self.interval
        }
    }

    fn next_copy_delay_at(&self, now: Instant) -> Option<Duration> {
        if let Some(ext) = &self.ext {
            if self.ring_len < 2 {
                return None;
            }
            if ext.inflight.iter().any(|j| !j.copied) {
                return Some(Duration::ZERO);
            }
            if ext.inflight.len() >= self.ext_max_inflight() {
                return None;
            }
            let slot = self.next_ext_slot()?;
            if self.buffers[slot].is_none() {
                return None;
            }
            return Some(self.next_due().saturating_duration_since(now));
        }
        next_copy_delay_for(self.ring_len, self.pending.is_some(), self.copied, self.next_due(), now)
    }

    pub(super) fn next_copy_delay(&self) -> Option<Duration> {
        self.next_copy_delay_at(Instant::now())
    }

    /// Start (or resume an un-copied pending) ring slot screencopy while the
    /// caller is still reading the previously returned slot (`buffers[1 - self.slot]`).
    /// Never blocks waiting for the compositor when `max_wait` is zero.
    fn kick_next_copy_with_wait(&mut self, max_wait: Duration) -> Result<()> {
        if self.ext.is_some() {
            if self.ring_len < 2 {
                return Ok(());
            }
            let mut noop = |_| Ok(());
            if self.ext_has_uncopied() {
                self.read_prefetched()?;
                if !self.state.ext.done && !self.state.ext.stopped && !max_wait.is_zero() {
                    self.dispatch(Instant::now() + max_wait)?;
                }
                if self.check_ext_failures()? {
                    return Ok(());
                }
                let _ = self.submit_ext_uncopied(false, &mut noop)?;
            }
            while self
                .ext
                .as_ref()
                .is_some_and(|e| e.inflight.len() < self.ext_max_inflight())
                && Instant::now() >= self.next_due()
            {
                if self.ext_has_uncopied() {
                    break;
                }
                let Some(slot) = self.next_ext_slot() else {
                    break;
                };
                if !self.start_ext_job(slot, false, &mut noop)? {
                    break;
                }
                if self.ext_has_uncopied() {
                    if self.state.ext.done {
                        self.read_prefetched()?;
                    } else if !max_wait.is_zero() {
                        self.dispatch(Instant::now() + max_wait)?;
                    }
                    if self.check_ext_failures()? {
                        return Ok(());
                    }
                    if !self.submit_ext_uncopied(false, &mut noop)? {
                        break;
                    }
                }
            }
            return Ok(());
        }
        if self.ring_len < 2 || (self.pending.is_some() && self.copied) {
            return Ok(());
        }
        if self.pending.is_none() {
            if Instant::now() < self.next_due() {
                return Ok(());
            }
            self.state.shm = None;
            self.state.dma = None;
            self.state.enumerated = false;
            self.state.ready = false;
            self.state.failed = false;
            self.state.inverted = false;
            self.copied = false;
            self.damage_copy = false;
            self.state.damage_rect = None;
            self.state.invalid_damage = false;
            let qh = self.queue.handle();
            let prefetched = self.prefetched.is_some();
            self.pending = Some(self.prefetched.take().unwrap_or_else(|| {
                self.manager
                    .as_ref()
                    .unwrap()
                    .capture_output(1, &self.output, &qh, ())
            }));
            self.pending_since = Instant::now();
            self.request_slot = advance_slot(self.request_slot, self.interval, self.pending_since);
            if prefetched {
                self.read_prefetched()?;
            } else {
                self.dispatch(Instant::now() + max_wait)?;
            }
        } else {
            // Resume an un-copied pending request without sending another capture_output.
            self.read_prefetched()?;
        }
        if !self.state.enumerated && !self.state.failed && !max_wait.is_zero() {
            self.dispatch(Instant::now() + max_wait)?;
        }
        if self.state.failed {
            bail!("{}", crate::i18n::tr("compositor rejected screencopy frame", "合成器拒绝屏幕采集帧"));
        }
        if !self.copied && self.state.enumerated {
            let borrowed = &self.buffers[1 - self.slot];
            let compatible = if let Some(spec) = self.state.dma
                && self.device.is_some()
                && match spec.fourcc {
                    gbm::DRM_FORMAT_XRGB8888 | gbm::DRM_FORMAT_ARGB8888 => self.linear_bgra,
                    gbm::DRM_FORMAT_XBGR8888 | gbm::DRM_FORMAT_ABGR8888 => self.linear_rgba,
                    _ => false,
                }
            {
                matches!(borrowed, Some(Buffer::Dma(d)) if d.spec == spec)
            } else if let Some(spec) = self.state.shm {
                matches!(borrowed, Some(Buffer::Shm(s)) if s.spec == spec)
            } else {
                false
            };
            if !compatible {
                return Ok(());
            }
            self.select_buffer()?;
            let pending = self.pending.as_ref().unwrap();
            let buffer = self.buffers[self.slot].as_ref().unwrap().wl();
            self.damage_copy = self.damage && wait_for_damage(self.previous, &mut self.followups);
            if self.damage_copy { pending.copy_with_damage(buffer); }
            else { pending.copy(buffer); }
            self.copied = true;
            self.conn.flush()?;
        }
        Ok(())
    }

    /// Start or resume the next ring slot's screencopy, waiting up to 1 ms for
    /// compositor format enumeration.
    pub(super) fn kick_next_copy(&mut self) -> Result<()> {
        self.kick_next_copy_with_wait(Duration::from_millis(1))
    }

    /// Start or resume the next ring slot's screencopy without blocking in `ppoll`.
    pub(super) fn kick_next_copy_nonblocking(&mut self) -> Result<()> {
        self.kick_next_copy_with_wait(Duration::ZERO)
    }

    fn poll_ext_ready(
        &mut self,
        timeout: Duration,
        before_copy: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<Option<usize>> {
        let deadline = Instant::now() + timeout;
        // Drain already-queued events nonblockingly before deciding whether to
        // launch an overlapped capture or block in ppoll. Do not return a ready
        // front frame before checking whether another capture slot is due, so
        // synchronous callers keep the next capture overlapped with encode.
        let mut drained = false;
        if self.ext.as_ref().is_some_and(|e| !e.inflight.is_empty()) {
            self.read_prefetched()?;
            drained = true;
            if self.check_ext_failures()? {
                return Ok(None);
            }
        }
        // Start a frame if none is in flight (or an overlapped second session is due).
        let mut started_any = false;
        while self
            .ext
            .as_ref()
            .is_some_and(|e| e.inflight.len() < self.ext_max_inflight())
            && !self.ext_has_uncopied()
        {
            let Some(slot) = self.next_ext_slot() else {
                break;
            };
            let due = self.next_due();
            let now = Instant::now();
            let delay = due.saturating_duration_since(now);
            if !delay.is_zero() {
                if self.ext.as_ref().is_some_and(|e| !e.inflight.is_empty()) {
                    break;
                }
                if timeout.is_zero() {
                    return Ok(None);
                }
                self.timer.wait_until(due.min(deadline));
                if Instant::now() < due {
                    return Ok(None);
                }
            }
            if !self.start_ext_job(slot, true, before_copy)? {
                return Ok(None);
            }
            started_any = true;
            // If we just issued a non-pipelined request after a pacing sleep,
            // leave reading until the next poll without delaying encode or stop.
            if !delay.is_zero() && self.ext_has_uncopied() && !self.state.ext.done && Instant::now() >= deadline {
                return Ok(None);
            }
        }
        // Loop through intermediate session constraint events (e.g. 50+ dmabuf_format
        // events on fresh oneshot sessions) until Ready, failure, submission trigger,
        // next overlapped slot deadline, or caller deadline.
        let mut submitted_in_loop = false;
        loop {
            if self.check_ext_failures()? {
                return Ok(None);
            }
            if self.ext_has_uncopied() && self.state.ext.done {
                let _ = self.submit_ext_uncopied(true, before_copy)?;
                submitted_in_loop = true;
                if self.ext.is_none() {
                    return Ok(None);
                }
            }
            if self
                .ext
                .as_ref()
                .is_some_and(|e| e.inflight.len() < self.ext_max_inflight())
                && !self.ext_has_uncopied()
                && Instant::now() >= self.next_due()
                && let Some(slot) = self.next_ext_slot()
            {
                let _ = self.start_ext_job(slot, true, before_copy)?;
                submitted_in_loop = true;
                if self.ext.is_none() {
                    return Ok(None);
                }
            }
            if let Some(ready_slot) = self.finish_ext_front() {
                return Ok(Some(ready_slot));
            }
            if self.ext.as_ref().is_none_or(|e| e.inflight.is_empty()) {
                return Ok(None);
            }
            let now = Instant::now();
            if timeout.is_zero() || now >= deadline {
                // One nonblocking sweep catches events queued during submit above.
                if timeout.is_zero() && (!drained || started_any || submitted_in_loop) {
                    self.read_prefetched()?;
                    if self.check_ext_failures()? {
                        return Ok(None);
                    }
                    if let Some(ready_slot) = self.finish_ext_front() {
                        return Ok(Some(ready_slot));
                    }
                }
                break;
            }
            let wait_until = if self
                .ext
                .as_ref()
                .is_some_and(|e| e.inflight.len() < self.ext_max_inflight())
            {
                deadline.min(self.next_due())
            } else {
                deadline
            };
            self.dispatch(wait_until)?;
        }
        // Check timeout on the front-most frame.
        if let Some(front) = self.ext.as_ref().and_then(|e| e.inflight.front())
            && (!front.copied || !front.damage_copy)
            && front.pending_since.elapsed() > Duration::from_secs(3)
        {
            if self.fallback("timeout") {
                return Ok(None);
            }
            bail!("{}", crate::i18n::tr("screencopy frame timed out", "屏幕采集帧超时"));
        }
        Ok(None)
    }

    fn poll_ready(
        &mut self,
        timeout: Duration,
        mut before_copy: impl FnMut(usize) -> Result<()>,
    ) -> Result<Option<usize>> {
        if self.ext.is_some() {
            return self.poll_ext_ready(timeout, &mut before_copy);
        }
        let deadline = Instant::now() + timeout;
        let mut prefetched = false;
        if self.pending.is_none() {
            let due = self.next_due();
            let now = Instant::now();
            let delay = due.saturating_duration_since(now);
            if !delay.is_zero() {
                if timeout.is_zero() {
                    return Ok(None);
                }
                self.timer.wait_until(due.min(deadline));
                if Instant::now() < due {
                    return Ok(None);
                }
            }
            self.state.shm = None; self.state.dma = None; self.state.enumerated = false;
            self.state.ready = false; self.state.failed = false; self.state.inverted = false;
            self.copied = false;
            self.damage_copy = false;
            self.state.damage_rect = None;
            self.state.invalid_damage = false;
            let qh = self.queue.handle();
            prefetched = self.prefetched.is_some();
            self.pending = Some(self.prefetched.take().unwrap_or_else(|| {
                self.manager
                    .as_ref()
                    .unwrap()
                    .capture_output(1, &self.output, &qh, ())
            }));
            self.pending_since = Instant::now();
            self.request_slot = advance_slot(self.request_slot, self.interval, self.pending_since);
            // A pacing sleep already spent this poll's time budget. Flush
            // the request now without delaying encode completion or stop.
            if !delay.is_zero() && !prefetched && Instant::now() >= deadline {
                self.conn.flush()?;
                return Ok(None);
            }
        }
        if prefetched {
            self.read_prefetched()?;
        } else if self.copied || (!self.state.enumerated && !self.state.failed) {
            self.dispatch(deadline)?;
        }
        if self.state.failed {
            bail!("{}", crate::i18n::tr("compositor rejected screencopy frame", "合成器拒绝屏幕采集帧"));
        }
        if !self.copied && self.state.enumerated {
            // Defer the RGB read fence through pacing and format negotiation.
            // Fence before allocation replacement or compositor ownership.
            before_copy(self.slot)?;
            self.select_buffer()?;
            let pending = self.pending.as_ref().unwrap();
            let buffer = self.buffers[self.slot].as_ref().unwrap().wl();
            self.damage_copy = self.damage && wait_for_damage(self.previous, &mut self.followups);
            if self.damage_copy { pending.copy_with_damage(buffer); }
            else { pending.copy(buffer); }
            self.copied = true;
            self.conn.flush()?;
            if !self.state.ready && !timeout.is_zero() {
                self.dispatch(deadline)?;
                if self.state.failed {
                    bail!("{}", crate::i18n::tr("compositor rejected screencopy frame", "合成器拒绝屏幕采集帧"));
                }
            }
        }
        if !self.state.ready {
            // A damage-wait capture is allowed to remain pending on a static screen.
            if (!self.copied || !self.damage_copy) && self.pending_since.elapsed() > Duration::from_secs(3) {
                bail!("{}", crate::i18n::tr("screencopy frame timed out", "屏幕采集帧超时"));
            }
            return Ok(None);
        }
        let now = Instant::now();
        if self.damage_copy
            && let Some(lead) = &mut self.lead
            && let Some(last) = self.last_ready
            && let Some(base) = native_vblank_guard(self.fps, self.output_refresh_mhz)
        {
            lead.observe(base, self.pending_since.saturating_duration_since(last), now.duration_since(last));
        }
        self.last_ready = Some(now);
        if crate::media::timing::enabled() {
            // Damage waits include static desktop time, not just GPU work.
            let stage = if self.damage_copy { "capture_damage_wait" } else { "capture" };
            self.timing[usize::from(self.damage_copy)].record(stage, &self.output_name, 0, now.duration_since(self.pending_since).as_micros() as u64);
        }
        if self.damage_copy
            && now.saturating_duration_since(self.pending_since) < self.interval * 2
            && let Some(left) = self.followups.as_mut()
        {
            *left = 0;
        }
        if let Some(p) = self.pending.take() { p.destroy(); }
        self.previous = true;
        let ready_slot = self.slot;
        self.held_slot = Some(ready_slot);
        self.slot = advance_ring_slot(ready_slot, self.ring_len);
        Ok(Some(ready_slot))
    }

    // Borrow the actual GBM allocation until VPP has finished reading it.
    // The next mutable capture call cannot overwrite it while borrowed.
    #[cfg(native_qsv)]
    pub(super) fn next_qsv_fenced(
        &mut self,
        timeout: Duration,
        before_copy: impl FnMut(usize) -> Result<()>,
    ) -> Result<Option<QsvFrame<'_>>> {
        let Some(ready_slot) = self.poll_ready(timeout, before_copy)? else { return Ok(None); };
        anyhow::ensure!(!self.state.inverted, "inverted QSV source");
        self.prefetch_formats()?;
        let Some(Buffer::Dma(b)) = &self.buffers[ready_slot] else { bail!("QSV requires a DMA-BUF"); };
        // make_dma validated single-plane storage and zero offset.
        anyhow::ensure!(matches!(b.spec.fourcc, gbm::DRM_FORMAT_XRGB8888 | gbm::DRM_FORMAT_ARGB8888),
            "QSV requires an RGB DMA-BUF");
        self.last_allocation = Some(b.allocation);
        Ok(Some(QsvFrame {
            slot: ready_slot,
            allocation: b.allocation, fd: b.bo.fd.as_fd(), width: b.spec.width,
            height: b.spec.height, stride: b.bo.stride, fourcc: b.spec.fourcc,
            modifier: b.bo.modifier,
        }))
    }

    pub(super) fn next_with_timeout_fenced(
        &mut self,
        out: &mut PwFrame,
        timeout: i32,
        before_copy: impl FnMut(usize) -> Result<()>,
    ) -> Result<Option<usize>> {
        let Some(ready_slot) = self.poll_ready(Duration::from_millis(timeout.max(0) as u64), before_copy)? else {
            return Ok(None);
        };
        let buf = self.buffers[ready_slot].as_ref().context(crate::i18n::tr("ready without buffer", "采集帧已就绪但没有缓冲区"))?;
        self.last_allocation = match buf {
            Buffer::Shm(_) => None,
            Buffer::Dma(b) => Some(b.allocation),
        };
        *out = match buf {
            Buffer::Shm(b) => PwFrame { pixels: b.ptr.cast(), len: b.len, width: b.spec.width, height: b.spec.height,
                stride: b.spec.stride, fourcc: fourcc(b.spec.format).unwrap(), modifier: 0, offset: 0, fd: -1, damage: 1,
                num_planes: 0, plane_fds: [-1; 4], plane_strides: [0; 4], plane_offsets: [0; 4] },
            Buffer::Dma(b) => PwFrame { pixels: std::ptr::null(), len: 0, width: b.spec.width, height: b.spec.height,
                stride: b.bo.stride, fourcc: b.spec.fourcc, modifier: b.bo.modifier, offset: 0, fd: b.bo.fd.as_raw_fd(), damage: 1,
                num_planes: 1, plane_fds: [b.bo.fd.as_raw_fd(), -1, -1, -1], plane_strides: [b.bo.stride, 0, 0, 0], plane_offsets: [0; 4] },
        };
        self.prefetch_formats()?;
        Ok(Some(ready_slot))
    }

    pub(super) fn last_allocation(&self) -> Option<u64> {
        self.last_allocation
    }

    pub(super) fn next_with_timeout(&mut self, out: &mut PwFrame, timeout: i32) -> Result<bool> {
        Ok(self.next_with_timeout_fenced(out, timeout, |_| Ok(()))?.is_some())
    }
}
pub(super) fn next_copy_delay_for(
    ring_len: usize,
    pending: bool,
    copied: bool,
    due: Instant,
    now: Instant,
) -> Option<Duration> {
    if ring_len < 2 || (pending && copied) {
        return None;
    }
    if pending {
        return Some(Duration::ZERO);
    }
    Some(due.saturating_duration_since(now))
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(p) = self.pending.take() { p.destroy(); }
        if let Some(p) = self.prefetched.take() { p.destroy(); }
        self.ext.take();
        self.buffers[0].take();
        self.buffers[1].take();
        self.buffers[2].take();
        if let Some(manager) = self.manager.take() { manager.destroy(); }
        let _ = self.conn.flush();
    }
}

/// Run with PICO_PROBE_OUTPUT set and continuous motion on that output.
/// Measure compositor delivery only; no encoder, transport or frame files.
#[cfg(test)]
#[test]
#[ignore = "requires an active Wayland output"]
fn live_screencopy_cadence() -> Result<()> {
    let output = std::env::var("PICO_PROBE_OUTPUT")?;
    let fps = std::env::var("PICO_PROBE_FPS").map_or(Ok(60), |v| v.parse::<u32>())?;
    let mut capture = Capture::open(&output, fps, true, true, PerformanceTuning::default())?;
    if let Ok(mhz) = std::env::var("PICO_PROBE_REFRESH_MHZ") {
        capture.set_output_refresh_mhz(Some(mhz.parse::<u32>()?));
    }
    if std::env::var_os("PICO_PROBE_RING").is_some_and(|v| v == "1") {
        capture.enable_ring();
    }
    let mut frame = PwFrame::empty();
    let start = Instant::now();
    let mut times = Vec::new();
    while start.elapsed() < Duration::from_secs(10) {
        if capture.next_with_timeout(&mut frame, 10)? && start.elapsed() >= Duration::from_secs(1) {
            times.push(Instant::now());
        }
    }
    anyhow::ensure!(times.len() >= 2, "no sustained updates on {output}");
    let mut gaps: Vec<_> = times.windows(2).map(|w| (w[1] - w[0]).as_micros()).collect();
    gaps.sort_unstable();
    eprintln!("{output} {}x{} ext={} dma={} damage={} fps={:.2} p95_us={} gaps_over_25ms={}/{}",
        frame.width, frame.height, capture.ext.is_some(), frame.fd >= 0, capture.damage,
        times.len() as f64 / (start.elapsed().as_secs_f64() - 1.0),
        gaps[gaps.len()*95/100], gaps.iter().filter(|&&us| us > 25_000).count(), gaps.len());
    Ok(())
}
