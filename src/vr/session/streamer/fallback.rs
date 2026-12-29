use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::super::hub::VrTrackingHub;
use super::super::shm_encoder;
use super::super::types::{VrFrameSource, now_ms, now_ns};
use super::wire::{FramePoseMeta, StereoWire};
use crate::media::dynamic_packet::{PoseHeader, VideoPacketFormat};
use crate::media::encoder::VideoEncoderConfig;
use crate::transport::tcp::PeerSender;
use crate::vr::steamvr_bridge::SteamVrShmReader;

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_fallback_pipeline(
    try_direct: bool,
    left_channel: Arc<AtomicU8>,
    right_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    frame_source: VrFrameSource,
    per_eye_cfg: VideoEncoderConfig,
    hub: Arc<VrTrackingHub>,
    sender: PeerSender,
    fb_lkf_rx: mpsc::Receiver<()>,
    fb_rkf_rx: mpsc::Receiver<()>,
    fb_stop_rx: watch::Receiver<bool>,
    stop_rx: watch::Receiver<bool>,
    wire: Arc<std::sync::Mutex<StereoWire>>,
) {
    // Only wait for the driver when direct NVENC is actually requested.
    tokio::spawn(async move {
        if try_direct {
            let mut stop_wait = stop_rx.clone();
            tokio::select! {
                _ = stop_wait.changed() => {
                    if *stop_wait.borrow() {
                        return;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(2500)) => {}
            }
            if wire.lock().unwrap().direct || *stop_rx.borrow() || *fb_stop_rx.borrow() {
                return;
            }
            info!("{}", crate::i18n::tr("direct NVENC not active after 2.5s -> starting SHM/FFmpeg VR fallback pipeline", "2.5s 后直通 NVENC 仍未激活 -> 启动 SHM/FFmpeg VR 回退管线"));
        }

        let (left_raw_tx, left_raw_rx) = mpsc::channel::<(shm_encoder::RawEyeFrame, FramePoseMeta)>(3);
        let (right_raw_tx, right_raw_rx) = mpsc::channel::<(shm_encoder::RawEyeFrame, FramePoseMeta)>(3);
        let (rate_tx, rate_rx) = watch::channel(per_eye_cfg.bitrate_kbps);

        let requested = std::env::var_os("PICO_VR_NATIVE_QSV").is_none_or(|v| v != "0");
        #[cfg(any(native_qsv, native_vpl))]
        let native = shm_encoder::eligible(&per_eye_cfg, requested);
        #[cfg(not(any(native_qsv, native_vpl)))]
        let native = false;
        if std::env::var_os("PICO_VR_NATIVE_QSV").is_some_and(|v| v == "1") && !native {
            warn!("Native VR QSV/VPL unavailable; using paired FFmpeg encoders");
        }
        #[cfg(any(native_qsv, native_vpl))]
        let use_dmabuf = native
            && frame_source != VrFrameSource::TestScene
            && std::env::var_os("PICO_VR_DMABUF").is_none_or(|v| v != "0");
        #[cfg(not(any(native_qsv, native_vpl)))]
        let use_dmabuf = false;
        let dmabuf_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (dmabuf_stop_tx, dmabuf_stop_rx) = watch::channel(!use_dmabuf);

        shm_encoder::spawn(
            per_eye_cfg.clone(), [left_raw_rx, right_raw_rx], [fb_lkf_rx, fb_rkf_rx],
            fb_stop_rx.clone(), rate_rx, [left_channel, right_channel], sender,
            package_type, Arc::clone(&hub), native, Arc::clone(&dmabuf_failed),
            dmabuf_stop_tx, wire, stop_rx,
        );

        let w = per_eye_cfg.width as usize;
        let h = per_eye_cfg.height as usize;
        let fps = per_eye_cfg.fps.max(1);
        let stop_prod = fb_stop_rx;

        let _ = std::thread::Builder::new()
            .name("pico-vr-capture".into())
            .spawn(move || {
                crate::thread_sched::configure_realtime_media_thread("vr-shm-fallback");
                let mut frame_timer = crate::desktop::frame_timer::FrameTimer::new();
                const SHM_IDLE_SYNTHETIC_FALLBACK: Duration = Duration::from_millis(500);
                const SHM_MISS_POLL_INTERVAL: Duration = Duration::from_micros(750);

                #[cfg(any(native_qsv, native_vpl))]
                let mut dmabuf_receiver = if use_dmabuf {
                    match crate::vr::steamvr_bridge::SteamVrDmabufReceiver::bind(
                        crate::vr::steamvr_bridge::dmabuf_socket_path(),
                    ) {
                        Ok(rx) => {
                            info!(
                                path = %crate::vr::steamvr_bridge::dmabuf_socket_path().display(),
                                "Listening for zero-copy VR DMA-BUF frames (Intel QSV)"
                            );
                            Some(rx)
                        }
                        Err(e) => {
                            warn!(err = %e, "Failed to bind vr-dmabuf.sock; using SHM v2");
                            None
                        }
                    }
                } else {
                    None
                };

                let mut shm_reader = if frame_source != VrFrameSource::TestScene {
                    match SteamVrShmReader::open_or_create() {
                        Ok(r) => Some(r),
                        Err(e) => {
                            warn!(err = %e, "{}", crate::i18n::tr("failed to open SteamVR SHM frame buffer; falling back to test scene", "打开 SteamVR SHM 帧缓冲失败；回退到测试画面"));
                            None
                        }
                    }
                } else {
                    None
                };

                let frame_interval = Duration::from_nanos(1_000_000_000 / fps as u64);
                let mut next_tick = Instant::now();
                let mut frame_no: u32 = 0;
                let mut pair_frame_index: u32 = 1;
                let shm_pool = Arc::new(shm_encoder::ShmBufferPool::default());
                let mut last_shm_frame_at = Instant::now() - Duration::from_secs(10);
                let mut last_stat_at = Instant::now();
                let mut stat_shm_frames: u64 = 0;
                let mut logged_first_pose = false;
                let mut last_rate_change = Instant::now();
                let mut rate = per_eye_cfg.bitrate_kbps;
                let mut last_hmd_active = false;
                let mut last_hmd_pos = [0.0f32; 3];
                let sample_pose = |logged_first_pose: &mut bool,
                                       last_hmd_active: &mut bool,
                                       last_hmd_pos: &mut [f32; 3]| {
                    let snap = hub.capture_pose_sample();
                    *last_hmd_active = snap.hmd_active;
                    *last_hmd_pos = snap.hmd_position;
                    if snap.hmd_active && !*logged_first_pose {
                        *logged_first_pose = true;
                        debug!(
                            pos = ?snap.hmd_position,
                            rot = ?snap.hmd_orientation,
                            eye_active = snap.eye_active,
                            left_gaze = ?snap.left_gaze_2d,
                            "{}",
                            crate::i18n::tr("first live HMD 6DoF pose received during VR streaming", "VR 串流期间已收到首帧头显实时 6DoF 位姿")
                        );
                    }
                    let capture_ns = now_ns();
                    let pose_hdr = PoseHeader {
                        orientation: snap.hmd_orientation,
                        position: snap.hmd_position,
                    };
                    let pose_ts = if snap.hmd_timestamp_ns > 0 {
                        snap.hmd_timestamp_ns
                    } else {
                        capture_ns
                    };
                    let left_gaze = if snap.eye_active
                        && (snap.left_gaze_2d[0] != 0.0 || snap.left_gaze_2d[1] != 0.0)
                    {
                        snap.left_gaze_2d
                    } else {
                        [0.5, 0.5]
                    };
                    let right_gaze = if snap.eye_active
                        && (snap.right_gaze_2d[0] != 0.0 || snap.right_gaze_2d[1] != 0.0)
                    {
                        snap.right_gaze_2d
                    } else {
                        [0.5, 0.5]
                    };
                    (snap, capture_ns, pose_hdr, pose_ts, left_gaze, right_gaze)
                };

                while !*stop_prod.borrow() {
                    if left_raw_tx.is_closed() && right_raw_tx.is_closed() {
                        break;
                    }

                    // Check bitrate target lock-free; defer pose lock + now_ns() until a frame arrives.
                    let cur_bitrate = hub.enc_bitrate_kbps();
                    if fallback_rate_due(rate, cur_bitrate, last_rate_change.elapsed()) {
                        rate = cur_bitrate;
                        last_rate_change = Instant::now();
                        rate_tx.send_replace(rate);
                    }
                    let sanitize_gaze = |g: [f32; 2], fallback: [f32; 2]| {
                        if g[0].is_finite()
                            && g[1].is_finite()
                            && (g[0].abs() > 1e-4 || g[1].abs() > 1e-4)
                        {
                            [g[0].clamp(0.1875, 0.8125), g[1].clamp(0.1875, 0.8125)]
                        } else {
                            fallback
                        }
                    };

                    #[cfg(any(native_qsv, native_vpl))]
                    {
                        if let Some(rx) = dmabuf_receiver.as_ref()
                            && (*dmabuf_stop_rx.borrow()
                                || dmabuf_failed.load(Ordering::Acquire)
                                || rx.was_rejected())
                        {
                            info!("Closing vr-dmabuf.sock and falling back to SHM v2");
                            dmabuf_receiver = None;
                            next_tick = Instant::now();
                        }
                        if let Some(rx) = dmabuf_receiver.as_mut() {
                            let timeout_ms = if rx.is_connected() { 50 } else { 0 };
                            if let Some(df) = rx.poll_next(timeout_ms) {
                                let (snap, capture_ns, pose_hdr, pose_ts, left_gaze, right_gaze) =
                                    sample_pose(&mut logged_first_pose, &mut last_hmd_active, &mut last_hmd_pos);
                                let meta_ts = if df.timestamp_ns > 0 {
                                    df.timestamp_ns
                                } else {
                                    capture_ns
                                };
                                let (frame_pose, frame_pose_ts) = if let Some(p) = df.pose {
                                    (
                                        PoseHeader {
                                            orientation: p.orientation,
                                            position: p.position,
                                        },
                                        if p.timestamp_ns > 0 {
                                            p.timestamp_ns
                                        } else {
                                            pose_ts
                                        },
                                    )
                                } else {
                                    (pose_hdr, pose_ts)
                                };
                                let lg = sanitize_gaze(df.left_gaze, left_gaze);
                                let rg = sanitize_gaze(df.right_gaze, right_gaze);
                                if left_raw_tx.capacity() > 0 && right_raw_tx.capacity() > 0 {
                                    let fidx = if df.frame_index > 0 {
                                        df.frame_index
                                    } else {
                                        let next = pair_frame_index;
                                        pair_frame_index = pair_frame_index.wrapping_add(1).max(1);
                                        next
                                    };
                                    if let Some(ref sfd) = df.sync_fd {
                                        use std::os::fd::AsRawFd;
                                        crate::vr::steamvr_bridge::import_dmabuf_write_sync_fd(
                                            df.set.fds[df.slot].as_raw_fd(),
                                            sfd.as_raw_fd(),
                                        );
                                    }
                                    let capture_ms = now_ms();
                                    let captured_at = Some(Instant::now());
                                    if let Some((left_slot, right_slot)) = shm_encoder::reserve_raw_pair(&left_raw_tx, &right_raw_tx) {
                                        left_slot.send((
                                            shm_encoder::RawEyeFrame::Dmabuf {
                                                set: Arc::clone(&df.set),
                                                slot: df.slot,
                                                lease: Arc::clone(&df.lease),
                                            },
                                            FramePoseMeta {
                                                frame_index: fidx,
                                                pose: frame_pose,
                                                pose_ts: frame_pose_ts,
                                                capture_ns: meta_ts,
                                                capture_ms,
                                                captured_at,
                                                gaze: lg,
                                            },
                                        ));
                                        right_slot.send((
                                            shm_encoder::RawEyeFrame::Dmabuf {
                                                set: Arc::clone(&df.set),
                                                slot: df.slot,
                                                lease: Arc::clone(&df.lease),
                                            },
                                            FramePoseMeta {
                                                frame_index: fidx,
                                                pose: frame_pose,
                                                pose_ts: frame_pose_ts,
                                                capture_ns: meta_ts,
                                                capture_ms,
                                                captured_at,
                                                gaze: rg,
                                            },
                                        ));
                                    }
                                    hub.steamvr_frames_captured.fetch_add(1, Ordering::Relaxed);
                                    stat_shm_frames += 1;
                                }
                                last_shm_frame_at = Instant::now();
                                if last_stat_at.elapsed() >= Duration::from_secs(5) {
                                    debug!(
                                        shm_frames_5s = stat_shm_frames,
                                        hmd_active = snap.hmd_active,
                                        hmd_pos = ?snap.hmd_position,
                                        dmabuf = true,
                                        "{}",
                                        crate::i18n::tr("VR capture stats", "VR 采集统计")
                                    );
                                    stat_shm_frames = 0;
                                    last_stat_at = Instant::now();
                                }
                                continue;
                            }
                            if rx.was_rejected() {
                                info!("DMA-BUF receiver rejected by driver/consumer; switching to SHM v2");
                                dmabuf_receiver = None;
                                next_tick = Instant::now();
                            } else if rx.is_connected() {
                                // Stay event-driven on vr-dmabuf.sock while connected.
                                continue;
                            }
                        }
                    }

                    let mut pushed_real = false;
                    // Do not memcpy tens of MiB and then discover that the pair
                    // cannot enter the raw queues. Check SHM sequence first to avoid
                    // reserving/acquiring buffers on miss polls. Only synthesize when
                    // a real read was tried.
                    let mut checked_shm = shm_reader.is_none();
                    let eye_bytes = w.saturating_mul(h).saturating_mul(4);
                    if let Some(reader) = shm_reader.as_mut() {
                        if !reader.has_new_frame() {
                            checked_shm = true;
                        } else if let Some((left_slot, right_slot)) = shm_encoder::reserve_raw_pair(&left_raw_tx, &right_raw_tx) {
                            checked_shm = true;
                            let mut left_rgba = shm_pool.acquire_for(eye_bytes);
                            let mut right_rgba = shm_pool.acquire_for(eye_bytes);
                            if let Some((shm_ts, shm_lg, shm_rg, shm_pose)) = reader.try_read_stereo_rgba_into(
                                w, h, left_rgba.bytes_mut(), right_rgba.bytes_mut(),
                            ) {
                                let (_snap, capture_ns, pose_hdr, pose_ts, left_gaze, right_gaze) =
                                    sample_pose(&mut logged_first_pose, &mut last_hmd_active, &mut last_hmd_pos);
                                let meta_ts = if shm_ts > 0 { shm_ts } else { capture_ns };
                                let (frame_pose, frame_pose_ts) = if let Some(p) = shm_pose {
                                    (
                                        PoseHeader {
                                            orientation: p.orientation,
                                            position: p.position,
                                        },
                                        if p.timestamp_ns > 0 {
                                            p.timestamp_ns
                                        } else {
                                            pose_ts
                                        },
                                    )
                                } else {
                                    (pose_hdr, pose_ts)
                                };
                                let lg = sanitize_gaze(shm_lg, left_gaze);
                                let rg = sanitize_gaze(shm_rg, right_gaze);
                                let fidx = pair_frame_index;
                                pair_frame_index = pair_frame_index.wrapping_add(1).max(1);
                                let capture_ms = now_ms();
                                let captured_at = Some(Instant::now());
                                left_slot.send((
                                    shm_encoder::RawEyeFrame::Shm(left_rgba),
                                    FramePoseMeta {
                                        frame_index: fidx,
                                        pose: frame_pose,
                                        pose_ts: frame_pose_ts,
                                        capture_ns: meta_ts,
                                        capture_ms,
                                        captured_at,
                                        gaze: lg,
                                    },
                                ));
                                right_slot.send((
                                    shm_encoder::RawEyeFrame::Shm(right_rgba),
                                    FramePoseMeta {
                                        frame_index: fidx,
                                        pose: frame_pose,
                                        pose_ts: frame_pose_ts,
                                        capture_ns: meta_ts,
                                        capture_ms,
                                        captured_at,
                                        gaze: rg,
                                    },
                                ));
                                hub.steamvr_frames_captured.fetch_add(1, Ordering::Relaxed);
                                stat_shm_frames += 1;
                                last_shm_frame_at = Instant::now();
                                pushed_real = true;
                            }
                        }
                    }
                    if last_stat_at.elapsed() >= Duration::from_secs(5) {
                        debug!(
                            shm_frames_5s = stat_shm_frames,
                            hmd_active = last_hmd_active,
                            hmd_pos = ?last_hmd_pos,
                            "{}",
                            crate::i18n::tr("VR capture stats", "VR 采集统计")
                        );
                        stat_shm_frames = 0;
                        last_stat_at = Instant::now();
                    }

                    if checked_shm && !pushed_real
                        && frame_source != VrFrameSource::SteamVrOnly
                        && last_shm_frame_at.elapsed() > SHM_IDLE_SYNTHETIC_FALLBACK
                        && let Some((left_slot, right_slot)) = shm_encoder::reserve_raw_pair(&left_raw_tx, &right_raw_tx) {
                            let (snap, capture_ns, pose_hdr, pose_ts, left_gaze, right_gaze) =
                                sample_pose(&mut logged_first_pose, &mut last_hmd_active, &mut last_hmd_pos);
                            let fidx = pair_frame_index;
                            pair_frame_index = pair_frame_index.wrapping_add(1).max(1);
                            let mut left_rgba = shm_pool.acquire_for(eye_bytes);
                            let mut right_rgba = shm_pool.acquire_for(eye_bytes);
                            render_vr_horizon_frame(w, h, &snap.hmd_orientation, -0.5, frame_no, left_rgba.bytes_mut());
                            render_vr_horizon_frame(w, h, &snap.hmd_orientation, 0.5, frame_no, right_rgba.bytes_mut());
                            let capture_ms = now_ms();
                            let captured_at = Some(Instant::now());
                            left_slot.send((
                                shm_encoder::RawEyeFrame::Shm(left_rgba),
                                FramePoseMeta {
                                    frame_index: fidx,
                                    pose: pose_hdr,
                                    pose_ts,
                                    capture_ns,
                                    capture_ms,
                                    captured_at,
                                    gaze: left_gaze,
                                },
                            ));
                            right_slot.send((
                                shm_encoder::RawEyeFrame::Shm(right_rgba),
                                FramePoseMeta {
                                    frame_index: fidx,
                                    pose: pose_hdr,
                                    pose_ts,
                                    capture_ns,
                                    capture_ms,
                                    captured_at,
                                    gaze: right_gaze,
                                },
                            ));
                        }

                    if pushed_real {
                        frame_no = frame_no.wrapping_add(1);
                        next_tick = Instant::now();
                    } else if shm_reader.is_some()
                        && last_shm_frame_at.elapsed() <= SHM_IDLE_SYNTHETIC_FALLBACK
                    {
                        frame_timer.wait_until(Instant::now() + SHM_MISS_POLL_INTERVAL);
                    } else {
                        frame_no = frame_no.wrapping_add(1);
                        next_tick += frame_interval;
                        let now = Instant::now();
                        if next_tick > now {
                            frame_timer.wait_until(next_tick);
                        } else {
                            next_tick = now;
                        }
                    }
                }
                debug!("{}", crate::i18n::tr("VR stereo SHM fallback producer thread exited", "VR 双眼共享内存后备生产线程已退出"));
            });
    });
}

pub(in crate::vr::session) fn fallback_rate_due(current: u32, next: u32, elapsed: Duration) -> bool {
    next != current && elapsed >= Duration::from_secs(if next < current { 1 } else { 4 })
}

/// Fast CPU procedural stereo VR sky/grid renderer reacting to real-time HMD yaw & pitch.
pub(in crate::vr::session) fn render_vr_horizon_frame(
    width: usize,
    height: usize,
    quat: &[f32; 4],
    eye_offset: f32,
    frame_no: u32,
    rgba: &mut Vec<u8>,
) {
    let [qx, qy, qz, qw] = *quat;
    let sinp = (2.0 * (qw * qx - qy * qz)).clamp(-1.0, 1.0);
    let pitch = sinp.asin();
    let yaw = (2.0 * (qw * qy + qx * qz)).atan2(1.0 - 2.0 * (qx * qx + qy * qy));

    let horizon_y = ((0.5 + pitch * 0.45) * height as f32) as i32;
    let yaw_px = ((yaw * 220.0 + eye_offset * 40.0) as i32).rem_euclid(128);
    let pulse = ((frame_no % 120) as i32 - 60).unsigned_abs() as u8;

    rgba.resize(width * height * 4, 255);
    for y in 0..height {
        let row_off = y * width * 4;
        let is_sky = (y as i32) < horizon_y;
        let is_horizon = ((y as i32) - horizon_y).abs() <= 2;
        for x in 0..width {
            let px = row_off + x * 4;
            rgba[px + 3] = 255; // pooled buffers may have come from a real capture
            if is_horizon {
                rgba[px] = 255;
                rgba[px + 1] = 210;
                rgba[px + 2] = 60;
            } else if is_sky {
                let g = ((y * 120) / height.max(1)) as u8;
                rgba[px] = 18;
                rgba[px + 1] = 40 + g / 2;
                rgba[px + 2] = 90 + g;
            } else {
                let gx = ((x as i32 + yaw_px) & 63) < 3;
                let gy = (((y as i32 - horizon_y) * 2) & 63) < 3;
                if gx || gy {
                    rgba[px] = 40 + pulse;
                    rgba[px + 1] = 200;
                    rgba[px + 2] = 180;
                } else {
                    rgba[px] = 22;
                    rgba[px + 1] = 28;
                    rgba[px + 2] = 36;
                }
            }
        }
    }
}
