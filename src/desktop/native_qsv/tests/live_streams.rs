use super::*;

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
            Capture::open_qsv(&output, fps, device.as_deref().unwrap(), true, mode.tiled, cfg.tuning)?;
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
            (1..=3).contains(&encoder.bindings),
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
            Capture::open_qsv(&output, fps, device.as_deref().unwrap(), true, mode.tiled, cfg.tuning)?;
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            ensure!(Instant::now() < deadline, "replacement capture timed out");
            encoder.sync_slot(replacement.next_slot())?;
            if let Some(frame) =
                replacement.next_qsv_fenced(Duration::from_millis(10), |slot| encoder.sync_slot(slot))?
            {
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
