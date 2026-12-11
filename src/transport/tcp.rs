//! Async Tokio TCP multiplexed transport for PICO Connect with:
//! 1. Low-latency socket tuning (`TCP_NODELAY`, 4 MiB buffers, TCP keepalive, Linux DSCP AF41 QoS / `SO_PRIORITY`)
//! 2. Priority queuing (control/RPC/audio strictly prioritized over bounded lossy video frames)
//! 3. Linux `TCP_INFO` congestion detection + stale queued video purge (`DropQueuedMediaData`) & IDR keyframe resync
//! 4. Official 17-byte `PRC1` transparent TCP reconnect (server-side peek & rebind + client-side 5s recovery window)
//!
//! NOTE (Deferred / Not Yet Implemented):
//! Official `PICOConnect-v20.6.7.8` also includes an optional companion UDP probe (`SessionParam.udp_probe` /
//! `ps_service::UdpProbeSession`) coupled with dynamic encoder bitrate adjustment (`AbrSessionRuntime`).
//! Live mid-stream encoder bitrate reconfiguration + `UdpProbeSession` are intentionally NOT implemented yet;
//! when congestion occurs on TCP Wi-Fi links, this transport relies on `TCP_INFO` + stale video queue purging +
//! IDR keyframe resync while keeping the configured encoder bitrate steady.

use std::collections::{HashMap, VecDeque};
use std::io::IoSlice;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
#[cfg(test)]
use bytes::BytesMut;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, tcp::OwnedReadHalf, tcp::OwnedWriteHalf};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, trace, warn};
use uuid::Uuid;

#[cfg(test)]
use super::framing::encode_packet;
use super::framing::{MAX_PACKET_LEN, PacketDecoder, encode_reconnect_hello, parse_reconnect_hello};
use super::{CHANNEL_RECONNECT_HELLO, TransportPacket};

#[cfg(target_os = "linux")]
const TCP_NOTSENT_LOWAT: libc::c_int = 25;
const NOTSENT_LOWAT_BYTES: u32 = 131_072;
const MIN_NOTSENT_LOWAT_BYTES: u32 = 32 * 1024;
#[cfg(target_os = "linux")]
const TCP_USER_TIMEOUT: libc::c_int = 18;
#[cfg(target_os = "linux")]
const TCP_USER_TIMEOUT_MS: u32 = 8_000;
#[cfg(target_os = "linux")]
const TCP_QUICKACK: libc::c_int = 12;
const MAX_PER_CHANNEL_VIDEO_PACKETS: usize = 4;
const MAX_VR_PER_CHANNEL_VIDEO_PACKETS: usize = 2;
const MAX_PER_CHANNEL_VIDEO_BYTES: usize = 2 * 1024 * 1024;
/// A keyframe is far larger than the per-channel byte budget of a P-frame (measured ~200 KB vs
/// <1 KB on a 1200x1920 desktop), so it needs its own headroom. Without it the queue overflows
/// on every IDR, is purged, and the channel then drops frames until the *next* IDR — a
/// stutter that repeats exactly at the keyframe interval.
const MAX_KEYFRAME_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const STALE_VIDEO_AGE: Duration = Duration::from_millis(100);

// Keep compatibility mode available for congested wireless links. Cache once so
// the frame hot path does not read the process environment on every packet.
pub(crate) fn desktop_low_buffer() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PICO_DESKTOP_LOW_BUFFER").is_none_or(|v| v != "0"))
}

pub(crate) fn vr_low_buffer() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PICO_VR_LOW_BUFFER").is_none_or(|v| v != "0"))
}

fn desktop_frame_age(fps: u32) -> Duration {
    Duration::from_micros((2_000_000 / u64::from(fps.clamp(15, 144))).clamp(12_000, 40_000))
}

fn vr_frame_age(fps: u32) -> Duration {
    Duration::from_micros((2_000_000 / u64::from(fps.clamp(30, 144))).clamp(14_000, 45_000))
}
const TCP_TELEMETRY_POLL_INTERVAL: Duration = Duration::from_millis(100);
const TCP_INFO_POLL_INTERVAL: Duration = Duration::from_millis(250);
const TCP_PURGE_COOLDOWN: Duration = Duration::from_millis(1000);
const RECOVERY_WINDOW: Duration = Duration::from_secs(5);
const RECONNECT_HELLO_PEEK_TIMEOUT: Duration = Duration::from_millis(150);
const RECONNECT_HELLO_READ_TIMEOUT: Duration = Duration::from_millis(500);
const CLIENT_RECONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(1500);
const CLIENT_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DesktopNetworkFeedback {
    pub rtt_us: u32,
    pub retrans: u32,
    pub dropped: u64,
    pub queue_age_us: u32,
    pub unsent_bytes: u32,
    pub pending_frames: usize,
    pub needs_idr: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct VrNetworkFeedback {
    pub rtt_us: u32,
    pub retrans: u32,
    pub unsent_bytes: u32,
    pub dropped: u64,
    pub max_queue_age_us: u32,
    pub pending_frames: usize,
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

pub(crate) struct QueuedVideoPacket {
    pub(crate) pkt: TransportPacket,
    pub(crate) enqueued_at: Instant,
    pub(crate) max_age: Duration,
    is_keyframe: bool,
}

#[derive(Default)]
struct ChannelVideoState {
    items: VecDeque<QueuedVideoPacket>,
    total_bytes: usize,
    keyframe_gated: bool,
    awaiting_keyframe: bool,
    dropped: u64,
    native_desktop: bool,
}

#[derive(Default)]
struct VideoQueueInner {
    channels: HashMap<u8, ChannelVideoState>,
    rr_order: VecDeque<u8>,
}

impl VideoQueueInner {
    fn ensure_rr(&mut self, channel: u8) {
        if !self.rr_order.contains(&channel) {
            self.rr_order.push_back(channel);
        }
    }

    fn clear_channel(&mut self, channel: u8, mark_awaiting_kf: bool) -> (usize, usize, u64) {
        let Some(state) = self.channels.get_mut(&channel) else {
            return (0, 0, 0);
        };
        let count = state.items.len();
        let oldest_ms = state
            .items
            .front()
            .map(|q| Instant::now().saturating_duration_since(q.enqueued_at).as_millis() as u64)
            .unwrap_or(0);
        let bytes = state.total_bytes;
        state.items.clear();
        state.total_bytes = 0;
        if mark_awaiting_kf && count > 0 && state.keyframe_gated {
            state.dropped = state.dropped.saturating_add(count as u64);
            state.awaiting_keyframe = true;
        }
        (count, bytes, oldest_ms)
    }
}

#[derive(Clone, Copy)]
enum QueuePolicy {
    Default,
    Desktop(Duration),
    Vr(Duration),
}

impl QueuePolicy {
    fn age(self) -> Option<Duration> {
        match self {
            Self::Default => None,
            Self::Desktop(d) | Self::Vr(d) => Some(d),
        }
    }
}

/// Per-channel round-robin bounded lossy video queue supporting `DropQueuedMediaData`-style
/// purging and optional keyframe-gated recovery (drops orphaned P-frames until the next IDR arrives).
pub struct QueuedVideoQueue {
    inner: Mutex<VideoQueueInner>,
    notify: Notify,
    closed: AtomicBool,
    overflowed: AtomicBool,
    rtt_us: AtomicU32,
    retrans: AtomicU32,
    unsent_bytes: AtomicU32,
    target_lowat_bytes: AtomicU32,
}

impl QueuedVideoQueue {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VideoQueueInner::default()),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
            overflowed: AtomicBool::new(false),
            rtt_us: AtomicU32::new(0),
            retrans: AtomicU32::new(0),
            unsent_bytes: AtomicU32::new(0),
            target_lowat_bytes: AtomicU32::new(NOTSENT_LOWAT_BYTES),
        }
    }

    /// True once since the last call if a channel overflowed and is now gated until an IDR.
    pub fn take_overflowed(&self) -> bool {
        self.overflowed.swap(false, Ordering::AcqRel)
    }

    pub fn push(&self, pkt: TransportPacket) -> bool {
        self.push_internal(pkt, false, false, QueuePolicy::Default)
    }

    pub fn push_frame(&self, pkt: TransportPacket, is_keyframe: bool) -> bool {
        self.push_internal(pkt, is_keyframe, true, QueuePolicy::Default)
    }

    fn push_desktop_frame(&self, pkt: TransportPacket, is_keyframe: bool, fps: u32) -> bool {
        self.push_internal(pkt, is_keyframe, true, QueuePolicy::Desktop(desktop_frame_age(fps)))
    }

    fn push_vr_frame(&self, pkt: TransportPacket, is_keyframe: bool, fps: u32) -> bool {
        self.push_internal(pkt, is_keyframe, true, QueuePolicy::Vr(vr_frame_age(fps)))
    }

    fn push_internal(&self, pkt: TransportPacket, is_keyframe: bool, keyframe_gated: bool, policy: QueuePolicy) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let ch = pkt.channel;
        let sz = pkt.payload.len();
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        let state = g.channels.entry(ch).or_default();
        if keyframe_gated {
            state.keyframe_gated = true;
        }

        if is_keyframe {
            // A fresh IDR supersedes whatever is still queued behind it: stale P-frames must
            // never be sent *before* a newly encoded IDR (that decodes as garbage and then
            // freezes until the next IDR), and a full queue must not reject the IDR the
            // decoder is waiting for. Only an empty queue is left untouched.
            if state.awaiting_keyframe || !state.items.is_empty() {
                state.items.clear();
                state.total_bytes = 0;
            }
            // Dropping an oversized IDR also invalidates its dependent P-frames.
            if sz > MAX_KEYFRAME_BYTES {
                state.dropped = state.dropped.saturating_add(1);
                state.awaiting_keyframe = state.keyframe_gated;
                if !state.native_desktop { self.overflowed.store(true, Ordering::Release); }
                return false;
            }
            state.awaiting_keyframe = false;
            state.total_bytes += sz;
            state.items.push_back(QueuedVideoPacket {
                pkt,
                enqueued_at: now,
                max_age: STALE_VIDEO_AGE,
                is_keyframe: true,
            });
            g.ensure_rr(ch);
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
        // Desktop normally has one waiting P-frame (two behind an IDR for recovery).
        // VR keeps at most 2 frames per eye channel so the other eye can overlap without
        // piling up multi-frame Wi-Fi lag.
        let packet_limit = match policy {
            QueuePolicy::Desktop(_) => {
                if state.items.front().is_some_and(|q| q.is_keyframe) { 2 } else { 1 }
            }
            QueuePolicy::Vr(_) => MAX_VR_PER_CHANNEL_VIDEO_PACKETS,
            QueuePolicy::Default => MAX_PER_CHANNEL_VIDEO_PACKETS,
        };
        if state.items.len() >= packet_limit
            || state.total_bytes.saturating_add(sz) > byte_limit
        {
            if state.keyframe_gated {
                state.dropped = state.dropped.saturating_add(1);
                // Preserve a queued recovery IDR and its first dependent frame.
                // The rejected P-frame breaks the chain; accept nothing else until an IDR.
                let keep_front_idr = policy.age().is_some() && state.items.front().is_some_and(|q| q.is_keyframe);
                if !state.native_desktop && !keep_front_idr {
                    state.dropped = state.dropped.saturating_add(state.items.len() as u64);
                    state.items.clear();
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
            enqueued_at: now,
            max_age: policy.age().unwrap_or(STALE_VIDEO_AGE),
            is_keyframe: false,
        });
        g.ensure_rr(ch);
        drop(g);
        self.notify.notify_one();
        true
    }

    fn try_pop(&self) -> Option<QueuedVideoPacket> {
        let mut g = self.inner.lock().unwrap();
        let n = g.rr_order.len();
        for _ in 0..n {
            let ch = g.rr_order.pop_front()?;
            let item_opt = g.channels.get_mut(&ch).and_then(|st| {
                let item = st.items.pop_front()?;
                st.total_bytes = st.total_bytes.saturating_sub(item.pkt.payload.len());
                Some(item)
            });
            if let Some(item) = item_opt {
                if g.channels.get(&ch).is_some_and(|st| !st.items.is_empty()) {
                    g.rr_order.push_back(ch);
                }
                return Some(item);
            }
        }
        None
    }

    pub(crate) async fn pop_async(&self) -> Option<QueuedVideoPacket> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(item) = self.try_pop() {
                return Some(item);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }

    /// Purge all queued video packets (matches official `DropQueuedMediaData`).
    /// Returns `(dropped_packets, dropped_bytes, oldest_age_ms)`.
    pub fn purge_all(&self) -> (usize, usize, u64) { self.purge_channels(true) }

    fn purge_channels(&self, include_native: bool) -> (usize, usize, u64) {
        let mut g = self.inner.lock().unwrap();
        let keys: Vec<u8> = g.channels.iter().filter_map(|(&ch, s)|
            (include_native || !s.native_desktop).then_some(ch)).collect();
        let mut total_cnt = 0usize;
        let mut total_bytes = 0usize;
        let mut max_oldest = 0u64;
        for ch in keys {
            let (c, b, oldest) = g.clear_channel(ch, true);
            total_cnt += c;
            total_bytes += b;
            max_oldest = max_oldest.max(oldest);
        }
        if include_native { g.rr_order.clear(); }
        else { let pending: std::collections::HashSet<u8> = g.channels.iter().filter_map(|(&ch, s)| (!s.items.is_empty()).then_some(ch)).collect(); g.rr_order.retain(|ch| pending.contains(ch)); }
        (total_cnt, total_bytes, max_oldest)
    }

    // A popped frame was discarded before writing: even if the queue is now empty,
    // the next inter-frame depends on the dropped frame. Gate only this channel.
    pub(crate) fn purge_after_dropped_frame(&self, channel: u8) -> (usize, usize, u64, bool) {
        let mut g = self.inner.lock().unwrap();
        let dropped = g.clear_channel(channel, true);
        let mut native = false;
        if let Some(state) = g.channels.get_mut(&channel) {
            state.awaiting_keyframe = state.keyframe_gated;
            state.dropped = state.dropped.saturating_add(1);
            native = state.native_desktop;
        }
        g.rr_order.retain(|&ch| ch != channel);
        if !native { self.overflowed.store(true, Ordering::Release); }
        (dropped.0, dropped.1, dropped.2, !native)
    }

    /// If a channel's head-of-queue video packet is older than `max_age`, purge that channel.
    pub fn purge_if_stale(&self, max_age: Duration) -> (usize, usize, u64, bool) {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        let stale_channels: Vec<u8> = g
            .channels
            .iter()
            .filter_map(|(&ch, st)| {
                let front = st.items.front()?;
                (now.saturating_duration_since(front.enqueued_at) > max_age.min(front.max_age)).then_some(ch)
            })
            .collect();
        let mut total_cnt = 0usize;
        let mut total_bytes = 0usize;
        let mut max_oldest = 0u64;
        let mut needs_global_resync = false;
        for ch in stale_channels {
            needs_global_resync |= g.channels.get(&ch).is_some_and(|s| !s.native_desktop);
            let (c, b, oldest) = g.clear_channel(ch, true);
            total_cnt += c;
            total_bytes += b;
            max_oldest = max_oldest.max(oldest);
        }
        (total_cnt, total_bytes, max_oldest, needs_global_resync)
    }

    // Register the native producer before encoding, not after its first packet.
    // It can skip unencoded frames when the queue is occupied and repair its own
    // reference chain; transport-wide congestion must not flush its valid frames.
    fn native_desktop_feedback(&self, channel: u8) -> DesktopNetworkFeedback {
        let mut g = self.inner.lock().unwrap();
        let state = g.channels.entry(channel).or_default();
        state.native_desktop = true;
        let state = Some(&*state);
        DesktopNetworkFeedback {
            rtt_us: self.rtt_us.load(Ordering::Relaxed),
            retrans: self.retrans.load(Ordering::Relaxed),
            unsent_bytes: self.unsent_bytes.load(Ordering::Relaxed),
            dropped: state.map_or(0, |s| s.dropped),
            pending_frames: state.map_or(0, |s| s.items.len()),
            needs_idr: state.is_some_and(|s| s.awaiting_keyframe),
            queue_age_us: state.and_then(|s| s.items.front()).map_or(0, |q| q.enqueued_at.elapsed().as_micros().min(u128::from(u32::MAX)) as u32),
        }
    }

    fn vr_network_feedback(&self, left_ch: u8, right_ch: u8) -> VrNetworkFeedback {
        let g = self.inner.lock().unwrap();
        let mut dropped = 0u64;
        let mut pending_frames = 0usize;
        let mut max_queue_age_us = 0u32;
        for ch in [left_ch, right_ch] {
            if ch == 0 {
                continue;
            }
            if let Some(st) = g.channels.get(&ch) {
                dropped = dropped.saturating_add(st.dropped);
                pending_frames = pending_frames.saturating_add(st.items.len());
                if let Some(front) = st.items.front() {
                    let age = front.enqueued_at.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
                    max_queue_age_us = max_queue_age_us.max(age);
                }
            }
        }
        VrNetworkFeedback {
            rtt_us: self.rtt_us.load(Ordering::Relaxed),
            retrans: self.retrans.load(Ordering::Relaxed),
            unsent_bytes: self.unsent_bytes.load(Ordering::Relaxed),
            dropped,
            max_queue_age_us,
            pending_frames,
        }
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
    Mpsc(mpsc::Sender<TransportPacket>),
    Managed(Arc<QueuedVideoQueue>),
}

/// Handle for sending multiplexed packets to a connected peer (TCP or USB).
/// Uses a dedicated high-priority control/audio queue and a small bounded video queue
/// so congested video never head-of-line blocks KeepAlive, ClockSync, haptics, or audio.
#[derive(Clone)]
pub struct PeerSender {
    ctrl_tx: mpsc::Sender<TransportPacket>,
    video_tx: VideoTx,
    peer_addr: String,
    is_usb: bool,
    resync_rx: Option<watch::Receiver<u64>>,
    video_counters: Arc<[(AtomicU64, AtomicU64); 256]>,
}

impl PeerSender {
    pub fn new(
        ctrl_tx: mpsc::Sender<TransportPacket>,
        video_tx: mpsc::Sender<TransportPacket>,
        peer_addr: String,
        is_usb: bool,
    ) -> Self {
        Self {
            ctrl_tx,
            video_tx: VideoTx::Mpsc(video_tx),
            peer_addr,
            is_usb,
            resync_rx: None,
            video_counters: Arc::new(std::array::from_fn(|_| (AtomicU64::new(0), AtomicU64::new(0)))),
        }
    }

    pub(crate) fn new_managed(
        ctrl_tx: mpsc::Sender<TransportPacket>,
        video_queue: Arc<QueuedVideoQueue>,
        peer_addr: String,
        resync_rx: watch::Receiver<u64>,
        is_usb: bool,
    ) -> Self {
        Self {
            ctrl_tx,
            video_tx: VideoTx::Managed(video_queue),
            peer_addr,
            is_usb,
            resync_rx: Some(resync_rx),
            video_counters: Arc::new(std::array::from_fn(|_| (AtomicU64::new(0), AtomicU64::new(0)))),
        }
    }

    pub(crate) fn desktop_network_feedback(&self, channel: u8) -> Option<DesktopNetworkFeedback> {
        match &self.video_tx {
            VideoTx::Managed(q) => Some(q.native_desktop_feedback(channel)),
            VideoTx::Mpsc(_) => None,
        }
    }

    pub(crate) fn vr_network_feedback(&self, left_ch: u8, right_ch: u8) -> Option<VrNetworkFeedback> {
        match &self.video_tx {
            VideoTx::Managed(q) => Some(q.vr_network_feedback(left_ch, right_ch)),
            VideoTx::Mpsc(_) => None,
        }
    }

    pub(crate) fn set_tcp_notsent_lowat(&self, bytes: u32) {
        if let VideoTx::Managed(q) = &self.video_tx {
            q.target_lowat_bytes
                .store(bytes.clamp(MIN_NOTSENT_LOWAT_BYTES, NOTSENT_LOWAT_BYTES), Ordering::Relaxed);
        }
    }

    pub fn peer_addr(&self) -> &str {
        &self.peer_addr
    }

    pub fn is_usb(&self) -> bool {
        self.is_usb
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
            VideoTx::Mpsc(_) => (0, 0, 0),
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

    /// Non-blocking audio send that reserves headroom in `ctrl_tx` for RPC/KeepAlive
    /// (at most 4 queued 10ms audio frames = 40ms max audio latency) so audio bursts
    /// or brief USB/TCP pauses can NEVER fill `ctrl_tx` or stale-queue audio.
    pub fn try_send_audio(&self, channel: u8, payload: Bytes) -> Result<bool> {
        if self.ctrl_tx.is_closed() {
            return Err(anyhow::anyhow!("transport control channel closed"));
        }
        // Keep >= 252 of 256 slots free for RPC / KeepAlive / ClockSync.
        if self.ctrl_tx.capacity() < 252 {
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
            VideoTx::Mpsc(tx) => tx.try_send(TransportPacket { channel, payload }).is_ok(),
            VideoTx::Managed(q) => q.push(TransportPacket { channel, payload }),
        };
        self.account_video(channel, len, accepted)
    }

    /// Desktop-specific low-buffer path; VR and generic video retain their queue policy.
    pub fn try_send_desktop_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool, fps: u32) -> bool {
        if let VideoTx::Managed(q) = &self.video_tx {
            if let Some(s) = q.inner.lock().unwrap().channels.get_mut(&channel) { s.native_desktop = false; }
        }
        self.try_send_native_desktop_frame(channel, payload, is_keyframe, fps)
    }

    pub(crate) fn try_send_native_desktop_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool, fps: u32) -> bool {
        if !desktop_low_buffer() {
            return self.try_send_video_frame(channel, payload, is_keyframe);
        }
        Self::dump_video_packet(channel, &payload);
        let len = payload.len();
        let accepted = match &self.video_tx {
            VideoTx::Mpsc(tx) => tx.try_send(TransportPacket { channel, payload }).is_ok(),
            VideoTx::Managed(q) => q.push_desktop_frame(TransportPacket { channel, payload }, is_keyframe, fps),
        };
        self.account_video(channel, len, accepted)
    }

    /// Non-blocking keyframe-aware send on the bounded video queue.
    ///
    /// On TCP managed queues, once a channel overflows or is purged, orphaned P-frames are
    /// dropped until `is_keyframe == true` arrives so decoders do not stall waiting for the GOP.
    pub fn try_send_video_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool) -> bool {
        Self::dump_video_packet(channel, &payload);
        let len = payload.len();
        let accepted = match &self.video_tx {
            VideoTx::Mpsc(tx) => tx.try_send(TransportPacket { channel, payload }).is_ok(),
            VideoTx::Managed(q) => q.push_frame(TransportPacket { channel, payload }, is_keyframe),
        };
        self.account_video(channel, len, accepted)
    }

    /// VR-specific low-buffer send; keeps per-eye queue shallow (~22 ms at 90 Hz) on Wi-Fi TCP.
    pub fn try_send_vr_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool, fps: u32) -> bool {
        if !vr_low_buffer() {
            return self.try_send_video_frame(channel, payload, is_keyframe);
        }
        Self::dump_video_packet(channel, &payload);
        let len = payload.len();
        let accepted = match &self.video_tx {
            VideoTx::Mpsc(tx) => tx.try_send(TransportPacket { channel, payload }).is_ok(),
            VideoTx::Managed(q) => q.push_vr_frame(TransportPacket { channel, payload }, is_keyframe, fps),
        };
        self.account_video(channel, len, accepted)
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

#[cfg(target_os = "linux")]
fn set_tcp_notsent_lowat_fd(fd: std::os::unix::io::RawFd, lowat: u32) {
    unsafe {
        let _ = libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            TCP_NOTSENT_LOWAT,
            (&lowat as *const u32).cast::<libc::c_void>(),
            std::mem::size_of::<u32>() as libc::socklen_t,
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn set_tcp_notsent_lowat_fd(_fd: i32, _lowat: u32) {}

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
        token: u64,
        prefer_wired: bool,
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
                "[reconnect-diag][server] ignoring zero PRC1 token; running session without reconnect rebind"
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
                    "[reconnect-diag][server] creating new recoverable TCP session"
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

#[cfg(target_os = "linux")]
fn find_wired_ethernet_for_ipv4(target: std::net::Ipv4Addr) -> Option<(String, std::net::Ipv4Addr)> {
    use std::ffi::CStr;
    use std::net::Ipv4Addr;
    use std::path::Path;

    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 || ifap.is_null() {
        return None;
    }

    let target_bits = u32::from(target);
    let mut cur = ifap;
    let mut found = None;

    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;

        let flags = ifa.ifa_flags as libc::c_int;
        let up_running = (flags & libc::IFF_UP) != 0 && (flags & libc::IFF_RUNNING) != 0;
        let is_virt = (flags & libc::IFF_LOOPBACK) != 0 || (flags & libc::IFF_POINTOPOINT) != 0;
        if !up_running || is_virt || ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() {
            continue;
        }
        let family = unsafe { (*ifa.ifa_addr).sa_family as libc::c_int };
        let mask_family = unsafe { (*ifa.ifa_netmask).sa_family as libc::c_int };
        if family != libc::AF_INET || mask_family != libc::AF_INET {
            continue;
        }

        let addr_in = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
        let mask_in = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
        let if_ip = Ipv4Addr::from(u32::from_be(addr_in.sin_addr.s_addr));
        let mask = Ipv4Addr::from(u32::from_be(mask_in.sin_addr.s_addr));
        let mask_bits = u32::from(mask);
        if mask_bits == 0 || (u32::from(if_ip) & mask_bits) != (target_bits & mask_bits) {
            continue;
        }

        let Ok(name) = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str() else {
            continue;
        };
        let sys_net = Path::new("/sys/class/net").join(name);
        if sys_net.join("device").exists() && !sys_net.join("wireless").exists() {
            found = Some((name.to_string(), if_ip));
            break;
        }
    }

    unsafe { libc::freeifaddrs(ifap) };
    found
}

#[cfg(not(target_os = "linux"))]
fn find_wired_ethernet_for_ipv4(_target: std::net::Ipv4Addr) -> Option<(String, std::net::Ipv4Addr)> {
    None
}

async fn connect_tcp_stream(addr: SocketAddr, prefer_wired: bool) -> std::io::Result<TcpStream> {
    if prefer_wired
        && let SocketAddr::V4(v4) = addr
        && let Some((ifname, local_ip)) = find_wired_ethernet_for_ipv4(*v4.ip())
    {
        match tokio::net::TcpSocket::new_v4() {
            Ok(sock) => {
                #[cfg(target_os = "linux")]
                if let Err(e) = sock.bind_device(Some(ifname.as_bytes())) {
                    debug!(iface = %ifname, err = %e, "SO_BINDTODEVICE on wired NIC failed, continuing with source IP bind");
                }
                if let Err(e) = sock.bind(SocketAddr::from((local_ip, 0))) {
                    debug!(iface = %ifname, local_ip = %local_ip, peer = %addr, err = %e, "failed to bind wired NIC source IP, falling back to default route");
                } else {
                    match sock.connect(addr).await {
                        Ok(stream) => {
                            info!(
                                iface = %ifname,
                                local_ip = %local_ip,
                                peer = %addr,
                                "{}",
                                crate::i18n::tr("connected to PICO HMD via wired Ethernet interface", "已通过有线以太网网卡连接 PICO 头显")
                            );
                            return Ok(stream);
                        }
                        Err(e) => {
                            debug!(iface = %ifname, local_ip = %local_ip, peer = %addr, err = %e, "wired Ethernet connect failed, falling back to default route");
                        }
                    }
                }
            }
            Err(e) => {
                debug!(iface = %ifname, peer = %addr, err = %e, "TcpSocket::new_v4 failed, falling back to default route");
            }
        }
    }
    TcpStream::connect(addr).await
}

/// Dial an HMD's TCP service port with automatic 17-byte `PRC1` reconnect hello & 5s transparent recovery.
pub async fn connect_tcp(
    addr: SocketAddr,
) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    connect_tcp_with_wired_preference(addr, true).await
}

/// Dial an HMD's TCP service port, preferring a same-subnet wired Ethernet NIC when `prefer_wired` is true.
pub async fn connect_tcp_with_wired_preference(
    addr: SocketAddr,
    prefer_wired: bool,
) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    // The 17-byte PRC1 reconnect hello is a v20.6.7 (Space Pro) extension. Headsets on the
    // older 10.6.6 protocol (PICO 4 Ultra) drop the connection as soon as they see it, so it is
    // opt-in via PICO_TCP_PRC1=1 rather than always sent.
    let prc1 = std::env::var("PICO_TCP_PRC1").as_deref() == Ok("1");
    connect_tcp_with_prc1_and_wired(addr, prc1, prefer_wired).await
}

/// Dial an HMD with an explicit choice of the PRC1 reconnect hello.
pub async fn connect_tcp_with_prc1(
    addr: SocketAddr,
    prc1: bool,
) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    connect_tcp_with_prc1_and_wired(addr, prc1, true).await
}

async fn connect_tcp_with_prc1_and_wired(
    addr: SocketAddr,
    prc1: bool,
    prefer_wired: bool,
) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    let mut stream = connect_tcp_stream(addr, prefer_wired)
        .await
        .with_context(|| format!("connecting to PICO HMD at {addr}"))?;
    configure_tcp_stream(&stream);
    if !prc1 {
        return Ok(spawn_tcp_transport(stream, addr));
    }
    let token = generate_reconnect_token();
    write_reconnect_hello(&mut stream, token)
        .await
        .with_context(|| format!("sending initial PRC1 reconnect hello to {addr}"))?;
    debug!(
        peer = %addr,
        token = format_args!("{token:#018x}"),
        "[reconnect-diag][client] sent initial PRC1 reconnect hello"
    );
    Ok(spawn_tcp_transport_internal(
        stream,
        addr,
        ReconnectMode::Client {
            addr,
            token,
            prefer_wired,
        },
    ))
}

fn generate_reconnect_token() -> u64 {
    let b = *Uuid::new_v4().as_bytes();
    let v = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    if v == 0 { 1 } else { v }
}

pub(crate) fn bump_resync(resync_tx: &watch::Sender<u64>) {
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

#[cfg(target_os = "linux")]
fn read_half_raw_fd(r: &OwnedReadHalf) -> std::os::unix::io::RawFd {
    use std::os::unix::io::AsRawFd;
    r.as_ref().as_raw_fd()
}

#[cfg(not(target_os = "linux"))]
fn read_half_raw_fd(_r: &OwnedReadHalf) -> i32 {
    -1
}

async fn write_packet_vectored(
    writer: &mut OwnedWriteHalf,
    channel: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut hdr = [0u8; 5];
    hdr[0] = channel;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    let total = 5 + payload.len();
    let mut written = 0usize;
    while written < total {
        let n = if written < 5 {
            let bufs = [IoSlice::new(&hdr[written..]), IoSlice::new(payload)];
            writer.write_vectored(&bufs).await?
        } else {
            writer.write(&payload[written - 5..]).await?
        };
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "zero-byte TCP write",
            ));
        }
        written += n;
    }
    Ok(())
}

async fn run_writer_half(
    mut writer: OwnedWriteHalf,
    mut ctrl_rx: mpsc::Receiver<TransportPacket>,
    video_queue: Arc<QueuedVideoQueue>,
    resync_tx: watch::Sender<u64>,
    mut cancel_rx: watch::Receiver<bool>,
    peer_addr: String,
) -> (mpsc::Receiver<TransportPacket>, bool) {
    let raw_fd = write_half_raw_fd(&writer);
    video_queue.rtt_us.store(0, Ordering::Relaxed);
    video_queue.retrans.store(0, Ordering::Relaxed);
    video_queue.unsent_bytes.store(0, Ordering::Relaxed);
    let mut applied_lowat = NOTSENT_LOWAT_BYTES;
    let init_lowat = video_queue.target_lowat_bytes.load(Ordering::Relaxed);
    if init_lowat != applied_lowat {
        set_tcp_notsent_lowat_fd(raw_fd, init_lowat);
        applied_lowat = init_lowat;
    }
    let mut tcp_tick = tokio::time::interval(TCP_TELEMETRY_POLL_INTERVAL);
    tcp_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut prev_info: Option<TcpInfoSnapshot> = None;
    let mut last_purge: Option<Instant> = None;
    let mut last_tick_at: Option<Instant> = None;
    let mut last_congestion_check: Option<Instant> = None;
    let mut session_closed = false;

    loop {
        let pkt = tokio::select! {
            biased;
            res = cancel_rx.changed() => {
                if res.is_err() || *cancel_rx.borrow() {
                    break;
                }
                continue;
            }
            c = ctrl_rx.recv() => match c {
                Some(p) => p,
                None => {
                    session_closed = true;
                    break;
                }
            },
            // Rate-limit the telemetry/purge pass below the video branch: if the tick backlog
            // ever keeps this arm immediately ready, `biased` would re-enter it on every loop
            // iteration and the queued frames would age past STALE_VIDEO_AGE while the socket
            // is idle - a burst of "purged stale video" drops is exactly the visible stutter.
            _ = tcp_tick.tick(), if last_tick_at.is_none_or(|t: Instant| t.elapsed() >= TCP_TELEMETRY_POLL_INTERVAL) => {
                last_tick_at = Some(Instant::now());
                let want_lowat = video_queue.target_lowat_bytes.load(Ordering::Relaxed);
                if want_lowat != applied_lowat {
                    set_tcp_notsent_lowat_fd(raw_fd, want_lowat);
                    applied_lowat = want_lowat;
                }
                let tcp_info = read_tcp_info(raw_fd);
                video_queue.unsent_bytes.store(tcp_unsent_bytes(raw_fd), Ordering::Relaxed);
                if let Some(cur) = tcp_info {
                    video_queue.rtt_us.store(cur.rtt_us, Ordering::Relaxed);
                    video_queue.retrans.store(cur.total_retrans, Ordering::Relaxed);
                }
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
                    if cooldown_ok && global_resync {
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
                // 2. Poll Linux kernel TCP_INFO for RTT/cwnd saturation or retransmit spikes (250 ms window)
                if last_congestion_check.is_none_or(|t| t.elapsed() >= TCP_INFO_POLL_INTERVAL)
                    && let Some(cur) = tcp_info
                {
                    last_congestion_check = Some(Instant::now());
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
                continue;
            }
            v = video_queue.pop_async() => match v {
                Some(q) => {
                    if q.enqueued_at.elapsed() > q.max_age {
                        let (extra, extra_bytes, _, global_resync) = video_queue.purge_after_dropped_frame(q.pkt.channel);
                        let cooldown_ok = last_purge.is_none_or(|t| t.elapsed() >= TCP_PURGE_COOLDOWN);
                        if cooldown_ok && global_resync {
                            warn!(
                                peer = %peer_addr,
                                dropped = extra + 1,
                                bytes = extra_bytes + q.pkt.payload.len(),
                                oldest_age_ms = q.enqueued_at.elapsed().as_millis() as u64,
                                "{}",
                                crate::i18n::tr("[ABR] dropped stale video frame(s) & requesting keyframe", "[ABR] 已丢弃过期视频帧并请求关键帧")
                            );
                            last_purge = Some(Instant::now());
                            bump_resync(&resync_tx);
                        }
                        continue;
                    }
                    q.pkt
                }
                None => {
                    session_closed = true;
                    break;
                }
            },
        };

        if pkt.payload.len() > MAX_PACKET_LEN {
            warn!(
                peer = %peer_addr,
                err = %super::framing::FramingError::PacketTooLarge(pkt.payload.len()),
                "{}",
                crate::i18n::tr("encode error", "编码错误")
            );
            continue;
        }
        trace!(
            peer = %peer_addr,
            channel = pkt.channel,
            len = pkt.payload.len(),
            "{}", crate::i18n::tr("TCP TX", "TCP 发送")
        );

        let write_res = tokio::select! {
            biased;
            res = cancel_rx.changed() => {
                if res.is_err() || *cancel_rx.borrow() {
                    debug!(peer = %peer_addr, "{}", crate::i18n::tr("[reconnect-diag] cancelled in-flight TCP write", "[reconnect-diag] 已取消进行中的 TCP 写入"));
                    break;
                }
                Ok(())
            }
            res = write_packet_vectored(&mut writer, pkt.channel, &pkt.payload) => res,
        };
        if let Err(e) = write_res {
            debug!(peer = %peer_addr, "{}", crate::tr_fmt!("TCP write error: {e}", "TCP 写入错误：{e}"));
            break;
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
    let raw_fd = read_half_raw_fd(&reader);
    let mut dec = PacketDecoder::new();
    let mut tmp = vec![0u8; 64 * 1024];
    let mut session_closed = false;

    loop {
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
            res = reader.read(&mut tmp) => res,
        };

        match read_res {
            Ok(0) => {
                debug!(peer = %peer_addr, "{}", crate::i18n::tr("TCP peer closed connection", "TCP 对端已关闭连接"));
                break;
            }
            Ok(n) => {
                #[cfg(target_os = "linux")]
                if raw_fd >= 0 {
                    // Linux TCP_QUICKACK is one-shot and resets after incoming segments.
                    set_tcp_quickack(raw_fd);
                }
                dec.push(&tmp[..n]);
                loop {
                    match dec.decode_next() {
                        Ok(Some(pkt)) => {
                            if pkt.channel == CHANNEL_RECONNECT_HELLO {
                                if let Ok(token) = parse_reconnect_hello(&pkt.payload) {
                                    debug!(
                                        peer = %peer_addr,
                                        token = format_args!("{token:#018x}"),
                                        "received PRC1 reconnect hello"
                                    );
                                }
                                continue;
                            }
                            trace!(
                                peer = %peer_addr,
                                channel = pkt.channel,
                                len = pkt.payload.len(),
                                "TCP RX"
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
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<TransportPacket>(256);
    let video_queue = Arc::new(QueuedVideoQueue::new());
    let (in_tx, in_rx) = mpsc::channel::<TransportPacket>(256);
    let (resync_tx, resync_rx) = watch::channel(0u64);
    let addr_str = peer_addr.to_string();

    let vq_sup = Arc::clone(&video_queue);
    let addr_sup = addr_str.clone();
    tokio::spawn(async move {
        let mut cur_stream = stream;
        let mut cur_in_tx = in_tx;
        let mut fast_fail_streak: u32 = 0;

        loop {
            let conn_started_at = Instant::now();
            configure_tcp_stream(&cur_stream);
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
                    "[reconnect-diag] purged queued video frames on socket transition"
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
                ReconnectMode::Client {
                    addr,
                    token,
                    prefer_wired,
                } => {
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
                            res = tokio::time::timeout(attempt_timeout, connect_tcp_stream(*addr, *prefer_wired)) => res,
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

    (
        PeerSender::new_managed(ctrl_tx, video_queue, addr_str, resync_rx, false),
        in_rx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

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
        assert_eq!(q.purge_after_dropped_frame(3).0, 0);
        assert!(!q.push_frame(pkt(3), false));
        assert!(q.push_frame(pkt(4), false));
        assert!(q.take_overflowed());
        assert!(q.push_frame(pkt(3), true));
        assert!(q.push_frame(pkt(3), false));
    }

    #[test]
    fn native_desktop_congestion_preserves_reference_prefix_and_other_displays() {
        let q = QueuedVideoQueue::new();
        let pkt = |channel| TransportPacket { channel, payload: Bytes::from_static(b"frame") };
        q.native_desktop_feedback(3);
        q.native_desktop_feedback(4);
        assert!(q.push_desktop_frame(pkt(3), true, 90));
        assert!(q.try_pop().unwrap().is_keyframe);
        assert!(q.push_desktop_frame(pkt(3), false, 90));
        assert_eq!(q.native_desktop_feedback(3).pending_frames, 1);
        assert!(!q.push_desktop_frame(pkt(3), false, 90));
        assert!(q.native_desktop_feedback(3).needs_idr);
        assert!(q.push_desktop_frame(pkt(4), true, 90));
        assert_eq!(q.purge_channels(false).0, 0);
        assert_eq!(q.try_pop().unwrap().pkt.channel, 3);
        assert_eq!(q.try_pop().unwrap().pkt.channel, 4);
        assert!(!q.take_overflowed());
        assert!(q.push_desktop_frame(pkt(3), true, 90));
        assert!(!q.purge_after_dropped_frame(3).3);
        assert!(q.native_desktop_feedback(3).needs_idr);
        assert!(!q.take_overflowed());
    }

    #[test]
    fn desktop_queue_has_one_pending_p_frame_and_protects_recovery_idr() {
        let q = QueuedVideoQueue::new();
        let pkt = |channel| TransportPacket { channel, payload: Bytes::from_static(b"frame") };
        assert!(q.push_desktop_frame(pkt(3), true, 90));
        assert!(q.push_desktop_frame(pkt(3), false, 90));
        assert!(!q.push_desktop_frame(pkt(3), false, 90));
        assert!(q.try_pop().unwrap().is_keyframe);
        assert!(!q.try_pop().unwrap().is_keyframe);
        assert!(!q.push_desktop_frame(pkt(3), false, 90));
        assert!(q.push_desktop_frame(pkt(3), true, 90));
        assert!(q.try_pop().unwrap().is_keyframe);
        assert!(q.push_desktop_frame(pkt(3), false, 90));
        assert!(!q.push_desktop_frame(pkt(3), false, 90));
        assert!(q.try_pop().is_none());
        // Normal VR queue is unchanged.
        assert!(q.push_frame(pkt(4), true));
        for _ in 0..3 { assert!(q.push_frame(pkt(4), false)); }
    }

    #[test]
    fn desktop_frame_expiry_tracks_refresh_rate() {
        assert_eq!(desktop_frame_age(60), Duration::from_micros(33_333));
        assert_eq!(desktop_frame_age(90), Duration::from_micros(22_222));
        let q = QueuedVideoQueue::new();
        let pkt = TransportPacket { channel: 3, payload: Bytes::from_static(b"frame") };
        assert!(q.push_desktop_frame(pkt, false, 90));
        {
            let mut g = q.inner.lock().unwrap();
            g.channels.get_mut(&3).unwrap().items.front_mut().unwrap().enqueued_at =
                Instant::now() - Duration::from_millis(30);
        }
        assert_eq!(q.purge_if_stale(STALE_VIDEO_AGE).0, 1);
        assert!(q.try_pop().is_none());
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

    #[test]
    fn vr_queue_caps_at_two_frames_and_tracks_feedback() {
        assert_eq!(vr_frame_age(90), Duration::from_micros(22_222));
        assert_eq!(vr_frame_age(120), Duration::from_micros(16_666));
        let q = QueuedVideoQueue::new();
        let pkt = |ch, b: u8| TransportPacket {
            channel: ch,
            payload: Bytes::from(vec![b; 512]),
        };

        assert!(q.push_vr_frame(pkt(3, 1), true, 90));
        assert!(q.push_vr_frame(pkt(3, 2), false, 90));
        // 3rd packet in same VR channel overflows and gates until IDR, preserving front IDR.
        assert!(!q.push_vr_frame(pkt(3, 3), false, 90));
        assert!(q.take_overflowed());
        assert!(!q.push_vr_frame(pkt(3, 4), false, 90));
        let fb = q.vr_network_feedback(3, 4);
        assert_eq!(fb.pending_frames, 2);
        assert_eq!(fb.dropped, 1);

        // Fresh IDR supersedes queue and clears gate.
        assert!(q.push_vr_frame(pkt(3, 5), true, 90));
        assert!(q.push_vr_frame(pkt(4, 6), true, 90));
        assert_eq!(q.vr_network_feedback(3, 4).pending_frames, 2);
        assert_eq!(&q.try_pop().unwrap().pkt.payload[..1], &[5]);
        assert_eq!(&q.try_pop().unwrap().pkt.payload[..1], &[6]);
    }

    #[tokio::test]
    async fn vectored_tcp_write_roundtrips_small_and_large_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move { listener.accept().await.unwrap() });
        let client = TcpStream::connect(addr).await.unwrap();
        let (mut server, _) = accept_task.await.unwrap();

        let (sender, _rx) = spawn_tcp_transport(client, addr);
        let small = Bytes::from_static(b"ctrl-hello");
        let large = Bytes::from(vec![0x5Au8; 320 * 1024]);
        sender.send(1, small.clone()).await.unwrap();
        assert!(sender.try_send_vr_frame(3, large.clone(), true, 90));

        let mut dec = PacketDecoder::new();
        let mut buf = [0u8; 64 * 1024];
        let mut got = Vec::new();
        while got.len() < 2 {
            let n = tokio::time::timeout(Duration::from_secs(2), server.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0);
            dec.push(&buf[..n]);
            while let Some(pkt) = dec.decode_next().unwrap() {
                got.push(pkt);
            }
        }
        assert_eq!(got[0].channel, 1);
        assert_eq!(got[0].payload, small);
        assert_eq!(got[1].channel, 3);
        assert_eq!(got[1].payload, large);
    }

    #[test]
    fn audio_queue_caps_at_four_frames() {
        let (ctrl_tx, _ctrl_rx) = mpsc::channel::<TransportPacket>(256);
        let q = Arc::new(QueuedVideoQueue::new());
        let (_resync_tx, resync_rx) = watch::channel(0u64);
        let sender = PeerSender::new_managed(ctrl_tx, q, "test".to_string(), resync_rx, false);

        for _ in 0..4 {
            assert!(sender.try_send_audio(2, Bytes::from_static(b"pcm")).unwrap());
        }
        assert!(!sender.try_send_audio(2, Bytes::from_static(b"pcm")).unwrap());
    }
}
