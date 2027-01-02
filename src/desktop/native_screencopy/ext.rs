//! Output capture with session-scoped constraints and one outstanding frame.
use super::*;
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

pub(super) struct Ext {
    manager: Manager,
    source: Source,
    session: Option<Session>,
}

impl Ext {
    pub(super) fn bind(
        globals: &GlobalList,
        qh: &QueueHandle<State>,
        output: &wl_output::WlOutput,
    ) -> Option<Self> {
        let sources = globals.bind::<Sources, _, _>(qh, 1..=1, ()).ok()?;
        let manager = globals.bind::<Manager, _, _>(qh, 1..=1, ()).ok()?;
        let source = sources.create_source(output, qh, ());
        sources.destroy();
        Some(Self {
            manager,
            source,
            session: None,
        })
    }

    pub(super) fn begin(&mut self, s: &mut State, qh: &QueueHandle<State>, wait: bool) -> Frame {
        // Only the first capture in a session guarantees a frame on a static
        // desktop. Continuous capture and forced QSV followups need that guarantee.
        if !wait && let Some(old) = self.session.take() {
            old.destroy();
        }
        let session = self.session.get_or_insert_with(|| {
            // Keep storage, never the previous session's constraints.
            let mut formats = std::mem::take(&mut s.ext.formats);
            formats.clear();
            s.ext = Constraints {
                formats,
                ..Default::default()
            };
            self.manager
                .create_session(&self.source, Options::PaintCursors, qh, ())
        });
        s.ext.session = Some(session.clone());
        session.create_frame(qh, ())
    }
}
impl Drop for Ext {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.destroy();
        }
        self.source.destroy();
        self.manager.destroy();
    }
}

// A slot is reusable only after Ready, in this same session and
// constraint generation, with the exact same wl_buffer.
struct DamageHistory<B>([Option<(B, Option<DamageRect>)>; 2]);

impl<B> Default for DamageHistory<B> {
    fn default() -> Self {
        Self([None, None])
    }
}
impl<B: PartialEq> DamageHistory<B> {
    fn ready(&mut self, slot: usize, buffer: B, damage: Option<DamageRect>) {
        let other = &mut self.0[1 - slot];
        match damage {
            Some(r) => {
                if let Some((_, pending)) = other {
                    *pending = Some(pending.map_or(r, |old| old.union(r)));
                }
            }
            None => *other = None,
        }
        self.0[slot] = Some((buffer, None));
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

#[derive(Default)]
pub(super) struct Constraints {
    session: Option<Session>,
    output: Option<wl_output::WlOutput>,
    size: Option<(u32, u32)>,
    shm: Option<wl_shm::Format>,
    formats: Vec<(u32, u64)>,
    history: DamageHistory<wayland_client::protocol::wl_buffer::WlBuffer>,
    done: bool,
    pub(super) stopped: bool,
}

impl Constraints {
    fn choose_format(&self, bgra: bool, rgba: bool, tiled: bool, preferred: &[u64]) -> Option<u32> {
        let mut linear = None;
        for &(format, m) in &self.formats {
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
}

impl Dispatch<Session, ()> for State {
    fn event(
        s: &mut Self,
        session: &Session,
        event: session::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let c = &mut s.ext;
        if c.session.as_ref() != Some(session) {
            return;
        }
        if c.done {
            c.history = DamageHistory::default();
            c.done = false;
            c.formats.clear();
            c.shm = None;
            c.size = None;
        }
        match event {
            session::Event::BufferSize { width, height } => c.size = Some((width, height)),
            session::Event::ShmFormat {
                format: WEnum::Value(f),
            } if fourcc(f).is_some() => {
                c.shm.get_or_insert(f);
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
            session::Event::Done => c.done = true,
            session::Event::Stopped => c.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<Frame, ()> for State {
    fn event(
        s: &mut Self,
        f: &Frame,
        event: frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !f.is_alive() {
            return;
        }
        match event {
            // Existing encoders already rotate output-native buffers. Only
            // use ext if the source has the same orientation as wl_output.
            frame::Event::Transform {
                transform: WEnum::Value(t),
            } => {
                let expected = s
                    .ext
                    .output
                    .as_ref()
                    .and_then(|o| s.transforms.get(o))
                    .copied()
                    .unwrap_or(wl_output::Transform::Normal);
                s.failed |= t != expected;
            }
            frame::Event::Transform { .. } | frame::Event::Failed { .. } => s.failed = true,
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
                    s.damage_rect = Some(s.damage_rect.map_or(r, |old| old.union(r)));
                } else {
                    s.invalid_damage = true;
                }
            }
            frame::Event::Ready => s.ready = true,
            _ => {}
        }
    }
}

impl Capture {
    fn refresh_ext(&mut self) {
        if self.ext.is_none() {
            return;
        }
        let s = &mut self.state;
        let c = &s.ext;
        s.failed |= c.stopped;
        s.enumerated = c.done;
        if !c.done || self.copied {
            return;
        }
        let Some((width, height)) = c.size else {
            s.failed = true;
            return;
        };
        s.shm = c.shm.and_then(|format| {
            Some(ShmSpec {
                width,
                height,
                format,
                stride: width.checked_mul(4)?,
            })
        });
        s.dma = c
            .choose_format(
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
        // Don't silently downgrade a hardware path to CPU copies if wlr can still supply DMA-BUF.
        s.failed |= if self.device.is_some() && self.manager.is_some() {
            s.dma.is_none()
        } else {
            s.shm.is_none() && (s.dma.is_none() || self.device.is_none())
        };
    }

    pub(super) fn advertised(&self, format: u32, m: u64) -> bool {
        self.ext.is_none() || self.state.ext.formats.contains(&(format, m))
    }
}

pub(super) enum Pending {
    Ext(Frame),
    Wlr(ZwlrScreencopyFrameV1),
}
impl Pending {
    pub(super) fn destroy(self) {
        match self {
            Self::Ext(f) => f.destroy(),
            Self::Wlr(f) => f.destroy(),
        }
    }
}

impl Capture {
    pub(super) fn begin_frame(&mut self) -> bool {
        let qh = self.queue.handle();
        let prefetched = self.prefetched.is_some();
        self.pending = Some(if let Some(ext) = &mut self.ext {
            let wait = self.damage && will_wait_for_damage(self.previous, self.followups);
            let frame = ext.begin(&mut self.state, &qh, wait);
            self.state.ext.output = Some(self.output.clone());
            Pending::Ext(frame)
        } else {
            Pending::Wlr(self.prefetched.take().unwrap_or_else(|| {
                self.manager
                    .as_ref()
                    .unwrap()
                    .capture_output(1, &self.output, &qh, ())
            }))
        });
        // Only decide whether to poll here. Select formats once, after
        // dispatching any queued constraint changes in frame_rejected.
        if self.ext.is_some() {
            self.state.enumerated = self.state.ext.done;
        }
        prefetched
    }

    pub(super) fn frame_rejected(&mut self) -> Result<bool> {
        self.refresh_ext();
        if !self.state.failed {
            return Ok(false);
        }
        if self.fallback("frame rejected or incompatible session") {
            return Ok(true);
        }
        bail!(
            "{}",
            crate::i18n::tr(
                "compositor rejected screencopy frame",
                "合成器拒绝屏幕采集帧"
            )
        )
    }

    pub(super) fn submit(&mut self) -> Result<()> {
        if let Err(err) = self.select_buffer() {
            if self.fallback(&err.to_string()) {
                return Ok(());
            }
            return Err(err);
        }
        let buf = self.buffers[self.slot].as_ref().unwrap();
        let buffer = buf.wl();
        self.damage_copy = self.damage && wait_for_damage(self.previous, &mut self.followups);
        match self.pending.as_ref().unwrap() {
            Pending::Wlr(f) if self.damage_copy => f.copy_with_damage(buffer),
            Pending::Wlr(f) => f.copy(buffer),
            Pending::Ext(f) => {
                let (w, h) = match buf {
                    Buffer::Shm(b) => (b.spec.width, b.spec.height),
                    Buffer::Dma(b) => (b.spec.width, b.spec.height),
                };
                f.attach_buffer(buffer);
                // The compositor adds current source damage. Supply only
                // changes missed by this slot since it was last captured.
                if let Some(r) = self.state.ext.history.repair(self.slot, buffer, w, h) {
                    f.damage_buffer(
                        r.x0 as i32,
                        r.y0 as i32,
                        (r.x1 - r.x0) as i32,
                        (r.y1 - r.y0) as i32,
                    );
                }
                f.capture();
            }
        }
        self.copied = true;
        self.conn.flush()?;
        Ok(())
    }

    pub(super) fn record_ext_damage(&mut self) {
        if self.ext.is_none() || !self.partial_damage || !self.damage {
            return;
        }
        let damage = self
            .state
            .damage_rect
            .filter(|_| !self.state.invalid_damage);
        let buffer = self.buffers[self.slot].as_ref().unwrap().wl().clone();
        self.state.ext.history.ready(self.slot, buffer, damage);
    }

    pub(super) fn fallback(&mut self, reason: &str) -> bool {
        if self.ext.is_none() || self.manager.is_none() {
            return false;
        }
        tracing::warn!(output=%self.output_name,reason,"ext-image-copy-capture unavailable; switching to wlr-screencopy v3");
        if let Some(p) = self.pending.take() {
            p.destroy();
        }
        if self.copied {
            // A timed-out compositor may still hold this slot. Never hand
            // the same storage to a second capture protocol.
            self.buffers[self.slot] = None;
        }
        self.ext = None;
        self.state.ext = Constraints::default();
        self.previous = false;
        self.copied = false;
        self.damage_copy = false;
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
        let repair = |h: &DamageHistory<u32>, id| h.repair(0, &id, 1920, 1080);
        assert_eq!(repair(&history, 1), full);
        history.ready(0, 1, full);
        assert_eq!(repair(&history, 1), None);
        assert_eq!(repair(&history, 2), full);
        let patch = DamageRect::from_xywh(4, 5, 16, 20);
        history.ready(1, 3, patch);
        assert_eq!(repair(&history, 1), patch);
        history.ready(1, 3, DamageRect::from_xywh(0, 0, 8, 8));
        assert_eq!(repair(&history, 1), DamageRect::from_xywh(0, 0, 20, 25));
        history.ready(1, 3, None);
        assert_eq!(repair(&history, 1), full);
        history.ready(0, 1, full);
        history.ready(1, 3, DamageRect::from_xywh(1919, 0, 10, 10));
        assert_eq!(repair(&history, 1), full);
    }
}
