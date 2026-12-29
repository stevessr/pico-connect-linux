//! Async Tokio TCP multiplexed transport for PICO Connect with:
//! 1. Low-latency socket tuning (`TCP_NODELAY`, 4 MiB buffers, TCP keepalive, Linux DSCP AF41 QoS / `SO_PRIORITY`)
//! 2. Priority queuing (control/RPC/audio strictly prioritized over bounded lossy video frames)
//! 3. Linux `TCP_INFO` congestion detection + stale queued video purge (`DropQueuedMediaData`) & IDR keyframe resync
//! 4. Official 17-byte `PRC1` transparent TCP reconnect (server-side peek & rebind + client-side 5s recovery window)
//!
//! Desktop and VR rate control use local TCP and per-channel writer feedback, not a UDP probe.

use std::time::{Duration, Instant};

mod queue;
mod sender;
mod transport;

pub use queue::QueuedVideoQueue;
pub(crate) use sender::DesktopEncoderObservation;
pub use sender::{PeerSender, UsbLinkSpeed};
pub(crate) use sender::UsbVideoFeedback;
pub use transport::{
    TcpReconnectRegistry, accept_tcp_with_reconnect, configure_tcp_stream, connect_tcp,
    connect_tcp_with_prc1, peek_reconnect_hello, set_tcp_busy_poll_us, spawn_tcp_transport,
};
pub(crate) use transport::connect_tcp_on;
#[cfg(test)]
pub(crate) use transport::connect_tcp_with_recovery;

#[cfg(test)]
mod tests;


#[cfg(target_os = "linux")]
pub(super) const TCP_NOTSENT_LOWAT: libc::c_int = 25;
pub(crate) const NOTSENT_LOWAT_BYTES: u32 = 128 * 1024;
// Do not start another complete video AU behind a large kernel backlog
// while real-time PCM is active. Never interleave bytes inside a PICO packet.
pub(super) const AUDIO_VIDEO_UNSENT_LIMIT: u32 = 32 * 1024;
#[cfg(target_os = "linux")]
pub(super) const TCP_USER_TIMEOUT: libc::c_int = 18;
#[cfg(target_os = "linux")]
pub(super) const TCP_USER_TIMEOUT_MS: u32 = 8_000;
#[cfg(target_os = "linux")]
pub(super) const TCP_QUICKACK: libc::c_int = 12;
#[cfg(target_os = "linux")]
pub(super) const SO_BUSY_POLL: libc::c_int = 46;
pub(super) const MAX_PER_CHANNEL_VIDEO_PACKETS: usize = 4;
pub(super) const MAX_PER_CHANNEL_VIDEO_BYTES: usize = 2 * 1024 * 1024;
/// A keyframe is far larger than the per-channel byte budget of a P-frame (measured ~200 KB vs
/// <1 KB on a 1200x1920 desktop), so it needs its own headroom. Without it the queue overflows
/// on every IDR, is purged, and the channel then drops frames until the *next* IDR — a
/// stutter that repeats exactly at the keyframe interval.
pub(super) const MAX_KEYFRAME_BYTES: usize = 4 * 1024 * 1024;
pub(super) const STALE_VIDEO_AGE: Duration = Duration::from_millis(100);
/// While speaker PCM is active, split stereo pairs larger than this (or whenever
/// kernel send buffer already holds unsent bytes) so audio/RPC can preempt between
/// the left and right wire packets instead of waiting behind both eyes.
pub(super) const STEREO_AUDIO_PREEMPT_BYTES: usize = 64 * 1024;
/// On measured low-RTT wired links (`<= 2 ms`), relax the split threshold so normal
/// stereo pairs stay in a single vectored `writev`.
pub(super) const STEREO_AUDIO_PREEMPT_LOW_RTT_BYTES: usize = 256 * 1024;
pub(super) const STEREO_LOW_RTT_US: u32 = 2_000;

#[inline]
pub(super) fn should_split_stereo_for_audio(
    audio_active: bool,
    left_bytes: usize,
    right_bytes: usize,
    unsent_bytes: u32,
    rtt_us: u32,
) -> bool {
    let limit = if rtt_us > 0 && rtt_us <= STEREO_LOW_RTT_US {
        STEREO_AUDIO_PREEMPT_LOW_RTT_BYTES
    } else {
        STEREO_AUDIO_PREEMPT_BYTES
    };
    audio_active && (left_bytes.saturating_add(right_bytes) > limit || unsent_bytes > 0)
}

// Keep compatibility mode available for congested wireless links. Cache env
// override once so the frame hot path does not read the environment per packet.
static DESKTOP_LOW_BUFFER_RUNTIME: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

pub fn set_desktop_low_buffer(enabled: bool) {
    DESKTOP_LOW_BUFFER_RUNTIME.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn desktop_low_buffer() -> bool {
    static ENV_OVERRIDE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    ENV_OVERRIDE
        .get_or_init(|| std::env::var_os("PICO_DESKTOP_LOW_BUFFER").map(|v| v != "0"))
        .unwrap_or_else(|| DESKTOP_LOW_BUFFER_RUNTIME.load(std::sync::atomic::Ordering::Relaxed))
}

pub(super) fn desktop_frame_age(fps: u32) -> Duration {
    // Allow three refresh intervals for multiplexed desktop writes, not just
    // one queued P-frame competing with other screens, audio and control.
    Duration::from_micros((3_000_000 / u64::from(fps.clamp(15, crate::refresh_rate::MAX_DESKTOP_FPS))).clamp(25_000, 75_000))
}
pub(crate) const TCP_INFO_POLL_INTERVAL: Duration = Duration::from_millis(250);
pub(super) const TCP_PURGE_COOLDOWN: Duration = Duration::from_millis(1000);
pub(super) const RECOVERY_WINDOW: Duration = Duration::from_secs(5);
pub(super) const RECONNECT_HELLO_PEEK_TIMEOUT: Duration = Duration::from_millis(150);
pub(super) const RECONNECT_HELLO_READ_TIMEOUT: Duration = Duration::from_millis(500);
pub(super) const CLIENT_RECONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(1500);
pub(super) const CLIENT_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LinkSample {
    pub generation: u64,
    pub sampled_at: Option<Instant>,
    pub rtt_us: u32,
    pub min_rtt_us: u32,
    pub retrans: u32,
    pub unsent_bytes: u32,
    pub rwnd_limited_us: u64,
    pub active_channels: u32,
}

impl LinkSample {
    pub(crate) fn is_fresh(&self, now: Instant) -> bool {
        self.sampled_at.is_some_and(|at| now.saturating_duration_since(at) <= TCP_INFO_POLL_INTERVAL * 2)
    }
}

/// Completed socket writes, not queue admissions or estimates of network capacity.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct WriteWindow {
    pub(super) frames: u32,
    pub(super) delayed: u32,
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

/// Linux kernel `TCP_INFO` telemetry snapshot used for congestion detection on Wi-Fi and wired links.
#[derive(Debug, Clone, Copy, Default)]
pub struct TcpInfoSnapshot {
    pub rtt_us: u32,
    pub min_rtt_us: u32,
    pub unacked: u32,
    pub snd_cwnd: u32,
    pub total_retrans: u32,
    pub rwnd_limited_us: u64,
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
        let filled = len as usize;
        let has_min_rtt = filled
            >= std::mem::offset_of!(libc::tcp_info, tcpi_min_rtt)
                + std::mem::size_of::<u32>();
        let has_rwnd_limited = filled
            >= std::mem::offset_of!(libc::tcp_info, tcpi_rwnd_limited)
                + std::mem::size_of::<u64>();
        Some(TcpInfoSnapshot {
            rtt_us: info.tcpi_rtt,
            min_rtt_us: if has_min_rtt { info.tcpi_min_rtt } else { 0 },
            unacked: info.tcpi_unacked,
            snd_cwnd: info.tcpi_snd_cwnd,
            total_retrans: info.tcpi_total_retrans,
            rwnd_limited_us: if has_rwnd_limited {
                info.tcpi_rwnd_limited
            } else {
                0
            },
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
pub(super) fn tcp_unsent_bytes(fd: i32) -> u32 {
    let mut bytes: libc::c_int = 0;
    if unsafe { libc::ioctl(fd, 0x894B as libc::c_ulong, &mut bytes) } == 0 {
        bytes.max(0) as u32
    } else { 0 }
}
#[cfg(not(target_os = "linux"))]
pub(super) fn tcp_unsent_bytes(_fd: i32) -> u32 { 0 }

/// Evaluate whether a `TCP_INFO` sample indicates severe Wi-Fi congestion warranting a stale-frame purge.
pub(super) fn is_tcp_congested(prev: Option<TcpInfoSnapshot>, cur: TcpInfoSnapshot) -> bool {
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
