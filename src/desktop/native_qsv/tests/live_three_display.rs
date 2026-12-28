use super::*;

#[test]
#[ignore = "benchmarks 3 concurrent native Intel QSV desktop streams at full display rates"]
fn live_qsv_three_display_full_speed() -> Result<()> {
    use crate::desktop::gbm::{
        DRM_FORMAT_XRGB8888, GbmDevice, I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED,
    };
    use crate::proto::ps_rpc::package_config::PackageType;
    use std::os::fd::AsFd;

    struct DispSpec {
        name: &'static str,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        rot: u32,
        fps: u32,
        kbps: u32,
        ten_bit: bool,
    }
    struct DispStat {
        name: &'static str,
        target_fps: u32,
        tile_cols: u32,
        fps: f64,
        p50_us: u128,
        p95_us: u128,
        p99_us: u128,
        max_us: u128,
        vpp_p95_us: u128,
        enc_p95_us: u128,
        over_budget: usize,
        over_25ms: usize,
    }

    let (_, device) =
        crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
    let node = device.as_deref().context("missing Intel render node")?;

    let scenarios: [(&str, bool, [DispSpec; 3]); 4] = [
        (
            "PICO-RES HEVC 8-bit (60/120/165)",
            true,
            [
                DispSpec { name: "DP-1", src_w: 1920, src_h: 1200, dst_w: 900, dst_h: 1440, rot: 1, fps: 60, kbps: 15_000, ten_bit: false },
                DispSpec { name: "HDMI-A-1", src_w: 2560, src_h: 1600, dst_w: 1728, dst_h: 1080, rot: 0, fps: 120, kbps: 20_000, ten_bit: false },
                DispSpec { name: "eDP-1", src_w: 2560, src_h: 1600, dst_w: 1728, dst_h: 1080, rot: 0, fps: 165, kbps: 20_000, ten_bit: false },
            ],
        ),
        (
            "PICO-RES HEVC 10-bit P010 (60/120/165)",
            true,
            [
                DispSpec { name: "DP-1", src_w: 1920, src_h: 1200, dst_w: 900, dst_h: 1440, rot: 1, fps: 60, kbps: 15_000, ten_bit: true },
                DispSpec { name: "HDMI-A-1", src_w: 2560, src_h: 1600, dst_w: 1728, dst_h: 1080, rot: 0, fps: 120, kbps: 20_000, ten_bit: true },
                DispSpec { name: "eDP-1", src_w: 2560, src_h: 1600, dst_w: 1728, dst_h: 1080, rot: 0, fps: 165, kbps: 20_000, ten_bit: true },
            ],
        ),
        (
            "FULL-RES HEVC 8-bit (60/120/90)",
            true,
            [
                DispSpec { name: "DP-1", src_w: 1920, src_h: 1200, dst_w: 1200, dst_h: 1920, rot: 1, fps: 60, kbps: 15_000, ten_bit: false },
                DispSpec { name: "HDMI-A-1", src_w: 2560, src_h: 1600, dst_w: 2560, dst_h: 1600, rot: 0, fps: 120, kbps: 25_000, ten_bit: false },
                DispSpec { name: "eDP-1", src_w: 2560, src_h: 1600, dst_w: 2560, dst_h: 1600, rot: 0, fps: 90, kbps: 20_000, ten_bit: false },
            ],
        ),
        (
            "FULL-RES HEVC 8-bit max (60/120/165)",
            false,
            [
                DispSpec { name: "DP-1", src_w: 1920, src_h: 1200, dst_w: 1200, dst_h: 1920, rot: 1, fps: 60, kbps: 15_000, ten_bit: false },
                DispSpec { name: "HDMI-A-1", src_w: 2560, src_h: 1600, dst_w: 2560, dst_h: 1600, rot: 0, fps: 120, kbps: 25_000, ten_bit: false },
                DispSpec { name: "eDP-1", src_w: 2560, src_h: 1600, dst_w: 2560, dst_h: 1600, rot: 0, fps: 165, kbps: 25_000, ten_bit: false },
            ],
        ),
    ];

    let prev_active = ACTIVE_QSV_STREAMS.load(Ordering::Acquire);
    let _active_guards = [
        ActiveQsvGuard::enter(),
        ActiveQsvGuard::enter(),
        ActiveQsvGuard::enter(),
    ];
    let active_count = ACTIVE_QSV_STREAMS.load(Ordering::Acquire);
    assert_eq!(active_count, prev_active + 3);

    for (label, enforce, specs) in scenarios {
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let stats: Vec<DispStat> = std::thread::scope(|scope| {
            let handles: Vec<_> = specs
                .iter()
                .enumerate()
                .map(|(ch_idx, sp)| {
                    let barrier = Arc::clone(&barrier);
                    let dev = device.clone();
                    scope.spawn(move || -> Result<DispStat> {
                        let gbm = GbmDevice::open_path(node)?;
                        let cfg = VideoEncoderConfig {
                            width: sp.dst_w,
                            height: sp.dst_h,
                            device: dev,
                            fps: sp.fps,
                            bitrate_kbps: sp.kbps,
                            codec: VideoCodecType::KH265,
                            bit_depth_10: sp.ten_bit,
                            ..Default::default()
                        };
                        let mode = fast_mode_for(&cfg, 0, active_count);
                        let bos = [0u64, 1].map(|_| {
                            if mode.tiled {
                                gbm.alloc_with_modifiers(
                                    sp.src_w,
                                    sp.src_h,
                                    DRM_FORMAT_XRGB8888,
                                    &[I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED],
                                )
                                .or_else(|_| gbm.alloc_linear(sp.src_w, sp.src_h, DRM_FORMAT_XRGB8888))
                            } else {
                                gbm.alloc_linear(sp.src_w, sp.src_h, DRM_FORMAT_XRGB8888)
                            }
                        });
                        let bo0 = bos[0].as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
                        let bo1 = bos[1].as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
                        let bos_ref = [bo0, bo1];

                        let mut encoder = Encoder::open(
                            &cfg,
                            0,
                            sp.rot,
                            mode.low_power,
                            mode.tile_cols,
                        )?;
                        let (ctrl, _) = mpsc::channel(1);
                        let (tx, mut rx) = mpsc::channel(32);
                        let sender = PeerSender::new(ctrl, tx, "bench".into(), false);
                        let ch = Arc::new(AtomicU8::new((ch_idx + 3) as u8));
                        let (_quit, stop) = watch::channel(false);
                        let mut pipeline = Some(Pipeline::start(
                            &encoder,
                            sender,
                            ch,
                            stop,
                            VideoPacketFormat {
                                kind: PackageType::KRaw,
                                legacy_dynamic: false,
                            },
                            VideoCodecType::KH265,
                            1,
                        )?);

                        let interval =
                            Duration::from_nanos(1_000_000_000 / u64::from(sp.fps));
                        let budget_us = 1_000_000 / u128::from(sp.fps);
                        let duration = Duration::from_secs(3);
                        let mut lats = Vec::with_capacity((sp.fps as usize) * 4);
                        let mut vpps = Vec::with_capacity((sp.fps as usize) * 4);
                        let mut encs = Vec::with_capacity((sp.fps as usize) * 4);
                        let mut in_flight_submit: Option<Instant> = None;
                        let mut seen_keyframe = false;

                        barrier.wait();
                        let start = Instant::now();
                        let mut idx = 0u64;
                        while start.elapsed() < duration {
                            let due = start + interval.mul_f64(idx as f64);
                            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                                std::thread::sleep(wait);
                            }
                            let f_start = Instant::now();
                            let slot = (idx & 1) as usize;
                            encoder.sync_slot(slot)?;
                            let bo = bos_ref[slot];
                            let frame = QsvFrame {
                                slot,
                                allocation: (slot as u64) + 1,
                                fd: bo.fd.as_fd(),
                                width: sp.src_w,
                                height: sp.src_h,
                                stride: bo.stride,
                                fourcc: DRM_FORMAT_XRGB8888,
                                modifier: bo.modifier,
                            };
                            let vpp_t0 = Instant::now();
                            let surf = encoder.vpp(&frame)?;
                            let vpp_us = vpp_t0.elapsed().as_micros();

                            if let Some(prev_t0) = in_flight_submit.take() {
                                let done = pipeline.as_ref().unwrap().wait()?;
                                ensure!(done.produced, "{} dropped frame", sp.name);
                                lats.push(done.finished_at.saturating_duration_since(prev_t0).as_micros());
                                encs.push(u128::from(done.encode_us));
                            }
                            vpps.push(vpp_us);
                            pipeline.as_ref().unwrap().submit(EncodeJob {
                                captured_at: Instant::now(),
                                surface: Some(surf),
                                channel: (ch_idx + 3) as u8,
                                idr: idx == 0,
                                fps: sp.fps,
                                vpp_us: vpp_us as u64,
                            })?;
                            in_flight_submit = Some(f_start);
                            while let Ok(pkt) = rx.try_recv() {
                                if is_desktop_keyframe_au(VideoCodecType::KH265, &pkt.payload) {
                                    seen_keyframe = true;
                                }
                            }
                            idx += 1;
                        }
                        if let Some(prev_t0) = in_flight_submit.take() {
                            let done = pipeline.as_ref().unwrap().wait()?;
                            ensure!(done.produced, "{} dropped final frame", sp.name);
                            lats.push(done.finished_at.saturating_duration_since(prev_t0).as_micros());
                            encs.push(u128::from(done.encode_us));
                        }
                        while let Ok(pkt) = rx.try_recv() {
                            if is_desktop_keyframe_au(VideoCodecType::KH265, &pkt.payload) {
                                seen_keyframe = true;
                            }
                        }
                        ensure!(seen_keyframe, "{} produced no keyframe", sp.name);
                        let elapsed = start.elapsed().as_secs_f64();
                        let _ = pipeline.take().unwrap().finish();

                        let frames = lats.len();
                        let over_budget = lats.iter().filter(|&&us| us > budget_us).count();
                        let over_25ms = lats.iter().filter(|&&us| us > 25_000).count();
                        lats.sort_unstable();
                        vpps.sort_unstable();
                        encs.sort_unstable();
                        Ok(DispStat {
                            name: sp.name,
                            target_fps: sp.fps,
                            tile_cols: mode.tile_cols,
                            fps: frames as f64 / elapsed,
                            p50_us: lats[frames * 50 / 100],
                            p95_us: lats[frames * 95 / 100],
                            p99_us: lats[frames * 99 / 100],
                            max_us: lats[frames - 1],
                            vpp_p95_us: vpps[vpps.len() * 95 / 100],
                            enc_p95_us: encs[encs.len() * 95 / 100],
                            over_budget,
                            over_25ms,
                        })
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Result<Vec<_>>>()
        })?;

        let strict = std::env::var_os("PICO_QSV_STRICT_LATENCY").is_some_and(|v| v == "1");
        eprintln!("\n=== {label} ===");
        for st in &stats {
            eprintln!(
                "  {:8} tgt={:3} tile={} | fps={:6.2} | lat(ms) p50={:.2} p95={:.2} p99={:.2} max={:.2} | vpp95={:.2} enc95={:.2} | >bgt={} >25ms={}",
                st.name,
                st.target_fps,
                st.tile_cols,
                st.fps,
                st.p50_us as f64 / 1000.0,
                st.p95_us as f64 / 1000.0,
                st.p99_us as f64 / 1000.0,
                st.max_us as f64 / 1000.0,
                st.vpp_p95_us as f64 / 1000.0,
                st.enc_p95_us as f64 / 1000.0,
                st.over_budget,
                st.over_25ms,
            );
        }
        for st in &stats {
            ensure!(
                st.tile_cols == 0,
                "{label} {}: expected multi-display tile_cols=0, got {}",
                st.name,
                st.tile_cols
            );
            ensure!(
                st.max_us <= 60_000,
                "{label} {}: max_us {} > 60000",
                st.name,
                st.max_us
            );
            if enforce {
                let ratio = if strict {
                    0.98
                } else if st.target_fps >= 165 {
                    0.85
                } else {
                    0.95
                };
                let min_fps = f64::from(st.target_fps) * ratio;
                ensure!(
                    st.fps >= min_fps,
                    "{label} {}: fps {:.2} < {:.2}",
                    st.name,
                    st.fps,
                    min_fps
                );
                if strict {
                    ensure!(
                        st.p95_us <= 12_000,
                        "{label} {}: p95_us {} > 12000",
                        st.name,
                        st.p95_us
                    );
                    ensure!(
                        st.max_us <= 25_000,
                        "{label} {}: max_us {} > 25000",
                        st.name,
                        st.max_us
                    );
                }
            }
        }
    }
    Ok(())
}
