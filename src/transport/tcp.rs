//! Async Tokio TCP multiplexed transport for PICO Connect with:
//! 1. Low-latency socket tuning (`TCP_NODELAY`, 4 MiB buffers, TCP keepalive, Linux DSCP AF41 QoS / `SO_PRIORITY`)
//! 2. Priority queuing (control/RPC/audio strictly prioritized over bounded lossy video frames)
//! 3. Linux `TCP_INFO` congestion detection + stale queued video purge (`DropQueuedMediaData`) & IDR keyframe resync
//! 4. Official 17-byte `PRC1` transparent TCP reconnect (server-side peek & rebind + client-side 5s recovery window)
//!
//! Desktop and VR rate control use local TCP and per-channel writer feedback, not a UDP probe.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::{Buf, Bytes};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, tcp::OwnedReadHalf, tcp::OwnedWriteHalf};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, trace, warn};
use uuid::Uuid;

use super::framing::{PacketDecoder, packet_header, encode_reconnect_hello, parse_reconnect_hello};
use super::speaker::{PriorityReceiver, SpeakerQueue};
use super::{CHANNEL_RECONNECT_HELLO, TransportPacket};

#[cfg(target_os = "linux")]
const TCP_NOTSENT_LOWAT: libc::c_int = 25;
pub(crate) const NOTSENT_LOWAT_BYTES: u32 = 128 * 1024;
// Do not start another complete video AU behind a large kernel backlog
// while real-time PCM is active. Never interleave bytes inside a PICO packet.
const AUDIO_VIDEO_UNSENT_LIMIT: u32 = 32 * 1024;
#[cfg(target_os = "linux")]
const TCP_USER_TIMEOUT: libc::c_int = 18;
#[cfg(target_os = "linux")]
const TCP_USER_TIMEOUT_MS: u32 = 8_000;
#[cfg(target_os = "linux")]
const TCP_QUICKACK: libc::c_int = 12;
#[cfg(target_os = "linux")]
const SO_BUSY_POLL: libc::c_int = 46;
const MAX_PER_CHANNEL_VIDEO_PACKETS: usize = 4;
const MAX_PER_CHANNEL_VIDEO_BYTES: usize = 2 * 1024 * 1024;
/// A keyframe is far larger than the per-channel byte budget of a P-frame (measured ~200 KB vs
/// <1 KB on a 1200x1920 desktop), so it needs its own headroom. Without it the queue overflows
/// on every IDR, is purged, and the channel then drops frames until the *next* IDR — a
/// stutter that repeats exactly at the keyframe interval.
const MAX_KEYFRAME_BYTES: usize = 4 * 1024 * 1024;
const STALE_VIDEO_AGE: Duration = Duration::from_millis(100);
/// While speaker PCM is active, split stereo pairs larger than this (or whenever
/// kernel send buffer already holds unsent bytes) so audio/RPC can preempt between
/// the left and right wire packets instead of waiting behind both eyes.
const STEREO_AUDIO_PREEMPT_BYTES: usize = 64 * 1024;

#[inline]
fn should_split_stereo_for_audio(
    audio_active: bool,
    left_bytes: usize,
    right_bytes: usize,
    unsent_bytes: u32,
) -> bool {
    audio_active
        && (left_bytes.saturating_add(right_bytes) > STEREO_AUDIO_PREEMPT_BYTES
            || unsent_bytes > 0)
}

// Keep compatibility mode available for congested wireless links. Cache once so
// the frame hot path does not read the process environment on every packet.
pub(crate) fn desktop_low_buffer() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PICO_DESKTOP_LOW_BUFFER").is_none_or(|v| v != "0"))
}

fn desktop_frame_age(fps: u32) -> Duration {
    // Allow three refresh intervals for multiplexed desktop writes, not just
    // one queued P-frame competing with other screens, audio and control.
    Duration::from_micros((3_000_000 / u64::from(fps.clamp(15, crate::refresh_rate::MAX_DESKTOP_FPS))).clamp(25_000, 75_000))
}
pub(crate) const TCP_INFO_POLL_INTERVAL: Duration = Duration::from_millis(250);
const TCP_PURGE_COOLDOWN: Duration = Duration::from_millis(1000);
const RECOVERY_WINDOW: Duration = Duration::from_secs(5);
const RECONNECT_HELLO_PEEK_TIMEOUT: Duration = Duration::from_millis(150);
const RECONNECT_HELLO_READ_TIMEOUT: Duration = Duration::from_millis(500);
const CLIENT_RECONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(1500);
const CLIENT_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LinkSample {
    pub generation: u64,
    pub sampled_at: Option<Instant>,
    pub rtt_us: u32,
    pub retrans: u32,
    pub unsent_bytes: u32,
    pub active_channels: u32,
}

impl LinkSample {
    pub(crate) fn is_fresh(&self, now: Instant) -> bool {
        self.sampled_at.is_some_and(|at| now.saturating_duration_since(at) <= TCP_INFO_POLL_INTERVAL * 2)
    }
}

/// Completed socket writes, not queue admissions or estimates of network capacity.
#[derive(Clone, Copy, Debug, Default)]
struct WriteWindow {
    frames: u32,
    delayed: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct VideoNetworkFeedback {
    pub link: LinkSample,
    pub written: u32,
    pub delayed: u32,
    pub dropped: u64,
    pub queue_age_us: u32,
    pub pending_frames: usize,
    pub needs_idr: bool,
    pub audio_queue_age_us: u32,
    pub audio_dropped: u64,
    pub audio_late_writes: u64,
    pub audio_reserve_kbps: u32, // per video lane, not per session
}

/// Linux kernel `TCP_INFO` telemetry snapshot used for congestion detection on Wi-Fi links.
#[derive(Debug, Clone, Copy, Default)]
pub struct TcpInfoSnapshot {
    pub rtt_us: u32,
    pub unacked: u32,
    pub snd_cwnd: u32,
    pub total_retrans: u32,
}

#[cfg(target_os = "linux")]
pub fn read_tcp_info(fd: std::os::unix::io::RawFd) -> Option<TcpInfoSnapshot> {
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            (&mut info as *mut libc::tcp_info).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc == 0 {
        Some(TcpInfoSnapshot {
            rtt_us: info.tcpi_rtt,
            unacked: info.tcpi_unacked,
            snd_cwnd: info.tcpi_snd_cwnd,
            total_retrans: info.tcpi_total_retrans,
        })
    } else {
        None
    }
}

#[cfg(not(target_os = "linux"))]
pub fn read_tcp_info(_fd: i32) -> Option<TcpInfoSnapshot> {
    None
}

// SIOCOUTQNSD reports bytes not yet sent, unlike SIOCOUTQ which also
// counts unacknowledged bytes. This exposes kernel-side bufferbloat.
#[cfg(target_os = "linux")]
fn tcp_unsent_bytes(fd: i32) -> u32 {
    let mut bytes: libc::c_int = 0;
    if unsafe { libc::ioctl(fd, 0x894B as libc::c_ulong, &mut bytes) } == 0 {
        bytes.max(0) as u32
    } else { 0 }
}
#[cfg(not(target_os = "linux"))]
fn tcp_unsent_bytes(_fd: i32) -> u32 { 0 }

/// Evaluate whether a `TCP_INFO` sample indicates severe Wi-Fi congestion warranting a stale-frame purge.
fn is_tcp_congested(prev: Option<TcpInfoSnapshot>, cur: TcpInfoSnapshot) -> bool {
    let retrans_delta = prev
        .map(|p| cur.total_retrans.saturating_sub(p.total_retrans))
        .unwrap_or(0);
    if retrans_delta >= 16 {
        return true;
    }
    // High RTT (> 80 ms) combined with nearly saturated congestion window (>= 90% in-flight)
    let high_rtt = cur.rtt_us >= 80_000;
    let saturated_cwnd =
        cur.snd_cwnd >= 4 && cur.unacked.saturating_mul(100) >= cur.snd_cwnd.saturating_mul(90);
    high_rtt && saturated_cwnd
}

struct QueuedVideoPacket {
    pkt: TransportPacket,
    mate: Option<TransportPacket>,
    enqueued_at: Instant,
    max_age: Duration,
    is_keyframe: bool,
}

impl QueuedVideoPacket {
    fn packet_count(&self) -> usize {
        1 + usize::from(self.mate.is_some())
    }

    fn payload_bytes(&self) -> usize {
        self.pkt.payload.len() + self.mate.as_ref().map_or(0, |mate| mate.payload.len())
    }
}

#[derive(Default)]
struct ChannelVideoState {
    // Allocate only for channels that have actually blocked a producer.
    drained: Option<Arc<std::sync::Condvar>>,
    items: VecDeque<QueuedVideoPacket>,
    total_bytes: usize,
    keyframe_gated: bool,
    awaiting_keyframe: bool,
    dropped: u64,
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
struct VideoQueueInner {
    channels: HashMap<u8, ChannelVideoState>,
    rr_order: VecDeque<u8>,
    // The left queue owns both packets. Write telemetry remains per wire channel.
    stereo_channels: Option<[u8; 2]>,
    link: LinkSample,
}

impl VideoQueueInner {
    fn has_pending(&self) -> bool {
        self.channels.values().any(|s| !s.items.is_empty())
    }

    fn ensure_rr(&mut self, channel: u8) {
        if !self.rr_order.contains(&channel) {
            self.rr_order.push_back(channel);
        }
    }

    fn clear_channel(&mut self, channel: u8, mark_awaiting_kf: bool) -> (usize, usize, u64) {
        let Some(state) = self.channels.get_mut(&channel) else {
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

    fn clear_stereo_binding(&mut self) {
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
        [item.pkt.payload.len(), item.mate.as_ref().map_or(0, |mate| mate.payload.len())]
    };
    let head = state.items.front().map_or([0; 2], sizes);
    let mut totals = incoming;
    for item in &state.items {
        let [left, right] = sizes(item);
        totals[0] += left;
        totals[1] += right;
    }
    (0..2).all(|eye| {
        let limit = if head[eye] > MAX_PER_CHANNEL_VIDEO_BYTES / 2 {
            MAX_KEYFRAME_BYTES
        } else {
            MAX_PER_CHANNEL_VIDEO_BYTES
        };
        totals[eye] <= limit
    })
}

/// Per-channel round-robin bounded lossy video queue supporting `DropQueuedMediaData`-style
/// purging and optional keyframe-gated recovery (drops orphaned P-frames until the next IDR arrives).
pub struct QueuedVideoQueue {
    inner: Mutex<VideoQueueInner>,
    notify: Notify,
    closed: AtomicBool,
    overflowed: AtomicBool,
    has_pending: AtomicBool,
}

impl QueuedVideoQueue {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VideoQueueInner::default()),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
            overflowed: AtomicBool::new(false),
            has_pending: AtomicBool::new(false),
        }
    }

    /// True once since the last call if a channel overflowed and is now gated until an IDR.
    pub fn take_overflowed(&self) -> bool {
        self.overflowed.swap(false, Ordering::AcqRel)
    }

    fn has_pending_or_overflowed(&self) -> bool {
        self.overflowed.load(Ordering::Acquire) || self.has_pending.load(Ordering::Acquire)
    }

    pub fn push(&self, pkt: TransportPacket) -> bool {
        self.push_internal(pkt, false, false, None, false, false)
    }

    pub fn push_frame(&self, pkt: TransportPacket, is_keyframe: bool) -> bool {
        self.push_internal(pkt, is_keyframe, true, None, false, false)
    }

    /// Admit and dequeue direct SteamVR eyes as one unit, but keep separate wire packets.
    fn push_stereo_pair(&self, pair: [TransportPacket; 2], keyframe: bool, fps: u32) -> bool {
        let [left, right] = pair;
        let channels = [left.channel, right.channel];
        if self.closed.load(Ordering::Acquire) || channels.contains(&0) || channels[0] == channels[1] {
            return false;
        }
        let mut q = self.inner.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        if q.stereo_channels != Some(channels) {
            q.clear_stereo_binding();
            // A channel can be recycled on renegotiation. Discard its old queue.
            q.clear_channel(channels[0], true);
            q.clear_channel(channels[1], true);
            // Forget any prior desktop/fallback gate on the secondary channel.
            q.channels.insert(channels[1], ChannelVideoState::default());
            q.stereo_channels = Some(channels);
            q.channels.entry(channels[0]).or_default().awaiting_keyframe = true;
        }
        let st = q.channels.entry(channels[0]).or_default();
        st.keyframe_gated = true;
        st.native_desktop = false;
        st.desktop = false;
        let sizes = [left.payload.len(), right.payload.len()];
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
        self.has_pending.store(true, Ordering::Release);
        drop(q);
        self.notify.notify_one();
        true
    }

    fn push_desktop_frame(&self, pkt: TransportPacket, is_keyframe: bool, low_buffer_fps: Option<u32>, native: bool) -> bool {
        self.push_internal(pkt, is_keyframe, true, low_buffer_fps.map(desktop_frame_age), native, true)
    }

    fn push_internal(&self, pkt: TransportPacket, is_keyframe: bool, keyframe_gated: bool, desktop_age: Option<Duration>, native: bool, desktop: bool) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let ch = pkt.channel;
        let sz = pkt.payload.len();
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        if g.stereo_channels.is_some_and(|pair| pair.contains(&ch)) {
            g.clear_stereo_binding();
        }
        let state = g.channels.entry(ch).or_default();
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
                if !state.native_desktop { self.overflowed.store(true, Ordering::Release); }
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
            self.has_pending.store(true, Ordering::Release);
            drop(g);
            self.notify.notify_one();
            return true;
        }

        if state.keyframe_gated && state.awaiting_keyframe {
            return false;
        }
        // A queued keyframe already occupies most of the byte budget; keep room for the
        // follow-up P-frames so the decoder is not starved right after the IDR it waited for.
        let byte_limit = if state
            .items
            .front()
            .is_some_and(|q| q.pkt.payload.len() > MAX_PER_CHANNEL_VIDEO_BYTES / 2)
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
                if !state.native_desktop { self.overflowed.store(true, Ordering::Release); }
            }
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
        self.has_pending.store(true, Ordering::Release);
        drop(g);
        self.notify.notify_one();
        true
    }

    // Dedicated desktop workers only. Check under the queue mutex so a pop
    // between the feedback sample and parking cannot lose a wakeup.
    fn wait_drained(&self, channel: u8, budget: Duration) -> bool {
        let mut g = self.inner.lock().unwrap();
        let Some(state) = g.channels.get_mut(&channel) else { return true; };
        if state.items.is_empty() { return true; }
        let drained = state.drained.get_or_insert_with(Default::default).clone();
        let (g, _) = drained.wait_timeout_while(
            g, budget, |g| {
                !self.closed.load(Ordering::Acquire)
                    && g.channels.get(&channel).is_some_and(|s| !s.items.is_empty())
            },
        ).unwrap();
        g.channels.get(&channel).is_none_or(|s| s.items.is_empty())
    }

    fn try_pop(&self) -> Option<QueuedVideoPacket> {
        let mut g = self.inner.lock().unwrap();
        let n = g.rr_order.len();
        for _ in 0..n {
            let ch = g.rr_order.pop_front()?;
            let item_opt = g.channels.get_mut(&ch).and_then(|st| {
                let item = st.items.pop_front()?;
                st.total_bytes = st.total_bytes.saturating_sub(item.payload_bytes());
                Some(item)
            });
            if let Some(item) = item_opt {
                if g.channels.get(&ch).is_some_and(|st| !st.items.is_empty()) {
                    g.rr_order.push_back(ch);
                } else {
                    g.channels[&ch].notify_drained();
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
    async fn wait_pending(&self) -> bool {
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

    fn purge_channels(&self, include_native: bool) -> (usize, usize, u64) {
        let mut g = self.inner.lock().unwrap();
        let mut keys = [0u8; 256];
        let mut nkeys = 0usize;
        for (&ch, s) in &g.channels {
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
            for (&ch, s) in &g.channels {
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
    fn purge_after_dropped_frame(&self, channel: u8, count: usize) -> (usize, usize, u64, bool) {
        let mut g = self.inner.lock().unwrap();
        // A new IDR could arrive between try_pop and this lock. It does
        // not depend on the discarded frame. Do not erase its new GOP.
        if let Some(st) = g.channels.get_mut(&channel)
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
            return (removed, bytes, if removed == 0 { 0 } else { oldest }, false);
        }
        let dropped = g.clear_channel(channel, true);
        let mut native = false;
        if let Some(state) = g.channels.get_mut(&channel) {
            state.awaiting_keyframe = state.keyframe_gated;
            state.dropped = state.dropped.saturating_add(count as u64);
            native = state.native_desktop;
        }
        g.rr_order.retain(|&ch| ch != channel);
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
        for (&ch, st) in &g.channels {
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
            if let Some(st) = g.channels.get_mut(&ch)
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
                continue;
            }
            needs_global_resync |= g.channels.get(&ch).is_some_and(|s| !s.native_desktop);
            let (c, b, oldest) = g.clear_channel(ch, true);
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
    fn reset_after_reconnect(&self) {
        let mut g = self.inner.lock().unwrap();
        g.link = LinkSample { generation: g.link.generation.wrapping_add(1), ..Default::default() };
        g.rr_order.clear();
        for state in g.channels.values_mut() {
            state.items.clear();
            state.notify_drained();
            state.total_bytes = 0;
            state.awaiting_keyframe = state.keyframe_gated;
            state.recent = WriteWindow::default();
        }
        self.has_pending.store(false, Ordering::Release);
        self.overflowed.store(false, Ordering::Release);
    }

    fn sample_link(&self, info: Option<TcpInfoSnapshot>, unsent: u32, writes: &mut [WriteWindow; 256]) {
        let mut g = self.inner.lock().unwrap();
        let mut active_channels = 0;
        for (&ch, state) in &mut g.channels {
            state.recent = std::mem::take(&mut writes[ch as usize]);
            if state.recent.frames > 0 || !state.items.is_empty() {
                active_channels += 1;
            }
        }
        g.link = LinkSample {
            generation: g.link.generation,
            sampled_at: info.map(|_| Instant::now()),
            rtt_us: info.map_or(0, |i| i.rtt_us),
            retrans: info.map_or(0, |i| i.total_retrans),
            unsent_bytes: unsent,
            active_channels,
        };
    }

    // One coherent sample for a screen or stereo pair. Only count progress
    // when BOTH eyes were written; pressure on either eye affects the pair.
    fn feedback(&self, channels: &[u8]) -> VideoNetworkFeedback {
        let g = self.inner.lock().unwrap();
        let mut f = VideoNetworkFeedback { link: g.link, ..Default::default() };
        for (i, ch) in channels.iter().enumerate() {
            let Some(s) = g.channels.get(ch) else {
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
                    &g.channels[&left]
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

#[derive(Clone)]
enum VideoTx {
    Usb(mpsc::Sender<UsbVideo>),
    Mpsc(mpsc::Sender<TransportPacket>),
    Managed(Arc<QueuedVideoQueue>),
}

/// Bulk OUT may be occupied with an earlier frame during a desktop
/// handover. Discard queued packets at dequeue, never mid-USB-frame.
pub(super) struct UsbVideo {
    packet: TransportPacket,
    desktop: Option<(DesktopEncoderObservation, u64)>,
}

impl UsbVideo {
    pub(super) fn into_current(self) -> Option<TransportPacket> {
        if let Some((observation, epoch)) = self.desktop {
            let state = observation.0.lock().unwrap();
            if state.retired || state.attempt != epoch { return None; }
        }
        Some(self.packet)
    }
}

/// One admission gate per output and capture generation. Retiring the gate
/// and enqueueing a packet are mutually exclusive, including across fallback
/// encoder attempts. Already-written bytes are never revoked.
#[derive(Clone, Default)]
pub(crate) struct DesktopEncoderObservation(Arc<Mutex<DesktopGeneration>>);

#[derive(Default)]
struct DesktopGeneration {
    attempt: u64,
    device: Option<crate::media::gpu::DesktopEncoderDevice>,
    retired: bool,
    waiting_for_idr: bool,
    // Raw transports carry no sequence header.
    next_index: Option<u32>,
}

impl DesktopEncoderObservation {
    pub(crate) fn new(format: crate::media::dynamic_packet::VideoPacketFormat) -> Self {
        use crate::proto::ps_rpc::package_config::PackageType;
        Self(Arc::new(Mutex::new(DesktopGeneration {
            next_index: (format.kind != PackageType::KRaw).then_some(1),
            ..Default::default()
        })))
    }

    pub(crate) fn current(&self) -> Option<crate::media::gpu::DesktopEncoderDevice> {
        self.0.lock().ok()?.device.clone()
    }

    pub(crate) fn retire(&self) {
        let mut state = self.0.lock().unwrap();
        state.retired = true;
        state.device = None;
    }

    fn begin(&self, device: crate::media::gpu::DesktopEncoderDevice) -> Arc<DesktopEncoderTag> {
        let mut state = self.0.lock().unwrap();
        state.attempt = state.attempt.wrapping_add(1);
        state.device = None;
        Arc::new(DesktopEncoderTag {
            owner: self.clone(), epoch: state.attempt, device,
        })
    }
}

struct DesktopEncoderTag {
    owner: DesktopEncoderObservation,
    epoch: u64,
    device: crate::media::gpu::DesktopEncoderDevice,
}

impl Drop for DesktopEncoderTag {
    fn drop(&mut self) {
        let mut state = self.owner.0.lock().unwrap();
        if state.attempt == self.epoch { state.device = None; }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbLinkSpeed {
    HighSpeed,
    SuperSpeed,
    Unknown,
}

impl UsbLinkSpeed {
    pub fn label(self) -> &'static str {
        match self {
            Self::HighSpeed => "USB 2.0 (480 Mbps)",
            Self::SuperSpeed => "USB 3.x (SuperSpeed)",
            Self::Unknown => "USB",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct UsbVideoFeedback {
    pub(crate) written: u64,
    pub(crate) dropped: u64,
    pub(crate) slow_writes: u64,
    pub(crate) last_write_us: u32,
    pub(crate) audio_dropped: u64,
    pub(crate) audio_late_writes: u64,
    pub(crate) audio_queue_age_us: u32,
}

#[derive(Default)]
pub(super) struct UsbLinkFeedback {
    written_video: AtomicU64,
    dropped_video: AtomicU64,
    slow_writes: AtomicU64,
    last_write_us: AtomicU32,
}

impl UsbLinkFeedback {
    pub(super) fn record_video_write(&self, elapsed: Duration, max_chunk_ms: u64) {
        self.written_video.fetch_add(1, Ordering::Relaxed);
        self.last_write_us.store(
            elapsed.as_micros().min(u128::from(u32::MAX)) as u32,
            Ordering::Relaxed,
        );
        if elapsed >= Duration::from_millis(12) || max_chunk_ms >= 25 {
            self.slow_writes.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_video_drop(&self) {
        self.dropped_video.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> UsbVideoFeedback {
        UsbVideoFeedback {
            written: self.written_video.load(Ordering::Relaxed),
            dropped: self.dropped_video.load(Ordering::Relaxed),
            slow_writes: self.slow_writes.load(Ordering::Relaxed),
            last_write_us: self.last_write_us.load(Ordering::Relaxed),
            ..Default::default()
        }
    }
}

/// Handle for sending multiplexed packets to a connected peer (TCP or USB).
/// Uses a dedicated high-priority control/audio queue and a small bounded video queue
/// so congested video never head-of-line blocks KeepAlive, ClockSync, haptics, or audio.
#[derive(Clone)]
pub struct PeerSender {
    speaker: Option<Arc<SpeakerQueue>>,
    ctrl_tx: mpsc::Sender<TransportPacket>,
    video_tx: VideoTx,
    peer_addr: String,
    local_addr: Arc<Mutex<Option<SocketAddr>>>,
    usb_speed: Option<UsbLinkSpeed>,
    usb_feedback: Option<Arc<UsbLinkFeedback>>,
    resync_rx: Option<watch::Receiver<u64>>,
    video_counters: Arc<[(AtomicU64, AtomicU64); 256]>,
    desktop_encode_us: Arc<[AtomicU64; 256]>,
    // Local desktop benchmark sink only. Its dummy channels are disconnected.
    pub(crate) benchmark_origin: Option<(u32, u32)>,
    desktop_observation: Option<DesktopEncoderObservation>,
    desktop_encoder: Option<Arc<DesktopEncoderTag>>,
}

impl PeerSender {
    pub(crate) fn benchmark_sink(origin: (u32, u32)) -> Self {
        let mut sink = Self::new(mpsc::channel(1).0, mpsc::channel(1).0, String::new(), false);
        sink.benchmark_origin = Some(origin);
        sink
    }

    pub fn new(
        ctrl_tx: mpsc::Sender<TransportPacket>,
        video_tx: mpsc::Sender<TransportPacket>,
        peer_addr: String,
        is_usb: bool,
    ) -> Self {
        Self {
            speaker: None,
            ctrl_tx,
            video_tx: VideoTx::Mpsc(video_tx),
            peer_addr,
            local_addr: Arc::new(Mutex::new(None)),
            usb_speed: is_usb.then_some(UsbLinkSpeed::Unknown),
            usb_feedback: is_usb.then(|| Arc::new(UsbLinkFeedback::default())),
            resync_rx: None,
            benchmark_origin: None,
            desktop_observation: None,
            desktop_encoder: None,
            video_counters: Arc::new(std::array::from_fn(|_| (AtomicU64::new(0), AtomicU64::new(0)))),
            desktop_encode_us: Arc::new(std::array::from_fn(|_| AtomicU64::new(0))),
        }
    }

    pub(super) fn usb(
        ctrl_tx: mpsc::Sender<TransportPacket>,
        peer_addr: String,
        speed: UsbLinkSpeed,
    ) -> (Self, mpsc::Receiver<UsbVideo>, Arc<UsbLinkFeedback>) {
        let (tx, rx) = mpsc::channel(2);
        let feedback = Arc::new(UsbLinkFeedback::default());
        let mut peer = Self::new(ctrl_tx, mpsc::channel(1).0, peer_addr, true);
        peer.video_tx = VideoTx::Usb(tx);
        peer.usb_speed = Some(speed);
        peer.usb_feedback = Some(Arc::clone(&feedback));
        (peer, rx, feedback)
    }

    fn new_managed(
        ctrl_tx: mpsc::Sender<TransportPacket>,
        video_queue: Arc<QueuedVideoQueue>,
        peer_addr: String,
        local_addr: Arc<Mutex<Option<SocketAddr>>>,
        resync_rx: watch::Receiver<u64>,
    ) -> Self {
        Self {
            speaker: None,
            ctrl_tx,
            video_tx: VideoTx::Managed(video_queue),
            peer_addr,
            local_addr,
            usb_speed: None,
            usb_feedback: None,
            resync_rx: Some(resync_rx),
            benchmark_origin: None,
            desktop_observation: None,
            desktop_encoder: None,
            video_counters: Arc::new(std::array::from_fn(|_| (AtomicU64::new(0), AtomicU64::new(0)))),
            desktop_encode_us: Arc::new(std::array::from_fn(|_| AtomicU64::new(0))),
        }
    }

    pub(crate) fn desktop_start_index(&self) -> u32 {
        self.desktop_observation.as_ref()
            .and_then(|obs| obs.0.lock().unwrap().next_index)
            .unwrap_or(1)
    }

    /// Same stream_id, new capture worker. A previous worker may still own
    /// an already-sampled remote channel, so zeroing its atomic isn't enough.
    pub(crate) fn restart_desktop_encoder(
        &self, old: &DesktopEncoderObservation, channel: u8,
    ) -> DesktopEncoderObservation {
        let mut state = old.0.lock().unwrap();
        state.retired = true;
        state.device = None;
        self.clear_desktop_channel(channel);
        DesktopEncoderObservation(Arc::new(Mutex::new(DesktopGeneration {
            next_index: state.next_index,
            waiting_for_idr: true,
            ..Default::default()
        })))
    }

    // Caller holds the generation lock: a retiring worker must never
    // purge a replacement stream that has already acquired the channel.
    pub(crate) fn clear_desktop_channel(&self, channel: u8) {
        if channel != 0 && let VideoTx::Managed(queue) = &self.video_tx {
            let mut q = queue.inner.lock().unwrap();
            if !q.stereo_channels.is_some_and(|pair| pair.contains(&channel)) {
                q.clear_channel(channel, true);
                q.rr_order.retain(|&ch| ch != channel);
                queue.has_pending.store(q.has_pending(), Ordering::Release);
            }
        }
    }

    #[cfg(any(native_qsv, test))]
    pub(crate) fn pause_desktop_encoder(&self, channel: u8) -> bool {
        let Some(observation) = &self.desktop_observation else { return true; };
        let mut state = observation.0.lock().unwrap();
        if state.retired {
            return false;
        }
        state.attempt = state.attempt.wrapping_add(1);
        state.device = None;
        state.waiting_for_idr = true;
        self.clear_desktop_channel(channel);
        true
    }

    pub(crate) fn observing_desktop_encoder(&self, observation: DesktopEncoderObservation) -> Self {
        let mut sender = self.clone();
        sender.desktop_observation = Some(observation);
        sender
    }

    pub(crate) fn for_desktop_encoder(&self, backend: crate::media::encoder::EncoderBackend, device: Option<&str>) -> Self {
        let mut sender = self.clone();
        sender.desktop_encoder = self.desktop_observation.as_ref().map(|o| {
            o.begin(crate::media::gpu::desktop_encoder_device(backend, device))
        });
        sender
    }

    pub(crate) fn record_desktop_encode_us(&self, channel: u8, encode_us: u64) {
        if encode_us == 0 {
            return;
        }
        crate::media::timing::encode(self.peer_addr(), channel, encode_us);
        let slot = &self.desktop_encode_us[channel as usize];
        let prev = slot.load(Ordering::Relaxed);
        let next = if prev == 0 {
            encode_us
        } else {
            (prev.saturating_mul(3).saturating_add(encode_us)) / 4
        };
        slot.store(next, Ordering::Relaxed);
    }

    pub(crate) fn desktop_encode_us(&self, channel: u8) -> u64 {
        self.desktop_encode_us[channel as usize].load(Ordering::Relaxed)
    }

    // Channel zero is RPC, not video. Keep benchmark counting sinks usable
    // before negotiation and bound the delay on a real channel rebind.
    pub(crate) fn defer_unbound_desktop(&self, channel: u8) -> bool {
        if channel != 0 || self.benchmark_origin.is_some() { return false; }
        std::thread::sleep(Duration::from_millis(5));
        true
    }

    /// Bounded to allow cancellation and channel changes even on stalled TCP.
    pub(crate) fn wait_desktop_drain(&self, channel: u8, budget: Duration) -> bool {
        match &self.video_tx {
            VideoTx::Managed(q) => q.wait_drained(channel, budget.min(Duration::from_millis(5))),
            _ => true,
        }
    }

    // Per-frame checks do not consume audio pressure. Only sample the speaker
    // queue on ABR ticks; still read the live IDR gate before submission.
    pub(crate) fn desktop_feedback(&self, ch: u8, abr_tick: bool) -> Option<VideoNetworkFeedback> {
        if abr_tick {
            return self.video_network_feedback(&[ch]);
        }
        match &self.video_tx {
            VideoTx::Managed(q) => Some(q.feedback(&[ch])),
            _ => None,
        }
    }

    pub(crate) fn video_network_feedback(&self, channels: &[u8]) -> Option<VideoNetworkFeedback> {
        match &self.video_tx {
            VideoTx::Managed(q) => {
                let mut feedback = q.feedback(channels);
                if let Some(speaker) = &self.speaker {
                    feedback.audio_queue_age_us = speaker.oldest_age_us(Instant::now());
                    feedback.audio_dropped = speaker.dropped();
                    feedback.audio_late_writes = speaker.late_writes();
                    feedback.audio_reserve_kbps = speaker.reserved_kbps_per_lane();
                }
                Some(feedback)
            }
            VideoTx::Mpsc(_) | VideoTx::Usb(_) => None,
        }
    }

    pub fn peer_addr(&self) -> &str {
        &self.peer_addr
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr.lock().ok().and_then(|g| *g)
    }

    pub(crate) fn usb_video_feedback(&self) -> Option<UsbVideoFeedback> {
        let mut feedback = self.usb_feedback.as_ref()?.snapshot();
        if let Some(speaker) = &self.speaker {
            feedback.audio_dropped = speaker.dropped();
            feedback.audio_late_writes = speaker.late_writes();
            feedback.audio_queue_age_us = speaker.oldest_age_us(Instant::now());
        }
        Some(feedback)
    }

    pub fn is_usb(&self) -> bool {
        self.usb_speed.is_some()
    }

    pub fn usb_link_speed(&self) -> Option<UsbLinkSpeed> {
        self.usb_speed
    }

    /// Subscribe to transport keyframe-resync events (fired on `TCP_INFO` congestion purge or
    /// transparent `PRC1` TCP reconnect).
    pub fn subscribe_resync(&self) -> Option<watch::Receiver<u64>> {
        self.resync_rx.clone()
    }

    /// Explicitly drop all queued video frames (`DropQueuedMediaData` equivalent).
    /// Returns `(dropped_packets, dropped_bytes, oldest_age_ms)`.
    pub fn drop_queued_media(&self) -> (usize, usize, u64) {
        match &self.video_tx {
            VideoTx::Managed(q) => q.purge_all(),
            VideoTx::Mpsc(_) | VideoTx::Usb(_) => (0, 0, 0),
        }
    }

    /// Send a packet reliably on the high-priority control/RPC queue.
    pub async fn send(&self, channel: u8, payload: Bytes) -> Result<()> {
        self.ctrl_tx
            .send(TransportPacket { channel, payload })
            .await
            .map_err(|_| anyhow::anyhow!("transport control channel closed"))
    }

    /// Non-blocking send on the control queue (for periodic KeepAlive/ClockSync so
    /// `PeerSession::run` can NEVER deadlock draining `in_rx` if USB/TCP OUT stalls).
    /// Returns `Err` only when the transport is closed; `Ok(false)` if congested.
    pub fn try_send_ctrl(&self, channel: u8, payload: Bytes) -> Result<bool> {
        match self.ctrl_tx.try_send(TransportPacket { channel, payload }) {
            Ok(()) => Ok(true),
            Err(mpsc::error::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(anyhow::anyhow!("transport control channel closed"))
            }
        }
    }

    /// Install before cloning the peer. Plain channel-only peers keep the legacy API.
    pub(super) fn priority_receiver(&mut self, ctrl: mpsc::Receiver<TransportPacket>) -> PriorityReceiver {
        let speaker = Arc::new(SpeakerQueue::default());
        self.speaker = Some(Arc::clone(&speaker));
        PriorityReceiver { ctrl, speaker }
    }

    pub(crate) fn set_audio_reservation_lanes(&self, lanes: u32) {
        if !self.is_usb() && let Some(speaker) = &self.speaker {
            speaker.set_reservation_lanes(lanes);
        }
    }

    pub(crate) fn reset_audio(&self) {
        if let Some(q) = &self.speaker {
            q.reset();
        }
    }

    pub(crate) fn audio_epoch(&self) -> u64 {
        self.speaker.as_ref().map_or(0, |q| q.epoch())
    }

    pub(crate) fn audio_drops(&self) -> u64 {
        self.speaker.as_ref().map_or(0, |q| q.dropped())
    }

    pub(crate) fn audio_expired(&self) -> u64 {
        self.speaker.as_ref().map_or(0, |q| q.expired())
    }

    pub fn try_send_audio(&self, channel: u8, payload: Bytes) -> Result<bool> {
        self.try_send_audio_at(self.audio_epoch(), channel, payload)
    }

    pub(crate) fn try_send_audio_at(&self, epoch: u64, channel: u8, payload: Bytes) -> Result<bool> {
        if self.ctrl_tx.is_closed() {
            return Err(anyhow::anyhow!("transport control channel closed"));
        }
        // Channel zero is reserved for RPC; the speaker starts unassigned.
        if channel == super::CHANNEL_RPC_MAIN {
            return Ok(false);
        }
        if let Some(q) = &self.speaker {
            return Ok(q.push(epoch, TransportPacket { channel, payload }));
        }
        if self.ctrl_tx.capacity() < 240 {
            return Ok(false);
        }
        self.try_send_ctrl(channel, payload)
    }

    /// Debug aid: with `PICO_DUMP_VIDEO_DIR` set, append the first packets of each video channel to
    /// `<dir>/ch<N>.bin` so the exact bytes a headset receives can be inspected offline.
    fn dump_video_packet(channel: u8, payload: &[u8]) {
        use std::io::Write;
        use std::sync::OnceLock;
        static DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
        static WRITTEN: OnceLock<std::sync::Mutex<std::collections::HashMap<u8, usize>>> =
            OnceLock::new();
        const MAX_PACKETS_PER_CHANNEL: usize = 240;
        const MAX_BYTES_PER_CHANNEL: usize = 32 * 1024 * 1024;
        let dir = DIR.get_or_init(|| {
            std::env::var_os("PICO_DUMP_VIDEO_DIR").map(std::path::PathBuf::from)
        });
        let Some(dir) = dir else { return };
        let written = WRITTEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        let Ok(mut written) = written.lock() else { return };
        let path = dir.join(format!("ch{channel}.bin"));
        let already = std::fs::metadata(&path).map(|m| m.len() as usize).unwrap_or(0);
        if written.get(&channel).copied().unwrap_or(0) >= MAX_PACKETS_PER_CHANNEL
            || already >= MAX_BYTES_PER_CHANNEL
        {
            return;
        }
        *written.entry(channel).or_insert(0) += 1;
        drop(written);
        let mut f = match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => f,
            Err(_) => return,
        };
        let _ = f.write_all(&(payload.len() as u32).to_be_bytes());
        let _ = f.write_all(payload);
    }

    /// Cumulative encoded packets/bytes accepted by the video queue, not network ACKs.
    pub(crate) fn video_counts(&self, channel: u8) -> (u64,u64) {
        let (frames, bytes) = &self.video_counters[channel as usize];
        (frames.load(Ordering::Relaxed), bytes.load(Ordering::Relaxed))
    }

    #[inline]
    fn account_video(&self, channel: u8, len: usize, accepted: bool) -> bool {
        if accepted {
            let (frames, bytes) = &self.video_counters[channel as usize];
            frames.fetch_add(1, Ordering::Relaxed);
            bytes.fetch_add(len as u64, Ordering::Relaxed);
        }
        accepted
    }

    /// Non-blocking send on the small bounded video queue (drops stale frame under congestion).
    pub fn try_send_video(&self, channel: u8, payload: Bytes) -> bool {
        Self::dump_video_packet(channel, &payload);
        let len = payload.len();
        let accepted = match &self.video_tx {
            VideoTx::Usb(tx) => {
                let ok = tx.try_send(UsbVideo {
                    packet: TransportPacket { channel, payload }, desktop: None,
                }).is_ok();
                if !ok && let Some(fb) = &self.usb_feedback {
                    fb.record_video_drop();
                }
                ok
            }
            VideoTx::Mpsc(tx) => tx.try_send(TransportPacket { channel, payload }).is_ok(),
            VideoTx::Managed(q) => q.push(TransportPacket { channel, payload }),
        };
        self.account_video(channel, len, accepted)
    }

    /// Desktop-specific low-buffer path; VR and generic video retain their queue policy.
    pub fn try_send_desktop_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool, fps: u32) -> bool {
        self.send_desktop_frame(channel, payload, is_keyframe, fps, false)
    }

    pub(crate) fn try_send_native_desktop_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool, fps: u32) -> bool {
        self.send_desktop_frame(channel, payload, is_keyframe, fps, true)
    }

    fn send_desktop_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool, fps: u32, native: bool) -> bool {
        if self.benchmark_origin.is_some() {
            // Count complete encoded access units, then discard immediately.
            // In particular never honor PICO_DUMP_VIDEO_DIR for local samples.
            return self.account_video(channel, payload.len(), true);
        }
        if channel == 0 { return false; }
        // Keep optional packet dumping outside the handover lock. Lock order
        // is always generation -> managed queue, never the reverse.
        Self::dump_video_packet(channel, &payload);
        let mut gate = self.desktop_observation.as_ref().map(|o| o.0.lock().unwrap());
        let mut next_index = None;
        if let Some(state) = gate.as_ref() {
            if state.retired || (state.waiting_for_idr && !is_keyframe)
                || self.desktop_encoder.as_ref().is_some_and(|tag| tag.epoch != state.attempt)
            {
                return false;
            }
            if state.next_index.is_some() {
                // Dynamic and DynamicExtension both start with a BE32 frame
                // index. Track admissions, not async encoder submissions.
                let Some(header) = payload.first_chunk::<4>() else { return false; };
                next_index = Some(u32::from_be_bytes(*header).wrapping_add(1));
            }
        }
        let len = payload.len();
        let accepted = match &self.video_tx {
            VideoTx::Usb(tx) => {
                let ok = tx.try_send(UsbVideo {
                    packet: TransportPacket { channel, payload },
                    desktop: self.desktop_observation.clone().zip(gate.as_ref().map(|state| state.attempt)),
                }).is_ok();
                if !ok && let Some(fb) = &self.usb_feedback {
                    fb.record_video_drop();
                }
                ok
            }
            VideoTx::Mpsc(tx) => tx.try_send(TransportPacket { channel, payload }).is_ok(),
            VideoTx::Managed(q) => q.push_desktop_frame(
                TransportPacket { channel, payload }, is_keyframe, desktop_low_buffer().then_some(fps), native,
            ),
        };
        if accepted && let Some(state) = gate.as_mut() {
            state.next_index = next_index;
            state.waiting_for_idr = false;
            if state.device.is_none() && let Some(tag) = &self.desktop_encoder {
                state.device = Some(tag.device.clone());
            }
        }
        self.account_video(channel, len, accepted)
    }

    /// Retire only this encoder generation's still-bound pair. The writer
    /// finishes a dequeued mate before taking another video item.
    pub(crate) fn retire_stereo(&self, channels: [u8; 2]) {
        if let VideoTx::Managed(q) = &self.video_tx {
            let mut state = q.inner.lock().unwrap();
            if state.stereo_channels == Some(channels) {
                state.clear_stereo_binding();
            }
        }
    }

    pub(crate) fn try_send_stereo_pair(
        &self, left: (u8, Bytes), right: (u8, Bytes), keyframe: bool, fps: u32,
    ) -> bool {
        let pair = [TransportPacket {channel: left.0, payload: left.1}, TransportPacket {channel: right.0, payload: right.1}];
        if pair[0].channel == 0 || pair[1].channel == 0 || pair[0].channel == pair[1].channel {
            return false;
        }
        for pkt in &pair { Self::dump_video_packet(pkt.channel, &pkt.payload); }
        let sizes = [(pair[0].channel, pair[0].payload.len()), (pair[1].channel, pair[1].payload.len())];
        let accepted = match &self.video_tx {
            VideoTx::Managed(q) => q.push_stereo_pair(pair, keyframe, fps),
            VideoTx::Usb(tx) => match tx.try_reserve_many(2) {
                Ok(permits) => {
                    for (permit, packet) in permits.zip(pair) {
                        permit.send(UsbVideo { packet, desktop: None });
                    }
                    true
                }
                Err(_) => {
                    if let Some(fb) = &self.usb_feedback {
                        fb.record_video_drop();
                    }
                    false
                }
            },
            VideoTx::Mpsc(tx) => match tx.try_reserve_many(2) {
                Ok(permits) => {
                    for (permit, pkt) in permits.zip(pair) { permit.send(pkt); }
                    true
                }
                Err(_) => false,
            },
        };
        for (channel, len) in sizes { self.account_video(channel, len, accepted); }
        accepted
    }

    /// Non-blocking keyframe-aware send on the bounded video queue.
    ///
    /// On TCP managed queues, once a channel overflows or is purged, orphaned P-frames are
    /// dropped until `is_keyframe == true` arrives so decoders do not stall waiting for the GOP.
    pub fn try_send_video_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool) -> bool {
        Self::dump_video_packet(channel, &payload);
        let len = payload.len();
        let accepted = match &self.video_tx {
            VideoTx::Usb(tx) => {
                let ok = tx.try_send(UsbVideo {
                    packet: TransportPacket { channel, payload }, desktop: None,
                }).is_ok();
                if !ok && let Some(fb) = &self.usb_feedback {
                    fb.record_video_drop();
                }
                ok
            }
            VideoTx::Mpsc(tx) => tx.try_send(TransportPacket { channel, payload }).is_ok(),
            VideoTx::Managed(q) => q.push_frame(TransportPacket { channel, payload }, is_keyframe),
        };
        self.account_video(channel, len, accepted)
    }
}

#[cfg(target_os = "linux")]
fn set_busy_poll(fd: i32, us: libc::c_int) {
    // Best effort: some kernels/NICs do not support busy polling.
    unsafe {
        libc::setsockopt(
            fd, libc::SOL_SOCKET, SO_BUSY_POLL,
            (&us as *const libc::c_int).cast(),
            std::mem::size_of_val(&us) as libc::socklen_t,
        );
    }
}

const TCP_IDLE_POLL_TIMEOUT: Duration = Duration::from_secs(2);

struct TcpTickGate {
    active: bool,
    last_media: Instant,
}

impl TcpTickGate {
    fn new(now: Instant) -> Self {
        Self { active: true, last_media: now }
    }

    fn on_media(&mut self, now: Instant) -> bool {
        self.last_media = now;
        let resumed = !self.active;
        self.active = true;
        resumed
    }

    fn on_tick(&mut self, now: Instant, has_work: bool) -> bool {
        self.active = has_work
            || now.saturating_duration_since(self.last_media) < TCP_IDLE_POLL_TIMEOUT;
        self.active
    }
}

#[cfg(target_os = "linux")]
struct BusyPoll {
    adaptive: bool,
    active: bool,
    last_media: Instant,
}

#[cfg(target_os = "linux")]
impl BusyPoll {
    fn update(&mut self, now: Instant, media: bool) -> Option<i32> {
        if !self.adaptive { return None; }
        if media { self.last_media = now; }
        let active = now.saturating_duration_since(self.last_media) < Duration::from_secs(2);
        if active == self.active { return None; }
        self.active = active;
        Some(if active { 50 } else { 0 })
    }
}

/// Configure low-latency TCP socket options:
/// - `TCP_NODELAY` (disable Nagle's algorithm)
/// - 4 MiB send/recv buffers
/// - TCP KeepAlive (`idle=5s, interval=2s, retries=3`, matching `ConfigureSocketKeepAlive`)
/// - DSCP AF41 (`0x88`, RFC 8325 WMM Video AC_VI) + `SO_PRIORITY=5` (Linux equivalent of `TcpQosFlow`)
/// Ask the kernel to ACK immediately instead of batching delayed ACKs.
#[cfg(target_os = "linux")]
fn set_tcp_quickack(fd: std::os::unix::io::RawFd) {
    let quickack: libc::c_int = 1;
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            TCP_QUICKACK,
            (&quickack as *const libc::c_int).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

pub fn configure_tcp_stream(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let sock_ref = socket2::SockRef::from(stream);
    let _ = sock_ref.set_send_buffer_size(4 * 1024 * 1024);
    let _ = sock_ref.set_recv_buffer_size(4 * 1024 * 1024);
    let _ = sock_ref.set_keepalive(true);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let ka = socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(5))
            .with_interval(Duration::from_secs(2))
            .with_retries(3);
        let _ = sock_ref.set_tcp_keepalive(&ka);

        use std::os::unix::io::AsRawFd;
        let fd = stream.as_raw_fd();
        #[cfg(target_os = "linux")]
        {
            // Stop the kernel hiding multiple frames in front of interactive data: tokio only
            // writes again once unsent bytes drop below lowat, which keeps input low-latency
            // even while a big video frame is draining.
            let lowat = NOTSENT_LOWAT_BYTES;
            unsafe {
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    TCP_NOTSENT_LOWAT,
                    (&lowat as *const u32).cast::<libc::c_void>(),
                    std::mem::size_of::<u32>() as libc::socklen_t,
                );
            }
            // Fail dead/half-open Wi-Fi sockets promptly instead of hanging writes forever.
            let user_timeout = TCP_USER_TIMEOUT_MS;
            unsafe {
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_TCP,
                    TCP_USER_TIMEOUT,
                    (&user_timeout as *const u32).cast::<libc::c_void>(),
                    std::mem::size_of::<u32>() as libc::socklen_t,
                );
            }
            set_tcp_quickack(fd);
            // Best-effort busy-poll on ingress to trim pose/gaze receive jitter.
            let busy_poll_us: libc::c_int = std::env::var("PICO_TCP_BUSY_POLL_US")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(50);
            if busy_poll_us > 0 {
                set_busy_poll(fd, busy_poll_us);
            }
        }
        // DSCP AF41 (34 << 2 = 0x88): maps to Wi-Fi WMM AC_VI (Video) on compliant routers
        let tos: libc::c_int = 34 << 2;
        match stream.local_addr() {
            Ok(SocketAddr::V4(_)) => unsafe {
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_IP,
                    libc::IP_TOS,
                    (&tos as *const libc::c_int).cast::<libc::c_void>(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
            },
            Ok(SocketAddr::V6(v6)) => unsafe {
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_IPV6,
                    libc::IPV6_TCLASS,
                    (&tos as *const libc::c_int).cast::<libc::c_void>(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
                if v6.ip().to_ipv4_mapped().is_some() {
                    let _ = libc::setsockopt(
                        fd,
                        libc::IPPROTO_IP,
                        libc::IP_TOS,
                        (&tos as *const libc::c_int).cast::<libc::c_void>(),
                        std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                    );
                }
            },
            Err(_) => {}
        }
        // Best-effort Linux egress queueing priority (5 = WMM Video / interactive bulk)
        let prio: libc::c_int = 5;
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PRIORITY,
                (&prio as *const libc::c_int).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

/// Outcome of an atomic `PRC1` token lookup + rebind/registration in `TcpReconnectRegistry`.
enum RebindOutcome {
    /// Stream was delivered to an existing live session's rebind channel.
    Rebound,
    /// Existing live session's rebind channel is momentarily full; excess socket was dropped.
    Busy,
    /// No live session owned `token`; a new channel was atomically registered under the same lock.
    NewSession {
        stream: TcpStream,
        rebind_tx: mpsc::Sender<TcpStream>,
        rebind_rx: mpsc::Receiver<TcpStream>,
    },
}

/// Shared server-side registry mapping active `PRC1` reconnect tokens -> live TCP transport sessions.
/// Enables zero-interruption socket rebinding when an HMD reconnects within the 5s recovery window
/// (or reconnects proactively while the old socket is half-open after a Wi-Fi roam).
#[derive(Clone, Default)]
pub struct TcpReconnectRegistry {
    sessions: Arc<Mutex<HashMap<u64, mpsc::Sender<TcpStream>>>>,
}

impl TcpReconnectRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn unregister(&self, token: u64, tx: &mpsc::Sender<TcpStream>) {
        let mut g = self.sessions.lock().unwrap();
        if g.get(&token).is_some_and(|cur| cur.same_channel(tx)) {
            g.remove(&token);
        }
    }

    /// Atomically rebind `stream` to an existing live session for `token`, or register a new
    /// recoverable session under a single mutex acquisition (preventing TOCTOU duplicate sessions
    /// and ensuring `TrySendError::Full` never overwrites a live session).
    fn rebind_or_register(&self, token: u64, stream: TcpStream) -> RebindOutcome {
        let mut g = self.sessions.lock().unwrap();
        let stream = match g.get(&token) {
            Some(tx) => match tx.try_send(stream) {
                Ok(()) => return RebindOutcome::Rebound,
                Err(mpsc::error::TrySendError::Full(_)) => return RebindOutcome::Busy,
                Err(mpsc::error::TrySendError::Closed(s)) => s,
            },
            None => stream,
        };
        let (rebind_tx, rebind_rx) = mpsc::channel(2);
        g.insert(token, rebind_tx.clone());
        RebindOutcome::NewSession {
            stream,
            rebind_tx,
            rebind_rx,
        }
    }
}

enum ReconnectMode {
    Disabled,
    Server {
        token: u64,
        registry: TcpReconnectRegistry,
        rebind_tx: mpsc::Sender<TcpStream>,
        rebind_rx: mpsc::Receiver<TcpStream>,
    },
    Client {
        addr: SocketAddr,
        interface: Option<String>,
        token: u64,
    },
}

enum SocketLoopExit {
    NetworkError,
    Rebound(TcpStream),
}

async fn write_reconnect_hello(stream: &mut TcpStream, token: u64) -> Result<()> {
    let hello = encode_reconnect_hello(token);
    stream.write_all(&hello).await?;
    Ok(())
}

/// Peek a newly accepted server TCP socket for the optional 17-byte `PRC1` reconnect hello
/// (matching `ps_base::TransportServerTcp3::PeekReconnectHello`).
///
/// - If the first byte is NOT `0xFE` (`CHANNEL_RECONNECT_HELLO`), returns immediately with `Ok(None)`
///   without consuming any bytes.
/// - If the first byte IS `0xFE`, reads and validates the 17-byte `PRC1` frame and returns `Ok(Some(token))`.
/// - If no bytes arrive within 150ms, returns `Ok(None)` so normal handshake proceeds without stalling.
pub async fn peek_reconnect_hello(stream: &mut TcpStream) -> Result<Option<u64>> {
    let mut first = [0u8; 1];
    match tokio::time::timeout(RECONNECT_HELLO_PEEK_TIMEOUT, stream.peek(&mut first)).await {
        Ok(Ok(0)) => anyhow::bail!("TCP peer closed before sending data"),
        Ok(Ok(_)) => {
            if first[0] != CHANNEL_RECONNECT_HELLO {
                return Ok(None);
            }
        }
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Ok(None),
    }

    let mut frame = [0u8; 17];
    tokio::time::timeout(RECONNECT_HELLO_READ_TIMEOUT, stream.read_exact(&mut frame))
        .await
        .context("timed out reading 17-byte PRC1 reconnect hello")?
        .context("failed reading 17-byte PRC1 reconnect hello")?;

    let len = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]);
    if len != 12 {
        anyhow::bail!("invalid PRC1 reconnect hello length: {len}");
    }
    let token =
        parse_reconnect_hello(&frame[5..17]).context("invalid PRC1 reconnect hello payload")?;
    Ok(Some(token))
}

/// Accept a server TCP socket with `PRC1` reconnect-hello inspection and session rebinding.
///
/// - Returns `Ok(None)` if the socket was transparently rebound to an existing live `PeerSession`
///   (caller should NOT spawn a new `PeerSession`).
/// - Returns `Ok(Some((sender, rx)))` for a brand-new session.
pub async fn accept_tcp_with_reconnect(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    registry: TcpReconnectRegistry,
) -> Result<Option<(PeerSender, mpsc::Receiver<TransportPacket>)>> {
    let token = peek_reconnect_hello(&mut stream).await?;
    if let Some(tok) = token {
        if tok == 0 {
            debug!(
                peer = %peer_addr,
                "{}", crate::i18n::tr("[reconnect-diag][server] ignoring zero PRC1 token; running session without reconnect rebind", "[重连诊断][服务端] 忽略值为零的 PRC1 令牌，本次会话不启用重连重绑")
            );
            return Ok(Some(spawn_tcp_transport_internal(
                stream,
                peer_addr,
                ReconnectMode::Disabled,
            )));
        }
        match registry.rebind_or_register(tok, stream) {
            RebindOutcome::Rebound => {
                info!(
                    peer = %peer_addr,
                    token = format_args!("{tok:#018x}"),
                    "{}",
                    crate::i18n::tr("[reconnect-diag][server] transparently rebound TCP socket to existing session", "[重连诊断][服务端] 已将 TCP 套接字无感重绑到现有会话")
                );
                return Ok(None);
            }
            RebindOutcome::Busy => {
                warn!(
                    peer = %peer_addr,
                    token = format_args!("{tok:#018x}"),
                    "{}",
                    crate::i18n::tr("[reconnect-diag][server] reconnect burst dropped (rebind queue busy for active session)", "[重连诊断][服务端] 丢弃突发重连请求（活动会话的重绑队列正忙）")
                );
                return Ok(None);
            }
            RebindOutcome::NewSession {
                stream: s,
                rebind_tx,
                rebind_rx,
            } => {
                debug!(
                    peer = %peer_addr,
                    token = format_args!("{tok:#018x}"),
                    "{}", crate::i18n::tr("[reconnect-diag][server] creating new recoverable TCP session", "[重连诊断][服务端] 正在创建可恢复的 TCP 会话")
                );
                let pair = spawn_tcp_transport_internal(
                    s,
                    peer_addr,
                    ReconnectMode::Server {
                        token: tok,
                        registry,
                        rebind_tx,
                        rebind_rx,
                    },
                );
                return Ok(Some(pair));
            }
        }
    }

    Ok(Some(spawn_tcp_transport_internal(
        stream,
        peer_addr,
        ReconnectMode::Disabled,
    )))
}

/// Split a `TcpStream` into a `PeerSender` and an incoming `mpsc::Receiver<TransportPacket>`
/// with DSCP QoS, TCP keepalive, `TCP_INFO` congestion purging, and keyframe resync.
pub fn spawn_tcp_transport(
    stream: TcpStream,
    peer_addr: SocketAddr,
) -> (PeerSender, mpsc::Receiver<TransportPacket>) {
    spawn_tcp_transport_internal(stream, peer_addr, ReconnectMode::Disabled)
}

/// Dial an HMD's TCP service port with automatic 17-byte `PRC1` reconnect hello & 5s transparent recovery.
pub async fn connect_tcp(
    addr: SocketAddr,
) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    connect_tcp_on(addr, None, true).await
}

pub(crate) async fn connect_tcp_on(
    addr: SocketAddr,
    interface: Option<String>,
    allow_fallback: bool,
) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    // The 17-byte PRC1 reconnect hello is a v20.6.7 (Space Pro) extension. Headsets on the
    // older 10.6.6 protocol (PICO 4 Ultra) drop the connection as soon as they see it, so it is
    // opt-in via PICO_TCP_PRC1=1 rather than always sent.
    let prc1 = std::env::var("PICO_TCP_PRC1").as_deref() == Ok("1");
    connect_tcp_inner(addr, prc1, interface, allow_fallback).await
}

/// Older peers require a channel-0 RPC first and never negotiate a recovery token.
#[cfg(test)]
pub(crate) async fn connect_tcp_with_recovery(
    addr: SocketAddr,
    enable_prc1: bool,
) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    connect_tcp_inner(addr, enable_prc1, None, true).await
}

/// Dial an HMD with an explicit choice of the PRC1 reconnect hello.
pub async fn connect_tcp_with_prc1(
    addr: SocketAddr,
    prc1: bool,
) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    connect_tcp_inner(addr, prc1, None, true).await
}

async fn dial_tcp(
    addr: SocketAddr,
    interface: Option<&str>,
    allow_fallback: bool,
) -> std::io::Result<TcpStream> {
    #[cfg(target_os = "linux")]
    if let Some(name) = interface {
        let attempt = async {
            let socket = if addr.is_ipv4() {
                tokio::net::TcpSocket::new_v4()?
            } else {
                tokio::net::TcpSocket::new_v6()?
            };
            socket.bind_device(Some(name.as_bytes()))?;
            socket.connect(addr).await
        };
        match tokio::time::timeout(Duration::from_millis(750), attempt).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(err)) if !allow_fallback => return Err(err),
            Err(_) if !allow_fallback => return Err(std::io::ErrorKind::TimedOut.into()),
            _ => debug!(%addr, %name, "LAN dial failed; trying default route"),
        }
    }
    TcpStream::connect(addr).await
}

async fn connect_tcp_inner(
    addr: SocketAddr,
    prc1: bool,
    interface: Option<String>,
    allow_fallback: bool,
) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    let mut stream = dial_tcp(addr, interface.as_deref(), allow_fallback)
        .await
        .with_context(|| format!("connecting to PICO HMD at {addr}"))?;
    configure_tcp_stream(&stream);
    if !prc1 {
        info!(peer = %addr, "Wi-Fi RPC-first handshake (PRC1 disabled)");
        return Ok(spawn_tcp_transport(stream, addr));
    }
    let token = generate_reconnect_token();
    write_reconnect_hello(&mut stream, token)
        .await
        .with_context(|| format!("sending initial PRC1 reconnect hello to {addr}"))?;
    debug!(
        peer = %addr,
        token = format_args!("{token:#018x}"),
        "{}", crate::i18n::tr("[reconnect-diag][client] sent initial PRC1 reconnect hello", "[重连诊断][客户端] 已发送初始 PRC1 重连握手")
    );
    Ok(spawn_tcp_transport_internal(
        stream,
        addr,
        ReconnectMode::Client { addr, token, interface },
    ))
}

fn generate_reconnect_token() -> u64 {
    let b = *Uuid::new_v4().as_bytes();
    let v = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    if v == 0 { 1 } else { v }
}

fn bump_resync(resync_tx: &watch::Sender<u64>) {
    let next = resync_tx.borrow().wrapping_add(1);
    let _ = resync_tx.send(next);
}

#[cfg(target_os = "linux")]
fn write_half_raw_fd(w: &OwnedWriteHalf) -> std::os::unix::io::RawFd {
    use std::os::unix::io::AsRawFd;
    w.as_ref().as_raw_fd()
}

#[cfg(not(target_os = "linux"))]
fn write_half_raw_fd(_w: &OwnedWriteHalf) -> i32 {
    -1
}

// Walk the extension headers without allocating or copying an encoded AU.
// Require at least one known, correctly sized field to avoid guessing indices
// from arbitrary raw NALs. Unknown TLVs can accompany known fields.
fn diagnostic_extension_offset(payload: &[u8]) -> Option<usize> {
    let count = *payload.get(4)?;
    let mut known = false;
    let mut pos: usize = 5;
    for _ in 0..count {
        let header = payload.get(pos..)?.first_chunk::<6>()?;
        let kind = u16::from_be_bytes([header[0], header[1]]);
        let size = u32::from_be_bytes(header[2..].try_into().ok()?) as usize;
        match (kind, size) {
            (1, 28) | (2, 24) | (3, 16) | (9, 8) => known = true,
            (1..=3 | 9, _) => return None,
            _ => {}
        }
        pos = (pos + 6).checked_add(size)?;
        if pos > payload.len() { return None; }
    }
    known.then_some(pos)
}

// Require a recognized Dynamic or DynamicExtension header and Annex-B AU.
fn diagnostic_dynamic_index(payload: &[u8]) -> Option<u32> {
    let annex_b = |offset| payload.get(offset..).is_some_and(|p|
        p.starts_with(&[0, 0, 0, 1]) || p.starts_with(&[0, 0, 1]));
    if diagnostic_extension_offset(payload).is_some_and(annex_b) {
        return Some(u32::from_be_bytes(*payload.first_chunk::<4>()?));
    }
    if !annex_b(48) && !annex_b(60) { return None; }
    // A plausible quaternion is required as well; raw Annex-B and other
    // formats may coincidentally contain a start code at either offset.
    let orientation = payload.get(4..20)?;
    let norm: f32 = orientation.chunks_exact(4).map(|v| {
        let f = f32::from_le_bytes(v.try_into().unwrap());
        f * f
    }).sum();
    if !(0.5..=1.5).contains(&norm) { return None; }
    Some(u32::from_be_bytes(payload.first_chunk::<4>().copied()?))
}

fn video_can_start(audio_active: bool, unsent_bytes: u32) -> bool {
    !audio_active || unsent_bytes <= AUDIO_VIDEO_UNSENT_LIMIT
}

// Readiness uses TCP_NOTSENT_LOWAT, which is higher than the PCM guard.
// Back off only after several probes without progress. A PCM/RPC arrival
// cancels the enclosing select branch and resets the backoff.
#[derive(Default)]
struct AdmissionWait {
    previous: Option<u32>,
    stalled: u8,
}

impl AdmissionWait {
    fn next(&mut self, unsent: u32) -> Duration {
        if self.previous.replace(unsent).is_some_and(|last| unsent >= last) {
            self.stalled = self.stalled.saturating_add(1);
        } else {
            self.stalled = 0;
        }
        Duration::from_millis(if self.stalled >= 3 { 2 } else { 1 })
    }
}

async fn next_writable_video(
    writer: &OwnedWriteHalf, raw_fd: i32, queue: &QueuedVideoQueue, speaker: &SpeakerQueue,
) -> std::io::Result<Option<(QueuedVideoPacket, Option<u32>)>> {
    // This entire wait is inside the biased writer select. A newly ready
    // RPC or PCM packet cancels it before we remove a video AU from its queue.
    let mut wait = AdmissionWait::default();
    while queue.wait_pending().await {
        writer.writable().await?;
        let audio_active = speaker.recently_active(Instant::now());
        let sampled_unsent = if audio_active { Some(tcp_unsent_bytes(raw_fd)) } else { None };
        let unsent = sampled_unsent.unwrap_or(0);
        if video_can_start(audio_active, unsent) {
            if let Some(packet) = queue.try_pop() {
                return Ok(Some((packet, sampled_unsent)));
            }
            // A producer may have retired or purged the queued frame.
            continue;
        }
        // Only poll while a backed-up socket actually needs to drain.
        // No fixed delay on the healthy path, no busy spinning.
        tokio::time::sleep(wait.next(unsent)).await;
    }
    Ok(None)
}

async fn run_writer_half(
    mut writer: OwnedWriteHalf,
    mut ctrl_rx: PriorityReceiver,
    video_queue: Arc<QueuedVideoQueue>,
    resync_tx: watch::Sender<u64>,
    mut cancel_rx: watch::Receiver<bool>,
    peer_addr: String,
) -> (PriorityReceiver, bool) {
    let raw_fd = write_half_raw_fd(&writer);
    let now = Instant::now();
    let mut tick_gate = TcpTickGate::new(now);
    #[cfg(target_os = "linux")]
    let mut busy = BusyPoll {
        adaptive: std::env::var_os("PICO_TCP_BUSY_POLL_US").is_none(),
        active: true,
        last_media: now,
    };
    let mut timings = HashMap::<u8, [crate::media::timing::Samples; 3]>::new();
    let mut writes = [WriteWindow::default(); 256];
    let mut tcp_tick = tokio::time::interval(TCP_INFO_POLL_INTERVAL);
    tcp_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut prev_info: Option<TcpInfoSnapshot> = None;
    let mut last_purge: Option<Instant> = None;
    let mut session_closed = false;

    // Once dequeued, finish both eyes on this connection, even across
    // a purge. Keep control/audio priority between the two wire packets.
    let mut pending_eye: Option<(TransportPacket, Instant)> = None;
    let mut last_video_write: [Option<Instant>; 256] = [None; 256];
    let speaker = Arc::clone(&ctrl_rx.speaker);
    let mut last_audio_write: Option<Instant> = None;
    loop {
        // Short-circuit via `tick_gate.active` so the active media hot path
        // takes zero extra queue locks.
        let poll_tcp = tick_gate.active
            || pending_eye.is_some()
            || video_queue.has_pending_or_overflowed();
        let (pkt, mut mate_pkt, video_since, audio_since, sampled_unsent) = tokio::select! {
            biased;
            res = cancel_rx.changed() => {
                if res.is_err() || *cancel_rx.borrow() {
                    break;
                }
                continue;
            }
            c = ctrl_rx.recv_timed() => match c {
                Some((p, at)) => (p, None, None, at, None),
                None => {
                    session_closed = true;
                    break;
                }
            },
            ready = writer.writable(), if pending_eye.is_some() => {
                if let Err(e) = ready {
                    debug!(peer = %peer_addr, err = %e, "TCP stereo mate socket readiness failed");
                    break;
                }
                // Keep stereo ordering; let ready RPC/PCM run while waiting
                // for the mate's socket, but never drop an already-started pair.
                let (pkt, since) = pending_eye.take().unwrap();
                (pkt, None, Some(since), None, None)
            }
            // Never replay missed samples in a burst after a blocked socket write.
            _ = tcp_tick.tick(), if poll_tcp => {
                tcp_tick.reset();
                let tick_now = Instant::now();
                #[cfg(target_os = "linux")]
                if let Some(us) = busy.update(tick_now, false) {
                    set_busy_poll(raw_fd, us);
                }
                let tcp_info = read_tcp_info(raw_fd);
                video_queue.sample_link(tcp_info, tcp_unsent_bytes(raw_fd), &mut writes);
                let cooldown_ok = last_purge.is_none_or(|t| t.elapsed() >= TCP_PURGE_COOLDOWN);
                if cooldown_ok && video_queue.take_overflowed() {
                    warn!(
                        peer = %peer_addr,
                        "{}",
                        crate::i18n::tr("[ABR] video queue overflowed; requesting keyframe", "[ABR] 视频队列溢出；正在请求关键帧")
                    );
                    last_purge = Some(Instant::now());
                    bump_resync(&resync_tx);
                    continue;
                }
                // 1. Drop stale queued video if head-of-queue aged past STALE_VIDEO_AGE
                let (stale_cnt, stale_bytes, oldest_ms, global_resync) = video_queue.purge_if_stale(STALE_VIDEO_AGE);
                if stale_cnt > 0 {
                    if !cooldown_ok && global_resync {
                        video_queue.overflowed.store(true, Ordering::Release);
                    } else if global_resync {
                        warn!(
                            peer = %peer_addr,
                            dropped = stale_cnt,
                            bytes = stale_bytes,
                            oldest_age_ms = oldest_ms,
                            "{}",
                            crate::i18n::tr("[ABR] purged stale queued video frames", "[ABR] 已清理队列中的过期视频帧")
                        );
                        last_purge = Some(Instant::now());
                        bump_resync(&resync_tx);
                    }
                    continue;
                }
                // 2. Poll Linux kernel TCP_INFO for RTT/cwnd saturation or retransmit spikes
                if let Some(cur) = tcp_info {
                    if is_tcp_congested(prev_info, cur) && cooldown_ok {
                        let (cnt, bytes, oldest) = video_queue.purge_channels(false);
                        if cnt > 0 {
                            warn!(
                                peer = %peer_addr,
                                rtt_ms = cur.rtt_us / 1000,
                                unacked = cur.unacked,
                                cwnd = cur.snd_cwnd,
                                retrans = cur.total_retrans,
                                dropped = cnt,
                                bytes,
                                oldest_age_ms = oldest,
                                "{}",
                                crate::i18n::tr("[ABR] TCP_INFO congestion detected; purged queued media & requesting keyframe", "[ABR] 检测到 TCP_INFO 拥塞；已清理排队媒体数据并请求关键帧")
                            );
                            last_purge = Some(Instant::now());
                            bump_resync(&resync_tx);
                        }
                    }
                    prev_info = Some(cur);
                }
                if !tick_gate.on_tick(
                    tick_now,
                    pending_eye.is_some() || video_queue.has_pending_or_overflowed(),
                ) {
                    // Drop stale TCP_INFO baseline so retransmits accrued during idle
                    // standby do not trigger a false congestion purge upon resuming.
                    prev_info = None;
                }
                continue;
            }
            v = next_writable_video(&writer, raw_fd, &video_queue, &speaker), if pending_eye.is_none() => match v {
                Ok(Some((q, sampled_unsent))) => {
                    if q.enqueued_at.elapsed() > q.max_age {
                        let (extra, extra_bytes, _, global_resync) = video_queue.purge_after_dropped_frame(q.pkt.channel, q.packet_count());
                        let cooldown_ok = last_purge.is_none_or(|t| t.elapsed() >= TCP_PURGE_COOLDOWN);
                        if cooldown_ok && global_resync {
                            warn!(
                                peer = %peer_addr,
                                dropped = extra + q.packet_count(),
                                bytes = extra_bytes + q.payload_bytes(),
                                oldest_age_ms = q.enqueued_at.elapsed().as_millis() as u64,
                                "{}",
                                crate::i18n::tr("[ABR] dropped stale video frame(s) & requesting keyframe", "[ABR] 已丢弃过期视频帧并请求关键帧")
                            );
                            last_purge = Some(Instant::now());
                            bump_resync(&resync_tx);
                        }
                        continue;
                    }
                    (q.pkt, q.mate, Some(q.enqueued_at), None, sampled_unsent)
                }
                Ok(None) => {
                    session_closed = true;
                    break;
                }
                Err(e) => {
                    debug!(peer = %peer_addr, err = %e, "TCP socket readiness failed");
                    break;
                }
            },
        };

        let header = match packet_header(pkt.channel, pkt.payload.len()) {
            Ok(header) => header,
            Err(e) => {
                warn!(peer = %peer_addr, err = %e, "{}", crate::i18n::tr("encode error", "编码错误"));
                if let (Some(mate), Some(since)) = (mate_pkt, video_since) {
                    pending_eye = Some((mate, since));
                }
                continue;
            }
        };
        let write_started = video_since.or(audio_since).map(|_| Instant::now());
        if let (Some(since), Some(now)) = (video_since, write_started)
            && let Some(mate_len) = mate_pkt.as_ref().map(|m| m.payload.len())
            && {
                let audio_active = speaker.recently_active(now);
                let unsent = if audio_active {
                    sampled_unsent.unwrap_or_else(|| tcp_unsent_bytes(raw_fd))
                } else {
                    0
                };
                should_split_stereo_for_audio(audio_active, pkt.payload.len(), mate_len, unsent)
            }
            && let Some(mate) = mate_pkt.take()
        {
            pending_eye = Some((mate, since));
        }
        let mate_header = match mate_pkt.as_ref() {
            Some(mate) => match packet_header(mate.channel, mate.payload.len()) {
                Ok(h) => Some(h),
                Err(e) => {
                    warn!(peer = %peer_addr, err = %e, "{}", crate::i18n::tr("stereo mate encode error", "双目配对帧编码错误"));
                    None
                }
            },
            None => None,
        };
        if let Some(now) = write_started {
            if tick_gate.on_media(now) {
                tcp_tick.reset();
            }
            #[cfg(target_os = "linux")]
            if let Some(us) = busy.update(now, true) {
                set_busy_poll(raw_fd, us);
            }
        }
        // Coalesce single packet (or stereo pair: hdr1 + eye1 + hdr2 + eye2) into
        // one writev syscall without copying payloads into a staging buffer.
        let write_res = if let (Some(mate), Some(mhdr)) = (mate_pkt.as_ref(), mate_header.as_ref()) {
            let mut frame = Buf::chain(
                Buf::chain(header.as_slice(), pkt.payload.as_ref()),
                Buf::chain(mhdr.as_slice(), mate.payload.as_ref()),
            );
            trace!(
                peer = %peer_addr,
                ch_l = pkt.channel, len_l = pkt.payload.len(),
                ch_r = mate.channel, len_r = mate.payload.len(),
                "TCP TX stereo pair writev"
            );
            tokio::select! {
                biased;
                _ = cancel_rx.wait_for(|cancelled| *cancelled) => {
                    debug!(peer = %peer_addr, "{}", crate::i18n::tr("[reconnect-diag] cancelled in-flight TCP write", "[reconnect-diag] 已取消进行中的 TCP 写入"));
                    break;
                }
                res = writer.write_all_buf(&mut frame) => res,
            }
        } else {
            let mut frame = Buf::chain(header.as_slice(), pkt.payload.as_ref());
            trace!(
                peer = %peer_addr,
                channel = pkt.channel,
                len = pkt.payload.len(),
                "{}", crate::i18n::tr("TCP TX", "TCP 发送")
            );
            tokio::select! {
                biased;
                _ = cancel_rx.wait_for(|cancelled| *cancelled) => {
                    debug!(peer = %peer_addr, "{}", crate::i18n::tr("[reconnect-diag] cancelled in-flight TCP write", "[reconnect-diag] 已取消进行中的 TCP 写入"));
                    break;
                }
                res = writer.write_all_buf(&mut frame) => res,
            }
        };
        if let Err(e) = write_res {
            debug!(peer = %peer_addr, "{}", crate::tr_fmt!("TCP write error: {e}", "TCP 写入错误：{e}"));
            break;
        }
        if let Some(since) = audio_since {
            let completed = Instant::now();
            speaker.record_write(completed.saturating_duration_since(since));
            if tracing::enabled!(target: "pico_connect_linux::wire_audio", tracing::Level::TRACE) {
                trace!(target: "pico_connect_linux::wire_audio",
                    channel = pkt.channel, bytes = pkt.payload.len(),
                    gap_us = ?last_audio_write.map(|last| completed.saturating_duration_since(last).as_micros() as u64),
                    queue_us = write_started.unwrap_or(completed).saturating_duration_since(since).as_micros() as u64,
                    write_us = completed.saturating_duration_since(write_started.unwrap_or(completed)).as_micros() as u64,
                    unsent_bytes = tcp_unsent_bytes(raw_fd), "audio socket write completed");
            }
            last_audio_write = Some(completed);
        }
        if let Some(since) = video_since {
            let completed = Instant::now();
            let channel = pkt.channel as usize;
            if crate::media::timing::enabled() {
                let [queue, write, total] = timings.entry(pkt.channel).or_default();
                let start = write_started.unwrap_or(completed);
                total.record("tcp_total", &peer_addr, pkt.channel, completed.saturating_duration_since(since).as_micros() as u64);
                queue.record("tcp_queue", &peer_addr, pkt.channel, start.saturating_duration_since(since).as_micros() as u64);
                write.record("tcp_write", &peer_addr, pkt.channel, completed.saturating_duration_since(start).as_micros() as u64);
            }
            let delayed = u32::from(completed.saturating_duration_since(since) >= Duration::from_millis(15));
            let window = &mut writes[channel];
            window.frames += 1;
            window.delayed += delayed;
            if tracing::enabled!(target: "pico_connect_linux::wire_video", tracing::Level::TRACE) {
                let index = diagnostic_dynamic_index(&pkt.payload);
                let gap_us = last_video_write[channel].map(|last| completed.saturating_duration_since(last).as_micros() as u64);
                trace!(target: "pico_connect_linux::wire_video",
                    channel = pkt.channel, frame_index = ?index, bytes = pkt.payload.len(),
                    gap_us = ?gap_us,
                    queue_us = write_started.unwrap_or(completed).saturating_duration_since(since).as_micros() as u64,
                    write_us = completed.saturating_duration_since(write_started.unwrap_or(completed)).as_micros() as u64,
                    unsent_bytes = tcp_unsent_bytes(raw_fd), "video socket write completed");
            }
            last_video_write[channel] = Some(completed);
            if let (Some(mate), Some(_)) = (mate_pkt.as_ref(), mate_header.as_ref()) {
                let mch = mate.channel as usize;
                let mwin = &mut writes[mch];
                mwin.frames += 1;
                mwin.delayed += delayed;
                last_video_write[mch] = Some(completed);
            }
        }
    }

    if session_closed {
        let _ = writer.shutdown().await;
    }
    (ctrl_rx, session_closed)
}

async fn run_reader_half(
    mut reader: OwnedReadHalf,
    in_tx: mpsc::Sender<TransportPacket>,
    mut cancel_rx: watch::Receiver<bool>,
    peer_addr: String,
) -> (mpsc::Sender<TransportPacket>, bool) {
    let mut dec = PacketDecoder::new();
    let mut session_closed = false;
    #[cfg(target_os = "linux")]
    let raw_fd = {
        use std::os::unix::io::AsRawFd;
        reader.as_ref().as_raw_fd()
    };

    loop {
        let min_spare = match dec.peek_header() {
            Some((_ch, len)) => (5usize.saturating_add(len as usize))
                .saturating_sub(dec.buffered_len())
                .clamp(4 * 1024, 64 * 1024),
            None => 4 * 1024,
        };
        let read_res = tokio::select! {
            biased;
            res = cancel_rx.changed() => {
                if res.is_err() || *cancel_rx.borrow() {
                    break;
                }
                continue;
            }
            _ = in_tx.closed() => {
                debug!(peer = %peer_addr, "{}", crate::i18n::tr("TCP session dropped receiver, closing reader", "TCP 会话接收端已释放；正在关闭读取端"));
                session_closed = true;
                break;
            }
            res = reader.read_buf(dec.read_buf_mut(min_spare)) => res,
        };

        match read_res {
            Ok(0) => {
                debug!(peer = %peer_addr, "{}", crate::i18n::tr("TCP peer closed connection", "TCP 对端已关闭连接"));
                break;
            }
            Ok(_n) => {
                #[cfg(target_os = "linux")]
                set_tcp_quickack(raw_fd);
                loop {
                    match dec.decode_next() {
                        Ok(Some(pkt)) => {
                            if pkt.channel == CHANNEL_RECONNECT_HELLO {
                                if let Ok(token) = parse_reconnect_hello(&pkt.payload) {
                                    debug!(
                                        peer = %peer_addr,
                                        token = format_args!("{token:#018x}"),
                                        "{}", crate::i18n::tr("received PRC1 reconnect hello", "收到 PRC1 重连握手")
                                    );
                                }
                                continue;
                            }
                            trace!(
                                peer = %peer_addr,
                                channel = pkt.channel,
                                len = pkt.payload.len(),
                                "{}", crate::i18n::tr("TCP RX", "TCP 接收")
                            );
                            let send_res = tokio::select! {
                                biased;
                                _ = cancel_rx.wait_for(|&c| c) => {
                                    return (in_tx, false);
                                }
                                res = in_tx.send(pkt) => res,
                            };
                            if send_res.is_err() {
                                return (in_tx, true);
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            warn!(peer = %peer_addr, err = %e, "{}", crate::i18n::tr("TCP framing error", "TCP 帧解析错误"));
                            return (in_tx, false);
                        }
                    }
                }
            }
            Err(e) => {
                debug!(peer = %peer_addr, "{}", crate::tr_fmt!("TCP read error: {e}", "TCP 读取错误：{e}"));
                break;
            }
        }
    }

    (in_tx, session_closed)
}

fn spawn_tcp_transport_internal(
    stream: TcpStream,
    peer_addr: SocketAddr,
    mut mode: ReconnectMode,
) -> (PeerSender, mpsc::Receiver<TransportPacket>) {
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<TransportPacket>(256);
    let video_queue = Arc::new(QueuedVideoQueue::new());
    let (in_tx, in_rx) = mpsc::channel::<TransportPacket>(256);
    let (resync_tx, resync_rx) = watch::channel(0u64);
    let addr_str = peer_addr.to_string();
    let local_addr = Arc::new(Mutex::new(stream.local_addr().ok()));

    let vq_sup = Arc::clone(&video_queue);
    let addr_sup = addr_str.clone();
    let local_addr_sup = Arc::clone(&local_addr);
    let mut sender = PeerSender::new_managed(ctrl_tx, video_queue, addr_str, local_addr, resync_rx);
    let mut ctrl_rx = sender.priority_receiver(ctrl_rx);
    tokio::spawn(async move {
        let mut cur_stream = stream;
        let mut cur_in_tx = in_tx;
        let mut fast_fail_streak: u32 = 0;

        loop {
            let conn_started_at = Instant::now();
            configure_tcp_stream(&cur_stream);
            if let Ok(mut guard) = local_addr_sup.lock() {
                *guard = cur_stream.local_addr().ok();
            }
            let (reader, writer) = cur_stream.into_split();
            let (cancel_tx, cancel_rx) = watch::channel(false);

            let mut w_handle = tokio::spawn(run_writer_half(
                writer,
                ctrl_rx,
                Arc::clone(&vq_sup),
                resync_tx.clone(),
                cancel_rx.clone(),
                addr_sup.clone(),
            ));
            let mut r_handle = tokio::spawn(run_reader_half(
                reader,
                cur_in_tx,
                cancel_rx,
                addr_sup.clone(),
            ));

            // Wait until reader exits, writer exits, OR a proactive server-side PRC1 rebind arrives
            let exit_reason: SocketLoopExit;
            let (w_res, r_res) = match &mut mode {
                ReconnectMode::Server { rebind_rx, .. } => {
                    tokio::select! {
                        w = &mut w_handle => {
                            let _ = cancel_tx.send(true);
                            let r = r_handle.await;
                            exit_reason = SocketLoopExit::NetworkError;
                            (w, r)
                        }
                        r = &mut r_handle => {
                            let _ = cancel_tx.send(true);
                            let w = w_handle.await;
                            exit_reason = SocketLoopExit::NetworkError;
                            (w, r)
                        }
                        Some(new_stream) = rebind_rx.recv() => {
                            let _ = cancel_tx.send(true);
                            let w = w_handle.await;
                            let r = r_handle.await;
                            exit_reason = SocketLoopExit::Rebound(new_stream);
                            (w, r)
                        }
                    }
                }
                _ => {
                    tokio::select! {
                        w = &mut w_handle => {
                            let _ = cancel_tx.send(true);
                            let r = r_handle.await;
                            exit_reason = SocketLoopExit::NetworkError;
                            (w, r)
                        }
                        r = &mut r_handle => {
                            let _ = cancel_tx.send(true);
                            let w = w_handle.await;
                            exit_reason = SocketLoopExit::NetworkError;
                            (w, r)
                        }
                    }
                }
            };

            let (returned_ctrl, w_closed) = match w_res {
                Ok(pair) => pair,
                Err(_) => break,
            };
            let (returned_in, r_closed) = match r_res {
                Ok(pair) => pair,
                Err(_) => break,
            };
            ctrl_rx = returned_ctrl;
            cur_in_tx = returned_in;

            if w_closed || r_closed || cur_in_tx.is_closed() {
                break;
            }

            if conn_started_at.elapsed() < Duration::from_millis(500) {
                fast_fail_streak = fast_fail_streak.saturating_add(1);
            } else {
                fast_fail_streak = 0;
            }
            if fast_fail_streak >= 3 && matches!(mode, ReconnectMode::Client { .. }) {
                warn!(
                    peer = %addr_sup,
                    streak = fast_fail_streak,
                    "{}",
                    crate::i18n::tr("[reconnect-diag][client] peer immediately rejected PRC1 reconnect repeatedly; closing stale session", "[重连诊断][客户端] 对端连续立即拒绝 PRC1 重连；正在关闭失效会话")
                );
                break;
            }

            // Purge stale queued video frames before any reconnect attempt (matches DropQueuedMediaData)
            let (dropped, dropped_bytes, oldest_ms) = vq_sup.purge_all();
            if dropped > 0 {
                debug!(
                    peer = %addr_sup,
                    dropped,
                    bytes = dropped_bytes,
                    oldest_age_ms = oldest_ms,
                    "{}", crate::i18n::tr("[reconnect-diag] purged queued video frames on socket transition", "[重连诊断] 切换套接字时已清空排队的视频帧")
                );
            }

            match exit_reason {
                SocketLoopExit::Rebound(new_stream) => {
                    info!(
                        peer = %addr_sup,
                        "{}",
                        crate::i18n::tr("[reconnect-diag][server] switched live session to proactive rebound socket", "[重连诊断][服务端] 已将活动会话切换至主动重绑的套接字")
                    );
                    cur_stream = new_stream;
                    ctrl_rx.speaker.reset();
                    vq_sup.reset_after_reconnect();
                    bump_resync(&resync_tx);
                    continue;
                }
                SocketLoopExit::NetworkError => {}
            }

            // Enter 5-second transparent recovery window (official TransportClientTcp3 / TransportSessionTcp3)
            match &mut mode {
                ReconnectMode::Disabled => break,
                ReconnectMode::Server {
                    token, rebind_rx, ..
                } => {
                    warn!(
                        peer = %addr_sup,
                        token = format_args!("{:#018x}", *token),
                        "{}",
                        crate::i18n::tr("[reconnect-diag][server] transient TCP error, waiting up to 5s for PRC1 rebind", "[重连诊断][服务端] 发生瞬态 TCP 错误，最多等待 5s 进行 PRC1 重绑")
                    );
                    let recovered = tokio::select! {
                        _ = cur_in_tx.closed() => None,
                        res = tokio::time::timeout(RECOVERY_WINDOW, rebind_rx.recv()) => {
                            res.ok().flatten()
                        }
                    };
                    if let Some(new_stream) = recovered {
                        info!(
                            peer = %addr_sup,
                            token = format_args!("{:#018x}", *token),
                            "{}",
                            crate::i18n::tr("[reconnect-diag][server] transparent TCP recovery succeeded", "[重连诊断][服务端] 无感 TCP 恢复成功")
                        );
                        cur_stream = new_stream;
                        ctrl_rx.speaker.reset();
                        vq_sup.reset_after_reconnect();
                        bump_resync(&resync_tx);
                        continue;
                    } else {
                        warn!(
                            peer = %addr_sup,
                            token = format_args!("{:#018x}", *token),
                            "{}",
                            crate::i18n::tr("[reconnect-diag][server] 5s recovery window expired, closing session", "[重连诊断][服务端] 5s 恢复窗口已超时，正在关闭会话")
                        );
                        break;
                    }
                }
                ReconnectMode::Client { addr, token, interface } => {
                    warn!(
                        peer = %addr,
                        token = format_args!("{:#018x}", *token),
                        "{}",
                        crate::i18n::tr("[reconnect-diag][client] transient TCP error, attempting PRC1 reconnect within 5s", "[重连诊断][客户端] 发生瞬态 TCP 错误，正在 5s 内尝试 PRC1 重连")
                    );
                    let deadline = tokio::time::Instant::now() + RECOVERY_WINDOW;
                    let mut reconnected: Option<TcpStream> = None;
                    while tokio::time::Instant::now() < deadline && !cur_in_tx.is_closed() {
                        let remain =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        let attempt_timeout = remain.min(CLIENT_RECONNECT_ATTEMPT_TIMEOUT);
                        if attempt_timeout.is_zero() {
                            break;
                        }
                        let dial = tokio::select! {
                            _ = cur_in_tx.closed() => break,
                            res = tokio::time::timeout(attempt_timeout, dial_tcp(*addr, interface.as_deref(), true)) => res,
                        };
                        match dial {
                            Ok(Ok(mut s)) => {
                                configure_tcp_stream(&s);
                                if write_reconnect_hello(&mut s, *token).await.is_ok() {
                                    reconnected = Some(s);
                                    break;
                                }
                            }
                            Ok(Err(e)) => {
                                debug!(peer = %addr, "{}", crate::tr_fmt!("reconnect attempt failed: {e}", "重连尝试失败：{e}"));
                            }
                            Err(_) => {
                                debug!(peer = %addr, "{}", crate::i18n::tr("reconnect attempt timed out", "重连尝试超时"));
                            }
                        }
                        let sleep_dur = CLIENT_RECONNECT_BACKOFF
                            .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
                        if sleep_dur.is_zero() {
                            break;
                        }
                        tokio::select! {
                            _ = cur_in_tx.closed() => break,
                            _ = tokio::time::sleep(sleep_dur) => {}
                        }
                    }

                    if let Some(new_stream) = reconnected {
                        info!(
                            peer = %addr,
                            token = format_args!("{:#018x}", *token),
                            "{}",
                            crate::i18n::tr("[reconnect-diag][client] transparent TCP reconnect succeeded", "[重连诊断][客户端] 无感 TCP 重连成功")
                        );
                        cur_stream = new_stream;
                        ctrl_rx.speaker.reset();
                        vq_sup.reset_after_reconnect();
                        bump_resync(&resync_tx);
                        continue;
                    } else {
                        warn!(
                            peer = %addr,
                            token = format_args!("{:#018x}", *token),
                            "{}",
                            crate::i18n::tr("[reconnect-diag][client] 5s recovery budget exhausted, closing session", "[重连诊断][客户端] 5s 恢复预算已耗尽，正在关闭会话")
                        );
                        break;
                    }
                }
            }
        }

        // Clean teardown: unregister reconnect token and close video queue
        if let ReconnectMode::Server {
            token,
            registry,
            rebind_tx,
            ..
        } = mode
        {
            registry.unregister(token, &rebind_tx);
        }
        vq_sup.close();
    });

    (sender, in_rx)
}

#[cfg(test)]
mod tests {
    #[test]
    fn desktop_encoder_is_reported_only_for_an_admitted_current_generation() {
        use crate::media::encoder::EncoderBackend;
        let (ctrl, _ctrl_rx) = mpsc::channel(1);
        let (video, mut rx) = mpsc::channel(1);
        let observation = DesktopEncoderObservation::default();
        let peer = PeerSender::new(ctrl, video, "test".into(), false)
            .observing_desktop_encoder(observation.clone());
        let intel = peer.for_desktop_encoder(EncoderBackend::Qsv, Some("/dev/dri/renderD999999"));
        assert!(observation.current().is_none());
        assert!(peer.try_send_video(7, Bytes::from_static(b"fill")));
        assert!(!intel.try_send_desktop_frame(7, Bytes::from_static(b"rejected"), true, 60));
        assert!(observation.current().is_none());
        rx.try_recv().unwrap();
        assert!(intel.try_send_desktop_frame(7, Bytes::from_static(b"encoded"), true, 60));
        let route = observation.current().unwrap();
        assert_eq!(route.backend, EncoderBackend::Qsv);
        assert_eq!(route.label.as_deref(), Some("/dev/dri/renderD999999"));
        rx.try_recv().unwrap();

        let fallback = peer.for_desktop_encoder(EncoderBackend::Software, None);
        assert!(observation.current().is_none());
        assert!(fallback.try_send_native_desktop_frame(7, Bytes::from_static(b"fresh"), true, 60));
        drop(intel);
        assert_eq!(observation.current().unwrap().backend, EncoderBackend::Software);
        drop(fallback);
        assert!(observation.current().is_none());
    }

    use super::*;
    use crate::transport::framing::encode_packet;
    use bytes::BytesMut;
    use tokio::net::TcpListener;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn lan_dial_only_falls_back_when_allowed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let missing = Some("pico-missing0");
        assert!(dial_tcp(addr, missing, false).await.is_err());
        let stream = dial_tcp(addr, missing, true).await.unwrap();
        assert_eq!(stream.peer_addr().unwrap(), addr);
    }

    fn stereo_pair(left: u8, right: u8) -> [TransportPacket; 2] {
        [
            TransportPacket {
                channel: left,
                payload: Bytes::from_static(b"left"),
            },
            TransportPacket {
                channel: right,
                payload: Bytes::from_static(b"right"),
            },
        ]
    }

    #[test]
    fn desktop_pause_only_fences_current_output_and_cannot_purge_replacement() {
        use crate::media::{dynamic_packet::VideoPacketFormat, encoder::EncoderBackend};
        use crate::proto::ps_rpc::package_config::PackageType;

        let q = Arc::new(QueuedVideoQueue::new());
        let peer = PeerSender::new_managed(
            mpsc::channel(1).0, q.clone(), "test".into(),
            Arc::new(Mutex::new(None)), watch::channel(0).1,
        );
        let format = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
        let packet = |n| format.serialize_extensions(n, &[], b"au");
        let observation = DesktopEncoderObservation::new(format);
        let worker = peer.observing_desktop_encoder(observation.clone());
        let old = worker.for_desktop_encoder(EncoderBackend::Qsv, None);
        let other = peer.observing_desktop_encoder(DesktopEncoderObservation::new(format));
        assert!(old.try_send_native_desktop_frame(3, packet(41), true, 90));
        assert!(other.try_send_desktop_frame(4, packet(9), true, 60));
        assert!(worker.pause_desktop_encoder(3));
        assert!(!old.try_send_native_desktop_frame(3, packet(42), true, 90));
        let resumed = worker.for_desktop_encoder(EncoderBackend::Qsv, None);
        assert!(!resumed.try_send_native_desktop_frame(3, packet(42), false, 90));
        assert_eq!(q.try_pop().unwrap().pkt.channel, 4);
        assert!(q.try_pop().is_none());
        assert!(resumed.try_send_native_desktop_frame(3, packet(42), true, 90));
        let next = peer.restart_desktop_encoder(&observation, 3);
        let replacement = peer.observing_desktop_encoder(next);
        assert_eq!(replacement.desktop_start_index(), 43);
        assert!(replacement.try_send_desktop_frame(3, packet(43), true, 90));
        assert!(!worker.pause_desktop_encoder(3));
        assert_eq!(q.try_pop().unwrap().pkt.payload, packet(43));
    }


    #[test]
    fn usb_stereo_backpressure_cannot_admit_only_one_eye() {
        let (peer, mut rx, _fb) = PeerSender::usb(mpsc::channel(1).0, "usb".into(), UsbLinkSpeed::HighSpeed);
        let queue = |n: u8| peer.try_send_stereo_pair(
            (5, Bytes::from(vec![n, 0])), (7, Bytes::from(vec![n, 1])), true, 90);
        assert!(queue(1));
        let first = rx.try_recv().unwrap().into_current().unwrap();
        assert_eq!((first.channel, first.payload.as_ref()), (5, &[1,0][..]));
        assert!(!queue(2));
        let mate = rx.try_recv().unwrap().into_current().unwrap();
        assert_eq!((mate.channel, mate.payload.as_ref()), (7, &[1,1][..]));
        assert!(rx.try_recv().is_err());
        assert!(queue(3));
    }

    #[test]
    fn usb_video_feedback_tracks_drops_slow_writes_and_audio_pressure() {
        let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
        let (mut peer, mut rx, fb) =
            PeerSender::usb(ctrl_tx, "usb".into(), UsbLinkSpeed::HighSpeed);
        let writer = peer.priority_receiver(ctrl_rx);
        assert_eq!(peer.usb_link_speed(), Some(UsbLinkSpeed::HighSpeed));
        assert!(peer.try_send_stereo_pair(
            (5, Bytes::from_static(b"l1")),
            (7, Bytes::from_static(b"r1")),
            true,
            90,
        ));
        // Queue capacity is 2; next stereo pair is rejected and counted once.
        assert!(!peer.try_send_stereo_pair(
            (5, Bytes::from_static(b"l2")),
            (7, Bytes::from_static(b"r2")),
            false,
            90,
        ));
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_ok());
        fb.record_video_write(Duration::from_millis(15), 10);
        fb.record_video_write(Duration::from_millis(10), 30);
        fb.record_video_write(Duration::from_millis(5), 5);
        for _ in 0..10 {
            assert!(peer.try_send_audio(3, Bytes::from_static(b"pcm")).unwrap());
        }
        writer.speaker.record_write(Duration::from_millis(25));
        let snap = peer.usb_video_feedback().unwrap();
        assert_eq!(snap.written, 3);
        assert_eq!(snap.dropped, 1);
        assert_eq!(snap.slow_writes, 2);
        assert_eq!(snap.last_write_us, 5_000);
        assert_eq!(snap.audio_dropped, 2);
        assert_eq!(snap.audio_late_writes, 1);
        drop(writer);
    }

    #[test]
    fn desktop_restart_usb_drops_retired_packets_before_bulk_out() {
        let (peer, mut rx, _fb) = PeerSender::usb(mpsc::channel(1).0, "usb".into(), UsbLinkSpeed::SuperSpeed);
        let old = DesktopEncoderObservation::default();
        let sender = peer.observing_desktop_encoder(old.clone());
        assert!(sender.try_send_desktop_frame(5, Bytes::from_static(b"old"), true, 60));
        let next = peer.restart_desktop_encoder(&old, 5);
        assert!(rx.try_recv().unwrap().into_current().is_none());
        assert!(!sender.try_send_desktop_frame(5, Bytes::from_static(b"late"), true, 60));
        let sender = peer.observing_desktop_encoder(next);
        assert!(!sender.try_send_desktop_frame(5, Bytes::from_static(b"P"), false, 60));
        assert!(sender.try_send_desktop_frame(5, Bytes::from_static(b"IDR"), true, 60));
        assert_eq!(rx.try_recv().unwrap().into_current().unwrap().payload.as_ref(), b"IDR");
    }

    #[test]
    fn desktop_restart_fences_late_encoders_and_keeps_each_stream_sequence() {
        use crate::media::{dynamic_packet::VideoPacketFormat, encoder::EncoderBackend};
        use crate::proto::ps_rpc::package_config::PackageType;

        let q = Arc::new(QueuedVideoQueue::new());
        let peer = PeerSender::new_managed(
            mpsc::channel(1).0, q.clone(), "test".into(),
            Arc::new(Mutex::new(None)), watch::channel(0).1,
        );
        let format = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
        let packet = |n| format.serialize_extensions(n, &[], b"au");
        let observation = DesktopEncoderObservation::new(format);
        let worker = peer.observing_desktop_encoder(observation.clone());
        let old = worker.for_desktop_encoder(EncoderBackend::Qsv, None);
        let other = peer.observing_desktop_encoder(DesktopEncoderObservation::new(format));
        assert!(old.try_send_native_desktop_frame(3, packet(41), true, 90));
        assert!(other.try_send_desktop_frame(4, packet(9), true, 60));
        let next = peer.restart_desktop_encoder(&observation, 3);
        let replacement = peer.observing_desktop_encoder(next.clone());
        assert_eq!(replacement.desktop_start_index(), 42);
        assert_eq!(other.desktop_start_index(), 10);
        assert_eq!(q.try_pop().unwrap().pkt.channel, 4);
        assert!(q.try_pop().is_none());
        assert!(!old.try_send_native_desktop_frame(3, packet(42), true, 90));
        let stale_fallback = worker.for_desktop_encoder(EncoderBackend::Software, None);
        assert!(!stale_fallback.try_send_desktop_frame(3, packet(42), true, 90));
        assert!(!replacement.try_send_desktop_frame(3, packet(42), false, 90));
        assert!(replacement.try_send_desktop_frame(3, packet(42), true, 90));
        assert!(!old.try_send_native_desktop_frame(3, packet(43), false, 90));
        assert_eq!(q.try_pop().unwrap().pkt.payload, packet(42));
        assert!(q.try_pop().is_none());
        assert_eq!(replacement.desktop_start_index(), 43);
        assert_eq!(peer.observing_desktop_encoder(DesktopEncoderObservation::new(format)).desktop_start_index(), 1);
        assert_eq!(peer.video_counts(3).0, 2);
        assert!(!q.take_overflowed());
    }

    #[test]
    fn desktop_restart_wraps_dynamic_but_never_parses_raw_video() {
        use crate::media::dynamic_packet::VideoPacketFormat;
        use crate::proto::ps_rpc::package_config::PackageType;
        let (tx, mut rx) = mpsc::channel(1);
        let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
        for (kind, payload, wanted) in [
            (PackageType::KDynamic, Bytes::copy_from_slice(&u32::MAX.to_be_bytes()), 0),
            (PackageType::KRaw, Bytes::from_static(b"raw"), 1),
        ] {
            let old = DesktopEncoderObservation::new(VideoPacketFormat { kind, legacy_dynamic: true });
            let sender = peer.observing_desktop_encoder(old.clone());
            assert!(sender.try_send_desktop_frame(7, payload.clone(), true, 60));
            assert_eq!(rx.try_recv().unwrap().payload, payload);
            let replacement = peer.observing_desktop_encoder(peer.restart_desktop_encoder(&old, 7));
            assert_eq!(replacement.desktop_start_index(), wanted);
            assert!(!replacement.try_send_desktop_frame(7, payload, false, 60));
        }
    }

    #[test]
    fn retiring_stereo_generation_preserves_unrelated_channels_and_requires_idr() {
        let q = Arc::new(QueuedVideoQueue::new());
        let sender = PeerSender::new_managed(
            mpsc::channel(1).0, q.clone(), "test".into(),
            Arc::new(Mutex::new(None)), watch::channel(0).1,
        );
        assert!(q.push_frame(TransportPacket { channel: 8, payload: Bytes::new() }, true));
        assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
        sender.retire_stereo([1, 3]);
        assert!(q.push_stereo_pair(stereo_pair(1, 2), false, 90));
        sender.retire_stereo([1, 2]);
        assert_eq!(q.try_pop().unwrap().pkt.channel, 8);
        assert!(q.try_pop().is_none());
        assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));
        assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
    }

    #[test]
    fn stereo_queue_rejection_never_enqueues_only_one_eye() {
        let q = QueuedVideoQueue::new();
        assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));
        assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
        let initial_drops = q.feedback(&[1, 2]).dropped;
        for _ in 1..MAX_PER_CHANNEL_VIDEO_PACKETS {
            assert!(q.push_stereo_pair(stereo_pair(1, 2), false, 90));
        }
        assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));
        assert!(q.feedback(&[2]).needs_idr);
        assert_eq!(q.feedback(&[1, 2]).dropped, initial_drops + 2);
        assert_eq!(q.purge_channels(false).0, 0);
        assert!(q.try_pop().unwrap().is_keyframe);
        assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));
        assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
        let pair = q.try_pop().unwrap();
        assert!(pair.is_keyframe);
        assert_eq!(pair.pkt.channel, 1);
        assert_eq!(pair.mate.unwrap().channel, 2);
        assert!(q.try_pop().is_none());
    }

    #[test]
    fn stereo_purge_and_socket_change_require_a_new_idr() {
        let q = QueuedVideoQueue::new();
        assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
        q.inner.lock().unwrap().channels.get_mut(&1).unwrap().items[0].enqueued_at =
            Instant::now() - Duration::from_millis(65);
        let (count, bytes, _, resync) = q.purge_if_stale(STALE_VIDEO_AGE);
        assert_eq!((count, bytes, resync), (2, 9, true));
        assert!(q.try_pop().is_none());
        assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));

        assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
        let in_flight = q.try_pop().unwrap();
        assert_eq!(in_flight.packet_count(), 2);
        // Reconnect after both eyes were pulled from the queue, but potentially
        // before both reached the wire; the empty queue still needs a keyframe.
        q.reset_after_reconnect();
        assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));
        assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
        assert!(q.try_pop().unwrap().is_keyframe);
    }

    #[test]
    fn stereo_byte_budget_is_independent_for_each_eye() {
        let q = QueuedVideoQueue::new();
        let [left, mut right] = stereo_pair(1, 2);
        right.payload = Bytes::from(vec![0; MAX_PER_CHANNEL_VIDEO_BYTES + 1]);
        assert!(q.push_stereo_pair([left, right.clone()], true, 90));

        let [left, _] = stereo_pair(1, 2);
        assert!(!q.push_stereo_pair([left, right], false, 90));
        assert!(q.try_pop().unwrap().is_keyframe);
        assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
        assert_eq!(q.purge_after_dropped_frame(1, 2), (0, 0, 0, false));
        assert_eq!(q.try_pop().unwrap().packet_count(), 2);
    }

    #[test]
    fn stereo_rebind_drops_old_pairs_without_flushing_unrelated_video() {
        let q = QueuedVideoQueue::new();
        assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
        assert!(q.push_frame(
            TransportPacket {
                channel: 5,
                payload: Bytes::new()
            },
            true
        ));
        assert!(!q.push_stereo_pair(stereo_pair(1, 3), false, 90));
        assert!(q.push_stereo_pair(stereo_pair(1, 3), true, 90));
        let pair = q.try_pop().unwrap();
        assert_eq!(pair.pkt.channel, 1);
        assert_eq!(pair.mate.unwrap().channel, 3);
        assert_eq!(q.try_pop().unwrap().pkt.channel, 5);
        assert!(q.try_pop().is_none());
    }

    #[tokio::test]
    async fn stereo_writer_keeps_two_wire_packets_and_control_priority() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let (_, write_half) = server.into_split();
        let (ctrl, ctrl_rx) = mpsc::channel(4);
        ctrl.send(TransportPacket {
            channel: 7,
            payload: Bytes::from_static(b"control"),
        })
        .await
        .unwrap();
        let queue = Arc::new(QueuedVideoQueue::new());
        assert!(queue.push_stereo_pair(stereo_pair(1, 2), true, 90));
        let (resync, _resync_rx) = watch::channel(0);
        let (cancel, cancel_rx) = watch::channel(false);
        let ctrl_rx = PriorityReceiver {
            ctrl: ctrl_rx,
            speaker: Arc::new(SpeakerQueue::default()),
        };
        let writer = tokio::spawn(run_writer_half(
            write_half,
            ctrl_rx,
            queue,
            resync,
            cancel_rx,
            "test".into(),
        ));
        let mut expected = BytesMut::new();
        encode_packet(7, b"control", &mut expected).unwrap();
        encode_packet(1, b"left", &mut expected).unwrap();
        encode_packet(2, b"right", &mut expected).unwrap();
        let mut actual = vec![0; expected.len()];
        tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut actual))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&expected[..], actual);
        cancel.send(true).unwrap();
        assert!(!writer.await.unwrap().1);
    }

    #[test]
    fn feedback_is_read_only_and_stereo_uses_the_slower_eye() {
        let q = QueuedVideoQueue::new();
        let pkt = |channel| TransportPacket { channel, payload: Bytes::from_static(b"frame") };
        assert!(q.push_desktop_frame(pkt(3), true, Some(60), true));
        assert!(q.push_frame(pkt(7), true));
        assert!(q.push_frame(pkt(8), true));
        let mut writes = [WriteWindow::default(); 256];
        writes[3].frames = 15;
        writes[7].frames = 21;
        writes[8] = WriteWindow { frames: 16, delayed: 4 };
        let info = TcpInfoSnapshot { rtt_us: 3_000, total_retrans: 9, ..Default::default() };
        q.sample_link(Some(info), 100, &mut writes);
        let pair = q.feedback(&[7, 8]);
        assert_eq!((pair.written, pair.delayed, pair.link.active_channels), (16, 4, 3));
        assert_eq!(q.feedback(&[7, 9]).written, 0);
        assert_eq!(q.feedback(&[3]).delayed, 0);
        assert_eq!(q.purge_channels(false).0, 2);
        assert!(q.feedback(&[7, 8]).needs_idr);
        assert!(!q.feedback(&[3]).needs_idr);
        assert_eq!(q.try_pop().unwrap().pkt.channel, 3);
        q.sample_link(None, 0, &mut writes);
        let empty = q.feedback(&[7, 8]);
        assert_eq!((empty.written, empty.delayed, empty.link.sampled_at), (0, 0, None));
        assert!(q.push_frame(pkt(7), true)); // reuse a VR channel for a desktop and back
        assert!(q.push_desktop_frame(pkt(7), true, Some(60), true));
        assert!(q.push_frame(pkt(7), true));
        assert_eq!(q.purge_channels(false).0, 1);
        q.reset_after_reconnect();
        let screen = q.feedback(&[3]);
        assert!(screen.needs_idr); // even the already drained channel
        assert_ne!(screen.link.generation, pair.link.generation);
        assert_eq!(screen.link.retrans, 0);
    }

    #[tokio::test]
    async fn multiplexed_desktop_writes_preserve_wire_bytes_across_short_reads() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, addr) = listener.accept().await.unwrap();
        let (sender, _rx) = spawn_tcp_transport(stream, addr);
        let mut expected = BytesMut::new();
        for ch in 3..=5 {
            let payload = Bytes::from(vec![ch; 192 * 1024 + ch as usize]);
            encode_packet(ch, &payload, &mut expected).unwrap();
            assert!(sender.try_send_desktop_frame(ch, payload, true, 60));
        }
        let mut got = vec![0; expected.len()];
        tokio::time::timeout(Duration::from_secs(5), async {
            for part in got.chunks_mut(4093) {
                client.read_exact(part).await.unwrap();
            }
        }).await.unwrap();
        assert!(got == expected.as_ref());
    }

    #[test]
    fn tcp_info_congestion_heuristic_detects_retrans_and_saturation() {
        let base = TcpInfoSnapshot {
            rtt_us: 8_000,
            unacked: 4,
            snd_cwnd: 32,
            total_retrans: 10,
        };
        let healthy = TcpInfoSnapshot {
            rtt_us: 50_000,
            unacked: 10,
            snd_cwnd: 32,
            total_retrans: 15, // delta = 5 < 16
        };
        assert!(!is_tcp_congested(Some(base), healthy));

        let retrans_spike = TcpInfoSnapshot {
            rtt_us: 15_000,
            unacked: 8,
            snd_cwnd: 32,
            total_retrans: 28, // delta = 18 >= 16
        };
        assert!(is_tcp_congested(Some(base), retrans_spike));

        let cwnd_saturated = TcpInfoSnapshot {
            rtt_us: 90_000, // 90ms RTT >= 80ms
            unacked: 29,
            snd_cwnd: 32, // 90.6% in-flight >= 90%
            total_retrans: 10,
        };
        assert!(is_tcp_congested(Some(base), cwnd_saturated));
    }

    #[test]
    fn fresh_idr_is_never_rejected_and_supersedes_queued_frames() {
        let q = QueuedVideoQueue::new();
        let pkt = |b: u8| TransportPacket {
            channel: 9,
            payload: Bytes::from(vec![b; 512]),
        };

        // Fill the per-channel queue to its limit: an IDR encoded now must still be accepted,
        // otherwise the decoder never resyncs and the stream freezes until the next GOP.
        assert!(q.push_frame(pkt(1), true));
        for _ in 0..(MAX_PER_CHANNEL_VIDEO_PACKETS - 1) {
            assert!(q.push_frame(pkt(2), false));
        }
        assert!(q.push_frame(pkt(3), true));
        let first = q.try_pop().expect("queued IDR");
        assert_eq!(
            &first.pkt.payload[..1],
            &[3],
            "IDR must replace the stale queue"
        );

        // While gated, an IDR is accepted and un-gates the channel for the following P-frames.
        let q = QueuedVideoQueue::new();
        assert!(q.push_frame(pkt(1), true));
        for _ in 0..(MAX_PER_CHANNEL_VIDEO_PACKETS - 1) {
            assert!(q.push_frame(pkt(2), false));
        }
        assert!(!q.push_frame(pkt(3), false));
        assert!(q.take_overflowed());
        assert!(!q.push_frame(pkt(4), false));
        assert!(q.push_frame(pkt(5), true));
        assert!(q.push_frame(pkt(6), false));
        let head = q.try_pop().expect("IDR head");
        assert_eq!(&head.pkt.payload[..1], &[5]);
        let next = q.try_pop().expect("P-frame after IDR");
        assert_eq!(&next.pkt.payload[..1], &[6]);
    }

    #[test]
    fn dropped_popped_frame_gates_only_its_channel_even_when_empty() {
        let q = QueuedVideoQueue::new();
        let pkt = |channel| TransportPacket {
            channel,
            payload: Bytes::from_static(b"frame"),
        };
        assert!(q.push_frame(pkt(3), true));
        assert!(q.push_frame(pkt(4), true));
        assert_eq!(q.try_pop().unwrap().pkt.channel, 3);
        assert_eq!(q.purge_after_dropped_frame(3, 1).0, 0);
        assert!(!q.push_frame(pkt(3), false));
        assert!(q.push_frame(pkt(4), false));
        assert!(q.take_overflowed());
        assert!(q.push_frame(pkt(3), true));
        assert!(q.push_frame(pkt(3), false));
    }

    #[test]
    fn dropped_desktop_frame_preserves_a_new_recovery_gop() {
        for native in [false, true] {
            let q = QueuedVideoQueue::new();
            let pkt = |payload: &'static [u8]| TransportPacket { channel: 3, payload: Bytes::from_static(payload) };
            assert!(q.push_desktop_frame(pkt(b"initial IDR"), true, Some(90), native));
            assert!(q.try_pop().unwrap().is_keyframe);
            assert!(q.push_desktop_frame(pkt(b"expired P"), false, Some(90), native));
            assert!(!q.try_pop().unwrap().is_keyframe);
            assert!(q.push_desktop_frame(pkt(b"new IDR"), true, Some(90), native));
            assert!(q.push_desktop_frame(pkt(b"new P"), false, Some(90), native));
            assert_eq!(q.purge_after_dropped_frame(3, 1), (0, 0, 0, false));
            assert_eq!(q.inner.lock().unwrap().channels[&3].dropped, 1);
            assert!(!q.take_overflowed());
            assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), b"new IDR");
            assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), b"new P");
        }
    }

    #[test]
    fn native_desktop_congestion_preserves_reference_prefix_and_other_displays() {
        let q = QueuedVideoQueue::new();
        let pkt = |channel| TransportPacket { channel, payload: Bytes::from_static(b"frame") };
        assert!(q.push_desktop_frame(pkt(3), true, Some(90), true));
        assert!(q.try_pop().unwrap().is_keyframe);
        assert!(q.push_desktop_frame(pkt(3), false, Some(90), true));
        assert_eq!(q.feedback(&[3]).pending_frames, 1);
        assert!(!q.push_desktop_frame(pkt(3), false, Some(90), true));
        assert!(q.feedback(&[3]).needs_idr);
        assert!(q.push_desktop_frame(pkt(4), true, Some(90), true));
        assert_eq!(q.purge_channels(false).0, 0);
        assert_eq!(q.try_pop().unwrap().pkt.channel, 3);
        assert_eq!(q.try_pop().unwrap().pkt.channel, 4);
        assert!(!q.take_overflowed());
        assert!(q.push_desktop_frame(pkt(3), true, Some(90), true));
        assert!(q.try_pop().unwrap().is_keyframe);
        assert!(!q.purge_after_dropped_frame(3, 1).3);
        assert!(q.feedback(&[3]).needs_idr);
        assert!(!q.take_overflowed());
    }

    #[test]
    fn desktop_queue_absorbs_short_bursts_and_keeps_decodable_prefix() {
        let q = QueuedVideoQueue::new();
        let pkt = |channel| TransportPacket { channel, payload: Bytes::from_static(b"frame") };
        assert!(q.push_desktop_frame(pkt(3), true, Some(90), false));
        for _ in 0..3 { assert!(q.push_desktop_frame(pkt(3), false, Some(90), false)); }
        assert!(!q.push_desktop_frame(pkt(3), false, Some(90), false));
        assert!(q.try_pop().unwrap().is_keyframe);
        for _ in 0..3 { assert!(!q.try_pop().unwrap().is_keyframe); }
        assert!(!q.push_desktop_frame(pkt(3), false, Some(90), false));
        assert!(q.push_desktop_frame(pkt(3), true, Some(90), false));
        assert!(q.try_pop().unwrap().is_keyframe);
        for _ in 0..3 { assert!(q.push_desktop_frame(pkt(3), false, Some(90), false)); }
        assert!(!q.push_desktop_frame(pkt(3), false, Some(90), false));
        assert_eq!(q.feedback(&[3]).pending_frames, 3);
        // A historical TCP_INFO spike must not purge a fresh desktop prefix.
        assert_eq!(q.purge_channels(false).0, 0);
        // Normal VR queue is unchanged.
        assert!(q.push_frame(pkt(4), true));
        for _ in 0..3 { assert!(q.push_frame(pkt(4), false)); }
    }

    #[test]
    fn desktop_periodic_idr_preserves_fresh_prefix_and_recovers_after_loss() {
        for native in [false, true] {
            let q = QueuedVideoQueue::new();
            let pkt = |v| TransportPacket { channel: 3, payload: Bytes::from(vec![v]) };
            assert!(q.push_desktop_frame(pkt(1), true, Some(60), native));
            assert!(q.try_pop().unwrap().is_keyframe);
            assert!(q.push_desktop_frame(pkt(2), false, Some(60), native));
            assert!(q.push_desktop_frame(pkt(3), true, Some(60), native));
            assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), &[2]);
            assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), &[3]);

            assert!(q.push_desktop_frame(pkt(4), false, Some(60), native));
            assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), &[4]);
            assert!(q.push_desktop_frame(pkt(5), false, Some(60), native));
            assert!(q.push_desktop_frame(pkt(6), true, Some(60), native));
            let (count, bytes, _, resync) = q.purge_after_dropped_frame(3, 1);
            assert_eq!((count, bytes, resync), (1, 1, false));
            assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), &[6]);
            assert!(!q.feedback(&[3]).needs_idr);

            assert!(q.push_desktop_frame(pkt(7), false, Some(60), native));
            assert!(q.push_desktop_frame(pkt(8), true, Some(60), native));
            q.inner.lock().unwrap().channels.get_mut(&3).unwrap().items.front_mut().unwrap().enqueued_at =
                Instant::now() - Duration::from_millis(80);
            assert_eq!(q.purge_if_stale(STALE_VIDEO_AGE).0, 1);
            assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), &[8]);
        }
    }

    #[tokio::test]
    async fn video_wait_is_cancel_safe_and_does_not_remove_frame() {
        let q = QueuedVideoQueue::new();
        assert!(tokio::time::timeout(Duration::from_millis(5), q.wait_pending()).await.is_err());
        assert!(q.push_frame(TransportPacket { channel: 7, payload: Bytes::from_static(b"video") }, true));
        assert!(q.wait_pending().await);
        assert!(q.wait_pending().await);
        assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), b"video");
        q.close();
        assert!(!q.wait_pending().await);
    }

    #[test]
    fn video_admission_reserves_socket_headroom_for_active_audio() {
        assert!(video_can_start(false, u32::MAX));
        assert!(video_can_start(true, 0));
        assert!(video_can_start(true, AUDIO_VIDEO_UNSENT_LIMIT));
        assert!(!video_can_start(true, AUDIO_VIDEO_UNSENT_LIMIT + 1));
    }

    #[test]
    fn diagnostic_wire_index_checks_extension_boundaries() {
        use crate::media::dynamic_packet::{DynamicExtension, serialize_dynamic_extension_packet};
        let exts = [
            DynamicExtension::TimeStatics {
                pose_generated_timestamp_ns: 0, capture_start_timestamp_ns: 0, present_time_cost_ns: 0,
            },
            DynamicExtension::CodecInfo { start_timestamp_ms: 1, finish_timestamp_ms: 2 },
        ];
        for au in [&[0, 0, 1, 0x65][..], &[0, 0, 0, 1, 0x40, 1]] {
            let pkt = serialize_dynamic_extension_packet(42, &exts, au);
            assert_eq!(diagnostic_dynamic_index(&pkt), Some(42));
            for len in 0..=pkt.len() - au.len() {
                assert_eq!(diagnostic_dynamic_index(&pkt[..len]), None);
            }
            let mut invalid = pkt.to_vec();
            invalid[7..11].copy_from_slice(&u32::MAX.to_be_bytes());
            assert_eq!(diagnostic_dynamic_index(&invalid), None);
            assert_eq!(diagnostic_dynamic_index(au), None);
        }
    }

    #[test]
    fn diagnostic_wire_index_recognizes_legacy_header() {
        let mut p = vec![0u8; 48];
        p[..4].copy_from_slice(&1u32.to_be_bytes());
        p[16..20].copy_from_slice(&1f32.to_le_bytes());
        p.extend_from_slice(&[0, 0, 0, 1, 0x40, 1]);
        assert_eq!(diagnostic_dynamic_index(&p), Some(1));
        assert_eq!(diagnostic_dynamic_index(&p[48..]), None);
        p[16..20].fill(0);
        assert_eq!(diagnostic_dynamic_index(&p), None);
    }

    #[test]
    fn desktop_frame_expiry_tracks_refresh_rate() {
        assert_eq!(desktop_frame_age(60), Duration::from_micros(50_000));
        assert_eq!(desktop_frame_age(90), Duration::from_micros(33_333));
        assert_eq!(desktop_frame_age(120), Duration::from_micros(25_000));
        assert_eq!(desktop_frame_age(165), Duration::from_micros(25_000));
        let q = QueuedVideoQueue::new();
        let pkt = TransportPacket { channel: 3, payload: Bytes::from_static(b"frame") };
        assert!(q.push_desktop_frame(pkt, false, Some(90), false));
        {
            let mut g = q.inner.lock().unwrap();
            g.channels.get_mut(&3).unwrap().items.front_mut().unwrap().enqueued_at =
                Instant::now() - Duration::from_millis(45);
        }
        assert_eq!(q.purge_if_stale(STALE_VIDEO_AGE).0, 1);
        assert!(q.try_pop().is_none());
    }

    #[test]
    fn unbound_desktop_never_writes_rpc() {
        let (tx, mut rx) = mpsc::channel(1);
        let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
        assert!(!peer.try_send_native_desktop_frame(0, Bytes::from_static(b"idr"), true, 60));
        assert!(rx.try_recv().is_err());
        assert!(!peer.defer_unbound_desktop(3));
        assert!(!PeerSender::benchmark_sink((0, 0)).defer_unbound_desktop(0));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn busy_poll_changes_only_on_media_transitions() {
        let now = Instant::now();
        let mut busy = BusyPoll { adaptive: true, active: true, last_media: now };
        let later = now + Duration::from_secs(2);
        assert_eq!(busy.update(now, false), None);
        assert_eq!(busy.update(later, false), Some(0));
        assert_eq!(busy.update(later, false), None);
        assert_eq!(busy.update(later, true), Some(50));
        assert_eq!(busy.update(later, true), None);
        busy.adaptive = false;
        assert_eq!(busy.update(later + Duration::from_secs(5), false), None);
    }

    #[test]
    fn tcp_tick_gate_pauses_after_idle_and_resumes_on_media() {
        let now = Instant::now();
        let mut gate = TcpTickGate::new(now);
        assert!(gate.on_tick(now, false));
        assert!(gate.on_tick(now + Duration::from_millis(1999), false));
        let idle = now + Duration::from_secs(2);
        assert!(gate.on_tick(idle, true));
        assert!(!gate.on_tick(idle, false));
        assert!(gate.on_media(idle + Duration::from_secs(1)));
        assert!(!gate.on_media(idle + Duration::from_secs(1)));
        assert!(gate.on_tick(idle + Duration::from_secs(2), false));
        assert!(!gate.on_tick(idle + Duration::from_secs(3), false));
    }

    #[test]
    fn audio_guard_backoff_requires_sustained_stall() {
        let mut wait = AdmissionWait::default();
        let delays = [90, 90, 90, 90, 91, 80].map(|kb| wait.next(kb * 1024).as_millis());
        assert_eq!(delays, [1, 1, 1, 2, 2, 1]);
    }

    #[test]
    fn stereo_split_policy_only_preempts_when_audio_active_and_large_or_backed_up() {
        assert!(!should_split_stereo_for_audio(false, 512 * 1024, 512 * 1024, 1024));
        assert!(!should_split_stereo_for_audio(true, 16 * 1024, 16 * 1024, 0));
        assert!(should_split_stereo_for_audio(true, 40 * 1024, 40 * 1024, 0));
        assert!(should_split_stereo_for_audio(true, 1024, 1024, 1));
    }

    #[test]
    fn desktop_drain_isolated_by_channel() {
        let q = QueuedVideoQueue::new();
        for channel in [3, 4] {
            assert!(q.push_frame(TransportPacket { channel, payload: Bytes::from_static(b"idr") }, true));
            assert!(!q.wait_drained(channel, Duration::ZERO));
        }
        {
            let g = q.inner.lock().unwrap();
            assert!(!Arc::ptr_eq(g.channels[&3].drained.as_ref().unwrap(), g.channels[&4].drained.as_ref().unwrap()));
        }
        assert_eq!(q.try_pop().unwrap().pkt.channel, 3);
        assert!(q.wait_drained(3, Duration::ZERO));
        assert!(!q.wait_drained(4, Duration::ZERO));
    }

    #[test]
    fn desktop_drain_handles_pop_purge_reset_and_timeout() {
        let q = QueuedVideoQueue::new();
        for action in 0..4 {
            assert!(q.push_frame(TransportPacket { channel: 3, payload: Bytes::from_static(b"idr") }, true));
            assert!(q.wait_drained(4, Duration::ZERO));
            assert!(!q.wait_drained(3, Duration::ZERO));
            std::thread::scope(|scope| {
                let waiter = scope.spawn(|| q.wait_drained(3, Duration::from_secs(2)));
                match action {
                    0 => { q.try_pop().unwrap(); }
                    1 => { q.purge_all(); }
                    2 => q.reset_after_reconnect(),
                    _ => q.close(),
                }
                assert!(waiter.join().unwrap());
            });
            assert!(q.wait_drained(3, Duration::ZERO));
        }
    }

    #[test]
    fn queued_video_queue_purge_all_and_keyframe_gating() {
        let q = QueuedVideoQueue::new();
        // Send initial IDR on channel 3
        assert!(q.push_frame(
            TransportPacket {
                channel: 3,
                payload: Bytes::from(vec![0u8; 1024]),
            },
            true
        ));
        for i in 1..4u8 {
            assert!(q.push_frame(
                TransportPacket {
                    channel: 3,
                    payload: Bytes::from(vec![i; 1024]),
                },
                false
            ));
        }
        let (cnt, bytes, _) = q.purge_all();
        assert_eq!(cnt, 4);
        assert_eq!(bytes, 4096);
        assert!(q.try_pop().is_none());

        // Orphaned P-frame after purge is dropped until IDR arrives
        assert!(!q.push_frame(
            TransportPacket {
                channel: 3,
                payload: Bytes::from(vec![9u8; 512]),
            },
            false
        ));
        // Next IDR unlocks channel
        assert!(q.push_frame(
            TransportPacket {
                channel: 3,
                payload: Bytes::from(vec![7u8; 512]),
            },
            true
        ));
        assert!(q.try_pop().is_some());

        // Fill channel 4 past MAX_PER_CHANNEL_VIDEO_PACKETS with P-frames -> overflow gates channel
        assert!(q.push_frame(
            TransportPacket {
                channel: 4,
                payload: Bytes::from(vec![1u8; 256]),
            },
            true
        ));
        for _ in 0..(MAX_PER_CHANNEL_VIDEO_PACKETS - 1) {
            assert!(q.push_frame(
                TransportPacket {
                    channel: 4,
                    payload: Bytes::from(vec![2u8; 256]),
                },
                false
            ));
        }
        assert!(!q.push_frame(
            TransportPacket {
                channel: 4,
                payload: Bytes::from(vec![3u8; 256]),
            },
            false
        ));
        assert!(q.take_overflowed());
        assert!(!q.push_frame(
            TransportPacket {
                channel: 4,
                payload: Bytes::from(vec![4u8; 256]),
            },
            false
        ));
        assert!(q.push_frame(
            TransportPacket {
                channel: 4,
                payload: Bytes::from(vec![5u8; 256]),
            },
            true
        ));
        assert!(q.try_pop().is_some());
    }

    #[tokio::test]
    async fn transparent_prc1_reconnect_preserves_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let registry = TcpReconnectRegistry::new();

        // Spawn server accept loop using accept_tcp_with_reconnect
        let reg_srv = registry.clone();
        let (srv_sess_tx, mut srv_sess_rx) = mpsc::channel(4);
        let srv_task = tokio::spawn(async move {
            loop {
                let Ok((stream, peer)) = listener.accept().await else {
                    break;
                };
                let r = reg_srv.clone();
                let stx = srv_sess_tx.clone();
                tokio::spawn(async move {
                    if let Ok(Some(pair)) = accept_tcp_with_reconnect(stream, peer, r).await {
                        let _ = stx.send(pair).await;
                    }
                });
            }
        });

        // Client connects with initial PRC1 token
        let token = 0x1122_3344_5566_7788u64;
        let mut c1 = TcpStream::connect(addr).await.unwrap();
        c1.write_all(&encode_reconnect_hello(token)).await.unwrap();
        let mut wire = BytesMut::new();
        encode_packet(0, b"msg-before-drop", &mut wire).unwrap();
        c1.write_all(&wire).await.unwrap();

        let (srv_sender, mut srv_rx) =
            tokio::time::timeout(Duration::from_secs(2), srv_sess_rx.recv())
                .await
                .unwrap()
                .unwrap();
        let mut resync_rx = srv_sender.subscribe_resync().unwrap();
        let p1 = tokio::time::timeout(Duration::from_secs(2), srv_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&p1.payload[..], b"msg-before-drop");

        // Simulate abrupt Wi-Fi drop on client socket #1
        let before_drop = srv_sender.audio_epoch();
        drop(c1);
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Client reconnects on a brand-new TCP socket with the SAME PRC1 token
        let mut c2 = TcpStream::connect(addr).await.unwrap();
        c2.write_all(&encode_reconnect_hello(token)).await.unwrap();
        wire.clear();
        encode_packet(0, b"msg-after-reconnect", &mut wire).unwrap();
        c2.write_all(&wire).await.unwrap();

        // Same existing session receives post-reconnect packet & triggers keyframe resync!
        let p2 = tokio::time::timeout(Duration::from_secs(2), srv_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&p2.payload[..], b"msg-after-reconnect");
        assert!(*resync_rx.borrow_and_update() >= 1);

        // A capture started on the first socket must not reach the second one.
        assert!(!srv_sender.try_send_audio_at(before_drop, 7, Bytes::from_static(b"old")).unwrap());

        // Server reply also arrives on client socket #2
        srv_sender
            .send(0, Bytes::from_static(b"reply-on-c2"))
            .await
            .unwrap();
        let mut dec = PacketDecoder::new();
        let mut buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(2), c2.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        dec.push(&buf[..n]);
        let reply = dec.decode_next().unwrap().unwrap();
        assert_eq!(&reply.payload[..], b"reply-on-c2");

        // No second PeerSession was created
        assert!(srv_sess_rx.try_recv().is_err());

        drop(c2);
        drop(srv_rx);
        srv_task.abort();
    }

    #[tokio::test]
    async fn rpc_first_dial_starts_with_connect_peer_service() {
        use crate::proto::ps_rpc::{ConnectPeerServiceReq, Request};
        use crate::session::{PeerSession, ServerConfig};
        use crate::vr::session::VrTrackingHub;
        use prost::Message;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = connect_tcp_with_recovery(addr, false).await.unwrap();
        let (mut socket, _) = listener.accept().await.unwrap();
        let session = PeerSession::new(ServerConfig::default(), tx, VrTrackingHub::new())
            .with_rpc_first_dial(true);
        let task = tokio::spawn(session.run(rx, true));
        tokio::time::timeout(Duration::from_secs(3), async {
            assert_eq!(socket.read_u8().await.unwrap(), 0);
            let len = socket.read_u32().await.unwrap() as usize;
            assert!((2..=65536).contains(&len));
            let mut payload = vec![0; len];
            socket.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload[0], 0x30);
            let rpc = Request::decode(&payload[1..]).unwrap();
            assert_eq!(rpc.cmd_id, 101);
            let req = ConnectPeerServiceReq::decode(&rpc.body[..]).unwrap();
            assert!(req.device_info.is_some() && req.service_info.is_some());
            assert!(!req.connection_id.is_empty());
        })
        .await
        .unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn client_connect_tcp_recovers_transparently_with_prc1() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Accept initial connection, verify PRC1 + first msg, then forcibly close it,
        // then accept the automatic reconnect socket with the SAME PRC1 token!
        let srv = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let tok1 = peek_reconnect_hello(&mut s1)
                .await
                .unwrap()
                .expect("initial PRC1 token");
            let mut dec = PacketDecoder::new();
            let mut buf = [0u8; 256];
            let n = s1.read(&mut buf).await.unwrap();
            dec.push(&buf[..n]);
            let p1 = dec.decode_next().unwrap().unwrap();
            assert_eq!(&p1.payload[..], b"hello-1");
            // Drop socket #1 to trigger client-side 5s transparent recovery
            drop(s1);

            let (mut s2, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let tok2 = peek_reconnect_hello(&mut s2)
                .await
                .unwrap()
                .expect("reconnect PRC1 token");
            assert_eq!(tok1, tok2);

            let mut wire = BytesMut::new();
            encode_packet(0, b"welcome-back", &mut wire).unwrap();
            s2.write_all(&wire).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        let (client_tx, mut client_rx) = connect_tcp_with_prc1(addr, true).await.unwrap();
        let mut resync_rx = client_tx.subscribe_resync().unwrap();
        client_tx
            .send(0, Bytes::from_static(b"hello-1"))
            .await
            .unwrap();

        let back = tokio::time::timeout(Duration::from_secs(3), client_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&back.payload[..], b"welcome-back");
        assert!(*resync_rx.borrow_and_update() >= 1);

        drop(client_rx);
        srv.await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_tcp_qos_and_tcp_info_work_on_loopback() {
        use std::os::unix::io::AsRawFd;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move { listener.accept().await.unwrap() });
        let client = TcpStream::connect(addr).await.unwrap();
        let (_server, _) = accept_task.await.unwrap();

        configure_tcp_stream(&client);
        let info =
            read_tcp_info(client.as_raw_fd()).expect("TCP_INFO should succeed on Linux socket");
        assert!(info.snd_cwnd > 0);
    }
}
