use super::{
    Encoder, OutputUnknown, VPL_SLOTS, VplSurface, low_power_enabled, pico_vpl_bind_slot_planes,
    pico_vpl_collect_slot, pico_vpl_vpp,
};
use crate::{
    desktop::{
        capture::{DESKTOP_AU_SLAB_BYTES, native_transform, package_desktop_au_slice_timed_into},
        desktop_adaptation::DesktopAbrState,
        gbm::{DRM_FORMAT_MOD_LINEAR, I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED},
        native_desktop::{DmabufPlaneKey, DmabufSlotCache, PwFrame},
        native_screencopy::{Capture, OutputUnavailable, wait_for_idle},
        niri::Layout,
        virtual_display::PipeWireSource,
    },
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{VideoEncoderConfig, is_desktop_keyframe_au},
    },
    proto::ps_rpc::video_codec_config::VideoCodecType,
    transport::tcp::PeerSender,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::VecDeque,
    ffi::{CStr, c_char, c_void},
    os::fd::IntoRawFd,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

pub(in crate::desktop) fn waiting_for_output(err: &anyhow::Error) -> bool {
    err.is::<OutputUnavailable>() || err.is::<OutputUnknown>()
}

fn active_layout(output: &str, stop: &watch::Receiver<bool>) -> Result<Layout> {
    let layout = tokio::runtime::Handle::current()
        .block_on(Layout::query_for_capture(stop))
        .context(OutputUnknown)?;
    ensure!(layout.output_enabled(output), OutputUnavailable);
    Ok(layout)
}

/// Owns the free oneVPL bitstream slot tokens (`[0, 1]` for `async_depth == 2`,
/// `[0]` for `async_depth == 1`). A token is only returned after the collector
/// thread has finished copying the access unit out of `bs[bs_slot]`.
pub(super) struct SlotTokens {
    capacity: usize,
    free: VecDeque<usize>,
    in_flight: usize,
}

impl SlotTokens {
    pub(super) fn new(async_depth: u32) -> Self {
        let capacity = async_depth.clamp(1, 2) as usize;
        let free = (0..capacity).collect();
        Self {
            capacity,
            free,
            in_flight: 0,
        }
    }

    pub(super) fn capacity(&self) -> usize {
        self.capacity
    }

    pub(super) fn in_flight(&self) -> usize {
        self.in_flight
    }

    pub(super) fn has_free(&self) -> bool {
        !self.free.is_empty()
    }

    pub(super) fn acquire(&mut self) -> Option<usize> {
        let slot = self.free.pop_front()?;
        self.in_flight += 1;
        Some(slot)
    }

    pub(super) fn release(&mut self, bs_slot: usize) {
        debug_assert!(bs_slot < self.capacity, "invalid VPL bs_slot {bs_slot}");
        debug_assert!(self.in_flight > 0, "VPL bs_slot double release");
        debug_assert!(
            !self.free.contains(&bs_slot),
            "VPL bs_slot {bs_slot} already free"
        );
        if bs_slot < self.capacity && self.in_flight > 0 && !self.free.contains(&bs_slot) {
            self.in_flight -= 1;
            self.free.push_back(bs_slot);
        }
    }
}

/// Debounces ABR updates once libmfx-gen falls back from live `Reset` to
/// `Close + Init` (e.g. HEVC returning `-14`), avoiding stalls every 250 ms.
pub(super) struct VplBitrateGate {
    reinit_required: bool,
    last_applied_kbps: u32,
    last_reinit_at: Option<Instant>,
}

impl VplBitrateGate {
    pub(super) const MIN_DELTA_PCT: u64 = 25;
    pub(super) const COOLDOWN: Duration = Duration::from_millis(2500);

    pub(super) fn new(initial_kbps: u32) -> Self {
        Self {
            reinit_required: false,
            last_applied_kbps: initial_kbps,
            last_reinit_at: None,
        }
    }

    pub(super) fn should_apply(&self, next_kbps: u32, now: Instant) -> bool {
        if !self.reinit_required || self.last_applied_kbps == 0 {
            return true;
        }
        let delta_ok = u64::from(next_kbps.abs_diff(self.last_applied_kbps)) * 100
            >= u64::from(self.last_applied_kbps) * Self::MIN_DELTA_PCT;
        let cooldown_ok = self
            .last_reinit_at
            .is_none_or(|t| now.saturating_duration_since(t) >= Self::COOLDOWN);
        delta_ok && cooldown_ok
    }

    pub(super) fn record_applied(&mut self, kbps: u32, used_reinit: bool, now: Instant) {
        self.last_applied_kbps = kbps;
        if used_reinit {
            self.reinit_required = true;
            self.last_reinit_at = Some(now);
        }
    }
}

/// Selects the next VPP input slot while guarding against evicting a slot
/// still held by the other deferred PipeWire buffer.
pub(super) fn choose_vpl_slot(next_slot: &mut usize, protected: Option<usize>) -> usize {
    let mut s = *next_slot % VPL_SLOTS;
    if protected == Some(s) {
        *next_slot = next_slot.wrapping_add(1);
        s = *next_slot % VPL_SLOTS;
    }
    *next_slot = next_slot.wrapping_add(1);
    s
}

struct VplJob {
    bs_slot: usize,
    channel: u8,
    fps: u32,
    submitted_at: Instant,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct VplDone {
    pub(super) bs_slot: usize,
    pub(super) produced: bool,
    pub(super) accepted: bool,
    pub(super) stopped: bool,
    pub(super) bytes: usize,
}

/// Background collector thread (`"pico-vpl-collect"`). Owns `pkt_slab`,
/// `frame_index`, and the free `bs_slot` tokens. Always declare `encoder`
/// before `collector` so `collector` joins before `pico_vpl_close`.
pub(super) struct VplCollector {
    tokens: SlotTokens,
    jobs: Option<std::sync::mpsc::SyncSender<VplJob>>,
    done: std::sync::mpsc::Receiver<Result<VplDone>>,
    thread: Option<std::thread::JoinHandle<u32>>,
    fallback_index: u32,
}

impl VplCollector {
    #[allow(clippy::too_many_arguments)]
    fn start(
        encoder: &Encoder,
        async_depth: u32,
        sender: PeerSender,
        channel: Arc<AtomicU8>,
        stop: watch::Receiver<bool>,
        package: VideoPacketFormat,
        codec: VideoCodecType,
        initial_index: u32,
    ) -> Result<Self> {
        let tokens = SlotTokens::new(async_depth);
        let (tx, rx) = std::sync::mpsc::sync_channel::<VplJob>(tokens.capacity());
        let (done_tx, done) = std::sync::mpsc::channel();
        let raw_addr = encoder.raw as usize;
        let thread = std::thread::Builder::new()
            .name("pico-vpl-collect".into())
            .spawn(move || {
                crate::thread_sched::configure_realtime_media_thread("vpl-collect");
                let ptr = raw_addr as *mut c_void;
                let mut frame_index = initial_index;
                let mut pkt_slab = bytes::BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);
                while let Ok(job) = rx.recv() {
                    let mut error = [0 as c_char; 256];
                    let mut data = std::ptr::null();
                    let mut pts = -1i64;
                    let n = unsafe {
                        pico_vpl_collect_slot(
                            ptr,
                            job.bs_slot as i32,
                            &mut data,
                            &mut pts,
                            error.as_mut_ptr(),
                        )
                    };
                    if n < 0 {
                        let msg = unsafe { CStr::from_ptr(error.as_ptr()) }
                            .to_string_lossy()
                            .into_owned();
                        let _ = done_tx.send(Err(anyhow::anyhow!("{msg}")));
                        break;
                    }
                    let encode_us = job.submitted_at.elapsed().as_micros().max(1) as u64;
                    let stopped = *stop.borrow() || stop.has_changed().is_err();
                    let mut done = VplDone {
                        bs_slot: job.bs_slot,
                        produced: false,
                        accepted: false,
                        stopped,
                        bytes: 0,
                    };
                    if n > 0 {
                        if data.is_null() || n > 16 * 1024 * 1024 || pts < 0 {
                            let _ = done_tx.send(Err(anyhow::anyhow!("invalid VPL packet")));
                            break;
                        }
                        done.produced = true;
                        done.bytes = n as usize;
                        if !stopped && channel.load(Ordering::Acquire) == job.channel {
                            let au = unsafe { std::slice::from_raw_parts(data, n as usize) };
                            let is_key = is_desktop_keyframe_au(codec, au);
                            let pkt = package_desktop_au_slice_timed_into(
                                &mut pkt_slab,
                                package,
                                frame_index,
                                au,
                                encode_us,
                            );
                            frame_index = frame_index.wrapping_add(1);
                            sender.record_desktop_encode_us(job.channel, encode_us);
                            done.accepted = sender.try_send_native_desktop_frame(
                                job.channel,
                                pkt,
                                is_key,
                                job.fps,
                            );
                        }
                    }
                    // Token is only returned via `done` AFTER `au` has been copied into `pkt_slab`.
                    if done_tx.send(Ok(done)).is_err() || stopped {
                        break;
                    }
                }
                frame_index
            })?;
        Ok(Self {
            tokens,
            jobs: Some(tx),
            done,
            thread: Some(thread),
            fallback_index: initial_index,
        })
    }

    fn in_flight(&self) -> usize {
        self.tokens.in_flight()
    }

    fn has_free(&self) -> bool {
        self.tokens.has_free()
    }

    fn acquire_slot(&mut self) -> Option<usize> {
        self.tokens.acquire()
    }

    fn release_unused_slot(&mut self, bs_slot: usize) {
        self.tokens.release(bs_slot);
    }

    fn submit(&mut self, job: VplJob) -> Result<()> {
        let bs_slot = job.bs_slot;
        match self.jobs.as_ref().context("VPL collector closed")?.send(job) {
            Ok(()) => Ok(()),
            Err(_) => {
                self.tokens.release(bs_slot);
                anyhow::bail!("VPL collector stopped")
            }
        }
    }

    fn poll(&mut self) -> Result<Option<VplDone>> {
        match self.done.try_recv() {
            Ok(Ok(done)) => {
                self.tokens.release(done.bs_slot);
                Ok(Some(done))
            }
            Ok(Err(err)) => Err(err),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                anyhow::bail!("VPL collector disconnected")
            }
        }
    }

    fn wait(&mut self) -> Result<VplDone> {
        let done = self
            .done
            .recv()
            .map_err(|_| anyhow::anyhow!("VPL collector disconnected"))??;
        self.tokens.release(done.bs_slot);
        Ok(done)
    }

    fn drain(&mut self, mut on_done: impl FnMut(VplDone)) -> Result<()> {
        while self.in_flight() > 0 {
            let done = self.wait()?;
            on_done(done);
        }
        Ok(())
    }

    fn finish(mut self) -> u32 {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            return thread.join().unwrap_or(self.fallback_index);
        }
        self.fallback_index
    }
}

impl Drop for VplCollector {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::desktop) fn run_pipewire(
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
    let _rt_guard = crate::thread_sched::enter_realtime_media_thread("desktop-vpl-pw");
    unsafe extern "C" {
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
        I915_FORMAT_MOD_4_TILED,
        I915_FORMAT_MOD_Y_TILED,
        DRM_FORMAT_MOD_LINEAR,
    ];
    let linear_mods = [DRM_FORMAT_MOD_LINEAR];
    let mods: &[u64] = if tiled { &tiled_mods } else { &linear_mods };
    let fd = pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
    let cap = PwGuard(unsafe {
        pico_pw_open(
            fd,
            pw.node_id,
            cfg.fps,
            mods.as_ptr(),
            mods.len(),
            mods.as_ptr(),
            mods.len(),
        )
    });
    ensure!(!cap.0.is_null(), "native PipeWire open failed for oneVPL");
    let lp = low_power_enabled(cfg);
    let vcs = cfg
        .device
        .as_deref()
        .map_or(0, crate::media::gpu::intel_vcs_engines);
    let tile_cols = if cfg.codec == VideoCodecType::KH265 && lp && vcs >= 2 && cfg.width + pad >= 512
    {
        2
    } else {
        0
    };
    let kbps = cfg
        .bitrate_kbps
        .clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS);
    let async_depth = cfg.tuning.effective_vpl_async_depth();
    // Declare encoder before collector so collector always joins before pico_vpl_close.
    let mut encoder = match Encoder::open_at_rate(cfg, pad, rotation, lp, tile_cols, kbps, async_depth)
    {
        Ok(e) => e,
        Err(err) if lp => {
            warn!(%err, "oneVPL PipeWire low_power unavailable; retrying standard");
            Encoder::open_at_rate(cfg, pad, rotation, false, 0, kbps, async_depth)?
        }
        Err(err) => return Err(err),
    };
    let mut collector = VplCollector::start(
        &encoder,
        async_depth,
        sender.clone(),
        channel.clone(),
        stop.clone(),
        package,
        cfg.codec,
        *index,
    )?;
    info!(
        node = pw.node_id,
        codec = ?cfg.codec,
        tiled,
        async_depth,
        "native PipeWire DMA-BUF -> Intel oneVPL active"
    );
    let mut abr = DesktopAbrState::new(kbps);
    let mut bitrate_gate = VplBitrateGate::new(kbps);
    let node_label = format!("pw-{}", pw.node_id);
    let mut bound = DmabufSlotCache::<VPL_SLOTS>::new();
    let mut next_slot = 0usize;
    let mut held_pw = [false; 2];
    let mut held_vpl_slot: [Option<(usize, Option<usize>)>; 2] = [None; 2];
    let mut bs_in_flight = [false; 2];
    let mut next_pw_slot = 0usize;
    let mut frame = PwFrame::empty();
    let mut damage = crate::desktop::desktop_adaptation::DamageTracker::default();
    let use_damage = cfg.tuning.effective_damage_tracking();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);

    let apply_done = |done: VplDone,
                      started: &mut bool,
                      need_idr: &mut bool,
                      last_encode: &mut Instant,
                      bs_in_flight: &mut [bool; 2]| {
        if done.bs_slot < bs_in_flight.len() {
            bs_in_flight[done.bs_slot] = false;
        }
        if done.produced {
            if done.accepted {
                *started = true;
                *need_idr = false;
                *last_encode = Instant::now();
            } else {
                *need_idr = true;
            }
        }
    };

    let res = (|| -> Result<()> {
        while !*stop.borrow() && stop.has_changed().is_ok() {
            while collector.in_flight() > 0 {
                if let Some(done) = collector.poll()? {
                    apply_done(done, &mut started, &mut need_idr, &mut last_encode, &mut bs_in_flight);
                    if done.stopped {
                        return Ok(());
                    }
                } else {
                    break;
                }
            }
            let ch = channel.load(Ordering::Acquire);
            if ch == 0 && sender.benchmark_origin.is_none() {
                collector.drain(|done| {
                    apply_done(done, &mut started, &mut need_idr, &mut last_encode, &mut bs_in_flight);
                })?;
                for pw_s in 0..2 {
                    if let Some((old_slot, _)) = held_vpl_slot[pw_s].take() {
                        encoder.sync_slot(old_slot)?;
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
                    }
                    continue;
                }
            }
            if ch != last_ch {
                last_ch = ch;
                need_idr = true;
                abr.reset_channel();
            }
            while keyframe.try_recv().is_ok() {
                need_idr = true;
            }
            let (next_kbps, changed, congested) =
                abr.poll(&sender, "vpl", &node_label, ch, &mut need_idr);
            if changed {
                let now = Instant::now();
                if bitrate_gate.should_apply(next_kbps, now) {
                    collector.drain(|done| {
                        apply_done(done, &mut started, &mut need_idr, &mut last_encode, &mut bs_in_flight);
                    })?;
                    match encoder.set_bitrate(next_kbps) {
                        Ok(used_reinit) => {
                            bitrate_gate.record_applied(next_kbps, used_reinit, now);
                            if used_reinit {
                                need_idr = true;
                            }
                        }
                        Err(err) => {
                            warn!(%err, next_kbps, "oneVPL PipeWire bitrate update failed");
                        }
                    }
                }
            }
            if congested && collector.in_flight() == 0 {
                abr.wait_for_writer(&sender, ch);
                continue;
            }
            let use_deferred = unsafe { pico_pw_pool_buffers(cap.0) } >= 3;
            if !use_deferred && held_pw[1] {
                if let Some((old_slot, old_bs)) = held_vpl_slot[1].take() {
                    if let Some(bs) = old_bs {
                        while bs_in_flight[bs] {
                            let done = collector.wait()?;
                            apply_done(done, &mut started, &mut need_idr, &mut last_encode, &mut bs_in_flight);
                            if done.stopped {
                                return Ok(());
                            }
                        }
                    }
                    encoder.sync_slot(old_slot)?;
                }
                unsafe { pico_pw_release_slot(cap.0, 1) };
                held_pw[1] = false;
            }
            let pw_slot = if use_deferred { next_pw_slot } else { 0 };
            if let Some((old_slot, old_bs)) = held_vpl_slot[pw_slot].take() {
                if let Some(bs) = old_bs {
                    while bs_in_flight[bs] {
                        let done = collector.wait()?;
                        apply_done(done, &mut started, &mut need_idr, &mut last_encode, &mut bs_in_flight);
                        if done.stopped {
                            return Ok(());
                        }
                    }
                }
                encoder.sync_slot(old_slot)?;
            }
            held_pw[pw_slot] = false;
            let timeout_ms = if collector.in_flight() > 0 { 0 } else { 15 };
            let rc = unsafe { pico_pw_next_slot(cap.0, timeout_ms, pw_slot as i32, &mut frame) };
            ensure!(rc >= 0, "native PipeWire capture failed");
            if rc > 0 {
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
                    held_vpl_slot[1 - pw_slot].map(|(s, _)| s)
                } else {
                    None
                };
                let slot = if let Some(s) = bound.get(key) {
                    s
                } else {
                    let (n, fds, strides, offsets) = DmabufPlaneKey::plane_layout(&frame);
                    let s = choose_vpl_slot(&mut next_slot, protected);
                    let mut err = [0 as c_char; 256];
                    let brc = unsafe {
                        pico_vpl_bind_slot_planes(
                            encoder.raw,
                            s as i32,
                            n as u32,
                            fds.as_ptr(),
                            strides.as_ptr(),
                            offsets.as_ptr(),
                            frame.width,
                            frame.height,
                            frame.fourcc,
                            frame.modifier,
                            0,
                            0,
                            0,
                            0,
                            err.as_mut_ptr(),
                        )
                    };
                    ensure!(
                        brc == 0,
                        "{}",
                        unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy()
                    );
                    bound.insert(key, s);
                    s
                };
                if !collector.has_free() {
                    let done = collector.wait()?;
                    apply_done(done, &mut started, &mut need_idr, &mut last_encode, &mut bs_in_flight);
                    if done.stopped {
                        return Ok(());
                    }
                }
                let bs_slot = collector
                    .acquire_slot()
                    .context("no free VPL bitstream slot")?;
                let mut err = [0 as c_char; 256];
                let enc_t0 = Instant::now();
                let surf = unsafe { pico_vpl_vpp(encoder.raw, slot as i32, err.as_mut_ptr()) };
                if surf.is_null() {
                    collector.release_unused_slot(bs_slot);
                    if !use_deferred {
                        unsafe { pico_pw_release_slot(cap.0, 0) };
                        held_pw[0] = false;
                    }
                    anyhow::bail!("{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
                }
                let vpl_surf = VplSurface(surf);
                if !use_deferred {
                    // Non-deferred 2-buffer pool must sync VPP before releasing PipeWire buffer.
                    let sync_res = encoder.sync_slot(slot);
                    unsafe { pico_pw_release_slot(cap.0, 0) };
                    held_pw[0] = false;
                    held_vpl_slot[0] = None;
                    if let Err(err) = sync_res {
                        collector.release_unused_slot(bs_slot);
                        return Err(err);
                    }
                }
                // On deferred 3+-buffer pools, skip pre-submit sync_slot so i915/xe
                // implicit GEM sync orders VPP -> VCS on GPU with zero CPU wait.
                let idr = need_idr;
                match encoder.submit_slot(bs_slot, Some(vpl_surf), idr) {
                    Ok(true) => {
                        if use_deferred {
                            held_vpl_slot[pw_slot] = Some((slot, Some(bs_slot)));
                            bs_in_flight[bs_slot] = true;
                        }
                        collector.submit(VplJob {
                            bs_slot,
                            channel: ch,
                            fps: cfg.fps,
                            submitted_at: enc_t0,
                        })?;
                    }
                    Ok(false) => {
                        collector.release_unused_slot(bs_slot);
                        if use_deferred {
                            let _ = encoder.sync_slot(slot);
                            unsafe { pico_pw_release_slot(cap.0, pw_slot as i32) };
                            held_pw[pw_slot] = false;
                            held_vpl_slot[pw_slot] = None;
                        }
                    }
                    Err(err) => {
                        collector.release_unused_slot(bs_slot);
                        if use_deferred {
                            let _ = encoder.sync_slot(slot);
                            unsafe { pico_pw_release_slot(cap.0, pw_slot as i32) };
                            held_pw[pw_slot] = false;
                            held_vpl_slot[pw_slot] = None;
                        }
                        return Err(err);
                    }
                }
                if use_deferred {
                    next_pw_slot ^= 1;
                }
            } else if collector.in_flight() > 0 {
                let done = collector.wait()?;
                apply_done(done, &mut started, &mut need_idr, &mut last_encode, &mut bs_in_flight);
                if done.stopped {
                    return Ok(());
                }
            } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
                if !collector.has_free() {
                    let done = collector.wait()?;
                    apply_done(done, &mut started, &mut need_idr, &mut last_encode, &mut bs_in_flight);
                    if done.stopped {
                        return Ok(());
                    }
                }
                let bs_slot = collector
                    .acquire_slot()
                    .context("no free VPL bitstream slot")?;
                let enc_t0 = Instant::now();
                let idr = need_idr;
                match encoder.submit_slot(bs_slot, None, idr) {
                    Ok(true) => {
                        bs_in_flight[bs_slot] = true;
                        collector.submit(VplJob {
                            bs_slot,
                            channel: ch,
                            fps: cfg.fps,
                            submitted_at: enc_t0,
                        })?;
                    }
                    Ok(false) => {
                        collector.release_unused_slot(bs_slot);
                    }
                    Err(err) => {
                        collector.release_unused_slot(bs_slot);
                        return Err(err);
                    }
                }
            }
        }
        Ok(())
    })();
    let drain_res = collector.drain(|done| {
        apply_done(done, &mut started, &mut need_idr, &mut last_encode, &mut bs_in_flight);
    });
    *index = collector.finish();
    for pw_s in 0..2 {
        if let Some((old_slot, _)) = held_vpl_slot[pw_s].take() {
            let _ = encoder.sync_slot(old_slot);
        }
        if held_pw[pw_s] {
            unsafe { pico_pw_release_slot(cap.0, pw_s as i32) };
            held_pw[pw_s] = false;
        }
    }
    res?;
    drain_res?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(in crate::desktop) fn run(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    let _rt_guard = crate::thread_sched::enter_realtime_media_thread("desktop-vpl");
    if *stop.borrow() || stop.has_changed().is_err() {
        return Ok(());
    }
    let layout = active_layout(output, &stop)?;
    let output_refresh_mhz = layout.output_refresh_mhz(output);
    let transform = layout.output_transform(output).context(OutputUnknown)?;
    let rotation = native_transform(transform).context("unsupported rotation")?;
    let lp = low_power_enabled(cfg);
    let tiled = cfg.tuning.effective_intel_tiled_dmabuf();
    let vcs = cfg
        .device
        .as_deref()
        .map_or(0, crate::media::gpu::intel_vcs_engines);
    let tile_cols = if cfg.codec == VideoCodecType::KH265 && lp && vcs >= 2 && cfg.width + pad >= 512
    {
        2
    } else {
        0
    };
    let modes = [(lp, tile_cols, tiled), (false, 0, false)];
    let mut last_err = None;
    for (idx, (low_power, tiles, use_tiled)) in modes.into_iter().enumerate() {
        if idx > 0 && (low_power, tiles, use_tiled) == modes[0] {
            continue;
        }
        match stream(
            output,
            cfg,
            pad,
            rotation,
            output_refresh_mhz,
            low_power,
            tiles,
            use_tiled,
            &sender,
            &channel,
            package,
            &stop,
            keyframe,
            index,
        ) {
            Ok(()) => return Ok(()),
            Err(_) if *stop.borrow() || stop.has_changed().is_err() => return Ok(()),
            Err(err) if waiting_for_output(&err) => return Err(err),
            Err(err) => {
                if let Err(status) = active_layout(output, &stop) {
                    return Err(status);
                }
                if idx == 0 {
                    warn!(%output, %err, low_power, tiles, use_tiled, "retrying standard native VPL");
                }
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("native VPL failed")))
}

#[allow(clippy::too_many_arguments)]
fn stream(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    rotation: u32,
    output_refresh_mhz: Option<u32>,
    low_power: bool,
    tile_cols: u32,
    tiled: bool,
    sender: &PeerSender,
    channel: &Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: &watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    let node = cfg.device.as_deref().context("missing VPL DRM node")?;
    let measuring = sender.benchmark_origin.is_some();
    let mut cap = Capture::open_qsv(
        output,
        cfg.fps,
        node,
        measuring || !cfg.tuning.effective_damage_tracking(),
        tiled,
        cfg.tuning,
    )?;
    cap.set_output_refresh_mhz(output_refresh_mhz);
    let kbps = cfg
        .bitrate_kbps
        .clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS);
    let async_depth = cfg.tuning.effective_vpl_async_depth();
    // Declare encoder before collector so collector always joins before pico_vpl_close.
    let mut encoder =
        Encoder::open_at_rate(cfg, pad, rotation, low_power, tile_cols, kbps, async_depth)?;
    let mut collector = VplCollector::start(
        &encoder,
        async_depth,
        sender.clone(),
        channel.clone(),
        stop.clone(),
        package,
        cfg.codec,
        *index,
    )?;
    info!(
        %output,
        %node,
        rotation,
        low_power,
        tile_cols,
        async_depth,
        tiled,
        width = cfg.width,
        height = cfg.height,
        fps = cfg.fps,
        codec = ?cfg.codec,
        "Intel oneVPL DMA-BUF -> VA VPP -> direct VPL active"
    );

    let fps = u64::from(cfg.fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS));
    let frame_interval = Duration::from_nanos(1_000_000_000 / fps);
    let capture_budget = frame_interval.min(Duration::from_millis(50));
    let heartbeat = if measuring {
        frame_interval
    } else {
        Duration::from_secs(1)
    };
    let mut abr = DesktopAbrState::new(kbps);
    let mut bitrate_gate = VplBitrateGate::new(kbps);
    let mut need_idr = true;
    let mut started = false;
    let mut last_channel = 0u8;
    let mut last_encode = Instant::now();

    let mut idle_stop = stop.clone();
    let mut idle_runtime = tokio::runtime::Handle::try_current().ok();
    let apply_done = |done: VplDone,
                      started: &mut bool,
                      need_idr: &mut bool,
                      last_encode: &mut Instant| {
        if done.produced {
            if done.accepted {
                *started = true;
                *need_idr = false;
                *last_encode = Instant::now();
            } else {
                *need_idr = true;
            }
            debug!(%output, accepted = done.accepted, bytes = done.bytes, "VPL desktop frame");
        }
    };

    let res = (|| -> Result<()> {
        while !*stop.borrow() && stop.has_changed().is_ok() {
            while collector.in_flight() > 0 {
                if let Some(done) = collector.poll()? {
                    apply_done(done, &mut started, &mut need_idr, &mut last_encode);
                    if done.stopped {
                        return Ok(());
                    }
                } else {
                    break;
                }
            }
            let ch = channel.load(Ordering::Acquire);
            if ch == 0 && sender.benchmark_origin.is_none() {
                collector.drain(|done| {
                    apply_done(done, &mut started, &mut need_idr, &mut last_encode);
                })?;
                if sender.defer_unbound_desktop(ch) {
                    if last_channel != 0 {
                        last_channel = 0;
                        started = false;
                        need_idr = true;
                    }
                    continue;
                }
            }
            if ch != last_channel {
                last_channel = ch;
                need_idr = true;
                abr.reset_channel();
            }
            while keyframe.try_recv().is_ok() {
                need_idr = true;
            }
            let (next_kbps, changed, congested) =
                abr.poll(sender, "vpl", output, ch, &mut need_idr);
            if changed {
                let now = Instant::now();
                if bitrate_gate.should_apply(next_kbps, now) {
                    collector.drain(|done| {
                        apply_done(done, &mut started, &mut need_idr, &mut last_encode);
                    })?;
                    match encoder.set_bitrate(next_kbps) {
                        Ok(used_reinit) => {
                            bitrate_gate.record_applied(next_kbps, used_reinit, now);
                            if used_reinit {
                                need_idr = true;
                            }
                        }
                        Err(err) => {
                            warn!(%output, %err, next_kbps, "oneVPL bitrate update failed");
                        }
                    }
                }
            }
            if congested && collector.in_flight() == 0 {
                abr.wait_for_writer(sender, ch);
                continue;
            }
            if started && !need_idr && collector.in_flight() == 0 && cap.idle_fd().is_some() {
                let remaining = heartbeat.saturating_sub(last_encode.elapsed());
                if !remaining.is_zero() && idle_runtime.is_some() {
                    wait_for_idle(
                        &cap,
                        &mut idle_runtime,
                        &mut idle_stop,
                        keyframe,
                        remaining,
                        ch,
                        channel,
                        sender,
                        &mut need_idr,
                    );
                    if *stop.borrow() || stop.has_changed().is_err() {
                        break;
                    }
                    if channel.load(Ordering::Acquire) != ch {
                        continue;
                    }
                }
            }
            let timeout = if collector.in_flight() > 0 {
                Duration::ZERO
            } else {
                capture_budget
            };
            let fresh = cap.next_qsv_fenced(timeout, |slot| encoder.sync_slot(slot))?;
            if let Some(frame) = fresh.as_ref() {
                if !collector.has_free() {
                    let done = collector.wait()?;
                    apply_done(done, &mut started, &mut need_idr, &mut last_encode);
                    if done.stopped {
                        return Ok(());
                    }
                }
                let bs_slot = collector
                    .acquire_slot()
                    .context("no free VPL bitstream slot")?;
                let frame_slot = frame.slot;
                let enc_t0 = Instant::now();
                let surf = match encoder.vpp(frame) {
                    Ok(s) => s,
                    Err(err) => {
                        collector.release_unused_slot(bs_slot);
                        return Err(err);
                    }
                };
                // End borrow on `cap` before calling `cap.kick_next_copy*`.
                drop(fresh);
                // CRITICAL: sync VPP completion BEFORE submit_slot so we wait only ~0.3 ms
                // instead of blocking on VCS encode or racing MFXVideoCORE_SyncOperation.
                if let Err(err) = encoder.sync_slot(frame_slot) {
                    collector.release_unused_slot(bs_slot);
                    return Err(err);
                }
                let mut others_synced = false;
                if cap.next_copy_delay().is_some_and(|d| d.is_zero()) {
                    for s in 0..3 {
                        if s != frame_slot
                            && let Err(err) = encoder.sync_slot(s)
                        {
                            collector.release_unused_slot(bs_slot);
                            return Err(err);
                        }
                    }
                    others_synced = true;
                    if let Err(err) = cap.kick_next_copy_nonblocking() {
                        collector.release_unused_slot(bs_slot);
                        return Err(err);
                    }
                }
                let idr = need_idr;
                match encoder.submit_slot(bs_slot, Some(surf), idr) {
                    Ok(true) => {
                        collector.submit(VplJob {
                            bs_slot,
                            channel: ch,
                            fps: cfg.fps,
                            submitted_at: enc_t0,
                        })?;
                    }
                    Ok(false) => {
                        collector.release_unused_slot(bs_slot);
                    }
                    Err(err) => {
                        collector.release_unused_slot(bs_slot);
                        return Err(err);
                    }
                }
                if cap.next_copy_delay().is_some_and(|d| d.is_zero()) {
                    if !others_synced {
                        for s in 0..3 {
                            if s != frame_slot {
                                encoder.sync_slot(s)?;
                            }
                        }
                    }
                    cap.kick_next_copy()?;
                }
            } else if collector.in_flight() > 0 {
                let done = collector.wait()?;
                apply_done(done, &mut started, &mut need_idr, &mut last_encode);
                if done.stopped {
                    return Ok(());
                }
            } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
                if !collector.has_free() {
                    let done = collector.wait()?;
                    apply_done(done, &mut started, &mut need_idr, &mut last_encode);
                    if done.stopped {
                        return Ok(());
                    }
                }
                let bs_slot = collector
                    .acquire_slot()
                    .context("no free VPL bitstream slot")?;
                let enc_t0 = Instant::now();
                let idr = need_idr;
                match encoder.submit_slot(bs_slot, None, idr) {
                    Ok(true) => {
                        collector.submit(VplJob {
                            bs_slot,
                            channel: ch,
                            fps: cfg.fps,
                            submitted_at: enc_t0,
                        })?;
                    }
                    Ok(false) => {
                        collector.release_unused_slot(bs_slot);
                    }
                    Err(err) => {
                        collector.release_unused_slot(bs_slot);
                        return Err(err);
                    }
                }
            }
        }
        Ok(())
    })();
    let drain_res = collector.drain(|done| {
        apply_done(done, &mut started, &mut need_idr, &mut last_encode);
    });
    *index = collector.finish();
    res?;
    drain_res?;
    Ok(())
}
