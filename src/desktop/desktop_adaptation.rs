//! Desktop adaptation policy, independent of the capture backend.
use crate::transport::tcp::DesktopNetworkFeedback;
use std::time::Duration;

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

/// GPU-side frame budget control. Only real converted+encoded frames are
/// sampled; a static desktop or a network stall is not GPU overload.
pub(super) struct GpuPacing {
    max: u32,
    pub(super) fps: u32,
    ema_us: u64,
    busy: u8,
    healthy: u8,
}
impl GpuPacing {
    pub(super) fn new(fps: u32) -> Self {
        let max = fps.clamp(1, 144);
        Self { max, fps: max, ema_us: 0, busy: 0, healthy: 0 }
    }
    /// PipeWire cannot renegotiate its producer FPS cheaply. When the measured
    /// GPU budget reduces our target, defer draining until the next capture
    /// slot. The C capture helper drains to newest and merges discarded damage.
    /// Do not pace healthy streams twice: their producer already limits FPS.
    pub(super) fn capture_delay(&self, elapsed: Duration, shared_cap: u32) -> Duration {
        let fps = self.fps.min(shared_cap.max(1));
        if fps >= self.max { return Duration::ZERO; }
        Duration::from_micros(1_000_000 / u64::from(fps)).saturating_sub(elapsed)
    }

    pub(super) fn sample(&mut self, processing_us: u64) -> Option<u32> {
        if processing_us == 0 { return None; }
        self.ema_us = if self.ema_us == 0 { processing_us } else {
            (self.ema_us * 7 + processing_us) / 8
        };
        let budget = 1_000_000 / u64::from(self.fps);
        let old = self.fps;
        if self.ema_us * 100 > budget * 82 {
            self.busy = self.busy.saturating_add(1);
            self.healthy = 0;
            if self.busy >= 8 {
                let floor = self.max.min(30);
                self.fps = ((old * 4 / 5).max(floor)).min(old);
                self.busy = 0;
            }
        } else if self.ema_us * 100 < budget * 55 {
            self.busy = 0;
            self.healthy = self.healthy.saturating_add(1);
            if self.healthy >= 32 {
                self.fps = (old + (old / 8).max(5)).min(self.max);
                self.healthy = 0;
            }
        } else { self.busy = 0; self.healthy = 0; }
        (old != self.fps).then_some(self.fps)
    }
}

/// Native capture cadence governor. Physical mode rates are additional
/// preferred targets; a fixed-refresh monitor can also be sampled slower.
pub(super) struct RefreshGovernor { rates:Vec<u32>, current:u32, busy:u8, healthy:u8 }
impl RefreshGovernor {
    pub(super) fn new(max:u32,hardware:&[u32])->Self{
        let max=max.clamp(1,144);
        let mut rates=vec![max,max.min(15)];
        rates.extend([24,30,40,45,48,50,60,72,75,80,90,100,120,144].into_iter().filter(|&v|v<=max));
        rates.extend(hardware.iter().copied().filter(|&v|v>=15 && v<=max));
        rates.sort_unstable();rates.dedup();
        Self{rates,current:max,busy:0,healthy:0}
    }
    pub(super) fn update(&mut self,cap:u32,congested:bool,healthy:bool)->u32{
        let ceiling=cap.max(1);
        let allowed=self.rates.iter().copied().filter(|&r|r<=ceiling).max().unwrap_or(ceiling);
        if self.current>allowed {self.current=allowed;self.busy=0;self.healthy=0;}
        if congested {
            self.healthy=0;self.busy=self.busy.saturating_add(1);
            if self.busy>=4 {
                self.current=self.rates.iter().copied().filter(|&r|r<self.current && r>=15).max().unwrap_or(self.current);
                self.busy=0;
            }
        } else if healthy {
            self.busy=0;self.healthy=self.healthy.saturating_add(1);
            if self.healthy>=12 {
                self.current=self.rates.iter().copied().find(|&r|r>self.current && r<=allowed).unwrap_or(self.current);
                self.healthy=0;
            }
        } else {self.busy=0;self.healthy=0;}
        self.current
    }
}
#[cfg(test)]
#[test]
fn refresh_governor_caps_and_recovers_without_flapping(){
    let mut g=RefreshGovernor::new(90,&[60,72,90,165]);
    assert_eq!(g.update(90,false,true),90);
    assert_eq!(g.update(75,false,true),75);
    for _ in 0..3{assert_eq!(g.update(90,true,false),75);}
    assert_eq!(g.update(90,true,false),72);
    for _ in 0..11{assert_eq!(g.update(90,false,true),72);}
    assert_eq!(g.update(90,false,true),75);
    for _ in 0..20{assert_eq!(g.update(90,false,false),75);}
}

/// Bounding box of buffer-space damage. Reject malformed rectangles rather
/// than risking a stale NV12 tile. Coordinates are exclusive on the far edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DamageRect { pub x0: u32, pub y0: u32, pub x1: u32, pub y1: u32 }
impl DamageRect {
    pub(super) fn from_xywh(x: u32, y: u32, w: u32, h: u32) -> Option<Self> {
        if w == 0 || h == 0 { return None; }
        Some(Self { x0: x, y0: y, x1: x.checked_add(w)?, y1: y.checked_add(h)? })
    }
    pub(super) fn union(self, other: Self) -> Self {
        Self { x0: self.x0.min(other.x0), y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1), y1: self.y1.max(other.y1) }
    }
    /// One existing shader workgroup covers 32x16 output pixels. Align outwards
    /// to preserve 2x2 chroma blocks and packed 4-byte stores.
    pub(super) fn workgroups(self, width: u32, height: u32) -> Option<[u32; 4]> {
        if self.x0 >= self.x1 || self.y0 >= self.y1 || self.x1 > width || self.y1 > height {
            return None;
        }
        // Include one adjacent pixel for bilinear filtering at pixel centres.
        let x = self.x0.saturating_sub(1) / 32;
        let y = self.y0.saturating_sub(1) / 16;
        let end_x = self.x1.saturating_add(1).min(width).div_ceil(32);
        let end_y = self.y1.saturating_add(1).min(height).div_ceil(16);
        Some([x, y, end_x - x, end_y - y])
    }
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
    fn gpu_pacing_reduces_overload_then_recovers_without_changing_bitrate() {
        let mut p = GpuPacing::new(90);
        for _ in 0..8 { p.sample(13_000); }
        assert_eq!(p.fps, 72);
        for _ in 0..100 { p.sample(2_000); }
        assert_eq!(p.fps, 90);
        let mut p = GpuPacing::new(24);
        for _ in 0..100 { p.sample(50_000); }
        assert_eq!(p.fps, 24);
    }
    #[test]
    fn pipewire_gpu_pacing_only_defers_when_overloaded() {
        let mut p = GpuPacing::new(90);
        assert_eq!(p.capture_delay(Duration::ZERO, 90), Duration::ZERO);
        assert_eq!(p.capture_delay(Duration::ZERO, 60), Duration::from_micros(16666));
        for _ in 0..8 { p.sample(13_000); }
        assert_eq!(p.fps, 72);
        assert_eq!(p.capture_delay(Duration::from_millis(10), 90), Duration::from_micros(3888));
        assert_eq!(p.capture_delay(Duration::from_millis(14), 90), Duration::ZERO);
        for _ in 0..100 { p.sample(2000); }
        assert_eq!(p.capture_delay(Duration::ZERO, 90), Duration::ZERO);
    }

    #[test]
    fn damage_workgroups_include_chroma_and_filter_margin() {
        let a = DamageRect::from_xywh(32, 16, 1, 1).unwrap();
        assert_eq!(a.workgroups(1920, 1080), Some([0, 0, 2, 2]));
        let b = DamageRect::from_xywh(100, 100, 4, 4).unwrap();
        assert_eq!(a.union(b).workgroups(1920, 1080), Some([0, 0, 4, 7]));
        assert!(DamageRect::from_xywh(u32::MAX, 0, 2, 2).is_none());
        assert!(b.workgroups(100, 100).is_none());
    }
    #[test]
    fn ada_integer_bt709_matches_reference_with_bounded_rounding() {
        // Same packed DP4A coefficients as the SM89 kernel, evaluated on CPU.
        // Cover channel extremes and a regular 18-level grid. Real GPU
        // vector/affine transforms and mixed chroma are checked by the C++ self-test.
        let y = |r:i32,g:i32,b:i32| (54*r+183*g+19*b+128) >> 8;
        let chroma = |r:i32,g:i32,b:i32| (
            (128+((-15*r-49*g+64*b+64)>>7)).clamp(0,255),
            (128+((64*r-58*g-6*b+64)>>7)).clamp(0,255));
        for r in (0..=255).step_by(15) {
            for g in (0..=255).step_by(15) {
                for b in (0..=255).step_by(15) {
                    let yf = (0.2126*r as f64+0.7152*g as f64+0.0722*b as f64).round() as i32;
                    let uf = (128.0-0.114572*r as f64-0.385428*g as f64+0.5*b as f64).round().clamp(0.0,255.0) as i32;
                    let vf = (128.0+0.5*r as f64-0.454153*g as f64-0.045847*b as f64).round().clamp(0.0,255.0) as i32;
                    assert!((y(r,g,b)-yf).abs() <= 1);
                    let (u,v)=chroma(r,g,b);
                    assert!((u-uf).abs() <= 2 && (v-vf).abs() <= 2);
                }
            }
        }
        assert_eq!(y(0,0,0),0);
        assert_eq!(y(255,255,255),255);
        assert_eq!(chroma(0,0,0),(128,128));
        assert_eq!(chroma(255,255,255),(128,128));
        // 1200 active -> 1216 coded; padded words are black, not stretched.
        assert_eq!(1200u32.div_ceil(128), 10);
        assert_eq!(1216u32.div_ceil(128), 10);
    }

    #[test]
    fn limited_range_integer_mapping_preserves_legal_black_white_and_neutral() {
        let round255 = |n: u32| { let t = n + 128; (t + (t >> 8)) >> 8 };
        let y = |v: u32| 16 + round255(v*219);
        let uv = |v: i32| { let d=v-128; 128 + d.signum() * round255(d.unsigned_abs()*224) as i32 };
        assert_eq!((y(0), y(255), uv(0), uv(128), uv(255)), (16,235,16,128,240));
        for v in 0..=255 {
            assert_eq!(round255(v*219), (v*219+127)/255);
            assert!((16..=235).contains(&y(v)));
            assert!((16..=240).contains(&uv(v as i32)));
        }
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
