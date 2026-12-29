use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::net::{TcpStream, tcp::OwnedReadHalf};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, trace, warn};

use super::reconnect::{ReconnectMode, dial_tcp, write_reconnect_hello};
use super::writer::run_writer_half;
#[cfg(target_os = "linux")]
use super::set_tcp_quickack;
use super::{bump_resync, configure_tcp_stream};
use super::super::{
    CLIENT_RECONNECT_ATTEMPT_TIMEOUT, CLIENT_RECONNECT_BACKOFF, PeerSender, QueuedVideoQueue,
    RECOVERY_WINDOW,
};
use crate::transport::{
    CHANNEL_RECONNECT_HELLO, TransportPacket,
    framing::{PacketDecoder, parse_reconnect_hello},
};

enum SocketLoopExit {
    NetworkError,
    Rebound(TcpStream),
}

/// Split a `TcpStream` into a `PeerSender` and an incoming `mpsc::Receiver<TransportPacket>`
/// with DSCP QoS, TCP keepalive, `TCP_INFO` congestion purging, and keyframe resync.
pub fn spawn_tcp_transport(
    stream: TcpStream,
    peer_addr: SocketAddr,
) -> (PeerSender, mpsc::Receiver<TransportPacket>) {
    spawn_tcp_transport_internal(stream, peer_addr, ReconnectMode::Disabled)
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
                // Drain any immediately ready socket bytes in one burst before re-arming TCP_QUICKACK.
                const MAX_TRY_READS: usize = 4;
                let mut eof = false;
                let mut fatal = false;
                for burst in 0..=MAX_TRY_READS {
                    if burst > 0 {
                        let extra_spare = match dec.peek_header() {
                            Some((_ch, len)) => (5usize.saturating_add(len as usize))
                                .saturating_sub(dec.buffered_len())
                                .clamp(4 * 1024, 64 * 1024),
                            None => 4 * 1024,
                        };
                        match reader.as_ref().try_read_buf(dec.read_buf_mut(extra_spare)) {
                            Ok(0) => {
                                eof = true;
                                break;
                            }
                            Ok(_) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) => {
                                debug!(peer = %peer_addr, "{}", crate::tr_fmt!("TCP read error: {e}", "TCP 读取错误：{e}"));
                                fatal = true;
                                break;
                            }
                        }
                    }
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
                                match in_tx.try_send(pkt) {
                                    Ok(()) => {}
                                    Err(mpsc::error::TrySendError::Closed(_)) => {
                                        return (in_tx, true);
                                    }
                                    Err(mpsc::error::TrySendError::Full(pkt)) => {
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
                #[cfg(target_os = "linux")]
                set_tcp_quickack(raw_fd);
                if eof || fatal {
                    if eof {
                        debug!(peer = %peer_addr, "{}", crate::i18n::tr("TCP peer closed connection", "TCP 对端已关闭连接"));
                    }
                    break;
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

pub(super) fn spawn_tcp_transport_internal(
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
            let cancelled = Arc::new(AtomicBool::new(false));

            let mut w_handle = tokio::spawn(run_writer_half(
                writer,
                ctrl_rx,
                Arc::clone(&vq_sup),
                resync_tx.clone(),
                cancel_rx.clone(),
                Arc::clone(&cancelled),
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
                            cancelled.store(true, Ordering::Release);
                            let _ = cancel_tx.send(true);
                            let r = r_handle.await;
                            exit_reason = SocketLoopExit::NetworkError;
                            (w, r)
                        }
                        r = &mut r_handle => {
                            cancelled.store(true, Ordering::Release);
                            let _ = cancel_tx.send(true);
                            let w = w_handle.await;
                            exit_reason = SocketLoopExit::NetworkError;
                            (w, r)
                        }
                        Some(new_stream) = rebind_rx.recv() => {
                            cancelled.store(true, Ordering::Release);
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
                            cancelled.store(true, Ordering::Release);
                            let _ = cancel_tx.send(true);
                            let r = r_handle.await;
                            exit_reason = SocketLoopExit::NetworkError;
                            (w, r)
                        }
                        r = &mut r_handle => {
                            cancelled.store(true, Ordering::Release);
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
