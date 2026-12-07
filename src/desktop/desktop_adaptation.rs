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
    severe_streak: u8,
}
impl DesktopAbr {
    pub(super) fn new(requested: u32) -> Self {
        let ceiling = requested.clamp(2_000, 80_000);
        Self { ceiling, floor: (ceiling / 2).max(12_000).min(ceiling), current: ceiling,
            prev: None, base_rtt: 0, healthy: 0, severe_streak: 0 }
    }
    /// One sample per 250 ms. Connection-wide backlog is not a per-screen
    /// serialization delay; judge it together with RTT and sustained pressure.
    pub(super) fn update_with_pressure(&mut self, f: DesktopNetworkFeedback, skipped: u32) -> Option<u32> {
        let prev = self.prev.replace(f);
        if f.rtt_us != 0 {
            self.base_rtt = if self.base_rtt == 0 { f.rtt_us } else { self.base_rtt.min(f.rtt_us) };
        }
        let drops = prev.is_some_and(|p| f.dropped > p.dropped);
        let retrans = prev.map_or(0, |p| f.retrans.saturating_sub(p.retrans));
        let inflated = f.rtt_us > self.base_rtt.saturating_add(10_000).max(18_000);
        let busy = skipped >= 4 || f.queue_age_us >= 18_000;
        let backlog = f.unsent_bytes >= 256 * 1024;
        let persistent = prev.is_some_and(|p| p.unsent_bytes >= 256 * 1024);
        let severe = (drops && (inflated || busy)) || retrans >= 4 ||
            (backlog && persistent && (inflated || busy)) || f.rtt_us >= 70_000;
        let mild = drops || (busy && inflated) || (backlog && persistent) ||
            (inflated && retrans > 0) || f.rtt_us >= 45_000;
        let old = self.current;
        self.severe_streak = if severe { self.severe_streak.saturating_add(1) } else { 0 };
        if severe || mild {
            self.healthy = 0;
            // The quality floor is soft: a genuinely saturated link must still
            // recover rather than stay stuck at a rate it cannot carry.
            let floor = if self.severe_streak >= 8 || old < self.floor { self.floor.min(8_000) } else { self.floor };
            self.current = (old * if severe { 80 } else { 95 } / 100).max(floor);
        } else if f.rtt_us > 0 && !inflated && retrans == 0 && !backlog && !busy {
            self.healthy = self.healthy.saturating_add(1);
            if self.healthy >= 4 {
                self.healthy = 0;
                self.current = old.saturating_add((old / 10).clamp(1_000, 6_000)).min(self.ceiling);
            }
        } else { self.healthy = 0; }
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
    fn wifi_abr_quality_floor_and_fast_recovery() {
        let mut a = DesktopAbr::new(40_000);
        let healthy = DesktopNetworkFeedback { rtt_us: 3_000, ..Default::default() };
        assert_eq!(a.update_with_pressure(healthy, 0), None);
        let lost = DesktopNetworkFeedback { dropped: 1, rtt_us: 30_000, ..healthy };
        assert_eq!(a.update_with_pressure(lost, 5), Some(32_000));
        let recovered = DesktopNetworkFeedback { dropped: 1, ..healthy };
        for _ in 0..3 { assert_eq!(a.update_with_pressure(recovered, 0), None); }
        assert_eq!(a.update_with_pressure(recovered, 0), Some(35_200));
        for _ in 0..20 { a.update_with_pressure(recovered, 0); }
        assert_eq!(a.current, 40_000);
        for i in 2..100 { a.update_with_pressure(DesktopNetworkFeedback { dropped: i, ..lost }, 5); }
        assert_eq!(a.current, 8_000);
    }
    #[test]
    fn wifi_abr_ignores_single_multiscreen_kernel_burst() {
        let mut a = DesktopAbr::new(40_000);
        let f = DesktopNetworkFeedback { rtt_us: 3_000, unsent_bytes: 300_000, ..Default::default() };
        assert_eq!(a.update_with_pressure(f, 0), None);
        assert_eq!(a.update_with_pressure(f, 0), Some(38_000));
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
