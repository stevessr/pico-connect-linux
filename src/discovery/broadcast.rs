//! UDP broadcast discovery matching `ps_service::BroadcastServer`.
//!
//! Verified from `ps_server` disassembly:
//! - Broadcast ports: `61375` (`0xEFBF`), `61537` (`0xF061`), `61735` (`0xF127`)
//! - Password: `"PicoStreamingServiceDiscoveryBroadcast000"`
//! - Payload: raw serialized `ps_service::BroadcastMessage { password, id, port }`

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use prost::Message;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::DiscoveredPeer;
use crate::proto::ps_service::BroadcastMessage;

pub const BROADCAST_PASSWORD: &str = "PicoStreamingServiceDiscoveryBroadcast000";
// The 10.6.6 BroadcastServer expires a service after 1500 ms. A two-second
// cadence makes the PC disappear between broadcasts, even with perfect Wi-Fi.
const ANNOUNCE_INTERVAL: Duration = Duration::from_millis(500);
pub const BROADCAST_PORTS: &[u16] = &[61375, 61537, 61735];

fn bind_reusable_udp(port: u16) -> anyhow::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    let _ = sock.set_reuse_port(true);
    sock.set_broadcast(true)?;
    sock.set_nonblocking(true)?;
    let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    sock.bind(&addr.into())?;
    let std_sock: std::net::UdpSocket = sock.into();
    Ok(UdpSocket::from_std(std_sock)?)
}

fn directed_ipv4_broadcasts() -> Vec<Ipv4Addr> {
    let mut addrs = Vec::new();
    #[cfg(unix)]
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = &*cur;
                let flags = ifa.ifa_flags as i32;
                let is_up = (flags & libc::IFF_UP) != 0;
                let is_bcast = (flags & libc::IFF_BROADCAST) != 0;
                let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;
                if is_up && is_bcast && !is_loopback && !ifa.ifa_ifu.is_null() {
                    let sa = &*ifa.ifa_ifu;
                    if sa.sa_family as i32 == libc::AF_INET {
                        let sin = &*(ifa.ifa_ifu as *const libc::sockaddr_in);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                        if !ip.is_unspecified() && !ip.is_loopback() && !addrs.contains(&ip) {
                            addrs.push(ip);
                        }
                    }
                }
                cur = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
        }
    }
    if !addrs.contains(&Ipv4Addr::BROADCAST) {
        addrs.push(Ipv4Addr::BROADCAST);
    }
    addrs
}

/// Spawn stoppable UDP broadcast announce + listen loops on all three PICO discovery ports.
pub fn spawn_udp_broadcast_discovery(
    local_service_id: String,
    tcp_service_port: u16,
    discovered_tx: mpsc::Sender<DiscoveredPeer>,
    stop_rx: watch::Receiver<bool>,
) {
    for &bcast_port in BROADCAST_PORTS {
        let local_id = local_service_id.clone();
        let tx = discovered_tx.clone();
        let mut stop = stop_rx.clone();
        tokio::spawn(async move {
            let sock = match bind_reusable_udp(bcast_port) {
                Ok(s) => s,
                Err(e) => {
                    warn!(port = bcast_port, err = %e, "{}", crate::i18n::tr("failed to bind UDP discovery port", "绑定 UDP 发现端口失败"));
                    return;
                }
            };
            info!(
                udp_port = bcast_port,
                tcp_port = tcp_service_port,
                service_id = %local_id,
                "{}",
                crate::i18n::tr("UDP broadcast discovery active", "UDP 广播发现已启动")
            );

            let announce = BroadcastMessage {
                password: BROADCAST_PASSWORD.to_string(),
                id: local_id.clone(),
                port: tcp_service_port as u32,
            };
            let announce_bytes = announce.encode_to_vec();

            let mut interval = tokio::time::interval(ANNOUNCE_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut buf = vec![0u8; 4096];

            loop {
                tokio::select! {
                    res = stop.changed() => {
                        if res.is_err() || *stop.borrow() {
                            debug!(port = bcast_port, "{}", crate::i18n::tr("UDP broadcast discovery stopped", "UDP 广播发现已停止"));
                            break;
                        }
                    }
                    _ = tx.closed() => {
                        break;
                    }
                    _ = interval.tick() => {
                        for ip in directed_ipv4_broadcasts() {
                            let dst = SocketAddr::V4(SocketAddrV4::new(ip, bcast_port));
                            if let Err(e) = sock.send_to(&announce_bytes, dst).await {
                                debug!(port = bcast_port, dst = %dst, "{}", crate::tr_fmt!("UDP broadcast send error: {e}", "UDP 广播发送失败：{e}"));
                            }
                        }
                    }
                    recv = sock.recv_from(&mut buf) => {
                        match recv {
                            Ok((n, src_addr)) => {
                                if let Ok(msg) = BroadcastMessage::decode(&buf[..n])
                                    && msg.password == BROADCAST_PASSWORD
                                        && msg.id != local_id
                                        && !msg.id.starts_with("xre_")
                                        && msg.port > 0
                                        && msg.port <= 65535
                                    {
                                        let peer_addr = SocketAddr::new(src_addr.ip(), msg.port as u16);
                                        debug!(
                                            udp_port = bcast_port,
                                            peer_id = %msg.id,
                                            peer_addr = %peer_addr,
                                            "{}", crate::i18n::tr("discovered PICO peer via UDP broadcast", "通过 UDP 广播发现 PICO 对端")
                                        );
                                        let _ = tx.try_send(DiscoveredPeer {
                                            service_id: msg.id,
                                            addr: peer_addr,
                                            method: "udp_broadcast",
                                        });
                                    }
                            }
                            Err(e) => {
                                debug!(port = bcast_port, "{}", crate::tr_fmt!("UDP recv error: {e}", "UDP 接收失败：{e}"));
                            }
                        }
                    }
                }
            }
        });
    }
}
