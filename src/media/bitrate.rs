//! Local TCP video rate control. One controller per desktop, one for both
//! VR eyes. Rates are encoder targets in kbps (per eye for VR), not goodput.
use std::time::Instant;

use crate::transport::tcp::{
    NOTSENT_LOWAT_BYTES, TCP_INFO_POLL_INTERVAL, UsbVideoFeedback, VideoNetworkFeedback,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stream {
    Desktop,
    Stereo,
}

pub(crate) struct AdaptiveBitrate {
    stream: Stream,
    ceiling: u32,
    pub(crate) current: u32,
    previous: Option<VideoNetworkFeedback>,
    base_rtt: u32,
    healthy: u8,
    pressure: u8,
}

impl AdaptiveBitrate {
    pub(crate) fn desktop(requested: u32) -> Self {
        // Session negotiation already applies the peer, USB and legacy defaults.
        // Preserve an explicit higher host target on both native NVENC inputs.
        let ceiling = requested.clamp(2_000, crate::session::MAX_DESKTOP_BITRATE_KBPS);
        Self::new(Stream::Desktop, ceiling, ceiling)
    }

    pub(crate) fn stereo(initial: u32, ceiling: u32) -> Self {
        Self::new(Stream::Stereo, initial.min(ceiling), ceiling)
    }

    fn new(stream: Stream, current: u32, ceiling: u32) -> Self {
        Self {
            stream,
            ceiling,
            current,
            previous: None,
            base_rtt: 0,
            healthy: 0,
            pressure: 0,
        }
    }

    fn reserved_target(&self, target: u32, reserve: u32) -> u32 {
        let floor = match self.stream {
            Stream::Desktop => 4_000,
            Stream::Stereo => 5_000,
        };
        target.saturating_sub(reserve).max(target.min(floor))
    }

    /// Fixed bitrate mode still honours the shared audio reservation.
    pub(crate) fn update_fixed(&mut self, nominal: u32, f: VideoNetworkFeedback) -> Option<u32> {
        let old = self.current;
        self.current = self.reserved_target(nominal.min(self.ceiling), f.audio_reserve_kbps);
        (old != self.current).then_some(self.current)
    }

    /// Forget counter baselines, but never jump back to full rate on a roam.
    pub(crate) fn reset_feedback(&mut self) {
        self.previous = None;
        self.base_rtt = 0;
        self.healthy = 0;
        self.pressure = 0;
    }

    /// Poll at most once per TCP sample interval. A blocked writer may not
    /// publish TCP_INFO: live queue pressure still works, but a cached clean
    /// sample must never advance recovery twice.
    pub(crate) fn update(
        &mut self,
        f: VideoNetworkFeedback,
        skipped: u32,
        now: Instant,
    ) -> Option<u32> {
        let original = self.current;
        let reserved_ceiling = self.reserved_target(self.ceiling, f.audio_reserve_kbps);
        // Clamp immediately, including when there is no fresh TCP_INFO sample.
        // This is a ceiling, so repeated polls do not subtract the reserve again.
        self.current = self.current.min(reserved_ceiling);
        let link = f.link;
        if self
            .previous
            .is_some_and(|p| p.link.generation != link.generation)
        {
            self.reset_feedback();
        }
        let prev = self.previous.replace(f);
        let drops = prev.is_some_and(|p| f.dropped > p.dropped);
        // Audio shares this TCP byte stream with video. Live queue age and
        // cumulative write/drop counters catch short stalls missed by TCP_INFO.
        let audio_loss = prev.is_some_and(|p| f.audio_dropped > p.audio_dropped);
        let audio_late = prev.map_or(0, |p| f.audio_late_writes.saturating_sub(p.audio_late_writes));
        let video_active = f.written > 0 || f.pending_frames > 0;
        let audio_severe = video_active && (audio_loss || f.audio_queue_age_us >= 25_000 || audio_late >= 3);
        let audio_busy = video_active && (audio_severe || f.audio_queue_age_us >= 15_000 || audio_late > 0);
        let fresh = link.is_fresh(now);
        let new_sample = fresh && prev.is_none_or(|p| p.link.sampled_at != link.sampled_at);
        if !fresh
            || prev.is_some_and(|p| {
                p.link
                    .sampled_at
                    .is_none_or(|t| now.saturating_duration_since(t) > TCP_INFO_POLL_INTERVAL * 3)
            })
        {
            self.healthy = 0;
        }
        let stalled = f.queue_age_us >= 18_000 || skipped >= 4;
        if !new_sample && !drops && !stalled && !audio_busy {
            return (original != self.current).then_some(self.current);
        }

        let rtt = if new_sample { link.rtt_us } else { 0 };
        let baseline_rtt = if new_sample {
            if link.min_rtt_us > 0 { link.min_rtt_us } else { rtt }
        } else {
            0
        };
        if baseline_rtt != 0 {
            self.base_rtt = if self.base_rtt == 0 {
                baseline_rtt
            } else {
                self.base_rtt.min(baseline_rtt)
            };
        }
        let retrans = prev
            .filter(|p| new_sample && p.link.sampled_at.is_some())
            .map_or(0, |p| link.retrans.saturating_sub(p.link.retrans));
        let rwnd_limited_delta = prev
            .filter(|p| new_sample && p.link.sampled_at.is_some())
            .map_or(0, |p| link.rwnd_limited_us.saturating_sub(p.link.rwnd_limited_us));
        // On wired Ethernet (base_rtt <= 3 ms), an 18 ms floor masks 10x-15x bufferbloat.
        let inflated = if self.base_rtt > 0 && self.base_rtt <= 3_000 {
            rtt > self.base_rtt.saturating_add(6_000)
        } else {
            rtt > self.base_rtt.saturating_add(10_000).max(18_000)
        };
        // A large single IDR can fill TCP_NOTSENT_LOWAT even on a good link.
        // This backlog is connection-wide; never divide it by one screen's rate.
        let backlog = new_sample && link.unsent_bytes >= NOTSENT_LOWAT_BYTES;
        let persistent =
            backlog && prev.is_some_and(|p| p.link.unsent_bytes >= NOTSENT_LOWAT_BYTES);
        let busy = stalled || (new_sample && f.delayed >= 3);
        let active = f.written > 0 || f.pending_frames > 0;
        let rwnd_severe = active && rwnd_limited_delta >= 25_000;
        let rwnd_mild = active && rwnd_limited_delta >= 5_000;
        let severe = audio_severe || (drops && (self.stream == Stream::Stereo || inflated || busy))
            || f.queue_age_us >= 35_000
            || (persistent && (inflated || busy))
            || rwnd_severe
            || (active && (retrans >= 4 || rtt >= 70_000));
        let extreme = (video_active && f.audio_queue_age_us >= 50_000)
            || f.queue_age_us >= 100_000
            || (active && (retrans >= 12 || rtt >= 120_000));
        let mild = audio_busy
            || drops
            || busy
            || rwnd_mild
            || (active && (persistent || rtt >= 45_000 || (inflated && retrans > 0)));
        let old = self.current;
        if extreme || severe || mild {
            self.healthy = 0;
            self.pressure = self.pressure.saturating_add(1);
            let (percent, floor) = match self.stream {
                Stream::Stereo => (if extreme { 60 } else if severe { 75 } else { 90 }, 5_000),
                Stream::Desktop => {
                    // Keep a short quality cushion for mild/transient pressure,
                    // but bypass it immediately on extreme stalls or audio loss.
                    let floor = if audio_severe {
                        4_000
                    } else if extreme {
                        if link.active_channels > 1 { 4_000 } else { 8_000 }
                    } else if self.pressure < 8 {
                        (self.ceiling / 2).max(12_000)
                    } else if link.active_channels > 1 {
                        4_000
                    } else {
                        8_000
                    };
                    (if extreme { 60 } else if severe { 80 } else { 95 }, floor)
                }
            };
            self.current = (old * percent / 100).max(floor.min(old));
        } else {
            self.pressure = 0;
            let clean = rtt > 0
                && rtt < 35_000
                && !inflated
                && retrans == 0
                && rwnd_limited_delta == 0
                && !backlog
                && f.audio_queue_age_us < 10_000
                && f.written > 0
                && f.delayed == 0
                && f.queue_age_us < 8_000
                && f.pending_frames <= 1
                && !f.needs_idr
                && skipped == 0;
            self.healthy = if clean {
                self.healthy.saturating_add(1)
            } else {
                0
            };
            let (samples, step) = match self.stream {
                Stream::Stereo => (8, (old / 10).clamp(2_000, 10_000)),
                // Recover low rates without spending dozens of intervals at
                // the floor. Limit probes to 25% and share 6 Mbps per link.
                Stream::Desktop => (
                    4,
                    (old / 10)
                        .max(2_000)
                        .min(old / 4)
                        .min(6_000 / link.active_channels.max(1)),
                ),
            };
            if self.healthy >= samples {
                self.healthy = 0;
                self.current = old.saturating_add(step).min(reserved_ceiling);
            }
        }
        (original != self.current).then_some(self.current)
    }
}

pub(crate) struct UsbBitrateGuard {
    ceiling: u32,
    pub(crate) current: u32,
    previous: Option<UsbVideoFeedback>,
    healthy: u8,
}

impl UsbBitrateGuard {
    pub(crate) fn stereo(initial: u32, ceiling: u32) -> Self {
        Self {
            ceiling,
            current: initial.min(ceiling),
            previous: None,
            healthy: 0,
        }
    }

    pub(crate) fn reset_feedback(&mut self) {
        self.previous = None;
        self.healthy = 0;
    }

    pub(crate) fn update(&mut self, f: UsbVideoFeedback) -> Option<u32> {
        let old = self.current;
        let floor = 5_000u32.min(self.ceiling);
        let prev = self.previous.replace(f);
        let video_written = prev.map_or(0, |p| f.written.saturating_sub(p.written));
        let video_dropped = prev.map_or(0, |p| f.dropped.saturating_sub(p.dropped));
        let slow_writes = prev.map_or(0, |p| f.slow_writes.saturating_sub(p.slow_writes));
        let audio_dropped = prev.map_or(0, |p| f.audio_dropped.saturating_sub(p.audio_dropped));
        let audio_late = prev.map_or(0, |p| f.audio_late_writes.saturating_sub(p.audio_late_writes));

        let video_active = video_written > 0 || video_dropped > 0 || slow_writes > 0;
        let audio_severe =
            video_active && (audio_dropped > 0 || f.audio_queue_age_us >= 25_000 || audio_late >= 2);
        let audio_busy =
            video_active && (audio_severe || f.audio_queue_age_us >= 15_000 || audio_late > 0);
        let severe = audio_severe || video_dropped >= 4 || slow_writes >= 2;
        let mild = audio_busy || video_dropped > 0 || slow_writes > 0;

        if severe {
            self.healthy = 0;
            self.current = (old * 75 / 100).max(floor.min(old));
        } else if mild {
            self.healthy = 0;
            self.current = (old * 90 / 100).max(floor.min(old));
        } else if video_written > 0 && f.audio_queue_age_us < 10_000 {
            self.healthy = self.healthy.saturating_add(1);
            if self.healthy >= 16 {
                self.healthy = 0;
                let step = (old / 10).clamp(2_000, 5_000);
                self.current = old.saturating_add(step).min(self.ceiling);
            }
        } else {
            self.healthy = 0;
        }
        (old != self.current).then_some(self.current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::tcp::LinkSample;

    fn healthy() -> VideoNetworkFeedback {
        VideoNetworkFeedback {
            link: LinkSample {
                rtt_us: 3_000,
                active_channels: 1,
                ..Default::default()
            },
            written: 15,
            ..Default::default()
        }
    }

    fn tick(a: &mut AdaptiveBitrate, mut f: VideoNetworkFeedback, skipped: u32) -> Option<u32> {
        let now = a
            .previous
            .and_then(|p| p.link.sampled_at)
            .unwrap_or_else(Instant::now)
            + TCP_INFO_POLL_INTERVAL;
        f.link.sampled_at = Some(now);
        a.update(f, skipped, now)
    }

    #[test]
    fn desktop_abr_preserves_explicit_host_limits_across_pressure_and_recovery() {
        use crate::session::desktop_target_kbps;
        for (host, usb, target) in [
            (30_000, false, 80_000),
            (200_000, false, 200_000),
            (1_000_000, false, 1_000_000),
            (1_000_000, true, 20_000),
        ] {
            let negotiated = desktop_target_kbps(host, i32::MAX, usb, true, false);
            let mut a = AdaptiveBitrate::desktop(negotiated);
            assert_eq!((a.current, a.ceiling), (target, target));
            tick(&mut a, healthy(), 0);
            let stalled = VideoNetworkFeedback { queue_age_us: 40_000, ..healthy() };
            assert_eq!(tick(&mut a, stalled, 5), Some(target * 80 / 100));
            for _ in 0..1_000 {
                tick(&mut a, healthy(), 0);
                assert!(a.current <= target);
            }
            assert_eq!(a.current, target);
        }
    }

    #[test]
    fn wifi_abr_quality_floor_and_fast_recovery() {
        let mut a = AdaptiveBitrate::desktop(40_000);
        assert_eq!(tick(&mut a, healthy(), 0), None);
        let mut lost = healthy();
        lost.dropped = 1;
        lost.link.rtt_us = 30_000;
        assert_eq!(tick(&mut a, lost, 5), Some(32_000));
        let recovered = VideoNetworkFeedback {
            dropped: 1,
            ..healthy()
        };
        for _ in 0..3 {
            assert_eq!(tick(&mut a, recovered, 0), None);
        }
        assert_eq!(tick(&mut a, recovered, 0), Some(35_200));
        for _ in 0..20 {
            tick(&mut a, recovered, 0);
        }
        assert_eq!(a.current, 40_000);
        for i in 2..100 {
            tick(&mut a, VideoNetworkFeedback { dropped: i, ..lost }, 5);
        }
        assert_eq!(a.current, 8_000);
    }

    #[test]
    fn audio_reserve_clamps_ceiling_once_and_releases_on_pause() {
        let mut a = AdaptiveBitrate::desktop(20_000);
        let mut f = healthy();
        f.audio_reserve_kbps = 1_000; // 3 Mbps across three screens
        assert_eq!(a.update(f, 0, Instant::now()), Some(19_000));
        for _ in 0..100 { tick(&mut a, f, 0); }
        assert_eq!(a.current, 19_000);
        f.audio_reserve_kbps = 0;
        for _ in 0..20 { tick(&mut a, f, 0); }
        assert_eq!(a.current, 20_000);
        f.audio_reserve_kbps = 3_000;
        assert_eq!(a.update_fixed(20_000, f), Some(17_000));
        assert_eq!(a.update_fixed(20_000, f), None);
        f.audio_reserve_kbps = 0;
        assert_eq!(a.update_fixed(20_000, f), Some(20_000));
        let mut stereo = AdaptiveBitrate::stereo(30_000, 40_000);
        f.audio_reserve_kbps = 1_500;
        assert_eq!(stereo.update_fixed(30_000, f), Some(28_500));
        let mut low = AdaptiveBitrate::desktop(4_000);
        assert_eq!(low.update_fixed(4_000, f), None);
    }

    #[test]
    fn audio_loss_reduces_video_rate_even_when_tcp_info_looks_healthy() {
        let mut a = AdaptiveBitrate::desktop(20_000);
        let mut f = healthy();
        assert_eq!(tick(&mut a, f, 0), None);
        f.audio_dropped = 1;
        assert_eq!(tick(&mut a, f, 0), Some(16_000));
        f.audio_queue_age_us = 30_000;
        for _ in 0..20 { tick(&mut a, f, 0); }
        assert_eq!(a.current, 4_000);
        f.audio_queue_age_us = 0;
        for _ in 0..120 { tick(&mut a, f, 0); }
        assert_eq!(a.current, 20_000);
        // The cumulative counter is not interpreted as a new loss forever.
        assert_eq!(tick(&mut a, f, 0), None);
        f.audio_late_writes = 3;
        assert_eq!(tick(&mut a, f, 0), Some(16_000));
    }

    #[test]
    fn wifi_abr_ignores_single_multiscreen_kernel_burst() {
        let mut a = AdaptiveBitrate::desktop(40_000);
        let mut f = healthy();
        f.link.unsent_bytes = 300_000;
        assert_eq!(tick(&mut a, f, 0), None);
        assert_eq!(tick(&mut a, f, 0), Some(38_000));
    }

    #[test]
    fn three_desktops_share_probe_budget_and_escape_the_quality_floor() {
        let mut a = AdaptiveBitrate::desktop(80_000);
        let mut f = healthy();
        f.link.active_channels = 3;
        f.delayed = 5; // queue drained by the time of the poll, no losses
        for _ in 0..65 {
            tick(&mut a, f, 0);
        }
        assert_eq!(a.current, 4_000);
        f.delayed = 0;
        for _ in 0..160 {
            let old = a.current;
            tick(&mut a, f, 0);
            assert!((old..=old + 2_000).contains(&a.current));
        }
        assert_eq!(a.current, 80_000);
    }

    #[test]
    fn stereo_recovers_past_startup_but_never_past_the_user_limit() {
        let mut a = AdaptiveBitrate::stereo(60_000, 100_000);
        let mut f = healthy();
        for _ in 0..7 {
            assert_eq!(tick(&mut a, f, 0), None);
        }
        assert_eq!(tick(&mut a, f, 0), Some(66_000));
        f.link.retrans = 4;
        assert_eq!(tick(&mut a, f, 0), Some(49_500));
        f.dropped = 1;
        assert_eq!(tick(&mut a, f, 0), Some(37_125));
        for _ in 0..7 {
            assert_eq!(tick(&mut a, f, 0), None);
        }
        assert_eq!(tick(&mut a, f, 0), Some(40_837));
        for _ in 0..160 {
            tick(&mut a, f, 0);
        }
        assert_eq!(a.current, 100_000);
    }

    #[test]
    fn stereo_backs_off_before_a_purge_and_while_writer_is_blocked() {
        let mut a = AdaptiveBitrate::stereo(10_000, 10_000);
        let mut f = healthy();
        f.link.rtt_us = 50_000;
        assert_eq!(tick(&mut a, f, 0), Some(9_000));
        f.queue_age_us = 20_000;
        f.link.rtt_us = 3_000;
        assert_eq!(tick(&mut a, f, 0), Some(8_100));
        f.queue_age_us = 70_000;
        let now = Instant::now();
        for _ in 0..20 {
            a.update(f, 0, now);
        }
        assert_eq!(a.current, 5_000);
    }

    #[test]
    fn extreme_weak_network_converges_rapidly_past_quality_cushion() {
        let mut desktop = AdaptiveBitrate::desktop(60_000);
        let mut f = healthy();
        f.link.rtt_us = 200_000;
        f.queue_age_us = 220_000;
        assert_eq!(tick(&mut desktop, f, 0), Some(36_000));
        assert_eq!(tick(&mut desktop, f, 0), Some(21_600));
        assert_eq!(tick(&mut desktop, f, 0), Some(12_960));
        assert_eq!(tick(&mut desktop, f, 0), Some(8_000));

        let mut stereo = AdaptiveBitrate::stereo(100_000, 100_000);
        assert_eq!(tick(&mut stereo, f, 0), Some(60_000));
    }

    #[test]
    fn duplicate_stale_idle_gated_and_noisy_samples_never_probe() {
        let mut a = AdaptiveBitrate::stereo(40_000, 80_000);
        tick(&mut a, healthy(), 0);
        let same = a.previous.unwrap();
        let now = same.link.sampled_at.unwrap();
        for _ in 0..20 {
            assert_eq!(a.update(same, 0, now), None);
        }
        for i in 1..20 {
            let stale = now + TCP_INFO_POLL_INTERVAL * i;
            let f = VideoNetworkFeedback {
                link: LinkSample {
                    sampled_at: Some(stale),
                    ..same.link
                },
                ..same
            };
            assert_eq!(a.update(f, 0, stale + TCP_INFO_POLL_INTERVAL * 3), None);
        }
        for f in [
            VideoNetworkFeedback {
                written: 0,
                ..healthy()
            },
            VideoNetworkFeedback {
                needs_idr: true,
                ..healthy()
            },
            VideoNetworkFeedback {
                delayed: 1,
                ..healthy()
            },
            VideoNetworkFeedback {
                link: LinkSample::default(),
                ..healthy()
            },
        ] {
            for _ in 0..16 {
                assert_eq!(tick(&mut a, f, 0), None);
            }
        }
        assert_eq!(a.current, 40_000);
    }

    #[test]
    fn reconnect_does_not_mix_counters_or_carry_over_clean_streaks() {
        let mut a = AdaptiveBitrate::stereo(30_000, 80_000);
        for _ in 0..7 {
            tick(&mut a, healthy(), 0);
        }
        let mut f = healthy();
        f.link.generation = 2;
        f.link.retrans = 15;
        f.dropped = 5;
        for _ in 0..7 {
            assert_eq!(tick(&mut a, f, 0), None);
        }
        assert_eq!(tick(&mut a, f, 0), Some(33_000));
        a.reset_feedback(); // remote channel rebind, same TCP socket
        assert_eq!(tick(&mut a, healthy(), 0), None);
        assert_eq!(a.current, 33_000);
    }

    #[test]
    fn usb_guard_ignores_first_baseline_and_backs_off_on_video_or_audio_pressure() {
        let mut g = UsbBitrateGuard::stereo(75_000, 75_000);
        // First sample establishes baseline without treating historical counters as fresh drops.
        let baseline = UsbVideoFeedback {
            written: 100,
            dropped: 5,
            slow_writes: 3,
            audio_dropped: 2,
            audio_late_writes: 4,
            audio_queue_age_us: 30_000,
            ..Default::default()
        };
        assert_eq!(g.update(baseline), None);
        assert_eq!(g.current, 75_000);

        // Mild single video drop backs off to 90%.
        let mut f = UsbVideoFeedback {
            written: 110,
            dropped: 6,
            audio_queue_age_us: 0,
            ..baseline
        };
        assert_eq!(g.update(f), Some(67_500));

        // Severe slow writes back off to 75%.
        f.written = 120;
        f.slow_writes = 5;
        assert_eq!(g.update(f), Some(50_625));

        // Audio drop while video is active triggers severe backoff.
        f.written = 130;
        f.audio_dropped = 3;
        assert_eq!(g.update(f), Some(37_968));

        // Audio queue age >= 25ms triggers severe backoff; 15..25ms triggers mild backoff.
        f.written = 140;
        f.audio_queue_age_us = 25_000;
        assert_eq!(g.update(f), Some(28_476));
        f.written = 150;
        f.audio_queue_age_us = 15_000;
        assert_eq!(g.update(f), Some(25_628));

        // Audio late writes >= 2 triggers severe backoff.
        f.written = 160;
        f.audio_queue_age_us = 0;
        f.audio_late_writes = 6;
        assert_eq!(g.update(f), Some(19_221));

        // Sustained pressure clamps at 5_000 floor.
        for i in 0..20 {
            f.written += 10;
            f.dropped += 4;
            g.update(f);
            let _ = i;
        }
        assert_eq!(g.current, 5_000);
    }

    #[test]
    fn usb_guard_recovers_after_clean_active_ticks_and_never_probes_when_idle() {
        let mut g = UsbBitrateGuard::stereo(20_000, 40_000);
        let mut f = UsbVideoFeedback { written: 10, ..Default::default() };
        assert_eq!(g.update(f), None);
        assert_eq!(g.current, 20_000);

        // Idle ticks must never probe upward.
        for _ in 0..20 {
            assert_eq!(g.update(f), None);
        }
        assert_eq!(g.current, 20_000);

        // 16 clean active ticks recover cautiously (+10%, clamped 2..=5 Mbps/eye).
        for _ in 0..15 {
            f.written += 10;
            assert_eq!(g.update(f), None);
        }
        f.written += 10;
        assert_eq!(g.update(f), Some(22_000));

        // Backoff drops from the current rate.
        f.written += 10;
        f.dropped = 4;
        assert_eq!(g.update(f), Some(16_500));

        // Sustained clean ticks climb toward ceiling and never exceed it.
        for _ in 0..200 {
            f.written += 10;
            g.update(f);
            assert!(g.current <= 40_000);
        }
        assert_eq!(g.current, 40_000);
    }

    #[test]
    fn wired_low_rtt_detects_bufferbloat_and_rwnd_backpressure() {
        let mut a = AdaptiveBitrate::stereo(200_000, 550_000);
        let mut f = healthy();
        f.link.min_rtt_us = 621;
        f.link.rtt_us = 1_200;
        assert_eq!(tick(&mut a, f, 0), None);

        // 11x RTT bloat above wired min_rtt (621 us -> 6.9 ms) stops upward probing
        // even without drops or retransmits.
        f.link.rtt_us = 6_922;
        for _ in 0..16 {
            assert_eq!(tick(&mut a, f, 0), None);
        }
        // Combining wired RTT inflation with a retransmit steps down instead of climbing.
        f.link.retrans = 1;
        assert_eq!(tick(&mut a, f, 0), Some(180_000));

        // Any receiver-window stall blocks upward probing; 5 ms/tick backs off 10%;
        // 25 ms/tick backs off 25%.
        f.link.rtt_us = 1_200;
        f.link.rwnd_limited_us = 1_000;
        for _ in 0..16 {
            f.link.rwnd_limited_us += 1_000;
            assert_eq!(tick(&mut a, f, 0), None);
        }
        f.link.rwnd_limited_us += 5_000;
        assert_eq!(tick(&mut a, f, 0), Some(162_000));
        f.link.rwnd_limited_us += 25_000;
        assert_eq!(tick(&mut a, f, 0), Some(121_500));

        // Socket reconnect resets rwnd_limited baseline.
        f.link.generation = 2;
        f.link.rwnd_limited_us = 500_000;
        assert_eq!(tick(&mut a, f, 0), None);
    }
}
