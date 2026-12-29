//! One blocking, absolute `clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME)`
//! wait per capture worker. Single syscall per wake, 1 ns timer slack, zero
//! descriptor creation, zero preemption drift, and no spinning or helper thread.
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

static PRECISE_WAIT_RUNTIME: AtomicBool = AtomicBool::new(true);

pub(crate) fn set_precise_wait(enabled: bool) {
    PRECISE_WAIT_RUNTIME.store(enabled, Ordering::Relaxed);
}

fn precise_wait_enabled() -> bool {
    match std::env::var_os("PICO_DESKTOP_PRECISE_WAIT") {
        Some(v) => v != "0",
        None => PRECISE_WAIT_RUNTIME.load(Ordering::Relaxed),
    }
}

struct TimerAnchor {
    base_instant: Instant,
    base_ts: libc::timespec,
}

fn add_timespec(base: libc::timespec, delta: Duration) -> Option<libc::timespec> {
    let mut nsec = (base.tv_nsec as i64) + i64::from(delta.subsec_nanos());
    let mut sec = base.tv_sec.checked_add(delta.as_secs().try_into().ok()?)?;
    if nsec >= 1_000_000_000 {
        nsec -= 1_000_000_000;
        sec = sec.checked_add(1)?;
    }
    Some(libc::timespec {
        tv_sec: sec,
        tv_nsec: nsec as _,
    })
}

pub(crate) struct FrameTimer(Option<TimerAnchor>);

impl FrameTimer {
    pub(crate) fn new() -> Self {
        if !precise_wait_enabled() {
            return Self(None);
        }
        // SAFETY: unprivileged per-thread timer slack change to 1 ns.
        unsafe {
            let _ = libc::prctl(libc::PR_SET_TIMERSLACK, 1 as libc::c_ulong, 0, 0, 0);
        }
        // Capture Instant first so base_ts >= base_instant (avoids waking a few ns early).
        let base_instant = Instant::now();
        let mut base_ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: base_ts is writable and lives through the syscall.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut base_ts) };
        if rc != 0 || base_ts.tv_nsec < 0 || base_ts.tv_nsec >= 1_000_000_000 {
            return Self(None);
        }
        Self(Some(TimerAnchor {
            base_instant,
            base_ts,
        }))
    }

    pub(crate) fn wait_until(&mut self, deadline: Instant) {
        let Some(anchor) = self.0.as_ref() else {
            return sleep_until(deadline);
        };
        if deadline <= Instant::now() {
            return;
        }
        let Some(abs_ts) = deadline
            .checked_duration_since(anchor.base_instant)
            .and_then(|delta| add_timespec(anchor.base_ts, delta))
        else {
            return sleep_until(deadline);
        };
        loop {
            // SAFETY: abs_ts lives through the syscall; TIMER_ABSTIME makes EINTR retries drift-free.
            let rc = unsafe {
                libc::clock_nanosleep(
                    libc::CLOCK_MONOTONIC,
                    libc::TIMER_ABSTIME,
                    &abs_ts,
                    std::ptr::null_mut(),
                )
            };
            if rc == 0 {
                return;
            }
            if rc != libc::EINTR {
                self.0 = None;
                sleep_until(deadline);
                return;
            }
        }
    }
}

fn sleep_until(deadline: Instant) {
    if let Some(delay) = deadline.checked_duration_since(Instant::now()) {
        std::thread::sleep(delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_deadlines_and_repeated_arms() {
        for mut timer in [FrameTimer(None), FrameTimer::new()] {
            timer.wait_until(Instant::now());
            for us in [250, 50, 1000] {
                let deadline = Instant::now() + Duration::from_micros(us);
                timer.wait_until(deadline);
                assert!(Instant::now() >= deadline);
            }
        }
    }

    #[test]
    fn add_timespec_carries_nanos_and_detects_overflow() {
        let ts = libc::timespec {
            tv_sec: 10,
            tv_nsec: 750_000_000,
        };
        let out = add_timespec(ts, Duration::new(2, 500_000_000)).unwrap();
        assert_eq!((out.tv_sec, out.tv_nsec), (13, 250_000_000));
        let near_max = libc::timespec {
            tv_sec: libc::time_t::MAX,
            tv_nsec: 900_000_000,
        };
        assert!(add_timespec(near_max, Duration::from_millis(200)).is_none());
        assert!(add_timespec(near_max, Duration::from_secs(1)).is_none());
    }

    #[test]
    fn runtime_toggle_disables_and_reenables_timerfd() {
        if std::env::var_os("PICO_DESKTOP_PRECISE_WAIT").is_none() {
            set_precise_wait(false);
            assert!(FrameTimer::new().0.is_none());
            set_precise_wait(true);
            assert!(FrameTimer::new().0.is_some());
        }
    }

    fn cpu_ns() -> u128 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: ts is writable and lives through the call.
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) },
            0
        );
        ts.tv_sec as u128 * 1_000_000_000 + ts.tv_nsec as u128
    }

    #[test]
    #[ignore = "local wake latency and thread CPU comparison"]
    fn compare_frame_waits() {
        for us in [250, 1000, 6061] {
            for (name, mut timer) in [
                ("sleep", FrameTimer(None)),
                ("clock_nanosleep", FrameTimer::new()),
            ] {
                let mut samples = [0u128; 500];
                let start = Instant::now();
                let cpu = cpu_ns();
                for sample in &mut samples {
                    let due = Instant::now() + Duration::from_micros(us);
                    timer.wait_until(due);
                    *sample = due.elapsed().as_nanos();
                }
                let utilization =
                    (cpu_ns() - cpu) as f64 * 100.0 / start.elapsed().as_nanos() as f64;
                assert_eq!(timer.0.is_some(), name == "clock_nanosleep");
                samples.sort_unstable();
                eprintln!(
                    "{name} target_us={us} late_ns p50={} p95={} p99={} cpu={utilization:.3}%",
                    samples[249], samples[474], samples[494]
                );
            }
        }
    }
}
