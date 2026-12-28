use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
#[cfg(target_os = "linux")]
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::configure_tcp_stream;
use super::session::{spawn_tcp_transport, spawn_tcp_transport_internal};
use super::super::{PeerSender, RECONNECT_HELLO_PEEK_TIMEOUT, RECONNECT_HELLO_READ_TIMEOUT};
use crate::transport::{
    CHANNEL_RECONNECT_HELLO, TransportPacket,
    framing::{encode_reconnect_hello, parse_reconnect_hello},
};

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

    pub(super) fn unregister(&self, token: u64, tx: &mpsc::Sender<TcpStream>) {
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

pub(super) enum ReconnectMode {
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

pub(in crate::transport::tcp) async fn dial_tcp(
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
