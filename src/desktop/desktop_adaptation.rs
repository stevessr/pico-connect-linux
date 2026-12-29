//! Desktop adaptation policy, independent of the capture backend.
use crate::{media::bitrate::AdaptiveBitrate, transport::tcp::PeerSender};
use std::time::{Duration, Instant};
use tracing::debug;

/// Shared desktop ABR + queue-backpressure state for native encoders
/// (Vulkan Video, oneVPL, VA-API) that do not run NVENC's full pipeline.
pub(super) struct DesktopAbrState {
    abr: AdaptiveBitrate,
    enabled: bool,
    requested_kbps: u32,
    last_abr: Instant,
    last_dropped: u64,
    blocked: Duration,
}

// ABR historically counted 1 ms retries. Preserve the 4 ms stall
// threshold without counting early notifications as full retries.
fn wait_pressure(blocked: Duration) -> u32 {
    if blocked.is_zero() { 0 } else { blocked.as_millis().clamp(1, 4) as u32 }
}

impl DesktopAbrState {
    pub(super) fn wait_for_writer(&mut self, sender: &PeerSender, ch: u8) {
        let start = Instant::now();
        sender.wait_desktop_drain(ch, Duration::from_millis(5));
        self.blocked = self.blocked.saturating_add(start.elapsed());
    }

    pub(super) fn new(requested_kbps: u32) -> Self {
        Self {
            abr: AdaptiveBitrate::desktop(requested_kbps),
            enabled: std::env::var_os("PICO_DESKTOP_ABR").is_none_or(|v| v != "0"),
            requested_kbps,
            last_abr: Instant::now(),
            last_dropped: 0,
            blocked: Duration::ZERO,
        }
    }

    pub(super) fn reset_channel(&mut self) {
        self.abr = AdaptiveBitrate::desktop(self.requested_kbps);
        self.last_dropped = 0;
        self.blocked = Duration::ZERO;
    }

    /// Returns `(current_kbps, rate_changed, congested)`.
    /// When `congested` is true (`pending_frames > 0`), callers should defer
    /// capturing/encoding to avoid overflowing the per-channel queue.
    pub(super) fn poll(
        &mut self,
        sender: &PeerSender,
        backend: &str,
        output: &str,
        ch: u8,
        need_idr: &mut bool,
    ) -> (u32, bool, bool) {
        if ch == 0 {
            return (self.abr.current, false, false);
        }
        let mut rate_changed = false;
        let abr_tick = self.last_abr.elapsed() >= Duration::from_millis(250);
        let feedback = sender.desktop_feedback(ch, abr_tick);
        if let Some(f) = feedback {
            if f.needs_idr || f.dropped > self.last_dropped {
                *need_idr = true;
            }
            self.last_dropped = f.dropped;
            if abr_tick {
                let now = Instant::now();
                self.last_abr = now;
                let next = if self.enabled {
                    self.abr.update(f, wait_pressure(self.blocked), now)
                } else {
                    self.abr.update_fixed(self.requested_kbps, f)
                };
                if let Some(next) = next {
                    rate_changed = true;
                    debug!(
                        %backend,
                        %output,
                        channel = ch,
                        kbps = next,
                        audio_reserve_kbps = f.audio_reserve_kbps,
                        rtt_us = f.link.rtt_us,
                        queue_us = f.queue_age_us,
                        unsent_bytes = f.link.unsent_bytes,
                        "{}",
                        crate::i18n::tr("desktop Wi-Fi ABR", "桌面 Wi-Fi 动态码率调整")
                    );
                }
                self.blocked = Duration::ZERO;
            }
        }
        let congested = feedback.is_some_and(|f| f.pending_frames > 0);
        (self.abr.current, rate_changed, congested)
    }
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
        let max = fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS);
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
pub(super) struct RefreshGovernor { rates:Vec<u32>, network_cap:u32, current:u32, busy:u8, healthy:u8 }
impl RefreshGovernor {
    pub(super) fn new(max:u32,hardware:&[u32])->Self{
        let max=max.clamp(1,crate::refresh_rate::MAX_DESKTOP_FPS);
        let mut rates=vec![max,max.min(15)];
        rates.extend([24,30,40,45,48,50,60,72,75,80,90,100,120,144,165].into_iter().filter(|&v|v<=max));
        rates.extend(hardware.iter().copied().filter(|&v|v>=15 && v<=max));
        rates.sort_unstable();rates.dedup();
        Self{rates,network_cap:max,current:max,busy:0,healthy:0}
    }
    pub(super) fn update(&mut self,cap:u32,congested:bool,healthy:bool)->u32{
        let ceiling=cap.max(1);
        let allowed=self.rates.iter().copied().filter(|&r|r<=ceiling).max().unwrap_or(ceiling);
        // GpuPacing and the shared GPU budget already have recovery
        // hysteresis. Never turn a temporary GPU limit into network debt.
        // Never accelerate into an active backlog, even if the GPU recovers.
        let current = if congested { self.current.min(allowed) } else { self.network_cap.min(allowed) };
        if congested {
            self.healthy = 0;
            self.busy += 1;
            if self.busy >= 4 {
                self.network_cap = self.rates.iter().copied().rev()
                    .find(|&r| r < current && r >= 15).unwrap_or(current);
                self.busy = 0;
            }
        } else if healthy && current == self.network_cap {
            self.busy = 0;
            self.healthy += 1;
            if self.healthy >= 12 {
                self.network_cap = self.rates.iter().copied()
                    .find(|&r| r > current && r <= allowed).unwrap_or(current);
                self.healthy = 0;
            }
        } else {
            self.busy = 0;
            self.healthy = 0;
        }
        self.current = self.network_cap.min(if congested { current } else { allowed });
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
    let mut hi = RefreshGovernor::new(165, &[60, 120, 165]);
    assert_eq!(hi.update(165, false, true), 165);
    assert_eq!(hi.update(120, false, true), 120);
}

#[cfg(test)]
#[test]
fn gpu_recovery_does_not_wait_for_network_or_clear_congestion() {
    let mut g = RefreshGovernor::new(60, &[60]);
    assert_eq!(g.update(30, false, false), 30);
    assert_eq!(g.update(60, false, false), 60);
    for _ in 0..4 { g.update(60, true, false); }
    assert_eq!(g.update(60, false, false), 50);
    for _ in 0..20 { assert_eq!(g.update(30, false, true), 30); }
    assert_eq!(g.update(60, false, false), 50);
    for _ in 0..12 { g.update(60, false, true); }
    assert_eq!(g.update(60, false, false), 60);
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
    /// One shader workgroup covers `tile_w x tile_h` output pixels. Align
    /// outwards to preserve 2x2 chroma blocks and packed stores.
    pub(super) fn workgroups_tiled(
        self,
        width: u32,
        height: u32,
        tile_w: u32,
        tile_h: u32,
    ) -> Option<[u32; 4]> {
        if tile_w == 0 || tile_h == 0
            || self.x0 >= self.x1 || self.y0 >= self.y1 || self.x1 > width || self.y1 > height
        {
            return None;
        }
        // Include one adjacent pixel for bilinear filtering at pixel centres.
        let x = self.x0.saturating_sub(1) / tile_w;
        let y = self.y0.saturating_sub(1) / tile_h;
        let end_x = self.x1.saturating_add(1).min(width).div_ceil(tile_w);
        let end_y = self.y1.saturating_add(1).min(height).div_ceil(tile_h);
        Some([x, y, end_x - x, end_y - y])
    }
    /// One shader workgroup (local_size 16x4, 4x2 pixels/thread) covers 64x8
    /// output pixels. Align outwards to preserve 2x2 chroma blocks and packed
    /// 4-byte stores.
    #[cfg(test)]
    pub(super) fn workgroups(self, width: u32, height: u32) -> Option<[u32; 4]> {
        self.workgroups_tiled(width, height, 64, 8)
    }
}

/// Screencopy damage is relative to the previous capture, not the last
/// conversion into a particular NV12 surface. Keep a bounded union for each
/// slot, even when the encoder owns the other one for several captures.
#[derive(Default)]
pub(super) struct SurfaceDamage {
    last_full: [Option<Instant>; 2],
    pending: [Option<DamageRect>; 2],
}

impl SurfaceDamage {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn plan_tiled(
        &mut self,
        slot: usize,
        rect: Option<DamageRect>,
        width: u32,
        height: u32,
        padded_w: u32,
        tile_w: u32,
        tile_h: u32,
        now: Instant,
    ) -> Option<[u32; 4]> {
        if let Some(rect) = rect {
            for pending in &mut self.pending {
                *pending = Some(pending.map_or(rect, |old| old.union(rect)));
            }
        } else {
            // Unknown damage or a change in color interpretation invalidates both.
            *self = Self::default();
        }
        let changed = self.pending[slot].take();
        let groups = self.last_full[slot]
            .filter(|t| now.saturating_duration_since(*t) < Duration::from_secs(2))
            .and(changed)
            .and_then(|r| r.workgroups_tiled(width, height, tile_w, tile_h))
            .filter(|g| u64::from(g[2]) * u64::from(g[3]) * 4
                < u64::from(padded_w.div_ceil(tile_w)) * u64::from(height.div_ceil(tile_h)) * 3);
        if groups.is_none() {
            self.last_full[slot] = Some(now);
        }
        groups
    }

    pub(super) fn plan(&mut self, slot: usize, rect: Option<DamageRect>,
        width: u32, height: u32, padded_w: u32, now: Instant) -> Option<[u32; 4]> {
        self.plan_tiled(slot, rect, width, height, padded_w, 64, 8, now)
    }

    /// Plan an even-aligned dirty row band `[y0, y1)` for Ada PTX partial updates.
    /// Returns `None` (triggering a full-frame refresh) when the surface is cold,
    /// damage is unknown/invalid, or the band covers >= 50% of the frame height.
    pub(super) fn plan_rows(
        &mut self,
        slot: usize,
        rect: Option<DamageRect>,
        width: u32,
        height: u32,
        now: Instant,
    ) -> Option<(u32, u32)> {
        if let Some(rect) = rect {
            for pending in &mut self.pending {
                *pending = Some(pending.map_or(rect, |old| old.union(rect)));
            }
        } else {
            *self = Self::default();
        }
        let changed = self.pending[slot].take();
        let band = self.last_full[slot]
            .filter(|t| now.saturating_duration_since(*t) < Duration::from_secs(2))
            .and(changed)
            .filter(|r| r.x0 < r.x1 && r.y0 < r.y1 && r.x1 <= width && r.y1 <= height)
            .map(|r| {
                let y0 = r.y0 & !1;
                let y1 = (r.y1.saturating_add(1) & !1).min(height);
                (y0, y1)
            })
            .filter(|&(y0, y1)| y1 > y0 && (y1 - y0) < height / 2);
        if band.is_none() {
            self.last_full[slot] = Some(now);
        }
        band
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
    fn backpressure_uses_elapsed_time_not_wake_count() {
        assert_eq!(wait_pressure(Duration::ZERO), 0);
        assert_eq!(wait_pressure(Duration::from_micros(100) * 8), 1);
        assert_eq!(wait_pressure(Duration::from_micros(3999)), 3);
        assert_eq!(wait_pressure(Duration::from_millis(4)), 4);
        assert_eq!(wait_pressure(Duration::from_millis(5)), 4);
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
        let a = DamageRect::from_xywh(64, 8, 1, 1).unwrap();
        assert_eq!(a.workgroups(1920, 1080), Some([0, 0, 2, 2]));
        let b = DamageRect::from_xywh(130, 100, 4, 4).unwrap();
        assert_eq!(a.union(b).workgroups(1920, 1080), Some([0, 0, 3, 14]));
        assert!(DamageRect::from_xywh(u32::MAX, 0, 2, 2).is_none());
        assert!(b.workgroups(130, 100).is_none());
    }
    #[test]
    fn ping_pong_damage_covers_missed_frames_and_refreshes_each_surface() {
        let mut d = SurfaceDamage::default();
        let t = Instant::now();
        let a = DamageRect::from_xywh(10, 10, 4, 2);
        let b = DamageRect::from_xywh(68, 34, 3, 2);
        assert_eq!(d.plan(0, None, 1920, 1080, 1920, t), None);
        assert_eq!(d.plan(1, a, 1920, 1080, 1920, t), None);
        // Slot 0 missed a, so a conversion of just b would leave a stale tile.
        assert_eq!(d.plan(0, b, 1920, 1080, 1920, t), Some([0, 1, 2, 4]));
        assert_eq!(d.plan(0, a, 1920, 1080, 1920, t), Some([0, 1, 1, 1]));
        assert_eq!(d.plan(1, a, 1920, 1080, 1920, t), Some([0, 1, 2, 4]));
        let later = t + Duration::from_secs(2);
        assert_eq!(d.plan(1, b, 1920, 1080, 1920, later), None);
        assert_eq!(d.plan(0, b, 1920, 1080, 1920, later), None);
        assert_eq!(d.plan(1, None, 1920, 1080, 1920, later), None);
        assert_eq!(d.plan(0, a, 1920, 1080, 1920, later), None);
    }

    #[test]
    fn plan_tiled_16x16_covers_missed_frames_and_bounds() {
        let mut d = SurfaceDamage::default();
        let t = Instant::now();
        let a = DamageRect::from_xywh(16, 16, 2, 2);
        let b = DamageRect::from_xywh(48, 32, 3, 2);
        assert_eq!(a.unwrap().workgroups_tiled(1920, 1080, 16, 16), Some([0, 0, 2, 2]));
        assert_eq!(a.unwrap().workgroups_tiled(1920, 1080, 0, 16), None);
        assert_eq!(d.plan_tiled(0, None, 1920, 1080, 1920, 16, 16, t), None);
        assert_eq!(d.plan_tiled(1, a, 1920, 1080, 1920, 16, 16, t), None);
        // Slot 0 missed `a`, so union covers x=[15..52)->tiles 0..4, y=[15..35)->tiles 0..3.
        assert_eq!(d.plan_tiled(0, b, 1920, 1080, 1920, 16, 16, t), Some([0, 0, 4, 3]));
        // >= 75% of frame falls back to full frame.
        let big = DamageRect::from_xywh(0, 0, 1920, 900);
        assert_eq!(d.plan_tiled(0, big, 1920, 1080, 1920, 16, 16, t), None);
        // Slot 1 still has the missed big rect pending.
        assert_eq!(d.plan_tiled(1, a, 1920, 1080, 1920, 16, 16, t), None);
    }

    #[test]
    fn plan_rows_aligns_even_bands_and_rejects_large_or_stale_updates() {
        let mut d = SurfaceDamage::default();
        let t = Instant::now();
        let r1 = DamageRect::from_xywh(10, 11, 40, 21); // y: [11..32) -> aligned [10..32)
        let r2 = DamageRect::from_xywh(5, 50, 10, 11);  // y: [50..61) -> aligned [50..62)
        // Cold slots return None first.
        assert_eq!(d.plan_rows(0, r1, 1920, 1080, t), None);
        assert_eq!(d.plan_rows(1, r1, 1920, 1080, t), None);
        // Slot 0 receives aligned band.
        assert_eq!(d.plan_rows(0, r1, 1920, 1080, t), Some((10, 32)));
        // Slot 1 missed r1, then receives r2 -> union covers [10..62).
        assert_eq!(d.plan_rows(1, r2, 1920, 1080, t), Some((10, 62)));
        // Exact 50% height (540 of 1080) returns None (uses full-frame CUDA Graph).
        let half = DamageRect::from_xywh(0, 0, 100, 540);
        assert_eq!(d.plan_rows(0, half, 1920, 1080, t), None);
        // Unknown damage resets both slots.
        assert_eq!(d.plan_rows(1, None, 1920, 1080, t), None);
        assert_eq!(d.plan_rows(0, r2, 1920, 1080, t), None);
        // Stale surface (>2s) refreshes full frame.
        let later = t + Duration::from_secs(2);
        assert_eq!(d.plan_rows(1, r2, 1920, 1080, later), None);
        assert_eq!(d.plan_rows(0, r2, 1920, 1080, later), None);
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
