//! UDP broadcast discovery matching `ps_service::BroadcastServer`.
//!
//! Verified from `ps_server` disassembly:
//! - Broadcast ports: `61375` (`0xEFBF`), `61537` (`0xF061`), `61735` (`0xF127`)
//! - Password: `"PicoStreamingServiceDiscoveryBroadcast000"`
//! - Payload: raw serialized `ps_service::BroadcastMessage { password, id, port }`

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use prost::Message;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::DiscoveredPeer;
use crate::proto::ps_service::BroadcastMessage;
use crate::runtime::NetworkPriority;
use crate::session::ServerConfig;
use crate::transport::lan::{LanIpv4Interface, cached_lan_ipv4_interfaces, select_lan_interfaces};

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

#[cfg(target_os = "linux")]
fn send_via_pktinfo_raw(
    fd: std::os::unix::io::RawFd,
    payload: &[u8],
    dst: SocketAddrV4,
    ifindex: u32,
    src_ip: Ipv4Addr,
) -> std::io::Result<usize> {
    #[repr(C)]
    union CmsgBuf {
        _align: libc::cmsghdr,
        bytes: [u8; 64],
    }

    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::in_pktinfo>() as u32) } as usize;
    if space > 64 {
        return Err(std::io::Error::other("in_pktinfo cmsg exceeds buffer"));
    }

    let sin = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: dst.port().to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from_ne_bytes(dst.ip().octets()),
        },
        sin_zero: [0; 8],
    };
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let mut cmsg_buf = CmsgBuf { bytes: [0; 64] };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_name = (&sin as *const libc::sockaddr_in) as *mut libc::c_void;
    msg.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = unsafe { cmsg_buf.bytes.as_mut_ptr() } as *mut libc::c_void;
    msg.msg_controllen = space;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(std::io::Error::other("CMSG_FIRSTHDR returned null"));
        }
        (*cmsg).cmsg_level = libc::IPPROTO_IP;
        (*cmsg).cmsg_type = libc::IP_PKTINFO;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::in_pktinfo>() as u32) as _;
        let pktinfo = libc::in_pktinfo {
            ipi_ifindex: ifindex as libc::c_int,
            ipi_spec_dst: libc::in_addr {
                s_addr: u32::from_ne_bytes(src_ip.octets()),
            },
            ipi_addr: libc::in_addr { s_addr: 0 },
        };
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg) as *mut libc::in_pktinfo, pktinfo);
        msg.msg_controllen = (*cmsg).cmsg_len;

        let rc = libc::sendmsg(fd, &msg, 0);
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(rc as usize)
        }
    }
}

async fn send_broadcast_on_target(
    sock: &UdpSocket,
    payload: &[u8],
    target: &LanIpv4Interface,
    bcast_port: u16,
) -> std::io::Result<usize> {
    let dst = SocketAddrV4::new(Ipv4Addr::BROADCAST, bcast_port);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        loop {
            sock.writable().await?;
            match sock.try_io(tokio::io::Interest::WRITABLE, || {
                send_via_pktinfo_raw(sock.as_raw_fd(), payload, dst, target.ifindex, target.local_ip)
            }) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                res => return res,
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = target;
        sock.send_to(payload, SocketAddr::V4(dst)).await
    }
}

async fn announce_all_ports(
    sockets: &[(u16, Arc<UdpSocket>)],
    payload: &[u8],
    priority: NetworkPriority,
) {
    if priority == NetworkPriority::WiredOnly {
        return;
    }
    let ifaces = cached_lan_ipv4_interfaces();
    let targets = select_lan_interfaces(&ifaces, priority);
    for &(bcast_port, ref sock) in sockets {
        for target in &targets {
            if let Err(e) = send_broadcast_on_target(sock, payload, target, bcast_port).await {
                debug!(
                    port = bcast_port,
                    iface = %target.name,
                    ifindex = target.ifindex,
                    src = %target.local_ip,
                    dst = %Ipv4Addr::BROADCAST,
                    "{}",
                    crate::tr_fmt!("UDP broadcast send error: {e}", "UDP 广播发送失败：{e}")
                );
            }
        }
    }
}

/// Spawn stoppable UDP broadcast announce + listen loops on all three PICO discovery ports.
/// Coalesces the three announcement timers into one 500 ms sender loop while keeping event-driven
/// receive loops per bound port.
pub fn spawn_udp_broadcast_discovery(
    local_service_id: String,
    tcp_service_port: u16,
    live_cfg: Arc<RwLock<ServerConfig>>,
    discovered_tx: mpsc::Sender<DiscoveredPeer>,
    mut stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut bound = Vec::with_capacity(BROADCAST_PORTS.len());
        for &bcast_port in BROADCAST_PORTS {
            match bind_reusable_udp(bcast_port) {
                Ok(sock) => {
                    info!(
                        udp_port = bcast_port,
                        tcp_port = tcp_service_port,
                        service_id = %local_service_id,
                        "{}",
                        crate::i18n::tr("UDP broadcast discovery active", "UDP 广播发现已启动")
                    );
                    bound.push((bcast_port, Arc::new(sock)));
                }
                Err(e) => {
                    warn!(port = bcast_port, err = %e, "{}", crate::i18n::tr("failed to bind UDP discovery port", "绑定 UDP 发现端口失败"));
                }
            }
        }
        if bound.is_empty() {
            return;
        }

        // Pure event-driven receive loops (no timers; zero idle wakeups).
        const RX_DEDUP_WINDOW: Duration = Duration::from_millis(200);
        const RX_DEDUP_CAP: usize = 64;
        for &(bcast_port, ref sock) in &bound {
            let sock = Arc::clone(sock);
            let local_id = local_service_id.clone();
            let tx = discovered_tx.clone();
            let mut stop = stop_rx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut recent: HashMap<SocketAddr, HashMap<String, Instant>> = HashMap::new();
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
                                        let now = Instant::now();
                                        if recent
                                            .get(&peer_addr)
                                            .and_then(|m| m.get(msg.id.as_str()))
                                            .is_some_and(|last| now.duration_since(*last) < RX_DEDUP_WINDOW)
                                        {
                                            continue;
                                        }
                                        let total_entries: usize = recent.values().map(HashMap::len).sum();
                                        if total_entries >= RX_DEDUP_CAP {
                                            recent.retain(|_, m| {
                                                m.retain(|_, last| {
                                                    now.duration_since(*last) < RX_DEDUP_WINDOW
                                                });
                                                !m.is_empty()
                                            });
                                            let remaining: usize = recent.values().map(HashMap::len).sum();
                                            if remaining >= RX_DEDUP_CAP {
                                                recent.clear();
                                            }
                                        }
                                        recent
                                            .entry(peer_addr)
                                            .or_default()
                                            .insert(msg.id.clone(), now);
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

        let announce = BroadcastMessage {
            password: BROADCAST_PASSWORD.to_string(),
            id: local_service_id,
            port: tcp_service_port as u32,
        };
        let announce_bytes = announce.encode_to_vec();

        let mut interval = tokio::time::interval(ANNOUNCE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                _ = discovered_tx.closed() => {
                    break;
                }
                _ = interval.tick() => {
                    let priority = live_cfg.read().unwrap().network_priority;
                    announce_all_ports(&bound, &announce_bytes, priority).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::lan::collect_lan_ipv4_interfaces;

    #[test]
    fn lan_interfaces_are_unique_and_non_loopback() {
        let ifaces = collect_lan_ipv4_interfaces();
        for (i, t) in ifaces.iter().enumerate() {
            assert_ne!(t.ifindex, 0);
            assert!(!t.local_ip.is_loopback() && !t.local_ip.is_unspecified());
            assert!(!t.netmask.is_unspecified());
            assert!(!ifaces[..i].contains(t));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pktinfo_sendmsg_delivers_on_loopback() {
        use std::os::unix::io::AsRawFd;
        let lo_idx = unsafe { libc::if_nametoindex(c"lo".as_ptr()) };
        assert_ne!(lo_idx, 0);
        let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let port = rx.local_addr().unwrap().port();
        let tx = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let sent = send_via_pktinfo_raw(
            tx.as_raw_fd(),
            b"pico-pktinfo",
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
            lo_idx,
            Ipv4Addr::LOCALHOST,
        )
        .unwrap();
        assert_eq!(sent, b"pico-pktinfo".len());
        let mut buf = [0u8; 32];
        let (n, src) = rx.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"pico-pktinfo");
        assert_eq!(src.ip(), Ipv4Addr::LOCALHOST);
    }
}
