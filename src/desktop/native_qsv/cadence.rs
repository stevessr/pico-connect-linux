use super::pipeline::Submission;
use crate::{
    media::encoder::VideoEncoderConfig,
    proto::ps_rpc::video_codec_config::VideoCodecType,
};
use anyhow::Result;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use tracing::{debug, info};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FastMode {
    pub(super) low_power: bool,
    pub(super) tile_cols: u32,
    pub(super) tiled: bool,
}

pub(super) static ACTIVE_QSV_STREAMS: AtomicUsize = AtomicUsize::new(0);
pub(super) static QSV_STREAM_SEQ: AtomicUsize = AtomicUsize::new(0);

pub(super) struct ActiveQsvGuard;
impl ActiveQsvGuard {
    pub(super) fn enter() -> Self {
        ACTIVE_QSV_STREAMS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for ActiveQsvGuard {
    fn drop(&mut self) {
        ACTIVE_QSV_STREAMS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) fn prefer_low_power(cfg: &VideoEncoderConfig) -> bool {
    matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
}

pub(super) fn low_power_enabled(cfg: &VideoEncoderConfig) -> bool {
    if !prefer_low_power(cfg) {
        return false;
    }
    match std::env::var_os("PICO_QSV_LOW_POWER") {
        Some(v) => v != "0",
        None => cfg.qsv_low_power,
    }
}

pub(super) fn tile_cols_for(
    cfg: &VideoEncoderConfig,
    pad: u32,
    low_power: bool,
    vcs_engines: usize,
    active_streams: usize,
) -> u32 {
    if cfg.codec != VideoCodecType::KH265 {
        return 0;
    }
    if let Ok(val) = std::env::var("PICO_QSV_TILE_COLS")
        && let Ok(n) = val.trim().parse::<u32>()
    {
        let n = n.clamp(0, 4);
        return if n <= 1 || cfg.width + pad < n * 256 {
            0
        } else {
            n
        };
    }
    if !low_power || vcs_engines < 2 || cfg.width + pad < 512 {
        return 0;
    }
    // Single stream or 4K-class gets full dual-VDBOX tiling; 2+ sub-4K streams run
    // independently across vcs0/vcs1 to eliminate cross-VDBOX barrier spikes.
    if active_streams <= 1 || cfg.width + pad >= 3840 {
        2
    } else {
        0
    }
}

pub(super) fn fast_mode_for(cfg: &VideoEncoderConfig, pad: u32, active_streams: usize) -> FastMode {
    let low_power = low_power_enabled(cfg);
    let vcs_engines = cfg
        .device
        .as_deref()
        .map_or(0, crate::media::gpu::intel_vcs_engines);
    FastMode {
        low_power,
        tile_cols: tile_cols_for(cfg, pad, low_power, vcs_engines, active_streams),
        tiled: std::env::var_os("PICO_QSV_TILED").is_none_or(|v| v != "0"),
    }
}

pub(super) fn fast_mode(cfg: &VideoEncoderConfig, pad: u32) -> FastMode {
    fast_mode_for(cfg, pad, ACTIVE_QSV_STREAMS.load(Ordering::Acquire).max(1))
}

pub(super) fn log_active(
    output: &str,
    node: &str,
    rotation: u32,
    mode: FastMode,
    pipeline: bool,
    cfg: &VideoEncoderConfig,
    pad: u32,
) {
    info!(
        %output,
        %node,
        rotation,
        low_power = mode.low_power,
        tile_cols = mode.tile_cols,
        tiled = mode.tiled,
        pipeline,
        width = cfg.width,
        height = cfg.height,
        pad,
        fps = cfg.fps,
        codec = ?cfg.codec,
        format = if cfg.bit_depth_10 { "P010" } else { "NV12" },
        matrix = if cfg.qsv_color.bt601 { "BT.601" } else { "BT.709" },
        full_range = cfg.qsv_color.full_range,
        "QSV DMA-BUF -> VA VPP -> direct QSV surface active"
    );
}

// If no surface is queued, let encode completion interrupt frame pacing.
// A pending Wayland request has no next_due delay: service its fd immediately.
pub(super) fn completion_budget(
    pending_age: Option<Duration>,
    period: Duration,
    next_copy: Option<Duration>,
) -> Duration {
    match pending_age {
        Some(age) => period.saturating_sub(age),
        None => next_copy.unwrap_or_default().min(Duration::from_millis(5)),
    }
}

// A compositor copy may have finished while we waited for the encoder
// or writer. Sample once, without waiting for another refresh. Never
// loop on continuous motion or lose the last edit on a static screen.
pub(super) fn select_for_submit<T>(
    stats: &mut CadenceStats,
    pending: T,
    copy_in_progress: bool,
    poll: impl FnOnce(i32) -> Result<Option<T>>,
) -> Result<T> {
    if copy_in_progress && let Some(latest) = poll(0)? {
        stats.record_fresh(false);
        stats.replaced += 1;
        stats.replaced_at_submit += 1;
        return Ok(latest);
    }
    Ok(pending)
}

// Limit the experiment to one comparison per single-display session.
// A mode switch requires a new encoder and IDR, so never chase isolated spikes.
#[derive(Default)]
pub(super) struct TileTrial {
    samples: Vec<u64>,
    previous: Option<u64>,
    baseline: Option<u64>,
    pub(super) winner: Option<u32>,
}

impl TileTrial {
    pub(super) fn desired(&self) -> u32 {
        self.winner.unwrap_or(if self.baseline.is_some() { 0 } else { 2 })
    }

    pub(super) fn observe(&mut self, tiles: u32, cost_us: u64, budget_us: u64) {
        if self.winner.is_some() || tiles != self.desired() { return; }
        const WINDOW: usize = 128;
        if self.samples.capacity() == 0 { self.samples.reserve_exact(WINDOW); }
        self.samples.push(cost_us);
        if self.samples.len() < WINDOW { return; }
        let rank = (WINDOW * 99).div_ceil(100) - 1;
        let p99 = *self.samples.select_nth_unstable(rank).1;
        self.samples.clear();
        if self.baseline.is_none() && p99 < budget_us * 4 / 5 {
            self.previous = None;
            return;
        }
        let Some(first) = self.previous.take() else {
            self.previous = Some(p99);
            return;
        };
        let score = first.saturating_add(p99) / 2;
        if let Some(baseline) = self.baseline {
            // Prefer the existing dual-tile policy unless the trial wins by 10%.
            let winner = if score <= baseline * 9 / 10 { 0 } else { 2 };
            self.winner = Some(winner);
            info!(baseline, trial_us = score, winner, "QSV Main10 tile trial finished");
        } else {
            self.baseline = Some(score);
            info!(baseline_us = score, budget_us, "QSV Main10 testing driver-default tiling");
        }
    }
}

pub(super) struct CadenceStats {
    pub(super) trial: Option<TileTrial>,
    report: Instant,
    pub(super) sent: u64,
    pub(super) deferred: u64,
    pub(super) over_budget: u64,
    pub(super) encode_max_us: u64,
    pub(super) vpp_max_us: u64,
    pub(super) fresh: u64,
    overlap: u64,
    gap_max_us: u64,
    last_fresh: Option<Instant>,
    last_pts: Option<i64>,
    pub(super) source_to_queue_max_us: u64,
    pub(super) writer_queue_max_us: u32,
    pub(super) replaced: u64,
    pub(super) replaced_at_submit: u64,
    rejected: u64,
    recovery: u64,
}

impl CadenceStats {
    pub(super) fn new() -> Self {
        Self {
            trial: None,
            report: Instant::now(),
            sent: 0,
            deferred: 0,
            over_budget: 0,
            encode_max_us: 0,
            vpp_max_us: 0,
            fresh: 0,
            overlap: 0,
            gap_max_us: 0,
            last_fresh: None,
            last_pts: None,
            source_to_queue_max_us: 0,
            writer_queue_max_us: 0,
            replaced: 0,
            replaced_at_submit: 0,
            rejected: 0,
            recovery: 0,
        }
    }

    pub(super) fn record_fresh(&mut self, overlapped: bool) {
        let now = Instant::now();
        self.fresh += 1;
        if overlapped {
            self.overlap += 1;
        }
        if let Some(prev) = self.last_fresh.replace(now) {
            self.gap_max_us = self
                .gap_max_us
                .max(now.duration_since(prev).as_micros() as u64);
        }
    }

    pub(super) fn record_packet(&mut self, input: Submission, finished: Instant, accepted: bool) {
        self.last_pts = Some(input.pts);
        self.recovery += u64::from(input.idr);
        self.rejected += u64::from(!accepted);
        self.source_to_queue_max_us = self.source_to_queue_max_us.max(
            finished.saturating_duration_since(input.captured_at).as_micros() as u64,
        );
    }

    pub(super) fn maybe_report(&mut self, output: &str, tile_cols: u32, kbps: u32) {
        let elapsed = self.report.elapsed();
        if elapsed < Duration::from_secs(5) {
            return;
        }
        debug!(
            %output,
            tile_cols,
            kbps,
            accepted_fps = self.sent as f64 / elapsed.as_secs_f64(),
            fresh = self.fresh,
            overlap = self.overlap,
            gap_max_us = self.gap_max_us,
            vpp_max_us = self.vpp_max_us,
            encode_max_us = self.encode_max_us,
            over_budget = self.over_budget,
            deferred = self.deferred,
            last_pts = ?self.last_pts,
            source_to_queue_max_us = self.source_to_queue_max_us,
            writer_queue_max_us = self.writer_queue_max_us,
            replaced = self.replaced,
            replaced_at_submit = self.replaced_at_submit,
            rejected = self.rejected,
            forced_idr = self.recovery,
            "QSV desktop cadence"
        );
        self.source_to_queue_max_us = 0;
        self.writer_queue_max_us = 0;
        self.replaced = 0;
        self.replaced_at_submit = 0;
        self.rejected = 0;
        self.recovery = 0;
        self.report = Instant::now();
        self.sent = 0;
        self.deferred = 0;
        self.over_budget = 0;
        self.fresh = 0;
        self.overlap = 0;
        self.gap_max_us = 0;
        self.vpp_max_us = 0;
        self.encode_max_us = 0;
    }
}
