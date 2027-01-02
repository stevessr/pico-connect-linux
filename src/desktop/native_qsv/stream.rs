use super::{
    cadence::{
        ACTIVE_QSV_STREAMS, CadenceStats, FastMode, QSV_STREAM_SEQ, TileTrial, completion_budget,
        log_active, select_for_submit, tile_cols_for,
    },
    encoder::{Encoder, QsvSurface},
    pipeline::{EncodeDone, EncodeJob, PacketOrder, Pipeline},
};
use crate::{
    desktop::{
        capture::{DESKTOP_AU_SLAB_BYTES, package_desktop_au_slice_timed_into},
        native_screencopy::{Capture, wait_for_idle},
    },
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{VideoEncoderConfig, is_desktop_keyframe_au},
    },
    proto::ps_rpc::video_codec_config::VideoCodecType,
    transport::tcp::PeerSender,
};
use anyhow::{Context, Result, ensure};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info};

#[allow(clippy::too_many_arguments)]
pub(super) fn stream(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    rotation: u32,
    output_refresh_mhz: Option<u32>,
    mode: FastMode,
    sender: &PeerSender,
    channel: &Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: &watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    let node = cfg.device.as_deref().context("missing QSV device")?;
    let vcs_engines = crate::media::gpu::intel_vcs_engines(node);
    let mut current_mode = mode;
    let mut cap = Capture::open_qsv(
        output,
        cfg.fps,
        node,
        sender.benchmark_origin.is_some() || !cfg.tuning.effective_damage_tracking(),
        current_mode.tiled,
        cfg.tuning,
    )?;
    cap.set_output_refresh_mhz(output_refresh_mhz);
    // Declare encoder before pipeline so pipeline always joins before pico_qsv_close.
    let mut encoder = Encoder::open(
        cfg,
        pad,
        rotation,
        current_mode.low_power,
        current_mode.tile_cols,
    )?;
    let use_pipeline = cfg.tuning.effective_qsv_pipeline();
    let mut pipeline = if use_pipeline {
        Some(Pipeline::start(
            &encoder,
            sender.clone(),
            channel.clone(),
            stop.clone(),
            package,
            cfg.codec,
            *index,
        )?)
    } else {
        None
    };
    let mut sync_order = PacketOrder::default();
    let mut last_channel = 0;
    let mut need_idr = true;
    let mut stats = CadenceStats::new();
    let tune_tiles = use_pipeline && cfg.bit_depth_10 && mode.low_power
        && cfg.codec == VideoCodecType::KH265 && cfg.width + pad < 3840
        && sender.benchmark_origin.is_none()
        && std::env::var_os("PICO_QSV_TILE_COLS").is_none()
        && std::env::var_os("PICO_QSV_AUTOTUNE").is_some_and(|v| v == "1");
    let mut started = false;
    let mut buffered = 0;
    let mut last_encode = Instant::now();
    let mut waiting = false;
    let mut in_flight = false;
    let mut pending: Option<(QsvSurface, u64, Instant)> = None;
    let fps = u64::from(cfg.fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS));
    let frame_interval = Duration::from_nanos(1_000_000_000 / fps);
    let frame_budget_us = 1_000_000 / fps;
    let stream_slot = QSV_STREAM_SEQ.fetch_add(1, Ordering::Relaxed) % 3;
    let mut stagger_idr_at: Option<Instant> = None;
    let mut tile_check_at = Instant::now();
    let mut solo_since: Option<Instant> = None;
    let mut idle_stop = stop.clone();
    let mut idle_runtime = tokio::runtime::Handle::try_current().ok();

    let apply_done = |done: EncodeDone,
                      started: &mut bool,
                      buffered: &mut usize,
                      need_idr: &mut bool,
                      stagger_idr_at: &mut Option<Instant>,
                      stats: &mut CadenceStats,
                      current_mode: FastMode|
     -> Result<bool> {
        if done.stopped {
            return Ok(true);
        }
        stats.vpp_max_us = stats.vpp_max_us.max(done.vpp_us);
        if let Some(input) = done.submission {
            stats.record_packet(input, done.finished_at, done.accepted);
            if done.accepted && !input.idr && done.vpp_us > 0
                && let Some(trial) = stats.trial.as_mut()
            {
                trial.observe(current_mode.tile_cols, done.vpp_us.saturating_add(done.encode_us), frame_budget_us);
            }
        }
        if !done.produced {
            *buffered += 1;
            ensure!(*buffered <= 8, "QSV returned no packets");
        } else {
            stats.encode_max_us = stats.encode_max_us.max(done.encode_us);
            if done.vpp_us.saturating_add(done.encode_us) > frame_budget_us {
                stats.over_budget += 1;
            }
            *buffered = 0;
            if !*started {
                log_active(output, node, rotation, current_mode, true, cfg, pad);
                *started = true;
                if stream_slot > 0 && stagger_idr_at.is_none() {
                    *stagger_idr_at =
                        Some(Instant::now() + Duration::from_millis(650 * stream_slot as u64));
                }
            }
            if !done.accepted || channel.load(Ordering::Acquire) != done.channel {
                *need_idr = true;
            }
            if done.accepted {
                stats.sent += 1;
            }
        }
        stats.maybe_report(output, current_mode.tile_cols, cfg.bitrate_kbps);
        Ok(false)
    };

    let mut pkt_slab = bytes::BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);
    let res = (|| -> Result<()> {
        while !*stop.borrow() && stop.has_changed().is_ok() {
            if in_flight
                && let Some(p) = &pipeline
                && let Some(done) = p.poll()?
            {
                in_flight = false;
                if apply_done(
                    done,
                    &mut started,
                    &mut buffered,
                    &mut need_idr,
                    &mut stagger_idr_at,
                    &mut stats,
                    current_mode,
                )? {
                    break;
                }
            }

            if tile_check_at.elapsed() >= Duration::from_millis(100) {
                tile_check_at = Instant::now();
                let active = ACTIVE_QSV_STREAMS.load(Ordering::Acquire).max(1);
                let policy = tile_cols_for(cfg, pad, current_mode.low_power, vcs_engines, active);
                let desired_tiles = if tune_tiles && active == 1 && policy == 2 {
                    stats.trial.get_or_insert_with(TileTrial::default).desired()
                } else {
                    stats.trial = None;
                    policy
                };
                let switch_now = if desired_tiles < current_mode.tile_cols {
                    solo_since = None;
                    true
                } else if desired_tiles > current_mode.tile_cols {
                    let since = solo_since.get_or_insert(tile_check_at);
                    since.elapsed() >= Duration::from_secs(1)
                } else {
                    solo_since = None;
                    false
                };
                if switch_now {
                    if in_flight
                        && let Some(p) = &pipeline
                    {
                        let done = p.wait()?;
                        in_flight = false;
                        if apply_done(
                            done,
                            &mut started,
                            &mut buffered,
                            &mut need_idr,
                            &mut stagger_idr_at,
                            &mut stats,
                            current_mode,
                        )? {
                            break;
                        }
                    }
                    // Probe before discarding the working pipeline. On a trial
                    // failure keep the current mode, pending surface and index.
                    let replacement = match Encoder::open(
                        cfg, pad, rotation, current_mode.low_power, desired_tiles,
                    ) {
                        Ok(enc) => enc,
                        Err(err) if stats.trial.is_some() => {
                            tracing::warn!(%output, %err, "keeping current QSV tiling");
                            if let Some(trial) = &mut stats.trial {
                                trial.winner = Some(current_mode.tile_cols);
                            }
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    pending = None;
                    if let Some(p) = pipeline.take() {
                        *index = p.finish();
                    }
                    encoder = replacement;
                    pipeline = if use_pipeline {
                        Some(Pipeline::start(
                            &encoder,
                            sender.clone(),
                            channel.clone(),
                            stop.clone(),
                            package,
                            cfg.codec,
                            *index,
                        )?)
                    } else {
                        None
                    };
                    sync_order = PacketOrder::default();
                    current_mode.tile_cols = desired_tiles;
                    need_idr = true;
                    started = false;
                    buffered = 0;
                    stagger_idr_at = None;
                    solo_since = None;
                    info!(
                        %output,
                        tile_cols = desired_tiles,
                        active_streams = active,
                        "reconfigured QSV VDBOX tiling"
                    );
                }
            }

            if stagger_idr_at.is_some_and(|at| Instant::now() >= at) {
                stagger_idr_at = None;
                if ACTIVE_QSV_STREAMS.load(Ordering::Acquire) >= 2 {
                    need_idr = true;
                }
            }

            let ch = channel.load(Ordering::Acquire);
            if ch != last_channel {
                need_idr = true;
                last_channel = ch;
            }
            if ch == 0 {
                if in_flight
                    && let Some(p) = &pipeline
                {
                    let done = p.wait()?;
                    in_flight = false;
                    if apply_done(
                        done,
                        &mut started,
                        &mut buffered,
                        &mut need_idr,
                        &mut stagger_idr_at,
                        &mut stats,
                        current_mode,
                    )? {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if keyframe.try_recv().is_ok() {
                need_idr = true;
            }
            let feedback = sender.desktop_feedback(ch, false);
            if let Some(f) = feedback {
                stats.writer_queue_max_us = stats.writer_queue_max_us.max(f.queue_age_us);
                need_idr |= f.needs_idr;
            }
            let backlog = feedback.is_some_and(|f| f.pending_frames > 0);

            if let Some(p) = &pipeline {
                if !in_flight && !backlog {
                    if let Some(queued) = pending.take() {
                        let (surface, vpp_us, captured_at) = select_for_submit(
                            &mut stats,
                            queued,
                            cap.copy_in_progress(),
                            |timeout| {
                                cap.next_qsv_fenced(
                                    Duration::from_millis(timeout.max(0) as u64),
                                    |slot| encoder.sync_slot(slot),
                                )?
                                    .map(|frame| encoder.prepare_surface(&frame))
                                    .transpose()
                            },
                        )?;
                        waiting = false;
                        last_encode = Instant::now();
                        let idr = std::mem::take(&mut need_idr);
                        p.submit(EncodeJob {
                            captured_at,
                            surface: Some(surface),
                            channel: ch,
                            idr,
                            fps: cfg.fps,
                            vpp_us,
                        })?;
                        in_flight = true;
                        continue;
                    }
                    let urgent =
                        started && (need_idr || last_encode.elapsed() >= Duration::from_secs(1));
                    if urgent {
                        waiting = false;
                        let fresh = cap.next_qsv_fenced(Duration::ZERO, |slot| encoder.sync_slot(slot))?;
                        let (surface, vpp_us) = if let Some(frame) = fresh {
                            stats.record_fresh(false);
                            let vpp_start = Instant::now();
                            let surf = encoder.vpp(&frame)?;
                            (
                                Some(surf),
                                vpp_start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
                            )
                        } else {
                            (None, 0)
                        };
                        last_encode = Instant::now();
                        let idr = std::mem::take(&mut need_idr);
                        p.submit(EncodeJob {
                            captured_at: last_encode,
                            surface,
                            channel: ch,
                            idr,
                            fps: cfg.fps,
                            vpp_us,
                        })?;
                        in_flight = true;
                        continue;
                    }
                }
                if backlog && let Some((_, _, captured_at)) = &pending {
                    if !waiting {
                        stats.deferred += 1;
                    }
                    waiting = true;
                    // Never throw away the final edit on a now-static display.
                    // Replace only an unencoded surface and only when fresher
                    // damage is available, never an AU in the prediction chain.
                    // Wake for writer progress or the next replacement deadline.
                    // On drain re-read the IDR gate before touching another slot.
                    let remaining = frame_interval.saturating_sub(captured_at.elapsed());
                    let budget = if remaining.is_zero() { Duration::from_millis(1) } else { remaining };
                    if sender.wait_desktop_drain(ch, budget) || captured_at.elapsed() < frame_interval {
                        continue;
                    }
                }
                // Bound head-of-line waiting to a display period. During a
                // long encode, keep sampling into the same single pending slot.
                if in_flight && !backlog
                    && let budget = completion_budget(
                        pending.as_ref().map(|(_, _, at)| at.elapsed()), frame_interval, cap.next_copy_delay(),
                    )
                    && !budget.is_zero()
                    && let Some(done) = p.wait_for(budget)?
                {
                    in_flight = false;
                    if apply_done(
                        done,
                        &mut started,
                        &mut buffered,
                        &mut need_idr,
                        &mut stagger_idr_at,
                        &mut stats,
                        current_mode,
                    )? {
                        break;
                    }
                    continue;
                }
                waiting = backlog;
                let timeout = if backlog {
                    Duration::ZERO
                } else if in_flight {
                    Duration::from_millis(1)
                } else {
                    Duration::from_millis(10)
                };
                if let Some(frame) = cap.next_qsv_fenced(timeout, |slot| encoder.sync_slot(slot))? {
                    stats.record_fresh(in_flight);
                    stats.replaced += u64::from(pending.is_some());
                    pending = Some(encoder.prepare_surface(&frame)?);
                    continue;
                }
                if backlog {
                    if pending.is_none() {
                        sender.wait_desktop_drain(ch, Duration::from_millis(1));
                    }
                    continue;
                }
                if in_flight {
                    if cap.idle_fd().is_some() {
                        let done = p.wait()?;
                        in_flight = false;
                        if apply_done(
                            done,
                            &mut started,
                            &mut buffered,
                            &mut need_idr,
                            &mut stagger_idr_at,
                            &mut stats,
                            current_mode,
                        )? {
                            break;
                        }
                    }
                    continue;
                }
                if !started && buffered == 0 {
                    continue;
                }
                let remaining = Duration::from_secs(1).saturating_sub(last_encode.elapsed());
                if !need_idr && !remaining.is_zero() {
                    wait_for_idle(
                        &cap,
                        &mut idle_runtime,
                        &mut idle_stop,
                        keyframe,
                        remaining,
                        ch,
                        channel,
                        sender,
                        &mut need_idr,
                    );
                }
                continue;
            }

            // Synchronous fallback (PICO_QSV_PIPELINE=0)
            if backlog {
                if !waiting {
                    stats.deferred += 1;
                }
                waiting = true;
                sender.wait_desktop_drain(ch, frame_interval);
                continue;
            }
            waiting = false;
            let urgent = started && (need_idr || last_encode.elapsed() >= Duration::from_secs(1));
            let timeout = if urgent { Duration::ZERO } else { Duration::from_millis(10) };
            let frame = cap.next_qsv_fenced(timeout, |slot| encoder.sync_slot(slot))?;
            if frame.is_none() {
                if !started && buffered == 0 {
                    continue;
                }
                let remaining = Duration::from_secs(1).saturating_sub(last_encode.elapsed());
                if !need_idr && !remaining.is_zero() {
                    wait_for_idle(
                        &cap,
                        &mut idle_runtime,
                        &mut idle_stop,
                        keyframe,
                        remaining,
                        ch,
                        channel,
                        sender,
                        &mut need_idr,
                    );
                    continue;
                }
            }
            last_encode = Instant::now();
            if frame.is_some() {
                stats.record_fresh(false);
            }
            let idr = std::mem::take(&mut need_idr);
            sync_order.submit(ch, idr, last_encode)?;
            let Some((pts, au)) = encoder.encode_packet(frame.as_ref(), idr)? else {
                buffered += 1;
                ensure!(buffered <= 8, "QSV returned no packets");
                continue;
            };
            let encode_us = last_encode.elapsed().as_micros() as u64;
            stats.encode_max_us = stats.encode_max_us.max(encode_us);
            if encode_us > frame_budget_us {
                stats.over_budget += 1;
            }
            buffered = 0;
            let key = is_desktop_keyframe_au(cfg.codec, au);
            let Some(input) = sync_order.complete(pts, key)? else {
                debug!(pts, "discarding pre-recovery QSV packet");
                continue;
            };
            if !started {
                log_active(output, node, rotation, current_mode, false, cfg, pad);
                started = true;
                if stream_slot > 0 && stagger_idr_at.is_none() {
                    stagger_idr_at =
                        Some(Instant::now() + Duration::from_millis(650 * stream_slot as u64));
                }
            }
            if *stop.borrow() || stop.has_changed().is_err() {
                break;
            }
            if channel.load(Ordering::Acquire) != input.channel {
                need_idr = true;
                continue;
            }
            let pkt =
                package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, encode_us);
            *index = index.wrapping_add(1);
            sender.record_desktop_encode_us(input.channel, encode_us);
            let accepted = sender.try_send_native_desktop_frame(input.channel, pkt, key, cfg.fps);
            stats.record_packet(input, Instant::now(), accepted);
            if !accepted {
                need_idr = true;
            } else {
                stats.sent += 1;
            }
            stats.maybe_report(output, current_mode.tile_cols, cfg.bitrate_kbps);
        }
        Ok(())
    })();
    if let Some(p) = pipeline.take() {
        *index = p.finish();
    }
    res
}
