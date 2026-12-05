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
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, tcp::OwnedReadHalf, tcp::OwnedWriteHalf};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, trace, warn};
use uuid::Uuid;

use super::framing::{
    MAX_PACKET_LEN, PacketDecoder, encode_reconnect_hello, parse_reconnect_hello,
};
use super::{CHANNEL_RECONNECT_HELLO, TransportPacket};

// Keep only a few frames per stream in app-space so each display drains fairly
// without accumulating seconds of stale video or cross-display starvation.
const MAX_PER_CHANNEL_VIDEO_PACKETS: usize = 4;
const MAX_PER_CHANNEL_VIDEO_BYTES: usize = 4 * 1024 * 1024;
const STALE_VIDEO_AGE: Duration = Duration::from_millis(100);
const MAX_AUDIO_QUEUE_PACKETS: usize = 4;
const STALE_AUDIO_AGE: Duration = Duration::from_millis(60);
const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TX_BATCH: usize = 8;
const MAX_TX_BATCH_BYTES: usize = 128 * 1024;
/// Linux TCP_NOTSENT_LOWAT: stop reporting the socket writable while more
/// than this many bytes are still unsent in the kernel so interactive RPC/input
/// and fresh frames never sit behind megabytes of stale video in kernel buffers.
#[cfg(target_os = "linux")]
const TCP_NOTSENT_LOWAT: libc::c_int = 25;
#[cfg(target_os = "linux")]
const NOTSENT_LOWAT_BYTES: u32 = 131_072;
#[cfg(target_os = "linux")]
const TCP_USER_TIMEOUT: libc::c_int = 18;
#[cfg(target_os = "linux")]
const TCP_USER_TIMEOUT_MS: u32 = 8_000;
#[cfg(target_os = "linux")]
const TCP_QUICKACK: libc::c_int = 12;
const TCP_INFO_POLL_INTERVAL: Duration = Duration::from_millis(250);
const TCP_PURGE_COOLDOWN: Duration = Duration::from_millis(500);
const RECOVERY_WINDOW: Duration = Duration::from_secs(5);
const RECONNECT_HELLO_PEEK_TIMEOUT: Duration = Duration::from_millis(150);
const RECONNECT_HELLO_READ_TIMEOUT: Duration = Duration::from_millis(500);
const CLIENT_RECONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(1500);
const CLIENT_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);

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

/// Evaluate whether a `TCP_INFO` sample indicates severe Wi-Fi congestion warranting a stale-frame purge.
fn is_tcp_congested(prev: Option<TcpInfoSnapshot>, cur: TcpInfoSnapshot) -> bool {
    let retrans_delta = prev
        .map(|p| cur.total_retrans.saturating_sub(p.total_retrans))
        .unwrap_or(0);
    if retrans_delta >= 24 {
        return true;
    }
    // High RTT (>= 70 ms) combined with nearly saturated congestion window (>= 85% in-flight)
    let high_rtt = cur.rtt_us >= 70_000;
    let saturated_cwnd = cur.snd_cwnd >= 4 && cur.unacked.saturating_mul(100) >= cur.snd_cwnd.saturating_mul(85);
    high_rtt && saturated_cwnd
}

struct QueuedAudioPacket {
    pkt: TransportPacket,
    enqueued_at: Instant,
}

/// Bounded drop-oldest audio queue (~40 ms @ 10 ms frames) so transient Wi-Fi
/// backpressure drops stale PCM instead of saturating the control queue or
/// overflowing PICO's 50 ms AAudio ring buffer.
pub struct BoundedAudioQueue {
    inner: Mutex<VecDeque<QueuedAudioPacket>>,
    notify: Notify,
    closed: AtomicBool,
}

impl BoundedAudioQueue {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VecDeque::with_capacity(MAX_AUDIO_QUEUE_PACKETS)),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
        }
    }

    pub fn push(&self, pkt: TransportPacket) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let mut g = self.inner.lock().unwrap();
        while g.len() >= MAX_AUDIO_QUEUE_PACKETS {
            g.pop_front();
        }
        g.push_back(QueuedAudioPacket {
            pkt,
            enqueued_at: Instant::now(),
        });
        drop(g);
        self.notify.notify_one();
        true
    }

    fn try_pop(&self) -> Option<TransportPacket> {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        while let Some(item) = g.pop_front() {
            if now.saturating_duration_since(item.enqueued_at) <= STALE_AUDIO_AGE {
                return Some(item.pkt);
            }
        }
        None
    }

    async fn pop_async(&self) -> Option<TransportPacket> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(pkt) = self.try_pop() {
                return Some(pkt);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }

    pub fn purge_all(&self) -> usize {
        let mut g = self.inner.lock().unwrap();
        let cnt = g.len();
        g.clear();
        cnt
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.purge_all();
        self.notify.notify_waiters();
    }
}

impl Default for BoundedAudioQueue {
    fn default() -> Self {
        Self::new()
    }
}

struct QueuedVideoPacket {
    pkt: TransportPacket,
    enqueued_at: Instant,
}

#[derive(Default)]
struct ChannelVideoState {
    items: VecDeque<QueuedVideoPacket>,
    total_bytes: usize,
    awaiting_keyframe: bool,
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
        if mark_awaiting_kf && count > 0 {
            state.awaiting_keyframe = true;
        }
        (count, bytes, oldest_ms)
    }
}

/// Per-channel round-robin lossy video queue supporting `DropQueuedMediaData`-style purging
/// and keyframe-gated recovery (drops orphaned P-frames until the next IDR arrives).
pub struct QueuedVideoQueue {
    inner: Mutex<VideoQueueInner>,
    notify: Notify,
    closed: AtomicBool,
    overflowed: AtomicBool,
}

impl QueuedVideoQueue {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VideoQueueInner::default()),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
            overflowed: AtomicBool::new(false),
        }
    }

    /// True once since the last call if a channel overflowed and is now gated
    /// until an IDR. The writer uses this to request an immediate keyframe.
    pub fn take_overflowed(&self) -> bool {
        self.overflowed.swap(false, Ordering::AcqRel)
    }

    pub fn push(&self, pkt: TransportPacket) -> bool {
        self.push_frame(pkt, false)
    }

    pub fn push_frame(&self, pkt: TransportPacket, is_keyframe: bool) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let ch = pkt.channel;
        let sz = pkt.payload.len();
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        let state = g.channels.entry(ch).or_default();

        if is_keyframe {
            let head_stale = state
                .items
                .front()
                .is_some_and(|q| now.saturating_duration_since(q.enqueued_at) > STALE_VIDEO_AGE);
            let full = state.items.len() >= MAX_PER_CHANNEL_VIDEO_PACKETS
                || state.total_bytes.saturating_add(sz) > MAX_PER_CHANNEL_VIDEO_BYTES;
            if state.awaiting_keyframe || head_stale || full {
                state.items.clear();
                state.total_bytes = 0;
            }
            state.awaiting_keyframe = false;
            if sz > MAX_PER_CHANNEL_VIDEO_BYTES {
                return false;
            }
            state.total_bytes += sz;
            state.items.push_back(QueuedVideoPacket {
                pkt,
                enqueued_at: now,
            });
            g.ensure_rr(ch);
            drop(g);
            self.notify.notify_one();
            return true;
        }

        if state.awaiting_keyframe {
            return false;
        }
        if state.items.len() >= MAX_PER_CHANNEL_VIDEO_PACKETS
            || state.total_bytes.saturating_add(sz) > MAX_PER_CHANNEL_VIDEO_BYTES
        {
            state.items.clear();
            state.total_bytes = 0;
            state.awaiting_keyframe = true;
            self.overflowed.store(true, Ordering::Release);
            return false;
        }
        state.total_bytes += sz;
        state.items.push_back(QueuedVideoPacket {
            pkt,
            enqueued_at: now,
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

    async fn pop_async(&self) -> Option<QueuedVideoPacket> {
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

    /// Purge a single channel's queued frames and gate it until the next keyframe.
    pub fn purge_channel(&self, channel: u8) -> (usize, usize, u64) {
        let mut g = self.inner.lock().unwrap();
        if let Some(st) = g.channels.get_mut(&channel) {
            st.awaiting_keyframe = true;
        }
        g.clear_channel(channel, true)
    }

    /// Purge all queued video packets across all channels (matches official `DropQueuedMediaData`).
    /// Returns `(dropped_packets, dropped_bytes, oldest_age_ms)`.
    pub fn purge_all(&self) -> (usize, usize, u64) {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        let mut total_cnt = 0usize;
        let mut total_bytes = 0usize;
        let mut max_oldest_ms = 0u64;
        for st in g.channels.values_mut() {
            if st.items.is_empty() {
                continue;
            }
            let oldest_ms = st
                .items
                .front()
                .map(|q| now.saturating_duration_since(q.enqueued_at).as_millis() as u64)
                .unwrap_or(0);
            max_oldest_ms = max_oldest_ms.max(oldest_ms);
            total_cnt += st.items.len();
            total_bytes += st.total_bytes;
            st.items.clear();
            st.total_bytes = 0;
            st.awaiting_keyframe = true;
        }
        (total_cnt, total_bytes, max_oldest_ms)
    }

    /// Purge any channel whose head-of-queue video packet is older than `max_age`.
    pub fn purge_if_stale(&self, max_age: Duration) -> (usize, usize, u64) {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        let mut total_cnt = 0usize;
        let mut total_bytes = 0usize;
        let mut max_oldest_ms = 0u64;
        for st in g.channels.values_mut() {
            let is_stale = st
                .items
                .front()
                .is_some_and(|q| now.saturating_duration_since(q.enqueued_at) > max_age);
            if !is_stale {
                continue;
            }
            let oldest_ms = st
                .items
                .front()
                .map(|q| now.saturating_duration_since(q.enqueued_at).as_millis() as u64)
                .unwrap_or(0);
            max_oldest_ms = max_oldest_ms.max(oldest_ms);
            total_cnt += st.items.len();
            total_bytes += st.total_bytes;
            st.items.clear();
            st.total_bytes = 0;
            st.awaiting_keyframe = true;
        }
        (total_cnt, total_bytes, max_oldest_ms)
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
/// Uses dedicated control, bounded drop-oldest audio, and per-channel bounded video queues
/// so congested media never head-of-line blocks KeepAlive, RPC, or input events.
#[derive(Clone)]
pub struct PeerSender {
    ctrl_tx: mpsc::Sender<TransportPacket>,
    audio_tx: Option<Arc<BoundedAudioQueue>>,
    video_tx: VideoTx,
    peer_addr: String,
    is_usb: bool,
    resync_rx: Option<watch::Receiver<u64>>,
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
            audio_tx: None,
            video_tx: VideoTx::Mpsc(video_tx),
            peer_addr,
            is_usb,
            resync_rx: None,
        }
    }

    fn new_managed(
        ctrl_tx: mpsc::Sender<TransportPacket>,
        audio_queue: Arc<BoundedAudioQueue>,
        video_queue: Arc<QueuedVideoQueue>,
        peer_addr: String,
        resync_rx: watch::Receiver<u64>,
    ) -> Self {
        Self {
            ctrl_tx,
            audio_tx: Some(audio_queue),
            video_tx: VideoTx::Managed(video_queue),
            peer_addr,
            is_usb: false,
            resync_rx: Some(resync_rx),
        }
    }

    pub fn peer_addr(&self) -> &str {
        &self.peer_addr
    }

    pub fn is_usb(&self) -> bool {
        self.is_usb
    }

    pub fn is_closed(&self) -> bool {
        self.ctrl_tx.is_closed()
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

    /// Non-blocking send on the bounded drop-oldest audio queue.
    pub fn try_send_audio(&self, channel: u8, payload: Bytes) -> bool {
        match &self.audio_tx {
            Some(q) => q.push(TransportPacket { channel, payload }),
            None => self.ctrl_tx.try_send(TransportPacket { channel, payload }).is_ok(),
        }
    }

    /// Non-blocking send on the small bounded video queue (drops stale frame under congestion).
    pub fn try_send_video(&self, channel: u8, payload: Bytes) -> bool {
        self.try_send_video_frame(channel, payload, false)
    }

    /// Non-blocking keyframe-aware send on the per-channel bounded video queue.
    pub fn try_send_video_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool) -> bool {
        match &self.video_tx {
            VideoTx::Mpsc(tx) => tx.try_send(TransportPacket { channel, payload }).is_ok(),
            VideoTx::Managed(q) => q.push_frame(TransportPacket { channel, payload }, is_keyframe),
        }
    }
}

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

/// Configure low-latency TCP socket options:
/// - `TCP_NODELAY` (disable Nagle's algorithm)
/// - Bounded send buffer (`512 KiB`) & `2 MiB` recv buffer
/// - Linux `TCP_NOTSENT_LOWAT=128 KiB`, `TCP_USER_TIMEOUT=8s`, `TCP_QUICKACK=1`
/// - TCP KeepAlive (`idle=5s, interval=2s, retries=3`, matching `ConfigureSocketKeepAlive`)
/// - DSCP AF41 (`0x88`, RFC 8325 WMM Video AC_VI) + `SO_PRIORITY=5` (Linux equivalent of `TcpQosFlow`)
pub fn configure_tcp_stream(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let sock_ref = socket2::SockRef::from(stream);
    let _ = sock_ref.set_send_buffer_size(512 * 1024);
    let _ = sock_ref.set_recv_buffer_size(2 * 1024 * 1024);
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
            // Keep the kernel from hiding multiple frames in front of interactive
            // data. tokio only calls write again once unsent bytes drop below lowat.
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
            // Fail dead/half-open Wi-Fi sockets promptly instead of hanging writes indefinitely.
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
    let token = parse_reconnect_hello(&frame[5..17]).context("invalid PRC1 reconnect hello payload")?;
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
                    "[reconnect-diag][server] transparently rebound TCP socket to existing session"
                );
                return Ok(None);
            }
            RebindOutcome::Busy => {
                warn!(
                    peer = %peer_addr,
                    token = format_args!("{tok:#018x}"),
                    "[reconnect-diag][server] reconnect burst dropped (rebind queue busy for active session)"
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

/// Default to a channel-0 RPC handshake: PICO Connect 10.x rejects channel
/// 254 as the first packet. Only send PRC1 to a known compatible peer.
pub async fn connect_tcp(addr: SocketAddr) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    connect_tcp_with_prc1(addr, std::env::var("PICO_TCP_PRC1").as_deref() == Ok("1")).await
}

async fn connect_tcp_with_prc1(
    addr: SocketAddr,
    prc1: bool,
) -> Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    let mut stream = TcpStream::connect(addr)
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
        ReconnectMode::Client { addr, token },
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

#[cfg(target_os = "linux")]
fn read_half_raw_fd(r: &OwnedReadHalf) -> std::os::unix::io::RawFd {
    use std::os::unix::io::AsRawFd;
    r.as_ref().as_raw_fd()
}

async fn write_batch_vectored(
    writer: &mut OwnedWriteHalf,
    batch: &[TransportPacket],
    headers: &mut [[u8; 5]; MAX_TX_BATCH],
    cancel_rx: &mut watch::Receiver<bool>,
    mut stall_sleep: Pin<&mut tokio::time::Sleep>,
    peer_addr: &str,
) -> std::io::Result<bool> {
    debug_assert!(!batch.is_empty() && batch.len() <= MAX_TX_BATCH);
    let n_pkts = batch.len();
    for (i, pkt) in batch.iter().enumerate() {
        headers[i][0] = pkt.channel;
        headers[i][1..5].copy_from_slice(&(pkt.payload.len() as u32).to_be_bytes());
    }

    let total_segs = n_pkts * 2;
    let mut seg_idx = 0usize;
    let mut seg_off = 0usize;
    let mut stall_armed = false;

    loop {
        while seg_idx < total_segs {
            let seg_len = if seg_idx & 1 == 0 {
                5
            } else {
                batch[seg_idx >> 1].payload.len()
            };
            if seg_off < seg_len {
                break;
            }
            seg_idx += 1;
            seg_off = 0;
        }
        if seg_idx >= total_segs {
            return Ok(true);
        }

        let mut ios = [IoSlice::new(&[]); 2 * MAX_TX_BATCH];
        let mut ios_len = 0usize;
        for idx in seg_idx..total_segs {
            let slice: &[u8] = if idx & 1 == 0 {
                &headers[idx >> 1]
            } else {
                &batch[idx >> 1].payload
            };
            let start = if idx == seg_idx { seg_off } else { 0 };
            if start < slice.len() {
                ios[ios_len] = IoSlice::new(&slice[start..]);
                ios_len += 1;
            }
        }
        if ios_len == 0 {
            return Ok(true);
        }

        match writer.try_write_vectored(&ios[..ios_len]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "TCP write returned 0 bytes",
                ));
            }
            Ok(mut written) => {
                while seg_idx < total_segs && written > 0 {
                    let seg_len = if seg_idx & 1 == 0 {
                        5
                    } else {
                        batch[seg_idx >> 1].payload.len()
                    };
                    let avail = seg_len.saturating_sub(seg_off);
                    if written >= avail {
                        written -= avail;
                        seg_idx += 1;
                        seg_off = 0;
                    } else {
                        seg_off += written;
                        written = 0;
                    }
                }
                while seg_idx < total_segs {
                    let seg_len = if seg_idx & 1 == 0 {
                        5
                    } else {
                        batch[seg_idx >> 1].payload.len()
                    };
                    if seg_off < seg_len {
                        break;
                    }
                    seg_idx += 1;
                    seg_off = 0;
                }
                if seg_idx >= total_segs {
                    return Ok(true);
                }
                if !stall_armed {
                    stall_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + WRITE_STALL_TIMEOUT);
                    stall_armed = true;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if !stall_armed {
                    stall_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + WRITE_STALL_TIMEOUT);
                    stall_armed = true;
                }
                tokio::select! {
                    biased;
                    res = cancel_rx.changed() => {
                        if res.is_err() || *cancel_rx.borrow() {
                            debug!(peer = %peer_addr, "[reconnect-diag] cancelled in-flight TCP write");
                            return Ok(false);
                        }
                    }
                    _ = &mut stall_sleep => {
                        warn!(peer = %peer_addr, timeout_s = WRITE_STALL_TIMEOUT.as_secs(), "TCP write stalled; closing socket");
                        return Ok(false);
                    }
                    res = writer.writable() => {
                        res?;
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
}

async fn run_writer_half(
    mut writer: OwnedWriteHalf,
    mut ctrl_rx: mpsc::Receiver<TransportPacket>,
    audio_queue: Arc<BoundedAudioQueue>,
    video_queue: Arc<QueuedVideoQueue>,
    resync_tx: watch::Sender<u64>,
    mut cancel_rx: watch::Receiver<bool>,
    peer_addr: String,
) -> (mpsc::Receiver<TransportPacket>, bool) {
    let raw_fd = write_half_raw_fd(&writer);
    let mut batch: Vec<TransportPacket> = Vec::with_capacity(MAX_TX_BATCH);
    let mut headers: [[u8; 5]; MAX_TX_BATCH] = [[0; 5]; MAX_TX_BATCH];
    let stall_sleep = tokio::time::sleep(WRITE_STALL_TIMEOUT);
    tokio::pin!(stall_sleep);
    let mut tcp_tick = tokio::time::interval(TCP_INFO_POLL_INTERVAL);
    tcp_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut prev_info: Option<TcpInfoSnapshot> = None;
    let mut last_purge: Option<Instant> = None;
    let mut session_closed = false;

    loop {
        let first_pkt = tokio::select! {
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
            a = audio_queue.pop_async() => match a {
                Some(p) => p,
                None => {
                    session_closed = true;
                    break;
                }
            },
            _ = tcp_tick.tick() => {
                // 0. An overflowed channel is gated until an IDR; ask the encoder
                // now instead of waiting for its periodic GOP boundary.
                if video_queue.take_overflowed()
                    && last_purge.map_or(true, |t| t.elapsed() >= TCP_PURGE_COOLDOWN)
                {
                    warn!(peer = %peer_addr, "[ABR] video queue overflowed; requesting keyframe");
                    last_purge = Some(Instant::now());
                    bump_resync(&resync_tx);
                }
                // 1. Drop stale queued video per channel if head-of-queue aged past STALE_VIDEO_AGE
                let (stale_cnt, stale_bytes, oldest_ms) = video_queue.purge_if_stale(STALE_VIDEO_AGE);
                if stale_cnt > 0 {
                    warn!(
                        peer = %peer_addr,
                        dropped = stale_cnt,
                        bytes = stale_bytes,
                        oldest_age_ms = oldest_ms,
                        "[ABR] purged stale queued video frames"
                    );
                    last_purge = Some(Instant::now());
                    bump_resync(&resync_tx);
                    continue;
                }
                // 2. Poll Linux kernel TCP_INFO for RTT/cwnd saturation or retransmit spikes
                if let Some(cur) = read_tcp_info(raw_fd) {
                    let cooldown_ok = last_purge.map_or(true, |t| t.elapsed() >= TCP_PURGE_COOLDOWN);
                    if is_tcp_congested(prev_info, cur) && cooldown_ok {
                        let (cnt, bytes, oldest) = video_queue.purge_all();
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
                                "[ABR] TCP_INFO congestion detected; purged queued media & requesting keyframe"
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
                    if q.enqueued_at.elapsed() > STALE_VIDEO_AGE {
                        let ch = q.pkt.channel;
                        let (extra, extra_bytes, _) = video_queue.purge_channel(ch);
                        warn!(
                            peer = %peer_addr,
                            channel = ch,
                            dropped = extra + 1,
                            bytes = extra_bytes + q.pkt.payload.len(),
                            oldest_age_ms = q.enqueued_at.elapsed().as_millis() as u64,
                            "[ABR] dropped stale video frame(s) & requesting keyframe"
                        );
                        last_purge = Some(Instant::now());
                        bump_resync(&resync_tx);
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

        batch.clear();
        let mut batch_bytes = 0usize;
        if first_pkt.payload.len() > MAX_PACKET_LEN {
            warn!(peer = %peer_addr, len = first_pkt.payload.len(), "encode error: packet exceeds MAX_PACKET_LEN");
            continue;
        }
        batch_bytes += first_pkt.payload.len();
        batch.push(first_pkt);

        // Coalesce additional already-queued packets into one writev() syscall in strict priority order.
        while batch.len() < MAX_TX_BATCH && batch_bytes < MAX_TX_BATCH_BYTES {
            let next_pkt = if let Ok(p) = ctrl_rx.try_recv() {
                Some(p)
            } else if let Some(p) = audio_queue.try_pop() {
                Some(p)
            } else {
                let mut found = None;
                while let Some(q) = video_queue.try_pop() {
                    if q.enqueued_at.elapsed() > STALE_VIDEO_AGE {
                        let ch = q.pkt.channel;
                        let (extra, extra_bytes, _) = video_queue.purge_channel(ch);
                        warn!(
                            peer = %peer_addr,
                            channel = ch,
                            dropped = extra + 1,
                            bytes = extra_bytes + q.pkt.payload.len(),
                            oldest_age_ms = q.enqueued_at.elapsed().as_millis() as u64,
                            "[ABR] dropped stale video frame(s) & requesting keyframe"
                        );
                        last_purge = Some(Instant::now());
                        bump_resync(&resync_tx);
                        continue;
                    }
                    found = Some(q.pkt);
                    break;
                }
                found
            };

            let Some(pkt) = next_pkt else {
                break;
            };
            if pkt.payload.len() > MAX_PACKET_LEN {
                warn!(peer = %peer_addr, len = pkt.payload.len(), "encode error: packet exceeds MAX_PACKET_LEN");
                continue;
            }
            batch_bytes += pkt.payload.len();
            batch.push(pkt);
        }

        if tracing::enabled!(tracing::Level::TRACE) {
            for pkt in &batch {
                trace!(
                    peer = %peer_addr,
                    channel = pkt.channel,
                    len = pkt.payload.len(),
                    "TCP TX"
                );
            }
        }

        match write_batch_vectored(
            &mut writer,
            &batch,
            &mut headers,
            &mut cancel_rx,
            stall_sleep.as_mut(),
            &peer_addr,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => {
                debug!(peer = %peer_addr, "TCP write error: {e}");
                break;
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
    #[cfg(target_os = "linux")]
    let raw_fd = read_half_raw_fd(&reader);
    let mut dec = PacketDecoder::new();
    let mut session_closed = false;

    loop {
        {
            let b = dec.buf_mut();
            if b.capacity() - b.len() < 16 * 1024 {
                b.reserve(64 * 1024);
            }
        }
        let read_res = tokio::select! {
            biased;
            res = cancel_rx.changed() => {
                if res.is_err() || *cancel_rx.borrow() {
                    break;
                }
                continue;
            }
            _ = in_tx.closed() => {
                debug!(peer = %peer_addr, "TCP session dropped receiver, closing reader");
                session_closed = true;
                break;
            }
            res = reader.read_buf(dec.buf_mut()) => res,
        };

        match read_res {
            Ok(0) => {
                debug!(peer = %peer_addr, "TCP peer closed connection");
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
                            warn!(peer = %peer_addr, "TCP framing error: {e}");
                            return (in_tx, false);
                        }
                    }
                }
            }
            Err(e) => {
                debug!(peer = %peer_addr, "TCP read error: {e}");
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
    let audio_queue = Arc::new(BoundedAudioQueue::new());
    let video_queue = Arc::new(QueuedVideoQueue::new());
    let (in_tx, in_rx) = mpsc::channel::<TransportPacket>(256);
    let (resync_tx, resync_rx) = watch::channel(0u64);
    let addr_str = peer_addr.to_string();

    let aq_sup = Arc::clone(&audio_queue);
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
                Arc::clone(&aq_sup),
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
                    "[reconnect-diag][client] peer immediately rejected PRC1 reconnect repeatedly; closing stale session"
                );
                break;
            }

            // Purge stale queued media frames before any reconnect attempt (matches DropQueuedMediaData)
            let _ = aq_sup.purge_all();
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
                        "[reconnect-diag][server] switched live session to proactive rebound socket"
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
                ReconnectMode::Server { token, rebind_rx, .. } => {
                    warn!(
                        peer = %addr_sup,
                        token = format_args!("{:#018x}", *token),
                        "[reconnect-diag][server] transient TCP error, waiting up to 5s for PRC1 rebind"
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
                            "[reconnect-diag][server] transparent TCP recovery succeeded"
                        );
                        cur_stream = new_stream;
                        bump_resync(&resync_tx);
                        continue;
                    } else {
                        warn!(
                            peer = %addr_sup,
                            token = format_args!("{:#018x}", *token),
                            "[reconnect-diag][server] 5s recovery window expired, closing session"
                        );
                        break;
                    }
                }
                ReconnectMode::Client { addr, token } => {
                    warn!(
                        peer = %addr,
                        token = format_args!("{:#018x}", *token),
                        "[reconnect-diag][client] transient TCP error, attempting PRC1 reconnect within 5s"
                    );
                    let deadline = tokio::time::Instant::now() + RECOVERY_WINDOW;
                    let mut reconnected: Option<TcpStream> = None;
                    while tokio::time::Instant::now() < deadline && !cur_in_tx.is_closed() {
                        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                        let attempt_timeout = remain.min(CLIENT_RECONNECT_ATTEMPT_TIMEOUT);
                        if attempt_timeout.is_zero() {
                            break;
                        }
                        let dial = tokio::select! {
                            _ = cur_in_tx.closed() => break,
                            res = tokio::time::timeout(attempt_timeout, TcpStream::connect(*addr)) => res,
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
                                debug!(peer = %addr, "reconnect attempt failed: {e}");
                            }
                            Err(_) => {
                                debug!(peer = %addr, "reconnect attempt timed out");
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
                            "[reconnect-diag][client] transparent TCP reconnect succeeded"
                        );
                        cur_stream = new_stream;
                        bump_resync(&resync_tx);
                        continue;
                    } else {
                        warn!(
                            peer = %addr,
                            token = format_args!("{:#018x}", *token),
                            "[reconnect-diag][client] 5s recovery budget exhausted, closing session"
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
        aq_sup.close();
        vq_sup.close();
    });

    (
        PeerSender::new_managed(ctrl_tx, audio_queue, video_queue, addr_str, resync_rx),
        in_rx,
    )
}

#[cfg(test)]
mod tests {
    use super::super::framing::encode_packet;
    use super::*;
    use bytes::BytesMut;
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
            rtt_us: 12_000,
            unacked: 10,
            snd_cwnd: 32,
            total_retrans: 12,
        };
        assert!(!is_tcp_congested(Some(base), healthy));

        let minor_retrans = TcpInfoSnapshot {
            rtt_us: 15_000,
            unacked: 8,
            snd_cwnd: 32,
            total_retrans: 20, // delta = 10 < 24
        };
        assert!(!is_tcp_congested(Some(base), minor_retrans));

        let retrans_spike = TcpInfoSnapshot {
            rtt_us: 15_000,
            unacked: 8,
            snd_cwnd: 32,
            total_retrans: 36, // delta = 26 >= 24
        };
        assert!(is_tcp_congested(Some(base), retrans_spike));

        let moderate_rtt_saturated = TcpInfoSnapshot {
            rtt_us: 55_000, // 55ms < 70ms threshold
            unacked: 29,
            snd_cwnd: 32,
            total_retrans: 10,
        };
        assert!(!is_tcp_congested(Some(base), moderate_rtt_saturated));

        let cwnd_saturated = TcpInfoSnapshot {
            rtt_us: 75_000, // 75ms RTT >= 70ms
            unacked: 29,
            snd_cwnd: 32, // 90.6% in-flight
            total_retrans: 10,
        };
        assert!(is_tcp_congested(Some(base), cwnd_saturated));
    }

    #[test]
    fn bounded_audio_queue_drops_oldest_over_cap() {
        let q = BoundedAudioQueue::new();
        for i in 0..6u8 {
            assert!(q.push(TransportPacket {
                channel: 3,
                payload: Bytes::from(vec![i; 1920]),
            }));
        }
        let mut popped = Vec::new();
        while let Some(pkt) = q.try_pop() {
            popped.push(pkt.payload[0]);
        }
        assert_eq!(popped, vec![2, 3, 4, 5]);
    }

    #[test]
    fn queued_video_queue_round_robin_and_keyframe_recovery() {
        let q = QueuedVideoQueue::new();
        // Push IDR on ch 5 and ch 7, then P-frames
        assert!(q.push_frame(TransportPacket { channel: 5, payload: Bytes::from_static(b"5-idr") }, true));
        assert!(q.push_frame(TransportPacket { channel: 5, payload: Bytes::from_static(b"5-p1") }, false));
        assert!(q.push_frame(TransportPacket { channel: 7, payload: Bytes::from_static(b"7-idr") }, true));
        assert!(q.push_frame(TransportPacket { channel: 7, payload: Bytes::from_static(b"7-p1") }, false));

        // Round-robin alternates between channels 5 and 7
        assert_eq!(&q.try_pop().unwrap().pkt.payload[..], b"5-idr");
        assert_eq!(&q.try_pop().unwrap().pkt.payload[..], b"7-idr");
        assert_eq!(&q.try_pop().unwrap().pkt.payload[..], b"5-p1");
        assert_eq!(&q.try_pop().unwrap().pkt.payload[..], b"7-p1");

        // Overflow ch 5 (> 4 packets): purges ch 5 and drops subsequent P-frames until next IDR
        for i in 0..4u8 {
            assert!(q.push_frame(TransportPacket { channel: 5, payload: Bytes::from(vec![i; 16]) }, i == 0));
        }
        assert!(!q.push_frame(TransportPacket { channel: 5, payload: Bytes::from_static(b"5-overflow") }, false));
        assert!(q.take_overflowed(), "overflow must request an immediate IDR");
        assert!(!q.take_overflowed(), "overflow flag must be consumed once");
        assert!(!q.push_frame(TransportPacket { channel: 5, payload: Bytes::from_static(b"5-orphan-p") }, false));
        assert!(q.push_frame(TransportPacket { channel: 5, payload: Bytes::from_static(b"5-fresh-idr") }, true));
        assert_eq!(&q.try_pop().unwrap().pkt.payload[..], b"5-fresh-idr");
        assert!(q.try_pop().is_none());
    }

    #[test]
    fn queued_video_queue_purge_all_and_stale() {
        let q = QueuedVideoQueue::new();
        for i in 0..4u8 {
            assert!(q.push_frame(
                TransportPacket {
                    channel: 3,
                    payload: Bytes::from(vec![i; 1024]),
                },
                i == 0,
            ));
        }
        let (cnt, bytes, _) = q.purge_all();
        assert_eq!(cnt, 4);
        assert_eq!(bytes, 4096);
        assert!(q.try_pop().is_none());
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

        let (srv_sender, mut srv_rx) = tokio::time::timeout(Duration::from_secs(2), srv_sess_rx.recv())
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
        srv_sender.send(0, Bytes::from_static(b"reply-on-c2")).await.unwrap();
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
    async fn legacy_hmd_receives_channel_zero_first() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (tx, _rx) = connect_tcp_with_prc1(listener.local_addr().unwrap(), false).await.unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        tx.send(0, Bytes::from_static(b"handshake")).await.unwrap();
        let mut expected = bytes::BytesMut::new();
        encode_packet(0, b"handshake", &mut expected).unwrap();
        let mut first = vec![0u8; expected.len()];
        tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut first))
            .await.unwrap().unwrap();
        assert_eq!(first.as_slice(), expected.as_ref());
    }

    #[tokio::test]
    async fn client_connect_tcp_recovers_transparently_with_prc1() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Accept initial connection, verify PRC1 + first msg, then forcibly close it,
        // then accept the automatic reconnect socket with the SAME PRC1 token!
        let srv = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let tok1 = peek_reconnect_hello(&mut s1).await.unwrap().expect("initial PRC1 token");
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
            let tok2 = peek_reconnect_hello(&mut s2).await.unwrap().expect("reconnect PRC1 token");
            assert_eq!(tok1, tok2);

            let mut wire = BytesMut::new();
            encode_packet(0, b"welcome-back", &mut wire).unwrap();
            s2.write_all(&wire).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        let (client_tx, mut client_rx) = connect_tcp_with_prc1(addr, true).await.unwrap();
        let mut resync_rx = client_tx.subscribe_resync().unwrap();
        client_tx.send(0, Bytes::from_static(b"hello-1")).await.unwrap();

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
        let info = read_tcp_info(client.as_raw_fd()).expect("TCP_INFO should succeed on Linux socket");
        assert!(info.snd_cwnd > 0);
    }

    #[tokio::test]
    async fn vectored_batch_write_preserves_order_across_large_partial_writes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            spawn_tcp_transport(sock, addr)
        });

        let (tx, rx) = connect_tcp_with_prc1(addr, false).await.unwrap();
        let (_srv_tx, mut srv_rx) = accept_task.await.unwrap();

        // Enqueue mixed control, audio, and multi-channel large video payloads (> 512 KiB SNDBUF
        // so writev exercises partial writes across header/payload segment boundaries).
        let big_video = Bytes::from(vec![0xABu8; 256 * 1024]);
        tx.send(1, Bytes::from_static(b"ctrl-first")).await.unwrap();
        assert!(tx.try_send_audio(3, Bytes::from_static(b"pcm-audio")));
        assert!(tx.try_send_video_frame(5, big_video.clone(), true));
        assert!(tx.try_send_video_frame(6, big_video.clone(), true));
        tx.send(1, Bytes::from_static(b"ctrl-second")).await.unwrap();

        let mut received = Vec::new();
        for _ in 0..5 {
            let pkt = tokio::time::timeout(Duration::from_secs(3), srv_rx.recv())
                .await
                .unwrap()
                .unwrap();
            received.push((pkt.channel, pkt.payload));
        }

        // Control packets must both arrive intact alongside audio & both 256KiB video frames.
        let ctrls: Vec<&[u8]> = received
            .iter()
            .filter(|(c, _)| *c == 1)
            .map(|(_, p)| p.as_ref())
            .collect();
        assert_eq!(ctrls, vec![b"ctrl-first".as_slice(), b"ctrl-second".as_slice()]);
        assert!(received.iter().any(|(c, p)| *c == 3 && p.as_ref() == b"pcm-audio"));
        assert_eq!(
            received
                .iter()
                .filter(|(c, p)| (*c == 5 || *c == 6) && *p == big_video)
                .count(),
            2
        );

        drop(tx);
        drop(rx);
    }
}
