use super::*;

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
    if std::env::var_os("PICO_QSV_TILED").is_none() {
        cfg.tuning.intel_tiled_dmabuf = false;
        assert!(!fast_mode_for(&cfg, 0, 1).tiled);
        cfg.tuning.intel_tiled_dmabuf = true;
        assert!(fast_mode_for(&cfg, 0, 1).tiled);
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
