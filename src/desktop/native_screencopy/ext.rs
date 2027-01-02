//! Output capture with session-scoped constraints, presentation-time pacing,
//! speculative pipelining, and up to two concurrent sessions in continuous mode.
use super::*;
use std::collections::VecDeque;
use wayland_client::{Dispatch, QueueHandle, WEnum, delegate_noop, globals::GlobalList};
use wayland_protocols::ext::{
    image_capture_source::v1::client::{
        ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 as Sources,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1 as Frame},
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1 as Manager, Options},
        ext_image_copy_capture_session_v1::{
            self as session, ExtImageCopyCaptureSessionV1 as Session,
        },
    },
};
delegate_noop!(State: ignore Manager);
delegate_noop!(State: ignore Sources);
delegate_noop!(State: ignore Source);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionTag {
    Persistent(u64),
    Oneshot(u64),
}

#[derive(Default)]
pub(super) struct FrameState {
    pub(super) ready: bool,
    pub(super) failed: bool,
    pub(super) unknown_failed: bool,
    pub(super) constraints_failed: bool,
    pub(super) damage_rect: Option<DamageRect>,
    pub(super) invalid_damage: bool,
    pub(super) presentation_time_ns: Option<u64>,
}

pub(super) struct InFlight {
    pub(super) id: u64,
    pub(super) slot: usize,
    pub(super) session: Option<Session>,
    pub(super) frame: Frame,
    pub(super) pending_since: Instant,
    pub(super) damage_copy: bool,
    pub(super) is_oneshot: bool,
    pub(super) copied: bool,
    pub(super) pipelined: bool,
}

impl InFlight {
    pub(super) fn destroy(self) {
        self.frame.destroy();
        if let Some(session) = self.session {
            session.destroy();
        }
    }
}

pub(super) struct Ext {
    manager: Manager,
    source: Source,
    pub(super) session: Option<(Session, u64)>,
    pub(super) prefetched_session: Option<(Session, u64)>,
    next_tag: u64,
    next_frame_id: u64,
    pub(super) inflight: VecDeque<InFlight>,
    pub(super) pipeline_enabled: bool,
    pub(super) concurrent_enabled: bool,
    pub(super) used_persistent: bool,
    pub(super) constraints_retries: u8,
    pub(super) unknown_retries: u8,
    pub(super) checked_dmabuf_device: Option<(u64, bool)>,
    pub(super) last_damage_rect: Option<DamageRect>,
}

impl Ext {
    pub(super) fn bind(
        globals: &GlobalList,
        qh: &QueueHandle<State>,
        output: &wl_output::WlOutput,
        state: &mut State,
    ) -> Option<Self> {
        let sources = globals.bind::<Sources, _, _>(qh, 1..=1, ()).ok()?;
        let manager = globals.bind::<Manager, _, _>(qh, 1..=1, ()).ok()?;
        let source = sources.create_source(output, qh, ());
        sources.destroy();
        state.ext.output = Some(output.clone());
        state.ext.can_pipeline = true;
        let pipeline_enabled = std::env::var_os("PICO_EXT_PIPELINE").is_none_or(|v| v != "0");
        let concurrent_enabled =
            pipeline_enabled && std::env::var_os("PICO_EXT_CONCURRENT").is_none_or(|v| v != "0");
        Some(Self {
            manager,
            source,
            session: None,
            prefetched_session: None,
            next_tag: 1,
            next_frame_id: 1,
            inflight: VecDeque::with_capacity(2),
            pipeline_enabled,
            concurrent_enabled,
            used_persistent: false,
            constraints_retries: 0,
            unknown_retries: 0,
            checked_dmabuf_device: None,
            last_damage_rect: None,
        })
    }

    pub(super) fn alloc_frame_id(&mut self) -> u64 {
        let id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1).max(1);
        id
    }

    fn alloc_tag(&mut self) -> u64 {
        let tag = self.next_tag;
        self.next_tag = self.next_tag.wrapping_add(1).max(1);
        tag
    }

    pub(super) fn can_speculative_pipeline(&self, s: &State) -> bool {
        self.pipeline_enabled && s.ext.can_pipeline && s.ext.cached_valid && !s.ext.stopped
    }

    pub(super) fn drop_persistent(&mut self) {
        if let Some((old, _)) = self.session.take() {
            old.destroy();
        }
        self.used_persistent = false;
    }

    pub(super) fn drop_prefetched(&mut self) {
        if let Some((old, _)) = self.prefetched_session.take() {
            old.destroy();
        }
    }

    pub(super) fn prefetch_session(&mut self, s: &mut State, qh: &QueueHandle<State>) -> bool {
        if self.prefetched_session.is_some() {
            return false;
        }
        // Only one session can feed Constraints at a time; discard the finished
        // persistent session so the prefetched session becomes the active source.
        self.drop_persistent();
        let tag = self.alloc_tag();
        s.ext.reset_live_for(tag);
        let session = self.manager.create_session(
            &self.source,
            Options::PaintCursors,
            qh,
            SessionTag::Persistent(tag),
        );
        self.prefetched_session = Some((session, tag));
        true
    }

    pub(super) fn ensure_persistent(&mut self, s: &mut State, qh: &QueueHandle<State>) -> &Session {
        if self.session.is_none() {
            if let Some((prefetched, tag)) = self.prefetched_session.take() {
                s.ext.session_tag = tag;
                self.session = Some((prefetched, tag));
            } else {
                let tag = self.alloc_tag();
                s.ext.reset_live_for(tag);
                let session = self.manager.create_session(
                    &self.source,
                    Options::PaintCursors,
                    qh,
                    SessionTag::Persistent(tag),
                );
                self.session = Some((session, tag));
            }
            self.used_persistent = false;
        }
        &self.session.as_ref().unwrap().0
    }

    pub(super) fn create_oneshot(
        &mut self,
        id: u64,
        qh: &QueueHandle<State>,
    ) -> (Session, Frame) {
        let session = self.manager.create_session(
            &self.source,
            Options::PaintCursors,
            qh,
            SessionTag::Oneshot(id),
        );
        let frame = session.create_frame(qh, id);
        (session, frame)
    }
}

impl Drop for Ext {
    fn drop(&mut self) {
        for job in self.inflight.drain(..) {
            job.destroy();
        }
        self.drop_prefetched();
        self.drop_persistent();
        self.source.destroy();
        self.manager.destroy();
    }
}

// A slot is reusable only after Ready, in this same session and
// constraint generation, with the exact same wl_buffer.
struct DamageHistory<B>([Option<(B, Option<DamageRect>)>; 3]);

impl<B> Default for DamageHistory<B> {
    fn default() -> Self {
        Self([None, None, None])
    }
}

impl<B: PartialEq> DamageHistory<B> {
    fn ready(&mut self, slot: usize, buffer: B, damage: Option<DamageRect>) {
        for (idx, entry) in self.0.iter_mut().enumerate() {
            if idx == slot {
                continue;
            }
            match damage {
                Some(r) => {
                    if let Some((_, pending)) = entry {
                        *pending = Some(pending.map_or(r, |old| old.union(r)));
                    }
                }
                None => *entry = None,
            }
        }
        self.0[slot] = Some((buffer, None));
    }

    fn invalidate_slot(&mut self, slot: usize) {
        if let Some(entry) = self.0.get_mut(slot) {
            *entry = None;
        }
    }

    fn repair(&self, slot: usize, buffer: &B, w: u32, h: u32) -> Option<DamageRect> {
        match &self.0[slot] {
            Some((old, rect)) if old == buffer && rect.is_none_or(|r| r.x1 <= w && r.y1 <= h) => {
                *rect
            }
            _ => DamageRect::from_xywh(0, 0, w, h),
        }
    }
}

pub(super) struct Constraints {
    session_tag: u64,
    pub(super) output: Option<wl_output::WlOutput>,
    size: Option<(u32, u32)>,
    shm: Option<wl_shm::Format>,
    pub(super) dmabuf_device: Option<u64>,
    formats: Vec<(u32, u64)>,
    pub(super) cached_valid: bool,
    cached_size: Option<(u32, u32)>,
    cached_shm: Option<wl_shm::Format>,
    pub(super) cached_dmabuf_device: Option<u64>,
    cached_formats: Vec<(u32, u64)>,
    pub(super) can_pipeline: bool,
    history: DamageHistory<wayland_client::protocol::wl_buffer::WlBuffer>,
    pub(super) done: bool,
    pub(super) stopped: bool,
}

impl Default for Constraints {
    fn default() -> Self {
        Self {
            session_tag: 0,
            output: None,
            size: None,
            shm: None,
            dmabuf_device: None,
            formats: Vec::new(),
            cached_valid: false,
            cached_size: None,
            cached_shm: None,
            cached_dmabuf_device: None,
            cached_formats: Vec::new(),
            can_pipeline: true,
            history: DamageHistory::default(),
            done: false,
            stopped: false,
        }
    }
}

impl Constraints {
    fn reset_live_for(&mut self, tag: u64) {
        self.session_tag = tag;
        self.size = None;
        self.shm = None;
        self.dmabuf_device = None;
        self.formats.clear();
        self.history = DamageHistory::default();
        self.done = false;
    }

    fn snapshot_cached(&mut self) {
        if self.size.is_some() && (self.shm.is_some() || !self.formats.is_empty()) {
            self.cached_valid = true;
            self.cached_size = self.size;
            self.cached_shm = self.shm;
            self.cached_dmabuf_device = self.dmabuf_device;
            self.cached_formats.clear();
            self.cached_formats.extend_from_slice(&self.formats);
        }
    }

    pub(super) fn active_size(&self) -> Option<(u32, u32)> {
        if self.done {
            self.size
        } else if self.cached_valid {
            self.cached_size
        } else {
            None
        }
    }

    pub(super) fn active_shm(&self) -> Option<wl_shm::Format> {
        if self.done {
            self.shm
        } else if self.cached_valid {
            self.cached_shm
        } else {
            None
        }
    }

    pub(super) fn active_dmabuf_device(&self) -> Option<u64> {
        if self.done {
            self.dmabuf_device
        } else if self.cached_valid {
            self.cached_dmabuf_device
        } else {
            None
        }
    }

    pub(super) fn active_formats(&self) -> &[(u32, u64)] {
        if self.done {
            &self.formats
        } else if self.cached_valid {
            &self.cached_formats
        } else {
            &[]
        }
    }

    fn choose_format_from(
        formats: &[(u32, u64)],
        bgra: bool,
        rgba: bool,
        tiled: bool,
        preferred: &[u64],
    ) -> Option<u32> {
        let mut linear = None;
        for &(format, m) in formats {
            let supported = match format {
                gbm::DRM_FORMAT_XRGB8888 | gbm::DRM_FORMAT_ARGB8888 => bgra,
                gbm::DRM_FORMAT_XBGR8888 | gbm::DRM_FORMAT_ABGR8888 => rgba,
                _ => false,
            };
            if !supported {
                continue;
            }
            if m == gbm::DRM_FORMAT_MOD_LINEAR {
                linear.get_or_insert(format);
                if !tiled {
                    break;
                }
            } else if tiled
                && (preferred.contains(&m)
                    || (preferred.is_empty()
                        && matches!(
                            m,
                            gbm::I915_FORMAT_MOD_4_TILED | gbm::I915_FORMAT_MOD_Y_TILED
                        )))
            {
                return Some(format);
            }
        }
        linear
    }

    #[cfg(test)]
    fn choose_format(&self, bgra: bool, rgba: bool, tiled: bool, preferred: &[u64]) -> Option<u32> {
        Self::choose_format_from(&self.formats, bgra, rgba, tiled, preferred)
    }
}

impl Dispatch<Session, SessionTag> for State {
    fn event(
        s: &mut Self,
        _session: &Session,
        event: session::Event,
        tag: &SessionTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let expected_tag = match *tag {
            SessionTag::Persistent(t) => t,
            SessionTag::Oneshot(id) => {
                if matches!(event, session::Event::Stopped) {
                    s.mark_ext_session_stopped(id);
                }
                return;
            }
        };
        let c = &mut s.ext;
        if c.session_tag != expected_tag {
            return;
        }
        if c.done && !matches!(event, session::Event::Done | session::Event::Stopped) {
            c.history = DamageHistory::default();
            c.done = false;
            c.formats.clear();
            c.shm = None;
            c.size = None;
            c.dmabuf_device = None;
        }
        match event {
            session::Event::BufferSize { width, height } => c.size = Some((width, height)),
            session::Event::ShmFormat {
                format: WEnum::Value(f),
            } if fourcc(f).is_some() => {
                c.shm.get_or_insert(f);
            }
            session::Event::DmabufDevice { device } => {
                if let Ok(bytes) =
                    <[u8; std::mem::size_of::<libc::dev_t>()]>::try_from(device.as_slice())
                {
                    c.dmabuf_device = Some(libc::dev_t::from_ne_bytes(bytes) as u64);
                }
            }
            session::Event::DmabufFormat { format, modifiers }
                if matches!(
                    format,
                    gbm::DRM_FORMAT_XRGB8888
                        | gbm::DRM_FORMAT_ARGB8888
                        | gbm::DRM_FORMAT_XBGR8888
                        | gbm::DRM_FORMAT_ABGR8888
                ) =>
            {
                c.formats.extend(
                    modifiers
                        .chunks_exact(8)
                        .map(|m| (format, u64::from_ne_bytes(m.try_into().unwrap()))),
                );
            }
            session::Event::Done => {
                c.done = true;
                c.snapshot_cached();
            }
            session::Event::Stopped => c.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<Frame, u64> for State {
    fn event(
        s: &mut Self,
        f: &Frame,
        event: frame::Event,
        id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !f.is_alive() {
            return;
        }
        let expected_transform = s
            .ext
            .output
            .as_ref()
            .and_then(|o| s.transforms.get(o))
            .copied()
            .unwrap_or(wl_output::Transform::Normal);
        let Some(st) = s.ext_frame_mut(*id) else {
            return;
        };
        match event {
            // Existing encoders already rotate output-native buffers. Only
            // use ext if the source has the same orientation as wl_output.
            frame::Event::Transform {
                transform: WEnum::Value(t),
            } => {
                st.failed |= t != expected_transform;
            }
            frame::Event::Transform { .. } => st.failed = true,
            frame::Event::Failed {
                reason: WEnum::Value(frame::FailureReason::BufferConstraints),
            } => st.constraints_failed = true,
            frame::Event::Failed {
                reason: WEnum::Value(frame::FailureReason::Unknown),
            } => st.unknown_failed = true,
            frame::Event::Failed { .. } => st.failed = true,
            frame::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                if x >= 0
                    && y >= 0
                    && width > 0
                    && height > 0
                    && let Some(r) =
                        DamageRect::from_xywh(x as u32, y as u32, width as u32, height as u32)
                {
                    st.damage_rect = Some(st.damage_rect.map_or(r, |old| old.union(r)));
                } else {
                    st.invalid_damage = true;
                }
            }
            frame::Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                if tv_nsec < 1_000_000_000 {
                    let sec = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                    st.presentation_time_ns = sec
                        .checked_mul(1_000_000_000)
                        .and_then(|v| v.checked_add(u64::from(tv_nsec)));
                } else {
                    st.presentation_time_ns = None;
                }
            }
            frame::Event::Ready => st.ready = true,
            _ => {}
        }
    }
}

impl Capture {
    pub(super) fn ext_concurrent_available(&self) -> bool {
        self.ext
            .as_ref()
            .is_some_and(|e| e.concurrent_enabled && e.pipeline_enabled)
    }

    pub(super) fn ext_max_inflight(&self) -> usize {
        if !self.damage
            && self.ring_len >= 3
            && self.ext_concurrent_available()
            && self.state.ext.can_pipeline
            && self.state.ext.cached_valid
        {
            2
        } else {
            1
        }
    }

    pub(super) fn ext_has_any_copied(&self) -> bool {
        self.ext
            .as_ref()
            .is_some_and(|e| e.inflight.iter().any(|j| j.copied))
    }

    pub(super) fn ext_has_uncopied(&self) -> bool {
        self.ext
            .as_ref()
            .is_some_and(|e| e.inflight.iter().any(|j| !j.copied))
    }

    pub(super) fn advertised(&self, format: u32, m: u64) -> bool {
        self.ext.is_none() || self.state.ext.active_formats().contains(&(format, m))
    }

    fn ext_reconcile_dmabuf_device(&mut self) -> bool {
        let Some(dev) = self.state.ext.active_dmabuf_device() else {
            return true;
        };
        if self.device.is_none() {
            return true;
        }
        if let Some((cached_dev, ok)) = self.ext.as_ref().and_then(|e| e.checked_dmabuf_device)
            && cached_dev == dev
        {
            return ok;
        }
        let Some(target_path) = gbm::drm_path_from_dev_t(dev)
            .and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)))
        else {
            tracing::warn!(output = %self.output_name, dev, "ext dmabuf_device has no DRM path");
            if let Some(ext) = self.ext.as_mut() {
                ext.checked_dmabuf_device = Some((dev, false));
            }
            return false;
        };
        if self.device_path.as_ref() == Some(&target_path) {
            if let Some(ext) = self.ext.as_mut() {
                ext.checked_dmabuf_device = Some((dev, true));
            }
            return true;
        }
        if self.pinned_render_node {
            tracing::warn!(
                output = %self.output_name,
                pinned = ?self.device_path,
                required = %target_path.display(),
                "ext dmabuf_device differs from PICO_SCREENCOPY_RENDER_NODE; avoiding wrong-GPU DMA-BUF"
            );
            if let Some(ext) = self.ext.as_mut() {
                ext.checked_dmabuf_device = Some((dev, false));
            }
            return false;
        }
        if self.ext_has_any_copied() {
            return true;
        }
        match GbmDevice::open_for_dev(Some(dev)) {
            Ok(new_dev) => {
                tracing::info!(
                    output = %self.output_name,
                    old = ?self.device_path,
                    new = %target_path.display(),
                    "switching screencopy GBM device to ext dmabuf_device"
                );
                self.device = Some(new_dev);
                self.device_path = Some(target_path.clone());
                self.buffers = [None, None, None];
                self.state.ext.history = DamageHistory::default();
                self.previous = false;
                self.held_slot = None;
                if self.encoder_node.as_ref() != Some(&target_path) {
                    self.prefer_tiled = false;
                    self.preferred_modifiers.clear();
                }
                if let Some(ext) = self.ext.as_mut() {
                    ext.checked_dmabuf_device = Some((dev, true));
                }
                true
            }
            Err(err) => {
                tracing::warn!(
                    output = %self.output_name,
                    %err,
                    required = %target_path.display(),
                    "failed to open ext dmabuf_device"
                );
                if let Some(ext) = self.ext.as_mut() {
                    ext.checked_dmabuf_device = Some((dev, false));
                }
                false
            }
        }
    }

    pub(super) fn populate_ext_specs(&mut self) -> bool {
        let Some((width, height)) = self.state.ext.active_size() else {
            return false;
        };
        if !self.ext_reconcile_dmabuf_device() {
            self.state.dma = None;
            return false;
        }
        self.state.shm = self.state.ext.active_shm().and_then(|format| {
            Some(ShmSpec {
                width,
                height,
                format,
                stride: width.checked_mul(4)?,
            })
        });
        self.state.dma = Constraints::choose_format_from(
            self.state.ext.active_formats(),
            self.linear_bgra,
            self.linear_rgba,
            self.prefer_tiled,
            &self.preferred_modifiers,
        )
        .map(|fourcc| DmaSpec {
            width,
            height,
            fourcc,
        });
        if self.device.is_some() && self.manager.is_some() {
            self.state.dma.is_some()
        } else {
            self.state.shm.is_some() || (self.state.dma.is_some() && self.device.is_some())
        }
    }

    pub(super) fn ext_slot_compatible(&self, slot: usize) -> bool {
        let Some(buf) = &self.buffers[slot] else {
            return false;
        };
        if let Some(spec) = self.state.dma
            && self.device.is_some()
            && match spec.fourcc {
                gbm::DRM_FORMAT_XRGB8888 | gbm::DRM_FORMAT_ARGB8888 => self.linear_bgra,
                gbm::DRM_FORMAT_XBGR8888 | gbm::DRM_FORMAT_ABGR8888 => self.linear_rgba,
                _ => false,
            }
        {
            matches!(buf, Buffer::Dma(d) if d.spec == spec && self.advertised(spec.fourcc, d.bo.modifier))
        } else if let Some(spec) = self.state.shm {
            matches!(buf, Buffer::Shm(s) if s.spec == spec)
        } else {
            false
        }
    }

    pub(super) fn next_ext_slot(&self) -> Option<usize> {
        let ext = self.ext.as_ref()?;
        if self.ring_len >= 3 && self.ext_max_inflight() >= 2 {
            for offset in 0..self.ring_len {
                let s = (self.next_submit + offset) % self.ring_len;
                if self.held_slot == Some(s) {
                    continue;
                }
                if ext.inflight.iter().any(|j| j.slot == s) {
                    continue;
                }
                return Some(s);
            }
            None
        } else if ext.inflight.is_empty() {
            Some(self.slot)
        } else {
            None
        }
    }

    pub(super) fn start_ext_job(
        &mut self,
        slot: usize,
        allow_alloc: bool,
        before_copy: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<bool> {
        let wait = self.damage && will_wait_for_damage(self.previous, self.followups);
        let qh = self.queue.handle();
        let can_pipeline = self
            .ext
            .as_ref()
            .is_some_and(|e| e.can_speculative_pipeline(&self.state));
        if !wait && can_pipeline {
            if !self.populate_ext_specs() {
                if self.fallback("incompatible cached ext session") {
                    return Ok(false);
                }
                bail!(
                    "{}",
                    crate::i18n::tr(
                        "compositor rejected screencopy frame",
                        "合成器拒绝屏幕采集帧"
                    )
                );
            }
            if !allow_alloc && !self.ext_slot_compatible(slot) {
                return Ok(false);
            }
            before_copy(slot)?;
            if let Err(err) = self.select_buffer_for(slot) {
                if self.fallback(&err.to_string()) {
                    return Ok(false);
                }
                return Err(err);
            }
            let buf = self.buffers[slot].as_ref().unwrap();
            let (w, h) = match buf {
                Buffer::Shm(b) => (b.spec.width, b.spec.height),
                Buffer::Dma(b) => (b.spec.width, b.spec.height),
            };
            let buffer = buf.wl().clone();
            let damage_copy = self.damage && wait_for_damage(self.previous, &mut self.followups);
            let now = Instant::now();
            let ext = self.ext.as_mut().unwrap();
            // In continuous mode there are no damage-wait frames, so drop any
            // idle persistent session rather than letting the compositor track damage for it.
            if !self.damage {
                ext.drop_persistent();
            }
            let id = ext.alloc_frame_id();
            self.state.insert_ext_frame(id);
            let (session, frame) = ext.create_oneshot(id, &qh);
            frame.attach_buffer(&buffer);
            frame.damage_buffer(0, 0, w as i32, h as i32);
            frame.capture();
            ext.inflight.push_back(InFlight {
                id,
                slot,
                session: Some(session),
                frame,
                pending_since: now,
                damage_copy,
                is_oneshot: true,
                copied: true,
                pipelined: true,
            });
            self.next_submit = (slot + 1) % self.ring_len.max(1);
            self.pending_since = now;
            self.request_slot = advance_slot(self.request_slot, self.interval, now);
            self.conn.flush()?;
            return Ok(true);
        }

        // Persistent session path (damage wait, initial constraint discovery,
        // or compositor that declined speculative pipelining).
        let ext = self.ext.as_mut().unwrap();
        if !wait && ext.used_persistent {
            ext.drop_persistent();
        }
        let session = ext.ensure_persistent(&mut self.state, &qh).clone();
        let id = ext.alloc_frame_id();
        self.state.insert_ext_frame(id);
        let frame = session.create_frame(&qh, id);
        let now = Instant::now();
        ext.inflight.push_back(InFlight {
            id,
            slot,
            session: None,
            frame,
            pending_since: now,
            damage_copy: false,
            is_oneshot: false,
            copied: false,
            pipelined: false,
        });
        self.next_submit = (slot + 1) % self.ring_len.max(1);
        self.pending_since = now;
        self.request_slot = advance_slot(self.request_slot, self.interval, now);
        self.state.enumerated = self.state.ext.done;
        self.conn.flush()?;
        Ok(true)
    }

    pub(super) fn submit_ext_uncopied(
        &mut self,
        allow_alloc: bool,
        before_copy: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<bool> {
        let Some(idx) = self
            .ext
            .as_ref()
            .and_then(|e| e.inflight.iter().position(|j| !j.copied))
        else {
            return Ok(false);
        };
        if !self.state.ext.done {
            return Ok(false);
        }
        if !self.populate_ext_specs() {
            if self.fallback("incompatible ext session") {
                return Ok(false);
            }
            bail!(
                "{}",
                crate::i18n::tr(
                    "compositor rejected screencopy frame",
                    "合成器拒绝屏幕采集帧"
                )
            );
        }
        let slot = self.ext.as_ref().unwrap().inflight[idx].slot;
        if !allow_alloc && !self.ext_slot_compatible(slot) {
            return Ok(false);
        }
        before_copy(slot)?;
        if let Err(err) = self.select_buffer_for(slot) {
            if self.fallback(&err.to_string()) {
                return Ok(false);
            }
            return Err(err);
        }
        let buf = self.buffers[slot].as_ref().unwrap();
        let (w, h) = match buf {
            Buffer::Shm(b) => (b.spec.width, b.spec.height),
            Buffer::Dma(b) => (b.spec.width, b.spec.height),
        };
        let buffer = buf.wl();
        let damage_copy = self.damage && wait_for_damage(self.previous, &mut self.followups);
        let repair = self.state.ext.history.repair(slot, buffer, w, h);
        let job = &mut self.ext.as_mut().unwrap().inflight[idx];
        job.frame.attach_buffer(buffer);
        if let Some(r) = repair {
            job.frame.damage_buffer(
                r.x0 as i32,
                r.y0 as i32,
                (r.x1 - r.x0) as i32,
                (r.y1 - r.y0) as i32,
            );
        }
        job.frame.capture();
        job.damage_copy = damage_copy;
        job.copied = true;
        self.damage_copy = damage_copy;
        self.conn.flush()?;
        Ok(true)
    }

    pub(super) fn check_ext_failures(&mut self) -> Result<bool> {
        let Some(ext) = self.ext.as_ref() else {
            return Ok(false);
        };
        if self.state.ext.stopped {
            if self.fallback("ext session stopped") {
                return Ok(true);
            }
            bail!(
                "{}",
                crate::i18n::tr(
                    "compositor rejected screencopy frame",
                    "合成器拒绝屏幕采集帧"
                )
            );
        }
        let mut constraints_hit = None;
        let mut unknown_hit = false;
        let mut hard_fail = false;
        for job in &ext.inflight {
            if let Some(st) = self.state.ext_frame(job.id) {
                if st.failed {
                    hard_fail = true;
                    break;
                }
                if st.constraints_failed {
                    constraints_hit = Some(constraints_hit.unwrap_or(false) || job.pipelined);
                } else if st.unknown_failed {
                    unknown_hit = true;
                }
            }
        }
        if hard_fail {
            if self.fallback("frame rejected or incompatible session") {
                return Ok(true);
            }
            bail!(
                "{}",
                crate::i18n::tr(
                    "compositor rejected screencopy frame",
                    "合成器拒绝屏幕采集帧"
                )
            );
        }
        if let Some(was_pipelined) = constraints_hit {
            let ext = self.ext.as_mut().unwrap();
            ext.constraints_retries = ext.constraints_retries.saturating_add(1);
            if ext.constraints_retries > 2 {
                if self.fallback("repeated ext buffer_constraints failure") {
                    return Ok(true);
                }
                bail!(
                    "{}",
                    crate::i18n::tr(
                        "compositor rejected screencopy frame",
                        "合成器拒绝屏幕采集帧"
                    )
                );
            }
            if was_pipelined {
                tracing::debug!(output = %self.output_name, "ext compositor rejected pipelined buffer constraints; switching to wait-done");
                self.state.ext.can_pipeline = false;
            }
            // Cancel all inflight ext frames and renegotiate fresh constraints.
            for job in ext.inflight.drain(..) {
                let st = self.state.take_ext_frame(job.id);
                let finished = st.is_some_and(|s| {
                    s.ready || s.failed || s.unknown_failed || s.constraints_failed
                });
                if job.copied && !finished {
                    self.buffers[job.slot] = None;
                }
                job.destroy();
            }
            ext.drop_prefetched();
            ext.drop_persistent();
            ext.checked_dmabuf_device = None;
            self.state.ext.done = false;
            self.state.ext.cached_valid = false;
            self.state.enumerated = false;
            self.sync_ring_len();
            let _ = self.conn.flush();
            return Ok(true);
        }
        if unknown_hit {
            let ext = self.ext.as_mut().unwrap();
            ext.unknown_retries = ext.unknown_retries.saturating_add(1);
            if ext.unknown_retries > 2 {
                if self.fallback("repeated ext unknown failure") {
                    return Ok(true);
                }
                bail!(
                    "{}",
                    crate::i18n::tr(
                        "compositor rejected screencopy frame",
                        "合成器拒绝屏幕采集帧"
                    )
                );
            }
            tracing::debug!(
                output = %self.output_name,
                retry = ext.unknown_retries,
                "transient ext capture failure (unknown); retrying"
            );
            for job in ext.inflight.drain(..) {
                let st = self.state.take_ext_frame(job.id);
                let finished = st.is_some_and(|s| {
                    s.ready || s.failed || s.unknown_failed || s.constraints_failed
                });
                if job.copied && !finished {
                    self.buffers[job.slot] = None;
                } else if job.is_oneshot {
                    self.state.ext.history.invalidate_slot(job.slot);
                }
                job.destroy();
            }
            ext.drop_prefetched();
            ext.drop_persistent();
            ext.checked_dmabuf_device = None;
            self.state.ext.done = false;
            self.state.enumerated = false;
            let _ = self.conn.flush();
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn finish_ext_front(&mut self) -> Option<usize> {
        let ready = self
            .ext
            .as_ref()?
            .inflight
            .front()
            .and_then(|j| self.state.ext_frame(j.id).map(|s| s.ready))
            .unwrap_or(false);
        if !ready {
            return None;
        }
        let job = self.ext.as_mut()?.inflight.pop_front()?;
        let job_id = job.id;
        let job_slot = job.slot;
        let job_pending_since = job.pending_since;
        let job_damage_copy = job.damage_copy;
        let job_is_oneshot = job.is_oneshot;
        let st = self.state.take_ext_frame(job_id).unwrap_or_default();
        job.destroy();
        let now = Instant::now();
        let present = st
            .presentation_time_ns
            .and_then(|pt_ns| monotonic_ns().and_then(|mono| presentation_instant(pt_ns, mono, now)));
        if job_damage_copy
            && let Some(lead) = &mut self.lead
            && let Some(base) = native_vblank_guard(self.fps, self.output_refresh_mhz)
        {
            let (anchor_prev, anchor_now) = if present.is_some() && self.last_present.is_some() {
                (
                    vblank_anchor(self.last_present, self.last_ready, base),
                    vblank_anchor(present, Some(now), base),
                )
            } else {
                (self.last_ready, Some(now))
            };
            if let (Some(prev), Some(curr)) = (anchor_prev, anchor_now) {
                lead.observe(
                    base,
                    job_pending_since.saturating_duration_since(prev),
                    curr.saturating_duration_since(prev),
                );
            }
        }
        self.last_ready = Some(now);
        self.last_present = present;
        if crate::media::timing::enabled() {
            let stage = if job_damage_copy {
                "capture_damage_wait"
            } else {
                "capture"
            };
            self.timing[usize::from(job_damage_copy)].record(
                stage,
                &self.output_name,
                0,
                now.duration_since(job_pending_since).as_micros() as u64,
            );
        }
        if job_damage_copy
            && now.saturating_duration_since(job_pending_since) < self.interval * 2
            && let Some(left) = self.followups.as_mut()
        {
            *left = 0;
        }
        let damage = st.damage_rect.filter(|_| !st.invalid_damage);
        let ext = self.ext.as_mut().unwrap();
        ext.constraints_retries = 0;
        ext.unknown_retries = 0;
        ext.last_damage_rect = damage.filter(|_| self.partial_damage && job_damage_copy);
        if job_is_oneshot {
            if self.partial_damage && self.damage {
                self.state.ext.history.invalidate_slot(job_slot);
            }
            // Release the finished session promptly when no other job will drive a flush.
            if ext.inflight.is_empty() {
                let _ = self.conn.flush();
            }
        } else {
            ext.used_persistent = true;
            if self.partial_damage && self.damage {
                let buffer = self.buffers[job_slot].as_ref().unwrap().wl().clone();
                self.state.ext.history.ready(job_slot, buffer, damage);
            }
        }
        self.damage_copy = job_damage_copy;
        self.previous = true;
        self.held_slot = Some(job_slot);
        self.slot = advance_ring_slot(job_slot, self.ring_len);
        Some(job_slot)
    }

    pub(super) fn fallback(&mut self, reason: &str) -> bool {
        if self.ext.is_none() || self.manager.is_none() {
            return false;
        }
        tracing::warn!(output=%self.output_name,reason,"ext-image-copy-capture unavailable; switching to wlr-screencopy v3");
        if let Some(mut ext) = self.ext.take() {
            for job in ext.inflight.drain(..) {
                let st = self.state.take_ext_frame(job.id);
                let finished = st.is_some_and(|s| {
                    s.ready || s.failed || s.unknown_failed || s.constraints_failed
                });
                if job.copied && !finished {
                    // A timed-out compositor may still hold this slot. Never hand
                    // the same storage to a second capture protocol.
                    self.buffers[job.slot] = None;
                }
                job.destroy();
            }
            ext.drop_prefetched();
            ext.drop_persistent();
        }
        self.state.ext = Constraints::default();
        self.state.ext_frames = Default::default();
        self.previous = false;
        self.copied = false;
        self.damage_copy = false;
        self.last_present = None;
        self.held_slot = None;
        self.next_submit = 0;
        self.ring_len = self.ring_len.min(2);
        self.buffers[2] = None;
        self.slot = self.slot % self.ring_len.max(1);
        self.state.failed = false;
        self.state.ready = false;
        self.state.enumerated = false;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gbm::{DRM_FORMAT_XBGR8888 as RGBA, DRM_FORMAT_XRGB8888 as BGRA};

    #[test]
    fn dma_must_match_both_encoder_and_session() {
        let c = Constraints {
            formats: vec![(BGRA, 77), (RGBA, 0)],
            ..Default::default()
        };
        assert_eq!(c.choose_format(true, false, false, &[]), None);
        assert_eq!(c.choose_format(true, false, true, &[78]), None);
        assert_eq!(c.choose_format(true, true, true, &[77]), Some(BGRA));
        assert_eq!(c.choose_format(false, true, true, &[77]), Some(RGBA));
        assert_eq!(c.choose_format(false, false, true, &[77]), None);
    }

    #[test]
    fn tiled_preference_does_not_depend_on_advertisement_order() {
        let c = Constraints {
            formats: vec![(BGRA, 0), (RGBA, gbm::I915_FORMAT_MOD_Y_TILED)],
            ..Default::default()
        };
        assert_eq!(c.choose_format(true, true, true, &[]), Some(RGBA));
        assert_eq!(c.choose_format(true, true, false, &[]), Some(BGRA));
    }

    #[test]
    fn only_repair_missed_damage_on_reused_buffers() {
        let mut history = DamageHistory::default();
        let full = DamageRect::from_xywh(0, 0, 1920, 1080);
        let repair = |h: &DamageHistory<u32>, slot, id| h.repair(slot, &id, 1920, 1080);
        assert_eq!(repair(&history, 0, 1), full);
        history.ready(0, 1, full);
        assert_eq!(repair(&history, 0, 1), None);
        assert_eq!(repair(&history, 0, 2), full);
        let patch = DamageRect::from_xywh(4, 5, 16, 20);
        history.ready(1, 3, patch);
        assert_eq!(repair(&history, 0, 1), patch);
        history.ready(1, 3, DamageRect::from_xywh(0, 0, 8, 8));
        assert_eq!(repair(&history, 0, 1), DamageRect::from_xywh(0, 0, 20, 25));
        // A oneshot capture into slot 0 invalidates only slot 0 while keeping slot 1.
        history.invalidate_slot(0);
        assert_eq!(repair(&history, 0, 1), full);
        assert_eq!(repair(&history, 1, 3), None);
        history.ready(0, 1, full);
        history.ready(1, 3, None);
        assert_eq!(repair(&history, 0, 1), full);
        history.ready(0, 1, full);
        history.ready(1, 3, DamageRect::from_xywh(1919, 0, 10, 10));
        assert_eq!(repair(&history, 0, 1), full);
    }

    #[test]
    fn presentation_time_and_anchor_reject_invalid_or_stale_clocks() {
        let now = Instant::now();
        let mono = 1_000_000_000u64;
        assert_eq!(presentation_instant(0, mono, now), None);
        assert_eq!(presentation_instant(mono - 300_000_000, mono, now), None);
        assert_eq!(presentation_instant(mono + 100_000_000, mono, now), None);
        let pt = presentation_instant(mono - 1_500_000, mono, now).unwrap();
        assert_eq!(now.duration_since(pt), Duration::from_micros(1500));
        let guard = Duration::from_micros(4500);
        assert_eq!(vblank_anchor(Some(pt), Some(now), guard), Some(pt));
        let old = now - Duration::from_millis(10);
        assert_eq!(vblank_anchor(Some(old), Some(now), guard), Some(now));
        let future = presentation_instant(mono + 2_000_000, mono, now).unwrap();
        assert_eq!(future.duration_since(now), Duration::from_micros(2000));
        assert_eq!(vblank_anchor(Some(future), None, guard), Some(future));
        // Predicted scanout within one period steps back to V_{k-1} so anchor + guard precedes V_k.
        let period = guard * 4 / 3;
        assert_eq!(
            vblank_anchor(Some(future), Some(now), guard),
            Some(future - period)
        );
        // A future timestamp beyond one period falls back to Ready.
        let too_far = now + period + Duration::from_micros(500);
        assert_eq!(vblank_anchor(Some(too_far), Some(now), guard), Some(now));
    }

    #[test]
    fn cached_constraints_survive_live_reset_until_new_done() {
        let mut c = Constraints {
            size: Some((2560, 1600)),
            shm: Some(wl_shm::Format::Xrgb8888),
            dmabuf_device: Some(0xE280),
            formats: vec![(BGRA, gbm::I915_FORMAT_MOD_Y_TILED)],
            done: true,
            ..Default::default()
        };
        c.snapshot_cached();
        c.reset_live_for(2);
        assert!(!c.done);
        assert_eq!(c.active_size(), Some((2560, 1600)));
        assert_eq!(c.active_dmabuf_device(), Some(0xE280));
        assert_eq!(c.active_formats(), &[(BGRA, gbm::I915_FORMAT_MOD_Y_TILED)]);
        c.size = Some((1920, 1200));
        c.dmabuf_device = Some(0xE281);
        c.formats.push((RGBA, 0));
        c.done = true;
        c.snapshot_cached();
        assert_eq!(c.active_size(), Some((1920, 1200)));
        assert_eq!(c.active_dmabuf_device(), Some(0xE281));
        assert_eq!(c.active_formats(), &[(RGBA, 0)]);
    }

    #[test]
    fn triple_slot_damage_history_tracks_all_three_buffers() {
        let mut history = DamageHistory::default();
        let full = DamageRect::from_xywh(0, 0, 1920, 1080);
        let p1 = DamageRect::from_xywh(0, 0, 10, 10);
        let p2 = DamageRect::from_xywh(20, 20, 10, 10);
        history.ready(0, 10, full);
        history.ready(1, 20, p1);
        history.ready(2, 30, p2);
        assert_eq!(history.repair(0, &10, 1920, 1080), DamageRect::from_xywh(0, 0, 30, 30));
        assert_eq!(history.repair(1, &20, 1920, 1080), p2);
        assert_eq!(history.repair(2, &30, 1920, 1080), None);
        history.invalidate_slot(1);
        assert_eq!(history.repair(1, &20, 1920, 1080), full);
        assert_eq!(history.repair(2, &30, 1920, 1080), None);
    }

    #[test]
    fn snapshot_cached_requires_size_and_a_usable_format() {
        let mut c = Constraints {
            size: Some((1920, 1080)),
            done: true,
            ..Default::default()
        };
        c.snapshot_cached();
        assert!(!c.cached_valid);
        c.shm = Some(wl_shm::Format::Xrgb8888);
        c.snapshot_cached();
        assert!(c.cached_valid);
        let mut d = Constraints {
            size: Some((1920, 1080)),
            formats: vec![(BGRA, 0)],
            done: true,
            ..Default::default()
        };
        d.snapshot_cached();
        assert!(d.cached_valid);
    }

    #[test]
    fn ext_frame_failure_flags_distinguish_unknown_and_constraints() {
        let mut s = State::default();
        s.insert_ext_frame(7);
        s.insert_ext_frame(8);
        s.ext_frame_mut(7).unwrap().unknown_failed = true;
        s.ext_frame_mut(8).unwrap().constraints_failed = true;
        assert!(s.ext_frame(7).unwrap().unknown_failed);
        assert!(!s.ext_frame(7).unwrap().failed);
        assert!(s.ext_frame(8).unwrap().constraints_failed);
        assert!(!s.ext_frame(8).unwrap().unknown_failed);
        s.mark_ext_session_stopped(7);
        assert!(s.ext_frame(7).unwrap().failed);
        s.ext_frame_mut(8).unwrap().ready = true;
        s.mark_ext_session_stopped(8);
        assert!(!s.ext_frame(8).unwrap().failed);
        assert!(s.take_ext_frame(7).is_some());
        assert!(s.ext_frame(7).is_none());
    }
}