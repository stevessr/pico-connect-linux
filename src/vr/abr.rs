//! Proactive Wi-Fi TCP Adaptive Bitrate (ABR) controller for VR streaming.
//!
//! Uses Linux `TCP_INFO` RTT/retransmissions, `SIOCOUTQNSD` kernel unsent bytes, and
//! per-eye `QueuedVideoQueue` pressure to step down per-eye NVENC bitrate *before*
//! multi-frame congestion stalls build up, and smoothly recovers once clean.

use std::time::{Duration, Instant};

use crate::transport::tcp::VrNetworkFeedback;

const DEFAULT_NOTSENT_LOWAT_BYTES: u32 = 131_072;
const MIN_NOTSENT_LOWAT_BYTES: u32 = 32 * 1024;
const MIN_VR_PER_EYE_KBPS: u32 = 15_000;

pub(crate) fn vr_abr_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PICO_VR_ABR").is_none_or(|v| v != "0"))
}

pub(crate) struct VrAbr {
    ceiling_kbps: u32,
    floor_kbps: u32,
    current_kbps: u32,
    prev: Option<VrNetworkFeedback>,
    base_rtt_us: u32,
    healthy_streak: u8,
    last_step_down: Option<Instant>,
}

impl VrAbr {
    pub(crate) fn new(target_per_eye_kbps: u32) -> Self {
        let ceiling_kbps = target_per_eye_kbps.max(2_000);
        let floor_kbps = MIN_VR_PER_EYE_KBPS.min(ceiling_kbps);
        Self {
            ceiling_kbps,
            floor_kbps,
            current_kbps: ceiling_kbps,
            prev: None,
            base_rtt_us: 0,
            healthy_streak: 0,
            last_step_down: None,
        }
    }

    pub(crate) fn current_kbps(&self) -> u32 {
        self.current_kbps
    }

    /// Target ~1 stereo frame of kernel unsent buffer, clamped to `[32 KiB, 128 KiB]`.
    pub(crate) fn recommended_lowat_bytes(per_eye_kbps: u32, fps: u32) -> u32 {
        let bytes_per_frame =
            (u64::from(per_eye_kbps) * 2 * 1_000 / 8) / u64::from(fps.clamp(30, 144));
        bytes_per_frame.clamp(
            u64::from(MIN_NOTSENT_LOWAT_BYTES),
            u64::from(DEFAULT_NOTSENT_LOWAT_BYTES),
        ) as u32
    }

    pub(crate) fn on_congestion_purge(&mut self) -> Option<u32> {
        let prev = self.current_kbps;
        let next = ((prev * 4) / 5).max(self.floor_kbps);
        self.healthy_streak = 0;
        self.last_step_down = Some(Instant::now());
        self.current_kbps = next;
        (next < prev).then_some(next)
    }

    /// Evaluate a ~200 ms telemetry sample and return the new per-eye bitrate if changed.
    pub(crate) fn update(&mut self, f: VrNetworkFeedback, fps: u32) -> Option<u32> {
        self.update_at(f, fps, Instant::now())
    }

    fn update_at(&mut self, f: VrNetworkFeedback, fps: u32, now: Instant) -> Option<u32> {
        let prev = self.prev.replace(f);
        if f.rtt_us > 0 {
            self.base_rtt_us = if self.base_rtt_us == 0 {
                f.rtt_us
            } else {
                self.base_rtt_us.min(f.rtt_us)
            };
        }

        let drops = prev.is_some_and(|p| f.dropped > p.dropped);
        let retrans = prev.map_or(0, |p| f.retrans.saturating_sub(p.retrans));
        let inflated = f.rtt_us > self.base_rtt_us.saturating_add(8_000).max(16_000);
        let queue_pressured = f.max_queue_age_us >= 15_000 || f.pending_frames >= 3;
        let backlog_thresh =
            (Self::recommended_lowat_bytes(self.current_kbps, fps).saturating_mul(3) / 2)
                .max(96 * 1024);
        let backlog = f.unsent_bytes >= backlog_thresh;
        let persistent_backlog = prev.is_some_and(|p| p.unsent_bytes >= backlog_thresh);

        let severe = (drops && (inflated || queue_pressured))
            || retrans >= 4
            || (backlog && persistent_backlog && inflated)
            || f.rtt_us >= 50_000;
        let mild = drops
            || (queue_pressured && inflated)
            || (backlog && persistent_backlog)
            || (inflated && retrans > 0)
            || f.rtt_us >= 30_000;

        let old = self.current_kbps;
        if severe {
            self.healthy_streak = 0;
            self.last_step_down = Some(now);
            self.current_kbps = (old * 80 / 100).max(self.floor_kbps);
        } else if mild {
            self.healthy_streak = 0;
            self.last_step_down = Some(now);
            self.current_kbps = (old * 92 / 100).max(self.floor_kbps);
        } else if f.rtt_us > 0 && !inflated && retrans == 0 && !backlog && !queue_pressured && !drops
        {
            self.healthy_streak = self.healthy_streak.saturating_add(1);
            let cooldown_ok = self
                .last_step_down
                .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(3));
            if self.healthy_streak >= 12 && cooldown_ok {
                self.healthy_streak = 0;
                let step = (old / 12).clamp(2_000, 8_000);
                self.current_kbps = old.saturating_add(step).min(self.ceiling_kbps);
            }
        } else {
            self.healthy_streak = 0;
        }

        (old != self.current_kbps).then_some(self.current_kbps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommended_lowat_is_bounded_around_one_stereo_frame() {
        // 100 Mbps/eye (200 Mbps total) @ 90 Hz -> ~277 KiB/frame -> clamped to 128 KiB
        assert_eq!(VrAbr::recommended_lowat_bytes(100_000, 90), 131_072);
        // 25 Mbps/eye (50 Mbps total) @ 90 Hz -> ~69.4 KiB
        let mid = VrAbr::recommended_lowat_bytes(25_000, 90);
        assert!((64 * 1024..=75 * 1024).contains(&mid));
        // 10 Mbps/eye @ 120 Hz -> ~20.8 KiB -> clamped to 32 KiB
        assert_eq!(VrAbr::recommended_lowat_bytes(10_000, 120), 32 * 1024);
    }

    #[test]
    fn healthy_link_stays_at_ceiling_and_ignores_single_unsent_spike() {
        let mut abr = VrAbr::new(100_000);
        let t0 = Instant::now();
        let healthy = VrNetworkFeedback {
            rtt_us: 3_500,
            ..Default::default()
        };
        assert_eq!(abr.update_at(healthy, 90, t0), None);
        // Single-frame IDR kernel burst should not immediately cut bitrate.
        let idr_burst = VrNetworkFeedback {
            unsent_bytes: 220 * 1024,
            ..healthy
        };
        assert_eq!(abr.update_at(idr_burst, 90, t0 + Duration::from_millis(200)), None);
        // If drained by next sample, stays at ceiling.
        assert_eq!(abr.update_at(healthy, 90, t0 + Duration::from_millis(400)), None);
        assert_eq!(abr.current_kbps(), 100_000);
    }

    #[test]
    fn persistent_backlog_and_retrans_step_down_then_recover_to_ceiling() {
        let mut abr = VrAbr::new(100_000);
        let mut now = Instant::now();
        let healthy = VrNetworkFeedback {
            rtt_us: 4_000,
            ..Default::default()
        };
        assert_eq!(abr.update_at(healthy, 90, now), None);

        // Severe step-down on retrans spike + RTT inflation
        now += Duration::from_millis(200);
        let congested = VrNetworkFeedback {
            rtt_us: 28_000,
            retrans: 5,
            ..Default::default()
        };
        assert_eq!(abr.update_at(congested, 90, now), Some(80_000));

        // Persistent unsent backlog -> mild step-down
        now += Duration::from_millis(200);
        let backlogged = VrNetworkFeedback {
            rtt_us: 10_000,
            retrans: 5,
            unsent_bytes: 200 * 1024,
            ..Default::default()
        };
        assert_eq!(abr.update_at(backlogged, 90, now), None);
        now += Duration::from_millis(200);
        assert_eq!(abr.update_at(backlogged, 90, now), Some(73_600));

        // Clean recovery after cooldown + 12 healthy ticks
        now += Duration::from_secs(4);
        let recovered = VrNetworkFeedback {
            rtt_us: 4_000,
            retrans: 5,
            ..Default::default()
        };
        for _ in 0..11 {
            now += Duration::from_millis(200);
            assert_eq!(abr.update_at(recovered, 90, now), None);
        }
        now += Duration::from_millis(200);
        let stepped_up = abr.update_at(recovered, 90, now).expect("should step up");
        assert!(stepped_up > 73_600 && stepped_up <= 100_000);

        for _ in 0..120 {
            now += Duration::from_millis(200);
            abr.update_at(recovered, 90, now);
        }
        assert_eq!(abr.current_kbps(), 100_000);
    }

    #[test]
    fn floor_clamps_below_min_for_low_target_and_at_15mbps_otherwise() {
        let mut low = VrAbr::new(10_000);
        assert_eq!(low.on_congestion_purge(), None);
        assert_eq!(low.current_kbps(), 10_000);

        let mut normal = VrAbr::new(50_000);
        for _ in 0..20 {
            normal.on_congestion_purge();
        }
        assert_eq!(normal.current_kbps(), 15_000);
    }
}
