use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use super::Capture;
use super::state::{Buffer, ShmSpec};
use crate::transport::tcp::PeerSender;

// Preserve sub-millisecond budgets and true nonblocking recovery probes.
pub(super) fn poll_budget(remaining: Duration) -> libc::timespec {
    libc::timespec {
        tv_sec: remaining.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
        tv_nsec: remaining.subsec_nanos().into(),
    }
}

// Register only during a sustained damage wait. A permanent epoll subscription
// would wake the Tokio reactor for every frame on an otherwise synchronous path.
// The bool indicates an IDR request consumed here rather than by try_recv().
pub(in crate::desktop) async fn wait_idle(
    fd: std::os::fd::BorrowedFd<'_>,
    stop: &mut watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    remaining: Duration,
    transport_changed: impl Fn() -> bool,
) -> std::io::Result<bool> {
    // SAFETY: BorrowedFd keeps the same Wayland socket open for this
    // registration, which cannot escape the future or outlive the borrow.
    let socket = unsafe {
        tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)?
    };
    let deadline = tokio::time::Instant::now() + remaining;
    loop {
        let next = deadline.min(tokio::time::Instant::now() + Duration::from_millis(100));
        tokio::select! {
            biased;
            _ = stop.changed() => return Ok(false),
            Some(()) = keyframe.recv() => return Ok(true),
            ready = socket.readable() => {
                // Leave the events for the Wayland queue; never read the fd here.
                drop(ready?);
                return Ok(false);
            }
            // Keep the registration until damage, heartbeat or a control change.
            _ = tokio::time::sleep_until(next) => {
                if next == deadline || transport_changed() { return Ok(false); }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::desktop) fn wait_for_idle(
    cap: &Capture,
    idle_runtime: &mut Option<tokio::runtime::Handle>,
    idle_stop: &mut watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    remaining: Duration,
    ch: u8,
    channel: &AtomicU8,
    sender: &PeerSender,
    need_idr: &mut bool,
) {
    if let Some(rt) = idle_runtime.as_ref()
        && let Some(fd) = cap.idle_fd()
    {
        match rt.block_on(wait_idle(fd, idle_stop, keyframe, remaining, || {
            channel.load(Ordering::Acquire) != ch
                || sender
                    .desktop_feedback(ch, false)
                    .is_some_and(|f| f.needs_idr)
        })) {
            Ok(force) => *need_idr |= force,
            Err(err) => {
                tracing::debug!(
                    %err,
                    "Wayland idle notification unavailable; keeping bounded polls"
                );
                *idle_runtime = None;
            }
        }
    }
}

pub(super) fn frame_interval(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS)))
}
pub(super) fn will_wait_for_damage(previous: bool, followups: Option<u8>) -> bool {
    previous && followups.is_none_or(|left| left == 0)
}
pub(super) fn native_vblank_guard(target_fps: u32, output_refresh_mhz: Option<u32>) -> Option<Duration> {
    let mhz = output_refresh_mhz?;
    if mhz == 0 || u64::from(target_fps) * 1000 + 500 < u64::from(mhz) {
        return None;
    }
    let native_ns = 1_000_000_000_000u64 / u64::from(mhz);
    Some(Duration::from_nanos(native_ns * 3 / 4))
}
// Only advance damage requests. A late response can reflect a static screen,
// so require repeated misses after timely requests, and decay slowly.
#[derive(Default)]
pub(super) struct DamageLead {
    steps: u32,
    late: u8,
    stable: u8,
}

impl DamageLead {
    pub(super) fn guard(&self, base: Duration) -> Duration {
        // 3/4 to 5/8 of a native period, in 1/32-period steps.
        base - base * self.steps / 24
    }

    pub(super) fn observe(&mut self, base: Duration, request_age: Duration, gap: Duration) {
        let period = base * 4 / 3;
        if gap > period * 9 / 4 {
            *self = Self::default();
        } else if request_age >= period || gap < period * 3 / 4 {
            // Downstream stall or early wake: not compositor pressure.
            self.late = 0;
            self.stable = 0;
        } else if gap > period * 9 / 8 {
            self.stable = 0;
            self.late += 1;
            if self.late == 2 {
                self.steps = (self.steps + 1).min(4);
                self.late = 0;
            }
        } else {
            self.late = 0;
            self.stable += 1;
            if self.stable == 32 {
                self.steps = self.steps.saturating_sub(1);
                self.stable = 0;
            }
        }
    }
}

// Keep the scheduled phase through small wake-up delays. Rebase after a
// missed slot or idle damage wait instead of issuing catch-up requests.
pub(super) fn advance_slot(previous: Instant, interval: Duration, now: Instant) -> Instant {
    let due = previous + interval;
    let late = now.saturating_duration_since(due);
    if late >= interval { now } else { due + late.saturating_sub(interval / 2) }
}

// With QSV, take two more fresh samples after startup or a damage wakeup.
// This pushes an isolated edit through a buffered decoder without keeping
// idle displays running at full rate. Only advance when issuing a copy.
pub(super) fn wait_for_damage(previous: bool, followups: &mut Option<u8>) -> bool {
    let Some(left) = followups else { return previous };
    if !previous || *left == 0 {
        *left = 2;
        return previous;
    }
    *left -= 1;
    false
}

pub(super) fn monotonic_ns() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0
        || ts.tv_sec < 0
        || !(0..1_000_000_000).contains(&ts.tv_nsec)
    {
        return None;
    }
    u64::try_from(ts.tv_sec)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(ts.tv_nsec as u64)
}

pub(super) fn presentation_instant(
    pt_ns: u64,
    now_mono_ns: u64,
    now: Instant,
) -> Option<Instant> {
    // Reject zero/stale/foreign-clock timestamps (e.g. >250ms past or >50ms future).
    if pt_ns == 0 {
        return None;
    }
    if pt_ns <= now_mono_ns {
        let back = now_mono_ns - pt_ns;
        if back > 250_000_000 {
            return None;
        }
        now.checked_sub(Duration::from_nanos(back))
    } else {
        let ahead = pt_ns - now_mono_ns;
        if ahead > 50_000_000 {
            return None;
        }
        now.checked_add(Duration::from_nanos(ahead))
    }
}

pub(super) fn vblank_anchor(
    last_present: Option<Instant>,
    last_ready: Option<Instant>,
    guard: Duration,
) -> Option<Instant> {
    let period = guard * 4 / 3;
    match (last_present, last_ready) {
        // Past presentation time within the latest period: V_{k-1}.
        (Some(pt), Some(ready)) if pt <= ready && pt + period >= ready => Some(pt),
        // Predicted upcoming scanout time (e.g. niri 26.12 reports V_k ~3.8 ms
        // ahead of Ready): step back one period so anchor + guard targets before
        // V_k instead of overshooting past V_k into the next vblank interval.
        (Some(pt), Some(ready)) if pt > ready && pt.duration_since(ready) <= period => {
            pt.checked_sub(period).or(Some(ready))
        }
        (Some(pt), None) => Some(pt),
        (_, ready) => ready,
    }
}

pub(super) fn shm_same_mode(buffers: &[Option<Buffer>; 3], spec: ShmSpec) -> bool {
    buffers.iter().any(|b| matches!(b, Some(Buffer::Shm(s)) if s.spec == spec))
}

pub(super) fn advance_ring_slot(slot: usize, ring_len: usize) -> usize {
    (slot + 1) % ring_len.max(1)
}
