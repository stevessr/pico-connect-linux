//! One blocking, one-shot timer per capture worker. No spinning, helper thread,
//! process-wide timer changes, or descriptor creation in the frame loop.
use std::{
    fs::File,
    io::Read,
    os::fd::{AsRawFd, FromRawFd},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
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

pub(super) struct FrameTimer(Option<File>);

impl FrameTimer {
    pub(super) fn new() -> Self {
        if !precise_wait_enabled() {
            return Self(None);
        }
        // SAFETY: no pointer arguments; only a newly owned fd is wrapped.
        let fd = unsafe { libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC) };
        Self((fd >= 0).then(|| unsafe { File::from_raw_fd(fd) }))
    }

    pub(super) fn wait_until(&mut self, deadline: Instant) {
        let Some(file) = self.0.as_mut() else {
            return sleep_until(deadline);
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        // A zero timerfd interval disarms it: never block on a disarmed timer.
        if remaining.is_zero() {
            return;
        }
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: remaining.as_secs() as libc::time_t,
                tv_nsec: remaining.subsec_nanos().into(),
            },
        };
        // SAFETY: spec lives through the syscall; no old value requested.
        let rc = unsafe { libc::timerfd_settime(file.as_raw_fd(), 0, &spec, std::ptr::null_mut()) };
        // read_exact retries EINTR without rearming the relative interval.
        if rc != 0 || file.read_exact(&mut [0; 8]).is_err() {
            self.0 = None;
            sleep_until(deadline);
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
    use std::time::Duration;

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
            for (name, mut timer) in [("sleep", FrameTimer(None)), ("timerfd", FrameTimer::new())] {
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
                assert_eq!(timer.0.is_some(), name == "timerfd");
                samples.sort_unstable();
                eprintln!(
                    "{name} target_us={us} late_ns p50={} p95={} p99={} cpu={utilization:.3}%",
                    samples[249], samples[474], samples[494]
                );
            }
        }
    }
}
