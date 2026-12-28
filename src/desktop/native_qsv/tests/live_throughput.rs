use super::*;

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
