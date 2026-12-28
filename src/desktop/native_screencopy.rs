//! Portal-free native capture via the compositor's advertised wlr-screencopy v3.
//! A single reusable buffer and at most one outstanding capture. The worker
//! waits for Ready before reading and waits for Vulkan before reusing it.
use std::sync::atomic::{AtomicU8, Ordering};
use tokio::sync::{mpsc, watch};
use crate::transport::tcp::PeerSender;
use anyhow::{Context, Result, bail};
use std::{collections::HashMap, ffi::c_void, os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd}, time::{Duration, Instant}};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool}};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1}};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    zwlr_screencopy_frame_v1::{self as frame, ZwlrScreencopyFrameV1}};
use super::{gbm::{self, GbmBo, GbmDevice}, native_desktop::PwFrame, desktop_adaptation::DamageRect};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShmSpec { format: wl_shm::Format, width: u32, height: u32, stride: u32 }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DmaSpec { fourcc: u32, width: u32, height: u32 }
#[derive(Debug, thiserror::Error)]
#[error("named Wayland output missing or inactive")]
pub(super) struct OutputUnavailable;

#[derive(Default)]
struct State {
    outputs: HashMap<String, wl_output::WlOutput>,
    shm: Option<ShmSpec>, dma: Option<DmaSpec>,
    enumerated: bool, ready: bool, failed: bool, inverted: bool,
    created: Option<wl_buffer::WlBuffer>, create_failed: bool,
    main_device: Option<u64>,
    format_table: Vec<(u32, u64)>,
    tranche_device: Option<u64>,
    tranche_formats: Vec<(u32, u64)>,
    main_modifiers: HashMap<u32, Vec<u64>>,
    damage_rect: Option<DamageRect>,
    invalid_damage: bool,
}
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event,
        _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(s: &mut Self, output: &wl_output::WlOutput, event: wl_output::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = event { s.outputs.insert(name, output.clone()); }
    }
}
impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(s: &mut Self, _: &ZwlrScreencopyFrameV1, e: frame::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            frame::Event::Buffer { format: WEnum::Value(format), width, height, stride } =>
                s.shm = Some(ShmSpec { format, width, height, stride }),
            frame::Event::LinuxDmabuf { format, width, height } =>
                s.dma = Some(DmaSpec { fourcc: format, width, height }),
            frame::Event::BufferDone => s.enumerated = true,
            frame::Event::Flags { flags: WEnum::Value(flags) } => s.inverted = flags.contains(frame::Flags::YInvert),
            frame::Event::Damage { x, y, width, height } => {
                match DamageRect::from_xywh(x, y, width, height) {
                    Some(r) => s.damage_rect = Some(s.damage_rect.map_or(r, |old| old.union(r))),
                    None => s.invalid_damage = true,
                }
            }
            frame::Event::Ready { .. } => s.ready = true,
            frame::Event::Failed => s.failed = true,
            _ => {}
        }
    }
}
impl Dispatch<ZwpLinuxBufferParamsV1, ()> for State {
    fn event(s: &mut Self, _: &ZwpLinuxBufferParamsV1, e: zwp_linux_buffer_params_v1::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => s.created = Some(buffer),
            zwp_linux_buffer_params_v1::Event::Failed => s.create_failed = true,
            _ => {}
        }
    }
    wayland_client::event_created_child!(State, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (wl_buffer::WlBuffer, ())
    ]);
}
impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(s: &mut Self, _: &ZwpLinuxDmabufFeedbackV1, e: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } => {
                if let Ok(bytes) = <[u8; std::mem::size_of::<libc::dev_t>()]>::try_from(device.as_slice()) {
                    s.main_device = Some(libc::dev_t::from_ne_bytes(bytes) as u64);
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::FormatTable { fd, size } => {
                s.format_table.clear();
                let len = size as usize;
                if len >= 16 && len <= 4 * 1024 * 1024 && len % 16 == 0 {
                    let ptr = unsafe {
                        libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, fd.as_raw_fd(), 0)
                    };
                    if ptr != libc::MAP_FAILED {
                        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
                        for chunk in bytes.chunks_exact(16) {
                            let fourcc = u32::from_ne_bytes(chunk[0..4].try_into().unwrap());
                            let modifier = u64::from_ne_bytes(chunk[8..16].try_into().unwrap());
                            s.format_table.push((fourcc, modifier));
                        }
                        unsafe { libc::munmap(ptr, len) };
                    }
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheTargetDevice { device } => {
                s.tranche_device = <[u8; std::mem::size_of::<libc::dev_t>()]>::try_from(device.as_slice())
                    .ok()
                    .map(|b| libc::dev_t::from_ne_bytes(b) as u64);
                s.tranche_formats.clear();
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats { indices } => {
                for chunk in indices.chunks_exact(2) {
                    let idx = u16::from_ne_bytes([chunk[0], chunk[1]]) as usize;
                    if let Some(&entry) = s.format_table.get(idx) {
                        s.tranche_formats.push(entry);
                    }
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheDone => {
                if s.tranche_device == s.main_device || s.tranche_device.is_none() {
                    for (fourcc, modifier) in s.tranche_formats.drain(..) {
                        let list = s.main_modifiers.entry(fourcc).or_default();
                        if !list.contains(&modifier) && list.len() < 64 {
                            list.push(modifier);
                        }
                    }
                } else {
                    s.tranche_formats.clear();
                }
            }
            _ => {}
        }
    }
}
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore ZwpLinuxDmabufV1);
delegate_noop!(State: ignore ZwlrScreencopyManagerV1);

struct Shm {
    ptr: *mut c_void, len: usize, spec: ShmSpec, buffer: wl_buffer::WlBuffer,
}
impl Drop for Shm {
    fn drop(&mut self) {
        self.buffer.destroy();
        unsafe { libc::munmap(self.ptr, self.len); }
    }
}
#[cfg(native_qsv)]
pub(super) struct QsvFrame<'a> {
    pub slot: usize,
    pub allocation: u64,
    pub fd: std::os::fd::BorrowedFd<'a>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub fourcc: u32,
    pub modifier: u64,
}

struct Dma {
    buffer: wl_buffer::WlBuffer, bo: GbmBo, spec: DmaSpec,
    #[cfg(native_qsv)]
    allocation: u64,
}
impl Drop for Dma { fn drop(&mut self) { self.buffer.destroy(); } }
enum Buffer { Shm(Shm), Dma(Dma) }
impl Buffer {
    fn wl(&self) -> &wl_buffer::WlBuffer {
        match self { Self::Shm(b) => &b.buffer, Self::Dma(b) => &b.buffer }
    }
}
fn fourcc(format: wl_shm::Format) -> Option<u32> {
    match format {
        wl_shm::Format::Xrgb8888 => Some(gbm::DRM_FORMAT_XRGB8888),
        wl_shm::Format::Argb8888 => Some(gbm::DRM_FORMAT_ARGB8888),
        wl_shm::Format::Xbgr8888 => Some(gbm::DRM_FORMAT_XBGR8888),
        wl_shm::Format::Abgr8888 => Some(gbm::DRM_FORMAT_ABGR8888),
        _ => None,
    }
}
fn valid_size(w: u32, h: u32, stride: u32) -> Option<usize> {
    if w == 0 || h == 0 || w > 8192 || h > 8192 || stride < w * 4 || stride % 4 != 0 { return None; }
    let len = u64::from(stride) * u64::from(h);
    (len <= 512 * 1024 * 1024).then_some(len as usize)
}
pub(super) struct Capture {
    timer: super::frame_timer::FrameTimer,
    timing: [crate::media::timing::Samples; 2],
    output_name: String,
    conn: Connection, queue: EventQueue<State>, state: State,
    manager: ZwlrScreencopyManagerV1, output: wl_output::WlOutput,
    shm: wl_shm::WlShm, dmabuf: Option<ZwpLinuxDmabufV1>,
    buffers: [Option<Buffer>; 2], ring_len: usize, slot: usize, prefer_tiled: bool,
    preferred_modifiers: Vec<u64>,
    device: Option<GbmDevice>,
    prefetched: Option<ZwlrScreencopyFrameV1>,
    pending: Option<ZwlrScreencopyFrameV1>, copied: bool, previous: bool,
    damage: bool, request_slot: Instant, pending_since: Instant, interval: Duration,
    lead: Option<DamageLead>,
    fps: u32, output_refresh_mhz: Option<u32>, last_ready: Option<Instant>,
    linear_bgra: bool, linear_rgba: bool,
    damage_copy: bool,
    followups: Option<u8>,
}
// Preserve sub-millisecond budgets and true nonblocking recovery probes.
fn poll_budget(remaining: Duration) -> libc::timespec {
    libc::timespec {
        tv_sec: remaining.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
        tv_nsec: remaining.subsec_nanos().into(),
    }
}

// Register only during a sustained damage wait. A permanent epoll subscription
// would wake the Tokio reactor for every frame on an otherwise synchronous path.
// The bool indicates an IDR request consumed here rather than by try_recv().
pub(super) async fn wait_idle(
    fd: std::os::fd::BorrowedFd<'_>,
    stop: &mut watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    remaining: Duration,
    transport_changed: impl Fn() -> bool,
) -> std::io::Result<bool> {
    // SAFETY: BorrowedFd keeps the same Wayland socket open for this
    // registration, which cannot escape the future or outlive the borrow.
    let socket = unsafe {
        tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)?
    };
    let deadline = tokio::time::Instant::now() + remaining;
    loop {
        let next = deadline.min(tokio::time::Instant::now() + Duration::from_millis(100));
        tokio::select! {
            biased;
            _ = stop.changed() => return Ok(false),
            Some(()) = keyframe.recv() => return Ok(true),
            ready = socket.readable() => {
                // Leave the events for the Wayland queue; never read the fd here.
                drop(ready?);
                return Ok(false);
            }
            // Keep the registration until damage, heartbeat or a control change.
            _ = tokio::time::sleep_until(next) => {
                if next == deadline || transport_changed() { return Ok(false); }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn wait_for_idle(
    cap: &Capture,
    idle_runtime: &mut Option<tokio::runtime::Handle>,
    idle_stop: &mut watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    remaining: Duration,
    ch: u8,
    channel: &AtomicU8,
    sender: &PeerSender,
    need_idr: &mut bool,
) {
    if let Some(rt) = idle_runtime.as_ref()
        && let Some(fd) = cap.idle_fd()
    {
        match rt.block_on(wait_idle(fd, idle_stop, keyframe, remaining, || {
            channel.load(Ordering::Acquire) != ch
                || sender
                    .desktop_feedback(ch, false)
                    .is_some_and(|f| f.needs_idr)
        })) {
            Ok(force) => *need_idr |= force,
            Err(err) => {
                tracing::debug!(
                    %err,
                    "Wayland idle notification unavailable; keeping bounded polls"
                );
                *idle_runtime = None;
            }
        }
    }
}

fn frame_interval(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS)))
}
fn will_wait_for_damage(previous: bool, followups: Option<u8>) -> bool {
    previous && followups.is_none_or(|left| left == 0)
}
fn native_vblank_guard(target_fps: u32, output_refresh_mhz: Option<u32>) -> Option<Duration> {
    let mhz = output_refresh_mhz?;
    if mhz == 0 || u64::from(target_fps) * 1000 + 500 < u64::from(mhz) {
        return None;
    }
    let native_ns = 1_000_000_000_000u64 / u64::from(mhz);
    Some(Duration::from_nanos(native_ns * 3 / 4))
}
// Only advance damage requests. A late response can reflect a static screen,
// so require repeated misses after timely requests, and decay slowly.
#[derive(Default)]
struct DamageLead {
    steps: u32,
    late: u8,
    stable: u8,
}

impl DamageLead {
    fn guard(&self, base: Duration) -> Duration {
        // 3/4 to 5/8 of a native period, in 1/32-period steps.
        base - base * self.steps / 24
    }

    fn observe(&mut self, base: Duration, request_age: Duration, gap: Duration) {
        let period = base * 4 / 3;
        if gap > period * 9 / 4 {
            *self = Self::default();
        } else if request_age >= period || gap < period * 3 / 4 {
            // Downstream stall or early wake: not compositor pressure.
            self.late = 0;
            self.stable = 0;
        } else if gap > period * 9 / 8 {
            self.stable = 0;
            self.late += 1;
            if self.late == 2 {
                self.steps = (self.steps + 1).min(4);
                self.late = 0;
            }
        } else {
            self.late = 0;
            self.stable += 1;
            if self.stable == 32 {
                self.steps = self.steps.saturating_sub(1);
                self.stable = 0;
            }
        }
    }
}

// Keep the scheduled phase through small wake-up delays. Rebase after a
// missed slot or idle damage wait instead of issuing catch-up requests.
fn advance_slot(previous: Instant, interval: Duration, now: Instant) -> Instant {
    let due = previous + interval;
    let late = now.saturating_duration_since(due);
    if late >= interval { now } else { due + late.saturating_sub(interval / 2) }
}

// With QSV, take two more fresh samples after startup or a damage wakeup.
// This pushes an isolated edit through a buffered decoder without keeping
// idle displays running at full rate. Only advance when issuing a copy.
fn wait_for_damage(previous: bool, followups: &mut Option<u8>) -> bool {
    let Some(left) = followups else { return previous };
    if !previous || *left == 0 {
        *left = 2;
        return previous;
    }
    *left -= 1;
    false
}

impl Capture {
    pub(super) fn open(name: &str, fps: u32, linear_bgra: bool, linear_rgba: bool) -> Result<Self> {
        let dma = linear_bgra || linear_rgba;
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let manager = globals.bind::<ZwlrScreencopyManagerV1, _, _>(&qh, 3..=3, ())
            .context(crate::i18n::tr("wlr-screencopy v3 unavailable", "wlr-screencopy v3 不可用"))?;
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
        let device = if dmabuf.is_some() {
            std::env::var("PICO_SCREENCOPY_RENDER_NODE").ok()
                .map_or_else(|| GbmDevice::open_for_dev(state.main_device), |p| GbmDevice::open_path(&p)).ok()
        } else { None };
        let interval = frame_interval(fps);
        Ok(Self { conn, queue, state, manager, output, shm, dmabuf,
            timer: super::frame_timer::FrameTimer::new(),
            timing: Default::default(), output_name: name.to_owned(),
            buffers: [None, None], ring_len: 1, slot: 0, prefer_tiled: false,
            preferred_modifiers: Vec::new(), device,
            prefetched: None, pending: None, copied: false, previous: false,
            damage: std::env::var_os("PICO_DESKTOP_DAMAGE").is_none_or(|v| v != "0"),
            request_slot: Instant::now() - interval, pending_since: Instant::now(), interval,
            lead: std::env::var_os("PICO_DESKTOP_ADAPTIVE_LEAD")
                .is_none_or(|v| v != "0").then(DamageLead::default),
            fps: fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS), output_refresh_mhz: None, last_ready: None,
            linear_bgra, linear_rgba, damage_copy: false, followups: None })
    }
    #[cfg(native_qsv)]
    pub(super) fn open_qsv(name: &str, fps: u32, node: &str, continuous: bool, prefer_tiled: bool) -> Result<Self> {
        let mut capture = Self::open(name, fps, true, false)?;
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
        capture.ring_len = 2;
        capture.prefer_tiled = same_gpu && prefer_tiled && std::env::var_os("PICO_QSV_TILED").is_none_or(|v| v != "0");
        if continuous { capture.damage = false; }
        else if capture.damage { capture.followups = Some(0); }
        Ok(capture)
    }

    pub(super) fn main_device_path(&self) -> Option<std::path::PathBuf> {
        self.state.main_device.and_then(gbm::drm_path_from_dev_t)
    }

    pub(super) fn set_preferred_modifiers(&mut self, mods: &[u64]) {
        self.preferred_modifiers.clear();
        for &m in mods {
            if m != gbm::DRM_FORMAT_MOD_LINEAR && m != gbm::DRM_FORMAT_MOD_INVALID && !self.preferred_modifiers.contains(&m) {
                self.preferred_modifiers.push(m);
            }
        }
        self.prefer_tiled = !self.preferred_modifiers.is_empty();
    }

    pub(super) fn set_damage(&mut self, enabled: bool) {
        self.damage = enabled;
    }

    pub(super) fn enable_ring(&mut self) {
        self.ring_len = 2;
    }

    #[cfg(all(test, native_qsv))]
    pub(super) fn next_slot(&self) -> usize {
        self.slot
    }

    // The slot was fenced before copy(_with_damage) was issued. A format
    // prefetch alone must not start a new copy on the encode submission path.
    #[cfg(native_qsv)]
    pub(super) fn copy_in_progress(&self) -> bool {
        self.pending.is_some() && self.copied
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
            let candidates: Vec<u64> = if !self.preferred_modifiers.is_empty() {
                if let Some(comp_mods) = self.state.main_modifiers.get(&spec.fourcc) {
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
            let tiled = {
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
        let bo = {
            let dev = self.device.as_ref().context(crate::i18n::tr("no GBM device", "没有可用的 GBM 设备"))?;
            dev.alloc_linear(spec.width, spec.height, spec.fourcc)?
        };
        if bo.modifier != 0 || bo.offset != 0 || bo.planes != 1 || valid_size(spec.width, spec.height, bo.stride).is_none() {
            bail!("{}", crate::i18n::tr("GBM buffer is not a single-plane linear RGB image", "GBM 缓冲区不是单平面线性 RGB 图像"));
        }
        self.import_dmabuf(bo, spec)
    }
    fn select_buffer(&mut self) -> Result<()> {
        let slot = self.slot;
        if let Some(spec) = self.state.dma && self.device.is_some()
            && match spec.fourcc {
                gbm::DRM_FORMAT_XRGB8888 | gbm::DRM_FORMAT_ARGB8888 => self.linear_bgra,
                gbm::DRM_FORMAT_XBGR8888 | gbm::DRM_FORMAT_ABGR8888 => self.linear_rgba,
                _ => false,
            } {
            if matches!(&self.buffers[slot], Some(Buffer::Dma(b)) if b.spec == spec) { return Ok(()); }
            let same_mode = self.buffers.iter().any(|b| matches!(b, Some(Buffer::Dma(d)) if d.spec == spec));
            match self.make_dma(spec) {
                Ok(b) => {
                    if !same_mode {
                        self.buffers[1 - slot] = None;
                        self.previous = false;
                    }
                    self.buffers[slot] = Some(Buffer::Dma(b));
                    return Ok(());
                }
                Err(e) => { tracing::warn!(err=%e, "{}", crate::i18n::tr("native screencopy DMA-BUF allocation failed; using SHM", "原生屏幕采集 DMA-BUF 分配失败；正在使用共享内存")); self.device = None; }
            }
        }
        let spec = self.state.shm.context(crate::i18n::tr("compositor did not offer SHM capture", "合成器未提供共享内存采集"))?;
        if !matches!(&self.buffers[slot], Some(Buffer::Shm(b)) if b.spec == spec) {
            let same_mode = shm_same_mode(&self.buffers, spec);
            let shm = self.make_shm(spec)?;
            if !same_mode {
                self.buffers[1 - slot] = None;
                self.previous = false;
            }
            self.buffers[slot] = Some(Buffer::Shm(shm));
        }
        Ok(())
    }
    // Overlap only the format negotiation round trip with encode. No wl_buffer
    // is submitted until the next paced call. Events stay on this private queue
    // until the previous frame's state is reset.
    fn prefetch_formats(&mut self) -> Result<()> {
        debug_assert!(self.pending.is_none() && self.prefetched.is_none());
        self.prefetched = Some(self.manager.capture_output(1, &self.output, &self.queue.handle(), ()));
        self.conn.flush()?;
        Ok(())
    }
    pub(super) fn inverted(&self) -> bool { self.state.inverted }
    pub(super) fn damage_rect(&self) -> Option<DamageRect> {
        if self.damage_copy && !self.state.invalid_damage { self.state.damage_rect } else { None }
    }
    pub(super) fn set_fps(&mut self, fps: u32) {
        self.fps = fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS);
        self.interval = frame_interval(fps);
        if let Some(lead) = &mut self.lead { *lead = DamageLead::default(); }
    }
    pub(super) fn set_output_refresh_mhz(&mut self, mhz: Option<u32>) {
        self.output_refresh_mhz = mhz;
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
        (self.pending.is_some() && self.copied && self.damage_copy
            && self.pending_since.elapsed() >= Duration::from_millis(100))
            .then(|| self.conn.as_fd())
    }

    fn next_due(&self) -> Instant {
        let upcoming_damage = self.damage && will_wait_for_damage(self.previous, self.followups);
        if upcoming_damage
            && let Some(guard) = native_vblank_guard(self.fps, self.output_refresh_mhz)
            && let Some(ready_at) = self.last_ready
        {
            ready_at + self.lead.as_ref().map_or(guard, |lead| lead.guard(guard))
        } else {
            self.request_slot + self.interval
        }
    }

    pub(super) fn next_copy_delay(&self) -> Option<Duration> {
        (self.ring_len >= 2 && self.pending.is_none())
            .then(|| self.next_due().saturating_duration_since(Instant::now()))
    }

    /// Start the next ring slot's screencopy while the caller is still
    /// reading the previously returned slot (`buffers[1 - self.slot]`).
    /// If the compositor advertises a changed format/size while the other
    /// slot is borrowed, defer reallocation until `poll_ready`.
    pub(super) fn kick_next_copy(&mut self) -> Result<()> {
        if self.ring_len < 2 || self.pending.is_some() || Instant::now() < self.next_due() {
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
        let prefetched = self.prefetched.is_some();
        self.pending = self.prefetched.take().or_else(|| {
            Some(self.manager.capture_output(1, &self.output, &self.queue.handle(), ()))
        });
        self.pending_since = Instant::now();
        self.request_slot = advance_slot(self.request_slot, self.interval, self.pending_since);
        if prefetched {
            self.read_prefetched()?;
        } else {
            self.dispatch(Instant::now() + Duration::from_millis(1))?;
        }
        if !self.state.enumerated && !self.state.failed {
            self.dispatch(Instant::now() + Duration::from_millis(1))?;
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
            if self.damage_copy {
                pending.copy_with_damage(buffer);
            } else {
                pending.copy(buffer);
            }
            self.copied = true;
            self.conn.flush()?;
        }
        Ok(())
    }

    fn poll_ready(&mut self, timeout: Duration, before_copy: impl FnOnce(usize) -> Result<()>) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        let mut prefetched = false;
        if self.pending.is_none() {
            let due = self.next_due();
            let now = Instant::now();
            let delay = due.saturating_duration_since(now);
            if !delay.is_zero() {
                if timeout.is_zero() {
                    return Ok(false);
                }
                self.timer.wait_until(due.min(deadline));
                if Instant::now() < due {
                    return Ok(false);
                }
            }
            self.state.shm = None; self.state.dma = None; self.state.enumerated = false;
            self.state.ready = false; self.state.failed = false; self.state.inverted = false;
            self.copied = false;
            self.damage_copy = false;
            self.state.damage_rect = None;
            self.state.invalid_damage = false;
            prefetched = self.prefetched.is_some();
            self.pending = self.prefetched.take().or_else(||
                Some(self.manager.capture_output(1, &self.output, &self.queue.handle(), ())));
            self.pending_since = Instant::now();
            self.request_slot = advance_slot(self.request_slot, self.interval, self.pending_since);
            // A pacing sleep already spent this poll's time budget. Flush
            // the request now without delaying encode completion or stop.
            if !delay.is_zero() && !prefetched && Instant::now() >= deadline {
                self.conn.flush()?;
                return Ok(false);
            }
        }
        if prefetched {
            self.read_prefetched()?;
        } else {
            self.dispatch(deadline)?;
        }
        if self.state.failed { bail!("{}", crate::i18n::tr("compositor rejected screencopy frame", "合成器拒绝屏幕采集帧")); }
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
                if self.state.failed { bail!("{}", crate::i18n::tr("compositor rejected screencopy frame", "合成器拒绝屏幕采集帧")); }
            }
        }
        if !self.state.ready {
            // A damage-wait capture is allowed to remain pending on a static screen.
            if (!self.copied || !self.damage_copy) && self.pending_since.elapsed() > Duration::from_secs(3) {
                bail!("{}", crate::i18n::tr("screencopy frame timed out", "屏幕采集帧超时"));
            }
            return Ok(false);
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
        Ok(true)
    }

    // Borrow the actual GBM allocation until VPP has finished reading it.
    // The next mutable capture call cannot overwrite it while borrowed.
    #[cfg(native_qsv)]
    pub(super) fn next_qsv(&mut self, timeout: i32) -> Result<Option<QsvFrame<'_>>> {
        self.next_qsv_for(Duration::from_millis(timeout.max(0) as u64))
    }

    #[cfg(native_qsv)]
    pub(super) fn next_qsv_for(&mut self, timeout: Duration) -> Result<Option<QsvFrame<'_>>> {
        self.next_qsv_fenced(timeout, |_| Ok(()))
    }

    #[cfg(native_qsv)]
    pub(super) fn next_qsv_fenced(
        &mut self,
        timeout: Duration,
        before_copy: impl FnOnce(usize) -> Result<()>,
    ) -> Result<Option<QsvFrame<'_>>> {
        if !self.poll_ready(timeout, before_copy)? { return Ok(None); }
        anyhow::ensure!(!self.state.inverted, "inverted QSV source");
        let ready_slot = self.slot;
        self.slot = (self.slot + 1) % self.ring_len;
        self.prefetch_formats()?;
        let Some(Buffer::Dma(b)) = &self.buffers[ready_slot] else { bail!("QSV requires a DMA-BUF"); };
        // make_dma validated single-plane storage and zero offset.
        anyhow::ensure!(matches!(b.spec.fourcc, gbm::DRM_FORMAT_XRGB8888 | gbm::DRM_FORMAT_ARGB8888),
            "QSV requires an RGB DMA-BUF");
        Ok(Some(QsvFrame {
            slot: ready_slot,
            allocation: b.allocation, fd: b.bo.fd.as_fd(), width: b.spec.width,
            height: b.spec.height, stride: b.bo.stride, fourcc: b.spec.fourcc,
            modifier: b.bo.modifier,
        }))
    }

    pub(super) fn next_with_timeout(&mut self, out: &mut PwFrame, timeout:i32) -> Result<bool> {
        if !self.poll_ready(Duration::from_millis(timeout.max(0) as u64), |_| Ok(()))? { return Ok(false); }
        let ready_slot = self.slot;
        self.slot = advance_ring_slot(self.slot, self.ring_len);
        *out = match self.buffers[ready_slot].as_ref().context(crate::i18n::tr("ready without buffer", "采集帧已就绪但没有缓冲区"))? {
            Buffer::Shm(b) => PwFrame { pixels: b.ptr.cast(), len: b.len, width: b.spec.width, height: b.spec.height,
                stride: b.spec.stride, fourcc: fourcc(b.spec.format).unwrap(), modifier: 0, offset: 0, fd: -1, damage: 1,
                num_planes: 0, plane_fds: [-1; 4], plane_strides: [0; 4], plane_offsets: [0; 4] },
            Buffer::Dma(b) => PwFrame { pixels: std::ptr::null(), len: 0, width: b.spec.width, height: b.spec.height,
                stride: b.bo.stride, fourcc: b.spec.fourcc, modifier: b.bo.modifier, offset: 0, fd: b.bo.fd.as_raw_fd(), damage: 1,
                num_planes: 1, plane_fds: [b.bo.fd.as_raw_fd(), -1, -1, -1], plane_strides: [b.bo.stride, 0, 0, 0], plane_offsets: [0; 4] },
        };
        self.prefetch_formats()?;
        Ok(true)
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(p) = self.pending.take() { p.destroy(); }
        if let Some(p) = self.prefetched.take() { p.destroy(); }
        self.buffers[0].take();
        self.buffers[1].take();
        self.manager.destroy();
        let _ = self.conn.flush();
    }
}

fn shm_same_mode(buffers: &[Option<Buffer>; 2], spec: ShmSpec) -> bool {
    buffers.iter().any(|b| matches!(b, Some(Buffer::Shm(s)) if s.spec == spec))
}

fn advance_ring_slot(slot: usize, ring_len: usize) -> usize {
    (slot + 1) % ring_len.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn damage_lead_is_bounded_and_ignores_idle_and_late_submissions() {
        let base = Duration::from_millis(12);
        let mut lead = DamageLead::default();
        for _ in 0..8 { lead.observe(base, Duration::from_millis(17), base * 2); }
        assert_eq!(lead.guard(base), base);
        lead.observe(base, base, base * 2);
        assert_eq!(lead.guard(base), base);
        for _ in 0..15 { lead.observe(base, base, base * 2); }
        assert_eq!(lead.guard(base), Duration::from_millis(10));
        for _ in 0..32 { lead.observe(base, base, Duration::from_millis(16)); }
        assert_eq!(lead.guard(base), Duration::from_micros(10_500));
        lead.observe(base, base, Duration::from_secs(2));
        assert_eq!(lead.guard(base), base);
    }

    #[test]
    fn ring_slot_alternates_when_double_buffered_and_stays_zero_when_single() {
        assert_eq!(advance_ring_slot(0, 1), 0);
        assert_eq!(advance_ring_slot(0, 2), 1);
        assert_eq!(advance_ring_slot(1, 2), 0);
        let empty: [Option<Buffer>; 2] = [None, None];
        let spec = ShmSpec { width: 1920, height: 1080, stride: 7680, format: wl_shm::Format::Xrgb8888 };
        assert!(!shm_same_mode(&empty, spec));
    }
    #[test]
    fn isolated_edits_get_bounded_fresh_followups() {
        let mut remaining = Some(0);
        let waits: Vec<_> = (0..10).map(|i| wait_for_damage(i != 0, &mut remaining)).collect();
        assert_eq!(waits, [false, false, false, true, false, false, true, false, false, true]);
        assert!(!wait_for_damage(false, &mut None));
        assert!(wait_for_damage(true, &mut None));
    }
    #[test]
    fn cadence_absorbs_jitter_but_not_idle_time() {
        let start = Instant::now();
        let period = Duration::from_micros(16_666);
        let mut slot = start;
        for n in 1..=120 {
            slot = advance_slot(slot, period, slot + period + Duration::from_micros(150));
            assert_eq!(slot, start + period * n);
        }
        // A 3/4-slot overrun should not throw away the entire next slot.
        // Still leave half a frame between requests, never a catch-up burst.
        let late = slot + period + period * 3 / 4;
        assert_eq!(advance_slot(slot, period, late) + period, late + period / 2);
        let resumed = slot + Duration::from_secs(2);
        assert_eq!(advance_slot(slot, period, resumed), resumed);
    }
    #[test] fn rejects_invalid_shm_stride_and_size() {
        assert_eq!(valid_size(1920,1080,7680), Some(8_294_400));
        assert!(valid_size(1920,1080,7679).is_none());
        assert!(valid_size(9000,1080,36000).is_none());
        assert_eq!(fourcc(wl_shm::Format::Xrgb8888), Some(gbm::DRM_FORMAT_XRGB8888));
    }
    #[test]
    fn short_worker_poll_does_not_spin_or_block_a_zero_probe() {
        for budget in [Duration::ZERO, Duration::from_micros(975),
            Duration::from_millis(10), Duration::from_nanos(1_000_000_001)] {
            let ts = poll_budget(budget);
            assert_eq!(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32), budget);
        }
        assert_eq!(frame_interval(240), Duration::from_nanos(4_166_666));
    }
    #[test]
    fn vblank_guard_locks_native_rates_and_skips_downpacing() {
        assert_eq!(frame_interval(165), Duration::from_nanos(6_060_606));
        assert!(!will_wait_for_damage(false, Some(0)));
        assert!(will_wait_for_damage(true, Some(0)));
        assert!(!will_wait_for_damage(true, Some(2)));
        assert!(will_wait_for_damage(true, None));
        assert_eq!(native_vblank_guard(60, Some(60_002)), Some(Duration::from_nanos(12_499_583)));
        assert_eq!(native_vblank_guard(120, Some(120_006)), Some(Duration::from_nanos(6_249_687)));
        assert_eq!(native_vblank_guard(165, Some(165_002)), Some(Duration::from_nanos(4_545_399)));
        // Down-pacing (e.g. 90 fps on 165 Hz) keeps fixed timer slot cadence.
        assert_eq!(native_vblank_guard(90, Some(165_002)), None);
        assert_eq!(native_vblank_guard(120, None), None);
    }
}

/// Run with PICO_PROBE_OUTPUT set and continuous motion on that output.
/// Measure compositor delivery only; no encoder, transport or frame files.
#[cfg(test)]
#[test]
#[ignore = "requires an active Wayland output"]
fn live_screencopy_cadence() -> Result<()> {
    let output = std::env::var("PICO_PROBE_OUTPUT")?;
    let mut capture = Capture::open(&output, 60, true, true)?;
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
    eprintln!("{output} {}x{} dma={} damage={} fps={:.2} p95_us={} gaps_over_25ms={}/{}",
        frame.width, frame.height, frame.fd >= 0, capture.damage,
        times.len() as f64 / (start.elapsed().as_secs_f64() - 1.0),
        gaps[gaps.len()*95/100], gaps.iter().filter(|&&us| us > 25_000).count(), gaps.len());
    Ok(())
}
