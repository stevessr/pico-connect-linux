mod reconnect;
mod session;
mod writer;

#[cfg(any(target_os = "linux", target_os = "android"))]
use std::net::SocketAddr;
#[cfg(any(target_os = "linux", target_os = "android"))]
use std::time::Duration;

use std::sync::atomic::{AtomicU16, Ordering};
use tokio::net::TcpStream;
use tokio::sync::watch;

#[cfg(target_os = "linux")]
use super::{
    NOTSENT_LOWAT_BYTES, SO_BUSY_POLL, TCP_NOTSENT_LOWAT, TCP_QUICKACK, TCP_USER_TIMEOUT,
    TCP_USER_TIMEOUT_MS,
};

pub use reconnect::{
    TcpReconnectRegistry, accept_tcp_with_reconnect, connect_tcp, connect_tcp_with_prc1,
    peek_reconnect_hello,
};
pub(crate) use reconnect::connect_tcp_on;
#[cfg(test)]
pub(crate) use reconnect::connect_tcp_with_recovery;
#[cfg(test)]
pub(super) use reconnect::dial_tcp;
pub use session::spawn_tcp_transport;
#[cfg(all(test, target_os = "linux"))]
pub(super) use writer::BusyPoll;
#[cfg(test)]
pub(super) use writer::{
    AdmissionWait, TcpTickGate, diagnostic_dynamic_index, diagnostic_dynamic_index_packet,
    run_writer_half, video_can_start,
};

#[cfg(target_os = "linux")]
pub(super) fn effective_tcp_busy_poll_us() -> libc::c_int {
    if let Some(v) = std::env::var("PICO_TCP_BUSY_POLL_US")
        .ok()
        .and_then(|v| v.parse::<libc::c_int>().ok())
    {
        return v.max(0);
    }
    libc::c_int::from(TCP_BUSY_POLL_US.load(Ordering::Relaxed))
}

static TCP_BUSY_POLL_US: AtomicU16 = AtomicU16::new(50);

/// Update runtime `SO_BUSY_POLL` target duration (`PICO_TCP_BUSY_POLL_US` env var overrides).
pub fn set_tcp_busy_poll_us(us: u16) {
    TCP_BUSY_POLL_US.store(us, Ordering::Relaxed);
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
            let busy_poll_us = effective_tcp_busy_poll_us();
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

fn bump_resync(resync_tx: &watch::Sender<u64>) {
    let next = resync_tx.borrow().wrapping_add(1);
    let _ = resync_tx.send(next);
}
