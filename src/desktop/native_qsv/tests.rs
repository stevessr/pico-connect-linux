use super::*;

mod tests {
    #[test]
    fn main10_trial_requires_sustained_pressure_and_a_clear_win() {
        for (trial_cost, winner) in [(7000, 0), (8500, 2), (11000, 2)] {
            let mut trial = TileTrial::default();
            for cost in [9000, 2000, 9000] {
                for _ in 0..128 { trial.observe(2, cost, 10000); }
                assert_eq!(trial.desired(), 2);
            }
            for _ in 0..128 { trial.observe(2, 9000, 10000); }
            assert_eq!(trial.desired(), 0);
            for _ in 0..256 { trial.observe(2, 100, 10000); }
            assert_eq!(trial.winner, None);
            for _ in 0..256 { trial.observe(0, trial_cost, 10000); }
            assert_eq!(trial.winner, Some(winner));
            for _ in 0..512 { trial.observe(winner, 20000, 10000); }
            assert_eq!(trial.desired(), winner);
        }
    }

    #[test]
    fn completion_wait_preserves_capture_and_replacement_deadlines() {
        let period = Duration::from_nanos(6_060_606);
        assert_eq!(completion_budget(None, period, None), Duration::ZERO);
        assert_eq!(completion_budget(None, period, Some(period)), Duration::from_millis(5));
        assert_eq!(completion_budget(None, period, Some(Duration::from_micros(477))), Duration::from_micros(477));
        assert_eq!(completion_budget(Some(period), period, None), Duration::ZERO);
        assert_eq!(completion_budget(Some(Duration::from_millis(6)), period, None), Duration::from_nanos(60_606));
    }

    use super::*;

    #[test]
    fn qsv_165hz_submit_prefers_completed_copy_without_waiting_for_damage() -> Result<()> {
        let start = Instant::now();
        let period = Duration::from_nanos(1_000_000_000 / 165);
        let mut stats = CadenceStats::new();
        // Writer stalls for two refreshes. A newer copy is already ready.
        let old = (1, 80, start);
        let latest = (3, 90, start + 2 * period);
        let selected = select_for_submit(&mut stats, old, true, |timeout| {
            assert_eq!(timeout, 0);
            Ok(Some(latest))
        })?;
        assert_eq!(selected, latest);
        // Queue clears on a static display: retain the final edit.
        let last = (4, 100, start + 3 * period);
        let retained = select_for_submit(&mut stats, last, true, |timeout| {
            assert_eq!(timeout, 0);
            Ok(None)
        })?;
        assert_eq!(retained, last);
        let unpolled = select_for_submit(&mut stats, last, false, |_| panic!("no copy issued"))?;
        assert_eq!(unpolled, last);
        assert_eq!((stats.replaced_at_submit, stats.replaced, stats.fresh), (1, 1, 1));
        // The recovery barrier and PTS continue to apply to the selected input.
        let mut order = PacketOrder::default();
        order.submit(7, true, selected.2)?;
        order.submit(7, false, retained.2)?;
        assert_eq!(order.complete(0, true)?.unwrap().captured_at, latest.2);
        assert_eq!(order.complete(1, false)?.unwrap().captured_at, last.2);
        Ok(())
    }

    #[test]
    fn delayed_qsv_recovery_keeps_original_capture_and_blocks_stale_aus() -> Result<()> {
        let t = Instant::now();
        let mut order = PacketOrder::default();
        order.submit(3, true, t).unwrap(); // EAGAIN
        order.submit(3, false, t + Duration::from_millis(8)).unwrap();
        let first = order.complete(0, true)?.unwrap();
        assert_eq!((first.channel, first.captured_at, first.idr), (3, t, true));
        let mut stats = CadenceStats::new();
        stats.record_packet(first, t + Duration::from_millis(12), true);
        assert_eq!(stats.source_to_queue_max_us, 12_000);
        order.submit(5, true, t + Duration::from_millis(16)).unwrap();
        // Old P returned from the forced-IDR call: neither mislabel nor fail.
        assert!(order.complete(1, false)?.is_none());
        order.submit(5, true, t + Duration::from_millis(24)).unwrap();
        let recovery = order.complete(2, true)?.unwrap();
        assert_eq!((recovery.channel, recovery.pts), (5, 2));
        assert!(order.complete(3, false).is_err());
        Ok(())
    }

    #[test]
    fn delayed_qsv_recovery_rejects_missing_reordered_and_duplicate_pts() {
        for pts in [i64::MIN, 0, 2] {
            let mut order = PacketOrder::default();
            order.submit(3, true, Instant::now()).unwrap();
            order.complete(0, true).unwrap().unwrap();
            order.submit(3, false, Instant::now()).unwrap();
            assert!(order.complete(pts, false).is_err());
        }
    }

    #[tokio::test]
    async fn idle_wait_wakes_for_input_idr_stop_and_timer() {
        use std::{
            io::{Read, Write},
            os::{fd::AsFd, unix::net::UnixStream},
        };
        let (mut socket, mut peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let (quit, mut stop) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(1);
        let wait = Duration::from_secs(1);
        let (wake, ()) = tokio::join!(
            wait_idle(socket.as_fd(), &mut stop, &mut rx, wait, || false),
            async {
                tokio::task::yield_now().await;
                peer.write_all(b"x").unwrap();
            }
        );
        assert!(!wake.unwrap());
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"x");
        tx.send(()).await.unwrap();
        assert!(
            wait_idle(socket.as_fd(), &mut stop, &mut rx, wait, || false)
                .await
                .unwrap()
        );
        assert!(rx.try_recv().is_err());
        drop(tx);
        assert!(
            !wait_idle(
                socket.as_fd(),
                &mut stop,
                &mut rx,
                Duration::from_millis(1),
                || false
            )
            .await
            .unwrap()
        );
        quit.send(true).unwrap();
        assert!(
            !wait_idle(socket.as_fd(), &mut stop, &mut rx, wait, || false)
                .await
                .unwrap()
        );
        assert!(!stop.has_changed().unwrap());
    }

    #[test]
    fn failed_fast_mode_retries_once_unless_stopped() {
        let (tx, stop) = watch::channel(false);
        let fast = FastMode {
            low_power: true,
            tile_cols: 2,
            tiled: true,
        };
        let fallback = FastMode {
            low_power: false,
            tile_cols: 0,
            tiled: false,
        };
        let mut modes = Vec::new();
        let result = with_native_retry("test", fast, &stop, |mode| {
            modes.push(mode);
            anyhow::bail!("encoder failure")
        });
        assert!(result.is_err());
        assert_eq!(modes, [fast, fallback]);
        modes.clear();
        let missing = with_native_retry("test", fast, &stop, |mode| {
            modes.push(mode);
            Err(OutputUnavailable.into())
        });
        assert!(missing.unwrap_err().is::<OutputUnavailable>());
        assert_eq!(modes, [fast]);
        modes.clear();
        with_native_retry("test", fast, &stop, |mode| {
            modes.push(mode);
            tx.send(true).unwrap();
            anyhow::bail!("stopped")
        })
        .unwrap();
        assert_eq!(modes, [fast]);
    }

    #[test]
    fn hevc_prefers_low_power_and_dual_vdbox_tiling() {
        let mut cfg = VideoEncoderConfig {
            width: 1728,
            height: 1080,
            fps: 120,
            codec: VideoCodecType::KH265,
            ..Default::default()
        };
        assert!(prefer_low_power(&cfg));
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 1), 2);
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 2), 0);
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 3), 0);
        assert_eq!(tile_cols_for(&cfg, 0, true, 1, 1), 0);
        assert_eq!(tile_cols_for(&cfg, 0, false, 2, 1), 0);

        cfg.width = 480;
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 1), 0);
        assert_eq!(tile_cols_for(&cfg, 32, true, 2, 1), 2);

        cfg.width = 3840;
        cfg.height = 2160;
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 3), 2);

        cfg.width = 900;
        cfg.height = 1440;
        cfg.fps = 60;
        assert!(prefer_low_power(&cfg));
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 1), 2);
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 3), 0);

        cfg.codec = VideoCodecType::KH264;
        assert!(prefer_low_power(&cfg));
        assert_eq!(tile_cols_for(&cfg, 0, true, 2, 1), 0);

        if std::env::var_os("PICO_QSV_LOW_POWER").is_none() {
            cfg.codec = VideoCodecType::KH265;
            cfg.qsv_low_power = true;
            assert!(low_power_enabled(&cfg));
            assert_eq!(fast_mode_for(&cfg, 0, 1).low_power, true);
            cfg.qsv_low_power = false;
            assert!(!low_power_enabled(&cfg));
            let mode = fast_mode_for(&cfg, 0, 1);
            assert!(!mode.low_power);
            assert_eq!(mode.tile_cols, 0);
        }
    }

    #[test]
    fn accepts_240hz_and_rejects_unsupported_modes_before_device_open() {
        let mut cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            fps: 240,
            codec: VideoCodecType::KH264,
            device: Some("/not-a-device".into()),
            ..Default::default()
        };
        // Reaches device open instead of failing FPS validation
        let err = Encoder::open(&cfg, 0, 0, true, 0).err().unwrap().to_string();
        assert_ne!(err, "unsupported QSV mode");
        cfg.fps = 241;
        assert_eq!(
            Encoder::open(&cfg, 0, 0, true, 0).err().unwrap().to_string(),
            "unsupported QSV mode"
        );
        cfg.fps = 60;
        for (rotation, depth, codec) in [
            (4, false, VideoCodecType::KH264),
            (0, true, VideoCodecType::KH264),
            (0, false, VideoCodecType::KAv1),
        ] {
            cfg.bit_depth_10 = depth;
            cfg.codec = codec;
            assert_eq!(
                Encoder::open(&cfg, 0, rotation, false, 0)
                    .err()
                    .unwrap()
                    .to_string(),
                "unsupported QSV mode"
            );
        }
    }

    /// A real capture/encode/TCP writer and receiver, no headset or frame files.
    /// Compare the same static display with PICO_DESKTOP_DAMAGE=0 and =1.
    #[tokio::test]
    #[ignore = "needs Intel QSV and an active named Wayland output"]
    async fn live_qsv_loopback_profile() -> Result<()> {
        use crate::proto::ps_rpc::package_config::PackageType;
        use crate::transport::tcp::spawn_tcp_transport;
        use tokio::net::{TcpListener, TcpStream};

        let output = std::env::var("PICO_PROBE_OUTPUT")?;
        let (backend, device) = crate::media::gpu::resolve_gpu(
            crate::media::encoder::EncoderBackend::Qsv, None,
        )?;
        let cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            device,
            backend,
            fps: 60,
            bitrate_kbps: 4000,
            codec: VideoCodecType::KH265,
            bit_depth_10: true,
            ..Default::default()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let client = TcpStream::connect(addr).await?;
        let (socket, peer) = listener.accept().await?;
        let (sender, _incoming) = spawn_tcp_transport(socket, peer);
        let (_receiver, mut rx) = spawn_tcp_transport(client, addr);
        let (quit, stop) = watch::channel(false);
        let (_force, mut keys) = mpsc::channel(1);
        let worker = tokio::task::spawn_blocking(move || {
            let mut index = 1;
            run(&output, &cfg, 0, sender, Arc::new(AtomicU8::new(3)),
                VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: false },
                stop, &mut keys, &mut index)
        });
        let mut gaps = Vec::with_capacity(800);
        let mut last = None;
        let mut bytes = 0usize;
        let warm = Instant::now() + Duration::from_secs(2);
        let end = warm + Duration::from_secs(10);
        while let Ok(Some(pkt)) = tokio::time::timeout_at(end.into(), rx.recv()).await {
            let now = Instant::now();
            if pkt.channel != 3 || now < warm { continue; }
            bytes += pkt.payload.len();
            if let Some(prev) = last.replace(now) {
                gaps.push(now.duration_since(prev).as_micros());
            }
            if now >= end { break; }
        }
        let _ = quit.send(true);
        worker.await??;
        ensure!(!gaps.is_empty(), "no sustained loopback packets");
        gaps.sort_unstable();
        let pct = |n: usize| gaps[(gaps.len() * n).div_ceil(100) - 1];
        eprintln!("loopback 10s packets={} bytes={bytes} gap_us p50={} p95={} p99={} max={} over25ms={}",
            gaps.len() + 1, pct(50usize), pct(95), pct(99), gaps.last().unwrap(),
            gaps.iter().filter(|&&v| v > 25_000).count());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Intel QSV and an active named Wayland output"]
    async fn live_qsv_worker() -> Result<()> {
        use crate::proto::ps_rpc::package_config::PackageType;
        let output = std::env::var("PICO_PROBE_OUTPUT")?;
        let (backend, device) =
            crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
        let cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            device,
            backend,
            fps: 60,
            bitrate_kbps: 4000,
            codec: VideoCodecType::KH264,
            ..Default::default()
        };
        let (ctrl, _) = mpsc::channel(1);
        let (tx, mut rx) = mpsc::channel(8);
        let sender = PeerSender::new(ctrl, tx, "local probe".into(), false);
        let (quit, stop) = watch::channel(false);
        let (force, mut keyframes) = mpsc::channel(1);
        let worker = tokio::task::spawn_blocking(move || {
            let mut index = 1;
            run(
                &output,
                &cfg,
                0,
                sender,
                Arc::new(AtomicU8::new(3)),
                VideoPacketFormat {
                    kind: PackageType::KRaw,
                    legacy_dynamic: false,
                },
                stop,
                &mut keyframes,
                &mut index,
            )
        });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            let mut count = 0;
            while let Some(packet) = rx.recv().await {
                ensure!(packet.channel == 3, "wrong QSV channel");
                let key = is_desktop_keyframe_au(VideoCodecType::KH264, &packet.payload);
                if count == 0 {
                    ensure!(key, "missing initial IDR");
                }
                if count == 1 {
                    // Let a static screen enter the event-driven wait before
                    // requesting recovery. Drain already delivered packets.
                    let until = tokio::time::Instant::now() + Duration::from_millis(450);
                    while let Ok(Some(_)) = tokio::time::timeout_at(until, rx.recv()).await {}
                    force.send(()).await?;
                }
                if count >= 2 && key {
                    return Ok(());
                }
                count += 1;
            }
            anyhow::bail!("QSV stopped before recovery")
        })
        .await;
        let _ = quit.send(true);
        worker.await??;
        received?
    }

    #[test]
    #[ignore = "needs a named Wayland output and matching Intel render node"]
    fn live_qsv_dmabuf() -> Result<()> {
        let output = std::env::var("PICO_PROBE_OUTPUT")?;
        let fps = std::env::var("PICO_PROBE_FPS").map_or(Ok(60), |value| value.parse::<u32>())?;
        ensure!((15..=crate::refresh_rate::MAX_DESKTOP_FPS).contains(&fps), "probe fps outside QSV range");
        let (_, device) =
            crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
        let rotation = crate::desktop::capture::native_transform(
            &crate::desktop::backend::primary()
                .output_transform(&output)
                .context("transform")?,
        )
        .context("rotation")?;
        for (codec, bit_depth_10) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
        ] {
            let (width, height) = if rotation % 2 == 1 {
                (900, 1440)
            } else {
                (1728, 1080)
            };
            let cfg = VideoEncoderConfig {
                width,
                height,
                device: device.clone(),
                fps,
                bitrate_kbps: 4000,
                codec,
                bit_depth_10,
                ..Default::default()
            };
            let pad = 0;
            let mode = fast_mode(&cfg, pad);
            let mut cap =
                Capture::open_qsv(&output, fps, device.as_deref().unwrap(), true, mode.tiled)?;
            let mut encoder = Encoder::open(&cfg, pad, rotation, mode.low_power, mode.tile_cols)?;
            let start = Instant::now();
            let mut arrivals = Vec::new();
            let mut encode_times = Vec::new();
            let mut keys = 0;
            let mut requested = false;
            while start.elapsed() < Duration::from_secs(8) {
                let Some(frame) = cap.next_qsv_fenced(Duration::from_millis(10), |slot| encoder.sync_slot(slot))? else {
                    continue;
                };
                let force = !requested && arrivals.len() >= 75;
                requested |= force;
                let encode_start = Instant::now();
                if let Some(au) = encoder.encode(if force { None } else { Some(&frame) }, force)? {
                    encode_times.push(encode_start.elapsed().as_micros());
                    let key = is_desktop_keyframe_au(codec, au);
                    if arrivals.is_empty() || force {
                        assert!(key);
                    }
                    keys += usize::from(key);
                    arrivals.push(Instant::now());
                }
            }
            ensure!(
                (1..=2).contains(&encoder.bindings),
                "unexpected QSV rebinds: {}",
                encoder.bindings
            );
            ensure!(arrivals.len() > 80 && keys >= 2, "no sustained QSV stream");
            let mut gaps: Vec<_> = arrivals
                .windows(2)
                .map(|w| (w[1] - w[0]).as_micros())
                .collect();
            gaps.sort_unstable();
            encode_times.sort_unstable();
            eprintln!(
                "{output} {codec:?} ten_bit={bit_depth_10} {width}x{height}+{pad} DMA-BUF mode={mode:?} target={fps} fps={:.2} p95_us={} encode_p95_us={} encode_p99_us={} over_budget={}/{} over25ms={}/{} keys={keys}",
                arrivals.len() as f64 / start.elapsed().as_secs_f64(),
                gaps[gaps.len() * 95 / 100],
                encode_times[encode_times.len() * 95 / 100],
                encode_times[(encode_times.len() * 99).div_ceil(100) - 1],
                encode_times
                    .iter()
                    .filter(|&&n| n * u128::from(fps) > 1_000_000)
                    .count(),
                encode_times.len(),
                gaps.iter().filter(|&&n| n > 25000).count(),
                gaps.len()
            );
            // Recreate the capture with the same geometry and encoder. A reused
            // fd must not leave VPP sampling the retired desktop allocation.
            let initial_bindings = encoder.bindings;
            drop(cap);
            let mut replacement =
                Capture::open_qsv(&output, fps, device.as_deref().unwrap(), true, mode.tiled)?;
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                ensure!(Instant::now() < deadline, "replacement capture timed out");
                encoder.sync_slot(replacement.next_slot())?;
                if let Some(frame) = replacement.next_qsv(10)? {
                    let au = encoder
                        .encode(Some(&frame), true)?
                        .context("missing rebind IDR")?;
                    ensure!(is_desktop_keyframe_au(codec, au), "rebind did not produce an IDR");
                    assert!(encoder.bindings > initial_bindings);
                    break;
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "benchmarks native Intel QSV VPP+encode throughput directly on local GPU"]
    fn live_qsv_throughput() -> Result<()> {
        use crate::desktop::gbm::{
            DRM_FORMAT_XRGB8888, GbmDevice, I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED,
        };
        use crate::proto::ps_rpc::package_config::PackageType;
        use std::os::fd::AsFd;

        let (_, device) =
            crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
        let node = device.as_deref().context("missing Intel render node")?;
        let gbm = GbmDevice::open_path(node)?;

        let cases = [
            ("1080p h264 nv12", 1920, 1080, 1920, 1080, 0, VideoCodecType::KH264, false, 120, 20_000),
            ("1080p hevc nv12", 1920, 1080, 1920, 1080, 0, VideoCodecType::KH265, false, 120, 20_000),
            ("1080p hevc p010", 1920, 1080, 1920, 1080, 0, VideoCodecType::KH265, true, 120, 20_000),
            ("rot90 900x1440 hevc", 1440, 900, 900, 1440, 1, VideoCodecType::KH265, false, 120, 4_000),
            ("1440p hevc nv12", 2560, 1440, 2560, 1440, 0, VideoCodecType::KH265, false, 120, 20_000),
            ("4k hevc nv12", 3840, 2160, 3840, 2160, 0, VideoCodecType::KH265, false, 120, 20_000),
        ];

        for (label, src_w, src_h, width, height, rotation, codec, bit_depth_10, fps, bitrate_kbps) in
            cases
        {
            let cfg = VideoEncoderConfig {
                width,
                height,
                device: device.clone(),
                fps,
                bitrate_kbps,
                codec,
                bit_depth_10,
                ..Default::default()
            };
            let mode = fast_mode(&cfg, 0);
            let bos = [0u64, 1].map(|_| {
                if mode.tiled {
                    gbm.alloc_with_modifiers(
                        src_w,
                        src_h,
                        DRM_FORMAT_XRGB8888,
                        &[I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED],
                    )
                    .or_else(|_| gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888))
                } else {
                    gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888)
                }
            });
            let bo0 = bos[0].as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
            let bo1 = bos[1].as_ref().map_err(|e| anyhow::anyhow!("{e}"))?;
            let bos_ref = [bo0, bo1];

            // 1. Synchronous VPP + Encode (160 frames, forced IDR on cached repeat @75)
            let mut encoder = Encoder::open(&cfg, 0, rotation, mode.low_power, mode.tile_cols)?;
            let mut sync_times = Vec::with_capacity(160);
            let sync_start = Instant::now();
            for i in 0..160usize {
                let slot = i & 1;
                let fresh = i != 75;
                let idr = i == 0 || i == 75;
                let t0 = Instant::now();
                let au = if fresh {
                    encoder.sync_slot(slot)?;
                    let bo = bos_ref[slot];
                    let frame = QsvFrame {
                        slot,
                        allocation: (slot as u64) + 1,
                        fd: bo.fd.as_fd(),
                        width: src_w,
                        height: src_h,
                        stride: bo.stride,
                        fourcc: DRM_FORMAT_XRGB8888,
                        modifier: bo.modifier,
                    };
                    encoder.encode(Some(&frame), idr)?
                } else {
                    encoder.encode(None, idr)?
                }
                .context("missing sync AU")?;
                if idr {
                    ensure!(is_desktop_keyframe_au(codec, au), "{label}: sync forced IDR failed @ {i}");
                }
                sync_times.push(t0.elapsed().as_micros());
            }
            let sync_fps = 160.0 / sync_start.elapsed().as_secs_f64();
            sync_times.sort_unstable();

            // 2. Overlapped 2-thread VPP || QSV Encode (240 frames, forced IDR on cached repeat @120)
            let (ctrl, _) = mpsc::channel(1);
            let (tx, mut rx) = mpsc::channel(32);
            let sender = PeerSender::new(ctrl, tx, "bench".into(), false);
            let ch = Arc::new(AtomicU8::new(3));
            let (_quit, stop) = watch::channel(false);
            let mut enc2 = Encoder::open(&cfg, 0, rotation, mode.low_power, mode.tile_cols)?;
            let mut pipeline = Some(Pipeline::start(
                &enc2,
                sender,
                ch,
                stop,
                VideoPacketFormat {
                    kind: PackageType::KRaw,
                    legacy_dynamic: false,
                },
                codec,
                1,
            )?);
            let ovlp_start = Instant::now();
            let mut in_flight = false;
            let mut received = 0usize;
            for i in 0..240usize {
                let slot = i & 1;
                let fresh = i != 120;
                let idr = i == 0 || i == 120;
                let surf = if fresh {
                    enc2.sync_slot(slot)?;
                    let bo = bos_ref[slot];
                    let frame = QsvFrame {
                        slot,
                        allocation: (slot as u64) + 10,
                        fd: bo.fd.as_fd(),
                        width: src_w,
                        height: src_h,
                        stride: bo.stride,
                        fourcc: DRM_FORMAT_XRGB8888,
                        modifier: bo.modifier,
                    };
                    Some(enc2.vpp(&frame)?)
                } else {
                    None
                };
                if in_flight {
                    let done = pipeline.as_ref().unwrap().wait()?;
                    ensure!(done.produced, "{label}: missing overlapped packet");
                    received += 1;
                }
                pipeline.as_ref().unwrap().submit(EncodeJob {
                    captured_at: Instant::now(),
                    surface: surf,
                    channel: 3,
                    idr,
                    fps,
                    vpp_us: 0,
                })?;
                in_flight = true;
                while rx.try_recv().is_ok() {}
            }
            if in_flight {
                let done = pipeline.as_ref().unwrap().wait()?;
                ensure!(done.produced, "{label}: missing final overlapped packet");
                received += 1;
            }
            while rx.try_recv().is_ok() {}
            let next_idx = pipeline.take().unwrap().finish();
            ensure!(received == 240 && next_idx == 241, "{label}: packet count {received}");
            let ovlp_fps = 240.0 / ovlp_start.elapsed().as_secs_f64();

            eprintln!(
                "{label:22} mod=0x{:x} lp={} tile={} | sync={:6.1} fps (p95={:5} us) | overlap={:6.1} fps",
                bo0.modifier,
                mode.low_power,
                mode.tile_cols,
                sync_fps,
                sync_times[sync_times.len() * 95 / 100],
                ovlp_fps,
            );
        }
        Ok(())
    }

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
    #[test]
    #[ignore = "requires an Intel GPU with two HEVC Main QSV sessions"]
    fn live_native_vr_qsv_dmabuf_stereo() {
        use crate::desktop::gbm::{DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_LINEAR, GbmDevice};
        use crate::media::encoder::EncoderBackend;
        use std::os::fd::AsRawFd;

        let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Qsv, None).unwrap();
        let node = device.as_deref().unwrap();
        let cfg = VideoEncoderConfig {
            backend: EncoderBackend::Qsv,
            device: device.clone(),
            codec: VideoCodecType::KH265,
            width: 1472,
            height: 1472,
            fps: 90,
            bitrate_kbps: 30_000,
            ..Default::default()
        };

        let gbm = GbmDevice::open_path(node).unwrap();
        let bos = [0, 1].map(|_| gbm.alloc_linear(2944, 1472, DRM_FORMAT_ABGR8888).unwrap());
        let mut eyes = [0, 1].map(|_| VrQsv::open(&cfg).unwrap());
        for (eye, encoder) in eyes.iter_mut().enumerate() {
            let crop = if eye == 0 {
                (0, 0, 1472, 1472)
            } else {
                (1472, 0, 1472, 1472)
            };
            for (slot, bo) in bos.iter().enumerate() {
                encoder
                    .bind_dmabuf_slot(
                        slot,
                        bo.fd.as_raw_fd(),
                        2944,
                        1472,
                        bo.stride,
                        DRM_FORMAT_ABGR8888,
                        DRM_FORMAT_MOD_LINEAR,
                        crop,
                    )
                    .unwrap();
            }
        }
        let mut next = [0; 2];
        let mut vpp_releases = 0usize;
        for i in 0..16 {
            let slot = i & 1;
            let idr = i == 0 || i == 4;
            for (eye, encoder) in eyes.iter_mut().enumerate() {
                if let Some((pts, au)) = encoder
                    .encode_dmabuf_slot(slot, idr, || vpp_releases += 1)
                    .unwrap()
                {
                    assert_eq!(pts, next[eye]);
                    if pts == 0 || pts == 4 {
                        assert!(crate::media::encoder::is_vr_keyframe_au(cfg.codec, au));
                    }
                    next[eye] += 1;
                }
            }
        }
        assert_eq!(vpp_releases, 32);
        assert!(
            next.iter().all(|n| *n >= 9),
            "excessive buffering: {next:?}"
        );
    }
}

#[cfg(test)]
pub(in crate::desktop) fn bench_qsv_stream(
    label: &str,
    src_w: u32,
    src_h: u32,
    width: u32,
    height: u32,
    fps: u32,
    duration: Duration,
) -> Result<(f64, u64, u64, u64)> {
    use crate::desktop::gbm::{
        DRM_FORMAT_XRGB8888, GbmDevice, I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED,
    };
    use crate::proto::ps_rpc::package_config::PackageType;
    use std::os::fd::AsFd;

    let (_, device) =
        crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
    let node = device.as_deref().context("missing Intel render node")?;
    let gbm = GbmDevice::open_path(node)?;
    let cfg = VideoEncoderConfig {
        width,
        height,
        device: device.clone(),
        fps,
        bitrate_kbps: 20_000,
        codec: VideoCodecType::KH265,
        bit_depth_10: false,
        ..Default::default()
    };
    let mode = fast_mode(&cfg, 0);
    let bo0 = if mode.tiled {
        gbm.alloc_with_modifiers(src_w, src_h, DRM_FORMAT_XRGB8888, &[I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED])
            .or_else(|_| gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888))?
    } else {
        gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888)?
    };
    let bo1 = if mode.tiled {
        gbm.alloc_with_modifiers(src_w, src_h, DRM_FORMAT_XRGB8888, &[I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_Y_TILED])
            .or_else(|_| gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888))?
    } else {
        gbm.alloc_linear(src_w, src_h, DRM_FORMAT_XRGB8888)?
    };
    let bos_ref = [&bo0, &bo1];

    let (ctrl, _) = mpsc::channel(1);
    let (tx, mut rx) = mpsc::channel(32);
    let sender = PeerSender::new(ctrl, tx, "qsv-hybrid-bench".into(), false);
    let (_quit, stop) = watch::channel(false);
    let mut index = 1u32;
    let mut encoder = Encoder::open(&cfg, 0, 0, mode.low_power, mode.tile_cols)?;
    let mut pipeline = Some(Pipeline::start(
        &encoder,
        sender,
        Arc::new(AtomicU8::new(5)),
        stop,
        VideoPacketFormat {
            kind: PackageType::KDynamicExtension,
            legacy_dynamic: false,
        },
        VideoCodecType::KH265,
        index,
    )?);

    let interval = Duration::from_nanos(1_000_000_000 / u64::from(fps));
    let mut lats = Vec::with_capacity((fps as usize) * 4);
    let mut in_flight_submit: Option<Instant> = None;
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
            width: src_w,
            height: src_h,
            stride: bo.stride,
            fourcc: DRM_FORMAT_XRGB8888,
            modifier: bo.modifier,
        };
        let vpp_t0 = Instant::now();
        let surf = encoder.vpp(&frame)?;
        let vpp_us = vpp_t0.elapsed().as_micros();
        if let Some(prev_t0) = in_flight_submit.take() {
            let done = pipeline.as_ref().unwrap().wait()?;
            anyhow::ensure!(done.produced, "{label} dropped frame");
            lats.push(done.finished_at.saturating_duration_since(prev_t0).as_micros() as u64);
        }
        pipeline.as_ref().unwrap().submit(EncodeJob {
            captured_at: Instant::now(),
            surface: Some(surf),
            channel: 5,
            idr: idx == 0,
            fps,
            vpp_us: vpp_us as u64,
        })?;
        in_flight_submit = Some(f_start);
        while rx.try_recv().is_ok() {}
        idx += 1;
    }
    if let Some(prev_t0) = in_flight_submit.take() {
        let done = pipeline.as_ref().unwrap().wait()?;
        anyhow::ensure!(done.produced, "{label} dropped final frame");
        lats.push(done.finished_at.saturating_duration_since(prev_t0).as_micros() as u64);
    }
    while rx.try_recv().is_ok() {}
    let elapsed = start.elapsed().as_secs_f64();
    index = pipeline.take().unwrap().finish();
    let _ = index;
    lats.sort_unstable();
    let achieved = lats.len() as f64 / elapsed;
    let avg = lats.iter().sum::<u64>() / lats.len().max(1) as u64;
    let p95 = lats[lats.len() * 95 / 100];
    let max = *lats.last().unwrap_or(&0);
    eprintln!("{label} QSV: fps={achieved:.2} lat_avg_us={avg} p95_us={p95} max_us={max}");
    Ok((achieved, avg, p95, max))
}
