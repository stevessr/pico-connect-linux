use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Buf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, tcp::OwnedReadHalf, tcp::OwnedWriteHalf};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, trace, warn};
use uuid::Uuid;

use super::queue::QueuedVideoPacket;
use super::{
    AUDIO_VIDEO_UNSENT_LIMIT, CLIENT_RECONNECT_ATTEMPT_TIMEOUT, CLIENT_RECONNECT_BACKOFF,
    NOTSENT_LOWAT_BYTES, PeerSender, QueuedVideoQueue, RECONNECT_HELLO_PEEK_TIMEOUT,
    RECONNECT_HELLO_READ_TIMEOUT, RECOVERY_WINDOW, SO_BUSY_POLL, STALE_VIDEO_AGE,
    TCP_INFO_POLL_INTERVAL, TCP_NOTSENT_LOWAT, TCP_PURGE_COOLDOWN, TCP_QUICKACK,
    TCP_USER_TIMEOUT, TCP_USER_TIMEOUT_MS, TcpInfoSnapshot, WriteWindow, is_tcp_congested,
    read_tcp_info, should_split_stereo_for_audio, tcp_unsent_bytes,
};
use crate::transport::{
    CHANNEL_RECONNECT_HELLO, TransportPacket,
    framing::{PacketDecoder, encode_reconnect_hello, packet_header, parse_reconnect_hello},
    speaker::{PriorityReceiver, SpeakerQueue},
};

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

pub(super) struct TcpTickGate {
    active: bool,
    last_media: Instant,
}

impl TcpTickGate {
    pub(super) fn new(now: Instant) -> Self {
        Self { active: true, last_media: now }
    }

    pub(super) fn on_media(&mut self, now: Instant) -> bool {
        self.last_media = now;
        let resumed = !self.active;
        self.active = true;
        resumed
    }

    pub(super) fn on_tick(&mut self, now: Instant, has_work: bool) -> bool {
        self.active = has_work
            || now.saturating_duration_since(self.last_media) < TCP_IDLE_POLL_TIMEOUT;
        self.active
    }
}

#[cfg(target_os = "linux")]
pub(super) struct BusyPoll {
    pub(super) adaptive: bool,
    pub(super) active: bool,
    pub(super) last_media: Instant,
}

#[cfg(target_os = "linux")]
impl BusyPoll {
    pub(super) fn update(&mut self, now: Instant, media: bool) -> Option<i32> {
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

pub(super) async fn write_reconnect_hello(stream: &mut TcpStream, token: u64) -> Result<()> {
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

pub(super) async fn dial_tcp(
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

pub(super) fn generate_reconnect_token() -> u64 {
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
pub(super) fn diagnostic_dynamic_index(payload: &[u8]) -> Option<u32> {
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

pub(super) fn video_can_start(audio_active: bool, unsent_bytes: u32) -> bool {
    !audio_active || unsent_bytes <= AUDIO_VIDEO_UNSENT_LIMIT
}

// Readiness uses TCP_NOTSENT_LOWAT, which is higher than the PCM guard.
// Back off only after several probes without progress. A PCM/RPC arrival
// cancels the enclosing select branch and resets the backoff.
#[derive(Default)]
pub(super) struct AdmissionWait {
    previous: Option<u32>,
    stalled: u8,
}

impl AdmissionWait {
    pub(super) fn next(&mut self, unsent: u32) -> Duration {
        if self.previous.replace(unsent).is_some_and(|last| unsent >= last) {
            self.stalled = self.stalled.saturating_add(1);
        } else {
            self.stalled = 0;
        }
        Duration::from_millis(if self.stalled >= 3 { 2 } else { 1 })
    }
}

pub(super) async fn next_writable_video(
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

pub(super) async fn run_writer_half(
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
