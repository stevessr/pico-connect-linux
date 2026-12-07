//! Desktop adaptation policy, independent of the capture backend.
use crate::transport::tcp::DesktopNetworkFeedback;

/// Fast backoff / slow recovery for low-RTT local Wi-Fi. The requested
/// bitrate is a hard ceiling, not the advertised PHY link rate.
pub(super) struct DesktopAbr {
    ceiling: u32,
    floor: u32,
    pub(super) current: u32,
    prev: Option<DesktopNetworkFeedback>,
    base_rtt: u32,
    healthy: u8,
}
impl DesktopAbr {
    pub(super) fn new(requested: u32) -> Self {
        let ceiling = requested.clamp(2_000, 80_000);
        Self { ceiling, floor: ceiling.min(8_000).max(2_000), current: ceiling,
            prev: None, base_rtt: 0, healthy: 0 }
    }
    /// One sample per 250 ms. Drops or rising queue age outweigh average throughput.
    /// Missing RTT alone is not evidence of congestion.
    pub(super) fn update(&mut self, f: DesktopNetworkFeedback) -> Option<u32> {
        let prev = self.prev.replace(f);
        if f.rtt_us != 0 {
            self.base_rtt = if self.base_rtt == 0 { f.rtt_us } else { self.base_rtt.min(f.rtt_us) };
        }
        let drops = prev.is_some_and(|p| f.dropped > p.dropped);
        let retrans = prev.map_or(0, |p| f.retrans.saturating_sub(p.retrans));
        let inflated = f.rtt_us > self.base_rtt.saturating_add(12_000).max(18_000);
        // Approximate queued serialization time at the current target bitrate.
        // This is a pressure indicator, not a measurement of Wi-Fi capacity.
        let kernel_us = u64::from(f.unsent_bytes) * 8_000 / u64::from(self.current.max(1));
        let severe = drops || retrans >= 4 || f.queue_age_us >= 18_000 || kernel_us >= 20_000;
        let mild = f.queue_age_us >= 8_000 || kernel_us >= 8_000 || (inflated && retrans > 0) || f.rtt_us >= 45_000;
        let old = self.current;
        if severe || mild {
            self.healthy = 0;
            self.current = (old * if severe { 75 } else { 90 } / 100).max(self.floor);
        } else if f.rtt_us > 0 && !inflated && retrans == 0 && f.queue_age_us < 4_000 && kernel_us < 4_000 {
            self.healthy = self.healthy.saturating_add(1);
            if self.healthy >= 8 {
                self.healthy = 0;
                self.current = old.saturating_add((old / 20).clamp(500, 2_000)).min(self.ceiling);
            }
        } else {
            self.healthy = 0;
        }
        (old != self.current).then_some(self.current)
    }
    pub(super) fn applied(&mut self, actual: u32) { self.current = actual; }
}

/// Never trust an empty allocated damage meta until the producer has sent a
/// positive region. Unknown metadata is always treated as changed.
#[derive(Default)]
pub(super) struct DamageTracker { reliable: bool }
impl DamageTracker {
    pub(super) fn changed(&mut self, damage: i32) -> bool {
        if damage > 0 { self.reliable = true; }
        damage != 0 || !self.reliable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wifi_abr_fast_backoff_slow_recovery_and_ceiling() {
        let mut a = DesktopAbr::new(40_000);
        let healthy = DesktopNetworkFeedback { rtt_us: 3_000, ..Default::default() };
        assert_eq!(a.update(healthy), None);
        let lost = DesktopNetworkFeedback { dropped: 1, ..healthy };
        assert_eq!(a.update(lost), Some(30_000));
        for _ in 0..7 { assert_eq!(a.update(lost), None); }
        assert_eq!(a.update(lost), Some(31_500));
        for _ in 0..200 { a.update(lost); }
        assert_eq!(a.current, 40_000);
        for i in 2..100 { a.update(DesktopNetworkFeedback { dropped: i, ..lost }); }
        assert_eq!(a.current, 8_000);
    }
    #[test]
    fn wifi_abr_detects_kernel_backlog_without_packet_loss() {
        let mut a = DesktopAbr::new(40_000);
        assert_eq!(a.update(DesktopNetworkFeedback { rtt_us: 3_000, unsent_bytes: 120_000, ..Default::default() }), Some(30_000));
    }
    #[test]
    fn damage_requires_positive_evidence_and_unknown_is_dirty() {
        let mut d = DamageTracker::default();
        assert!(d.changed(0));
        assert!(d.changed(1));
        assert!(!d.changed(0));
        assert!(d.changed(-1));
    }
}
