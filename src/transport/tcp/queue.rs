use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use super::{
    LinkSample, MAX_KEYFRAME_BYTES, MAX_PER_CHANNEL_VIDEO_BYTES, MAX_PER_CHANNEL_VIDEO_PACKETS,
    STALE_VIDEO_AGE, TcpInfoSnapshot, VideoNetworkFeedback, WriteWindow, desktop_frame_age,
};
use crate::transport::OutboundPacket;


pub(super) struct QueuedVideoPacket {
    pub(super) pkt: OutboundPacket,
    pub(super) mate: Option<OutboundPacket>,
    pub(super) enqueued_at: Instant,
    pub(super) max_age: Duration,
    pub(super) is_keyframe: bool,
}

impl QueuedVideoPacket {
    pub(super) fn packet_count(&self) -> usize {
        1 + usize::from(self.mate.is_some())
    }

    pub(super) fn payload_bytes(&self) -> usize {
        self.pkt.total_len() + self.mate.as_ref().map_or(0, OutboundPacket::total_len)
    }
}

#[derive(Default)]
pub(super) struct ChannelVideoState {
    // Allocate only for channels that have actually blocked a producer.
    pub(super) drained: Option<Arc<std::sync::Condvar>>,
    pub(super) items: VecDeque<QueuedVideoPacket>,
    total_bytes: usize,
    keyframe_gated: bool,
    awaiting_keyframe: bool,
    pub(super) dropped: u64,
    native_desktop: bool,
    desktop: bool,
    recent: WriteWindow,
}

impl ChannelVideoState {
    fn notify_drained(&self) {
        if let Some(cv) = &self.drained {
            cv.notify_all();
        }
    }
}

#[derive(Default)]
pub(super) struct VideoQueueInner {
    pub(super) channels: Vec<(u8, ChannelVideoState)>,
    pub(super) rr_order: VecDeque<u8>,
    // The left queue owns both packets. Write telemetry remains per wire channel.
    pub(super) stereo_channels: Option<[u8; 2]>,
    link: LinkSample,
}

impl VideoQueueInner {
    pub(super) fn channel(&self, ch: u8) -> Option<&ChannelVideoState> {
        self.channels.iter().find(|(id, _)| *id == ch).map(|(_, st)| st)
    }

    pub(super) fn channel_mut(&mut self, ch: u8) -> Option<&mut ChannelVideoState> {
        self.channels.iter_mut().find(|(id, _)| *id == ch).map(|(_, st)| st)
    }

    fn channel_or_insert(&mut self, ch: u8) -> &mut ChannelVideoState {
        if let Some(pos) = self.channels.iter().position(|(id, _)| *id == ch) {
            return &mut self.channels[pos].1;
        }
        self.channels.push((ch, ChannelVideoState::default()));
        &mut self.channels.last_mut().unwrap().1
    }

    fn reset_channel(&mut self, ch: u8) {
        if let Some(st) = self.channel_mut(ch) {
            *st = ChannelVideoState::default();
        } else {
            self.channels.push((ch, ChannelVideoState::default()));
        }
    }

    pub(super) fn has_pending(&self) -> bool {
        self.channels.iter().any(|(_, s)| !s.items.is_empty())
    }

    fn ensure_rr(&mut self, channel: u8) {
        if !self.rr_order.contains(&channel) {
            self.rr_order.push_back(channel);
        }
    }

    pub(super) fn clear_channel(&mut self, channel: u8, mark_awaiting_kf: bool) -> (usize, usize, u64) {
        let Some(state) = self.channel_mut(channel) else {
            return (0, 0, 0);
        };
        let count = state.items.iter().map(QueuedVideoPacket::packet_count).sum::<usize>();
        let oldest_ms = state
            .items
            .front()
            .map(|q| Instant::now().saturating_duration_since(q.enqueued_at).as_millis() as u64)
            .unwrap_or(0);
        let bytes = state.total_bytes;
        state.items.clear();
        state.total_bytes = 0;
        if count > 0 { state.notify_drained(); }
        if mark_awaiting_kf && count > 0 && state.keyframe_gated {
            state.dropped = state.dropped.saturating_add(count as u64);
            state.awaiting_keyframe = true;
        }
        (count, bytes, oldest_ms)
    }

    pub(super) fn clear_stereo_binding(&mut self) {
        if let Some([left, right]) = self.stereo_channels.take() {
            self.clear_channel(left, true);
            self.clear_channel(right, true);
        }
    }
}

fn stereo_fits_per_eye(state: &ChannelVideoState, incoming: [usize; 2]) -> bool {
    // At most four pending pairs. Apply the original independent per-eye
    // budgets without keeping duplicate counters or separate eye queues.
    let sizes = |item: &QueuedVideoPacket| {
        [item.pkt.total_len(), item.mate.as_ref().map_or(0, OutboundPacket::total_len)]
    };
    let head_is_keyframe = state.items.front().is_some_and(|q| q.is_keyframe);
    let head = state.items.front().map_or([0; 2], sizes);
    let mut totals = incoming;
    for item in &state.items {
        let [left, right] = sizes(item);
        totals[0] += left;
        totals[1] += right;
    }
    (0..2).all(|eye| {
        let limit = if head_is_keyframe && head[eye] > MAX_PER_CHANNEL_VIDEO_BYTES / 2 {
            MAX_KEYFRAME_BYTES
        } else {
            MAX_PER_CHANNEL_VIDEO_BYTES
        };
        totals[eye] <= limit
    })
}

#[derive(Default)]
struct ChannelAtomicSnapshot {
    pending_frames: AtomicUsize,
    needs_idr: AtomicBool,
    dropped: AtomicU64,
    /// Microseconds since `QueuedVideoQueue::created_at` of the head packet's `enqueued_at`,
    /// shifted by `+1` when non-empty; `0` when empty.
    head_enqueued_us: AtomicU64,
}

/// Per-channel round-robin bounded lossy video queue supporting `DropQueuedMediaData`-style
/// purging and optional keyframe-gated recovery (drops orphaned P-frames until the next IDR arrives).
pub struct QueuedVideoQueue {
    pub(super) inner: Mutex<VideoQueueInner>,
    notify: Notify,
    closed: AtomicBool,
    pub(super) overflowed: AtomicBool,
    pub(super) has_pending: AtomicBool,
    created_at: Instant,
    last_rtt_us: AtomicU32,
    channel_snapshots: Box<[ChannelAtomicSnapshot; 256]>,
}

impl QueuedVideoQueue {
    pub fn new() -> Self {
        let channel_snapshots = std::iter::repeat_with(ChannelAtomicSnapshot::default)
            .take(256)
            .collect::<Vec<_>>()
            .into_boxed_slice()
            .try_into()
            .ok()
            .unwrap();
        Self {
            inner: Mutex::new(VideoQueueInner::default()),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
            overflowed: AtomicBool::new(false),
            has_pending: AtomicBool::new(false),
            created_at: Instant::now(),
            last_rtt_us: AtomicU32::new(0),
            channel_snapshots,
        }
    }

    #[inline]
    fn instant_to_us(&self, at: Instant) -> u64 {
        1u64.saturating_add(
            at.saturating_duration_since(self.created_at)
                .as_micros()
                .min(u128::from(u64::MAX - 1)) as u64,
        )
    }

    #[inline]
    fn sync_channel_snapshot(&self, g: &VideoQueueInner, ch: u8) {
        let slot = &self.channel_snapshots[ch as usize];
        let state = match g.stereo_channels {
            Some([left, right]) if ch == right => g.channel(left),
            _ => g.channel(ch),
        };
        if let Some(s) = state {
            let head_us = s
                .items
                .front()
                .map_or(0, |q| self.instant_to_us(q.enqueued_at));
            slot.head_enqueued_us.store(head_us, Ordering::Release);
            slot.dropped.store(s.dropped, Ordering::Release);
            slot.needs_idr.store(s.awaiting_keyframe, Ordering::Release);
            slot.pending_frames.store(s.items.len(), Ordering::Release);
        } else {
            slot.head_enqueued_us.store(0, Ordering::Release);
            slot.dropped.store(0, Ordering::Release);
            slot.needs_idr.store(false, Ordering::Release);
            slot.pending_frames.store(0, Ordering::Release);
        }
    }

    #[inline]
    fn sync_channel_and_stereo_mate(&self, g: &VideoQueueInner, ch: u8) {
        self.sync_channel_snapshot(g, ch);
        if let Some([left, right]) = g.stereo_channels
            && ch == left
        {
            self.sync_channel_snapshot(g, right);
        }
    }

    fn sync_all_snapshots(&self, g: &VideoQueueInner) {
        for &(ch, _) in &g.channels {
            self.sync_channel_snapshot(g, ch);
        }
    }

    /// Lock-free per-channel snapshot for non-ABR desktop feedback checks.
    pub(super) fn desktop_feedback_fast(&self, ch: u8) -> VideoNetworkFeedback {
        let slot = &self.channel_snapshots[ch as usize];
        let pending_frames = slot.pending_frames.load(Ordering::Acquire);
        let needs_idr = slot.needs_idr.load(Ordering::Acquire);
        let dropped = slot.dropped.load(Ordering::Acquire);
        let head_us = slot.head_enqueued_us.load(Ordering::Acquire);
        let rtt_us = self.last_rtt_us.load(Ordering::Acquire);
        let queue_age_us = if head_us != 0 && pending_frames > 0 {
            let now_us = self.instant_to_us(Instant::now());
            now_us.saturating_sub(head_us).min(u64::from(u32::MAX)) as u32
        } else {
            0
        };
        VideoNetworkFeedback {
            link: LinkSample {
                rtt_us,
                ..Default::default()
            },
            dropped,
            queue_age_us,
            pending_frames,
            needs_idr,
            ..Default::default()
        }
    }

    pub(super) fn clear_desktop_channel(&self, channel: u8) {
        let mut q = self.inner.lock().unwrap();
        if !q.stereo_channels.is_some_and(|pair| pair.contains(&channel)) {
            q.clear_channel(channel, true);
            q.rr_order.retain(|&ch| ch != channel);
            self.sync_channel_snapshot(&q, channel);
            self.has_pending.store(q.has_pending(), Ordering::Release);
        }
    }

    pub(super) fn retire_stereo(&self, channels: [u8; 2]) {
        let mut q = self.inner.lock().unwrap();
        if q.stereo_channels == Some(channels) {
            q.clear_stereo_binding();
            q.rr_order
                .retain(|&ch| ch != channels[0] && ch != channels[1]);
            self.sync_channel_snapshot(&q, channels[0]);
            self.sync_channel_snapshot(&q, channels[1]);
            self.has_pending.store(q.has_pending(), Ordering::Release);
        }
    }

    /// True once since the last call if a channel overflowed and is now gated until an IDR.
    pub fn take_overflowed(&self) -> bool {
        self.overflowed.swap(false, Ordering::AcqRel)
    }

    pub(super) fn has_pending_or_overflowed(&self) -> bool {
        self.overflowed.load(Ordering::Acquire) || self.has_pending.load(Ordering::Acquire)
    }

    pub fn push(&self, pkt: impl Into<OutboundPacket>) -> bool {
        self.push_internal(pkt.into(), false, false, None, false, false)
    }

    pub fn push_frame(&self, pkt: impl Into<OutboundPacket>, is_keyframe: bool) -> bool {
        self.push_internal(pkt.into(), is_keyframe, true, None, false, false)
    }

    /// Admit and dequeue direct SteamVR eyes as one unit, but keep separate wire packets.
    pub(super) fn push_stereo_pair(&self, pair: [OutboundPacket; 2], keyframe: bool, fps: u32) -> bool {
        let [left, right] = pair;
        let channels = [left.channel, right.channel];
        if self.closed.load(Ordering::Acquire) || channels.contains(&0) || channels[0] == channels[1] {
            return false;
        }
        let mut q = self.inner.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let mut old_stereo = None;
        if q.stereo_channels != Some(channels) {
            old_stereo = q.stereo_channels;
            q.clear_stereo_binding();
            // A channel can be recycled on renegotiation. Discard its old queue.
            q.clear_channel(channels[0], true);
            q.clear_channel(channels[1], true);
            // Forget any prior desktop/fallback gate on the secondary channel.
            q.reset_channel(channels[1]);
            q.stereo_channels = Some(channels);
            q.channel_or_insert(channels[0]).awaiting_keyframe = true;
        }
        let st = q.channel_or_insert(channels[0]);
        st.keyframe_gated = true;
        st.native_desktop = false;
        st.desktop = false;
        let sizes = [left.total_len(), right.total_len()];
        let accepted = if keyframe {
            sizes.iter().all(|&bytes| bytes <= MAX_KEYFRAME_BYTES)
        } else {
            !st.awaiting_keyframe && st.items.len() < MAX_PER_CHANNEL_VIDEO_PACKETS
                && stereo_fits_per_eye(st, sizes)
        };
        if !accepted {
            // The rejected pair breaks *future* references only. Keep the
            // decodable prefix (especially the recovery IDR) while it is fresh.
            st.dropped = st.dropped.saturating_add(2);
            st.awaiting_keyframe = true;
            if let Some([ol, or]) = old_stereo {
                self.sync_channel_snapshot(&q, ol);
                self.sync_channel_snapshot(&q, or);
            }
            self.sync_channel_snapshot(&q, channels[0]);
            self.sync_channel_snapshot(&q, channels[1]);
            self.has_pending.store(q.has_pending(), Ordering::Release);
            self.overflowed.store(true, Ordering::Release);
            return false;
        }
        if keyframe {
            st.items.clear();
            st.total_bytes = 0;
            st.awaiting_keyframe = false;
        }
        st.total_bytes += sizes[0] + sizes[1];
        st.items.push_back(QueuedVideoPacket {
            pkt: left,
            mate: Some(right),
            enqueued_at: Instant::now(),
            // Four refresh intervals match the depth limit. Do not replay
            // a 100 ms backlog to a 90/120 Hz headset after a Wi-Fi stall.
            max_age: Duration::from_micros((4_000_000 / u64::from(fps.clamp(30, 144)))
                .clamp(40_000, 100_000)),
            is_keyframe: keyframe,
        });
        q.ensure_rr(channels[0]);
        if let Some([ol, or]) = old_stereo {
            self.sync_channel_snapshot(&q, ol);
            self.sync_channel_snapshot(&q, or);
        }
        self.sync_channel_snapshot(&q, channels[0]);
        self.sync_channel_snapshot(&q, channels[1]);
        let was_pending = self.has_pending.swap(true, Ordering::AcqRel);
        drop(q);
        if !was_pending {
            self.notify.notify_one();
        }
        true
    }

    pub(super) fn push_desktop_frame(&self, pkt: impl Into<OutboundPacket>, is_keyframe: bool, low_buffer_fps: Option<u32>, native: bool) -> bool {
        self.push_internal(pkt.into(), is_keyframe, true, low_buffer_fps.map(desktop_frame_age), native, true)
    }

    fn push_internal(&self, pkt: OutboundPacket, is_keyframe: bool, keyframe_gated: bool, desktop_age: Option<Duration>, native: bool, desktop: bool) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let ch = pkt.channel;
        let sz = pkt.total_len();
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        let mut cleared_stereo = None;
        if g.stereo_channels.is_some_and(|pair| pair.contains(&ch)) {
            cleared_stereo = g.stereo_channels;
            g.clear_stereo_binding();
        }
        let state = g.channel_or_insert(ch);
        // A binding may be reused by another encoder. Reading feedback must
        // never turn a VR/FFmpeg channel into a self-recovering native desktop.
        state.native_desktop = native;
        state.desktop = desktop;
        if keyframe_gated {
            state.keyframe_gated = true;
        }

        if is_keyframe {
            // A rejected oversized IDR breaks future references, but does not
            // invalidate the already queued, decodable prefix.
            if sz > MAX_KEYFRAME_BYTES {
                state.dropped = state.dropped.saturating_add(1);
                state.awaiting_keyframe = state.keyframe_gated;
                let native_desktop = state.native_desktop;
                if let Some([ol, or]) = cleared_stereo {
                    self.sync_channel_snapshot(&g, ol);
                    self.sync_channel_snapshot(&g, or);
                }
                self.sync_channel_snapshot(&g, ch);
                self.has_pending.store(g.has_pending(), Ordering::Release);
                if !native_desktop { self.overflowed.store(true, Ordering::Release); }
                return false;
            }
            // A healthy periodic IDR is the next picture in display order.
            // Preserve its fresh prefix when it fits; only replace backlog
            // for actual recovery, expiry, or capacity pressure.
            let preserve = desktop && !state.awaiting_keyframe
                && state.items.len() < MAX_PER_CHANNEL_VIDEO_PACKETS
                && state.total_bytes.saturating_add(sz) <= MAX_KEYFRAME_BYTES
                && state.items.iter().all(|q| now.saturating_duration_since(q.enqueued_at) <= q.max_age);
            if !preserve {
                if desktop {
                    state.dropped = state.dropped.saturating_add(state.items.len() as u64);
                }
                state.items.clear();
                state.total_bytes = 0;
            }
            state.awaiting_keyframe = false;
            state.total_bytes += sz;
            state.items.push_back(QueuedVideoPacket {
                pkt,
                mate: None,
                enqueued_at: now,
                max_age: STALE_VIDEO_AGE,
                is_keyframe: true,
            });
            g.ensure_rr(ch);
            if let Some([ol, or]) = cleared_stereo {
                self.sync_channel_snapshot(&g, ol);
                self.sync_channel_snapshot(&g, or);
            }
            self.sync_channel_snapshot(&g, ch);
            let was_pending = self.has_pending.swap(true, Ordering::AcqRel);
            drop(g);
            if !was_pending {
                self.notify.notify_one();
            }
            return true;
        }

        if state.keyframe_gated && state.awaiting_keyframe {
            if let Some([ol, or]) = cleared_stereo {
                self.sync_channel_snapshot(&g, ol);
                self.sync_channel_snapshot(&g, or);
                self.has_pending.store(g.has_pending(), Ordering::Release);
            }
            return false;
        }
        // A queued keyframe already occupies most of the byte budget; keep room for the
        // follow-up P-frames so the decoder is not starved right after the IDR it waited for.
        let byte_limit = if state
            .items
            .front()
            .is_some_and(|q| q.is_keyframe && q.pkt.total_len() > MAX_PER_CHANNEL_VIDEO_BYTES / 2)
        {
            MAX_KEYFRAME_BYTES
        } else {
            MAX_PER_CHANNEL_VIDEO_BYTES
        };
        // Native capture already observes backpressure before encoding.
        // External encoders can deliver short bursts of complete access units;
        // give them three pending frames, plus an optional recovery IDR.
        let packet_limit = if desktop_age.is_some() {
            let p = if native { 1 } else { 3 };
            p + usize::from(state.items.front().is_some_and(|q| q.is_keyframe))
        } else {
            MAX_PER_CHANNEL_VIDEO_PACKETS
        };
        if state.items.len() >= packet_limit
            || state.total_bytes.saturating_add(sz) > byte_limit
        {
            let mut set_overflowed = false;
            if state.keyframe_gated {
                state.dropped = state.dropped.saturating_add(1);
                // Preserve a queued recovery IDR and its first dependent frame.
                // The rejected P-frame breaks the chain; accept nothing else until an IDR.
                if !desktop {
                    state.dropped = state.dropped.saturating_add(state.items.len() as u64);
                    state.items.clear();
                    state.notify_drained();
                    state.total_bytes = 0;
                }
                state.awaiting_keyframe = true;
                set_overflowed = !state.native_desktop;
            }
            if let Some([ol, or]) = cleared_stereo {
                self.sync_channel_snapshot(&g, ol);
                self.sync_channel_snapshot(&g, or);
            }
            self.sync_channel_snapshot(&g, ch);
            self.has_pending.store(g.has_pending(), Ordering::Release);
            if set_overflowed { self.overflowed.store(true, Ordering::Release); }
            return false;
        }
        state.total_bytes += sz;
        state.items.push_back(QueuedVideoPacket {
            pkt,
            mate: None,
            enqueued_at: now,
            max_age: desktop_age.unwrap_or(STALE_VIDEO_AGE),
            is_keyframe: false,
        });
        g.ensure_rr(ch);
        if let Some([ol, or]) = cleared_stereo {
            self.sync_channel_snapshot(&g, ol);
            self.sync_channel_snapshot(&g, or);
        }
        self.sync_channel_snapshot(&g, ch);
        let was_pending = self.has_pending.swap(true, Ordering::AcqRel);
        drop(g);
        if !was_pending {
            self.notify.notify_one();
        }
        true
    }

    // Dedicated desktop workers only. Check under the queue mutex so a pop
    // between the feedback sample and parking cannot lose a wakeup.
    pub(super) fn wait_drained(&self, channel: u8, budget: Duration) -> bool {
        let mut g = self.inner.lock().unwrap();
        let Some(state) = g.channel_mut(channel) else { return true; };
        if state.items.is_empty() { return true; }
        let drained = state.drained.get_or_insert_with(Default::default).clone();
        let (g, _) = drained.wait_timeout_while(
            g, budget, |g| {
                !self.closed.load(Ordering::Acquire)
                    && g.channel(channel).is_some_and(|s| !s.items.is_empty())
            },
        ).unwrap();
        g.channel(channel).is_none_or(|s| s.items.is_empty())
    }

    pub(super) fn try_pop(&self) -> Option<QueuedVideoPacket> {
        let mut g = self.inner.lock().unwrap();
        let n = g.rr_order.len();
        for _ in 0..n {
            let ch = g.rr_order.pop_front()?;
            let popped = g.channel_mut(ch).and_then(|st| {
                let item = st.items.pop_front()?;
                st.total_bytes = st.total_bytes.saturating_sub(item.payload_bytes());
                let more = !st.items.is_empty();
                if !more {
                    st.notify_drained();
                }
                Some((item, more))
            });
            if let Some((item, more)) = popped {
                self.sync_channel_and_stereo_mate(&g, ch);
                if more {
                    g.rr_order.push_back(ch);
                } else {
                    self.has_pending.store(g.has_pending(), Ordering::Release);
                }
                return Some(item);
            }
        }
        self.has_pending.store(g.has_pending(), Ordering::Release);
        None
    }

    // Wait without removing a frame: the socket admission check must be
    // made AFTER the queue becomes ready, not before an unbounded idle wait.
    pub(super) async fn wait_pending(&self) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        if self.has_pending.load(Ordering::Acquire) {
            return true;
        }
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.closed.load(Ordering::Acquire) {
                return false;
            }
            if self.has_pending.load(Ordering::Acquire) {
                return true;
            }
            notified.await;
        }
    }

    /// Purge all queued video packets (matches official `DropQueuedMediaData`).
    /// Returns `(dropped_packets, dropped_bytes, oldest_age_ms)`.
    pub fn purge_all(&self) -> (usize, usize, u64) { self.purge_channels(true) }

    pub(super) fn purge_channels(&self, include_native: bool) -> (usize, usize, u64) {
        let mut g = self.inner.lock().unwrap();
        let mut keys = [0u8; 256];
        let mut nkeys = 0usize;
        for &(ch, ref s) in &g.channels {
            // TCP_INFO describes the past interval. The age check already
            // evicted stale pairs; a retransmit spike alone must not discard a
            // freshly queued recovery pair and force another large IDR.
            let stereo = g.stereo_channels.is_some_and(|pair| pair[0] == ch);
            if include_native || !(s.desktop || stereo) {
                keys[nkeys] = ch;
                nkeys += 1;
            }
        }
        let mut total_cnt = 0usize;
        let mut total_bytes = 0usize;
        let mut max_oldest = 0u64;
        for &ch in &keys[..nkeys] {
            let (c, b, oldest) = g.clear_channel(ch, true);
            self.sync_channel_and_stereo_mate(&g, ch);
            total_cnt += c;
            total_bytes += b;
            max_oldest = max_oldest.max(oldest);
        }
        if include_native {
            g.rr_order.clear();
            self.has_pending.store(false, Ordering::Release);
        } else {
            let mut pending = [false; 256];
            let mut any_pending = false;
            for &(ch, ref s) in &g.channels {
                if !s.items.is_empty() {
                    pending[ch as usize] = true;
                    any_pending = true;
                }
            }
            g.rr_order.retain(|&ch| pending[ch as usize]);
            self.has_pending.store(any_pending, Ordering::Release);
        }
        (total_cnt, total_bytes, max_oldest)
    }

    // A popped frame was discarded before writing: even if the queue is now empty,
    // the next inter-frame depends on the dropped frame. Gate only this channel.
    pub(super) fn purge_after_dropped_frame(&self, channel: u8, count: usize) -> (usize, usize, u64, bool) {
        let mut g = self.inner.lock().unwrap();
        // A new IDR could arrive between try_pop and this lock. It does
        // not depend on the discarded frame. Do not erase its new GOP.
        if let Some(st) = g.channel_mut(channel)
            && let Some(pos) = st.items.iter().position(|p| p.is_keyframe)
        {
            // A periodic IDR can now be behind dependent frames. Remove
            // only the invalid prefix and keep the independent GOP.
            let mut removed = 0;
            let mut bytes = 0;
            let oldest = st.items.front().map_or(0, |p| p.enqueued_at.elapsed().as_millis() as u64);
            for _ in 0..pos {
                let p = st.items.pop_front().unwrap();
                removed += p.packet_count();
                bytes += p.payload_bytes();
            }
            st.total_bytes = st.total_bytes.saturating_sub(bytes);
            st.dropped = st.dropped.saturating_add((count + removed) as u64);
            self.sync_channel_and_stereo_mate(&g, channel);
            return (removed, bytes, if removed == 0 { 0 } else { oldest }, false);
        }
        let dropped = g.clear_channel(channel, true);
        let mut native = false;
        if let Some(state) = g.channel_mut(channel) {
            state.awaiting_keyframe = state.keyframe_gated;
            state.dropped = state.dropped.saturating_add(count as u64);
            native = state.native_desktop;
        }
        g.rr_order.retain(|&ch| ch != channel);
        self.sync_channel_and_stereo_mate(&g, channel);
        self.has_pending.store(g.has_pending(), Ordering::Release);
        if !native { self.overflowed.store(true, Ordering::Release); }
        (dropped.0, dropped.1, dropped.2, !native)
    }

    /// If a channel's head-of-queue video packet is older than `max_age`, purge that channel.
    pub fn purge_if_stale(&self, max_age: Duration) -> (usize, usize, u64, bool) {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        let mut stale_channels = [0u8; 256];
        let mut nstale = 0usize;
        for &(ch, ref st) in &g.channels {
            if let Some(front) = st.items.front()
                && now.saturating_duration_since(front.enqueued_at) > max_age.min(front.max_age)
            {
                stale_channels[nstale] = ch;
                nstale += 1;
            }
        }
        if nstale == 0 {
            return (0, 0, 0, false);
        }
        let mut total_cnt = 0usize;
        let mut total_bytes = 0usize;
        let mut max_oldest = 0u64;
        let mut needs_global_resync = false;
        for &ch in &stale_channels[..nstale] {
            // Keep the next fresh independent GOP, if already queued.
            if let Some(st) = g.channel_mut(ch)
                && let Some(pos) = st.items.iter().position(|p| p.is_keyframe
                    && now.saturating_duration_since(p.enqueued_at) <= max_age.min(p.max_age))
            {
                for _ in 0..pos {
                    let p = st.items.pop_front().unwrap();
                    let count = p.packet_count();
                    let bytes = p.payload_bytes();
                    st.total_bytes = st.total_bytes.saturating_sub(bytes);
                    st.dropped = st.dropped.saturating_add(count as u64);
                    total_cnt += count;
                    total_bytes += bytes;
                    max_oldest = max_oldest.max(now.saturating_duration_since(p.enqueued_at).as_millis() as u64);
                }
                self.sync_channel_and_stereo_mate(&g, ch);
                continue;
            }
            needs_global_resync |= g.channel(ch).is_some_and(|s| !s.native_desktop);
            let (c, b, oldest) = g.clear_channel(ch, true);
            self.sync_channel_and_stereo_mate(&g, ch);
            total_cnt += c;
            total_bytes += b;
            max_oldest = max_oldest.max(oldest);
        }
        self.has_pending.store(g.has_pending(), Ordering::Release);
        (total_cnt, total_bytes, max_oldest, needs_global_resync)
    }

    // A reconnect invalidates even an empty queue: the old socket may
    // have failed halfway through a frame. Never replay frames accumulated
    // during the recovery window or compare counters across sockets.
    pub(super) fn reset_after_reconnect(&self) {
        let mut g = self.inner.lock().unwrap();
        g.link = LinkSample { generation: g.link.generation.wrapping_add(1), ..Default::default() };
        g.rr_order.clear();
        for (_, state) in &mut g.channels {
            state.items.clear();
            state.notify_drained();
            state.total_bytes = 0;
            state.awaiting_keyframe = state.keyframe_gated;
            state.recent = WriteWindow::default();
        }
        self.last_rtt_us.store(0, Ordering::Release);
        self.sync_all_snapshots(&g);
        self.has_pending.store(false, Ordering::Release);
        self.overflowed.store(false, Ordering::Release);
    }

    pub(super) fn sample_link(&self, info: Option<TcpInfoSnapshot>, unsent: u32, writes: &mut [WriteWindow; 256]) {
        let mut g = self.inner.lock().unwrap();
        let mut active_channels = 0;
        for (ch, state) in &mut g.channels {
            state.recent = std::mem::take(&mut writes[*ch as usize]);
            if state.recent.frames > 0 || !state.items.is_empty() {
                active_channels += 1;
            }
        }
        let rtt_us = info.map_or(0, |i| i.rtt_us);
        g.link = LinkSample {
            generation: g.link.generation,
            sampled_at: info.map(|_| Instant::now()),
            rtt_us,
            min_rtt_us: info.map_or(0, |i| i.min_rtt_us),
            retrans: info.map_or(0, |i| i.total_retrans),
            unsent_bytes: unsent,
            rwnd_limited_us: info.map_or(0, |i| i.rwnd_limited_us),
            active_channels,
        };
        self.last_rtt_us.store(rtt_us, Ordering::Release);
    }

    // One coherent sample for a screen or stereo pair. Only count progress
    // when BOTH eyes were written; pressure on either eye affects the pair.
    pub(super) fn feedback(&self, channels: &[u8]) -> VideoNetworkFeedback {
        let g = self.inner.lock().unwrap();
        let mut f = VideoNetworkFeedback { link: g.link, ..Default::default() };
        for (i, ch) in channels.iter().enumerate() {
            let Some(s) = g.channel(*ch) else {
                f.written = 0;
                continue;
            };
            f.written = if i == 0 { s.recent.frames } else { f.written.min(s.recent.frames) };
            f.delayed = f.delayed.max(s.recent.delayed);
            // A single-channel keyframe request for the right eye must
            // also observe the pair gate, without counting drops twice.
            let s = match g.stereo_channels {
                Some([left, right]) if *ch == right => {
                    if channels.contains(&left) { continue; }
                    g.channel(left).unwrap()
                }
                _ => s,
            };
            f.dropped = f.dropped.saturating_add(s.dropped);
            f.pending_frames = f.pending_frames.max(s.items.len());
            f.needs_idr |= s.awaiting_keyframe;
            if let Some(q) = s.items.front() {
                let age = q.enqueued_at.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
                f.queue_age_us = f.queue_age_us.max(age);
            }
        }
        f
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.purge_all();
        self.notify.notify_waiters();
    }
}

impl Default for QueuedVideoQueue {
    fn default() -> Self {
        Self::new()
    }
}
