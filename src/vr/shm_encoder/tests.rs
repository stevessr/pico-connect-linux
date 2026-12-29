use super::*;
use std::{
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[test]
fn shm_pool_preserves_inflight_ownership_and_bounds_free_buffers() {
    let pool = Arc::new(ShmBufferPool::default());
    let mut first = pool.acquire();
    first.bytes_mut().resize(64, 17);
    let ptr = first.as_ptr();
    let mut second = pool.acquire();
    second.bytes_mut().resize(64, 29);
    assert_ne!(first.as_ptr(), second.as_ptr());
    assert!(first.iter().all(|&b| b == 17));
    drop(first);
    let mut reused = pool.acquire();
    assert_eq!(reused.as_ptr(), ptr);
    reused.bytes_mut().fill(3);
    assert!(second.iter().all(|&b| b == 29));
    drop(second);
    drop(reused);

    // Pool cap is 8 free buffers.
    let mut batch: Vec<_> = (0..10)
        .map(|i| {
            let mut b = pool.acquire();
            b.bytes_mut().resize(64, i as u8);
            b
        })
        .collect();
    batch.clear();
    assert_eq!(pool.free.lock().unwrap().len(), 8);

    // Oversized buffers (capacity > 2 * len) are dropped instead of returned.
    let pool2 = Arc::new(ShmBufferPool::default());
    let mut big = pool2.acquire();
    big.bytes_mut().reserve_exact(1024);
    big.bytes_mut().resize(64, 1);
    assert!(big.bytes_mut().capacity() > big.len() * 2);
    drop(big);
    assert_eq!(pool2.free.lock().unwrap().len(), 0);

    // Moderate downscale via acquire_for drops stale free buffers exceeding 1.25x target.
    let mut prev = pool2.acquire_for(1000);
    prev.bytes_mut().resize(1000, 7);
    drop(prev);
    assert_eq!(pool2.free.lock().unwrap().len(), 1);
    let mut smaller = pool2.acquire_for(600);
    assert_eq!(smaller.bytes_mut().capacity(), 0);
    smaller.bytes_mut().resize(600, 9);
    assert_eq!(pool2.free.lock().unwrap().len(), 0);
    drop(smaller);
    assert_eq!(pool2.free.lock().unwrap().len(), 1);

    let mut taken = pool.acquire();
    taken.bytes_mut().resize(128, 0);
    assert_eq!(taken.len(), 128);
}

#[test]
fn raw_pair_reservation_is_all_or_nothing() {
    let (lt, mut lr) = mpsc::channel::<u32>(1);
    let (rt, mut rr) = mpsc::channel::<u32>(1);
    rt.try_send(9).unwrap();
    assert!(reserve_raw_pair(&lt, &rt).is_none());
    assert_eq!(lt.capacity(), 1);
    assert!(lr.try_recv().is_err());
    assert_eq!(rr.try_recv().unwrap(), 9);
    let (l, r) = reserve_raw_pair(&lt, &rt).unwrap();
    assert_eq!((lt.capacity(), rt.capacity()), (0, 0));
    l.send(10);
    r.send(10);
    assert_eq!((lr.try_recv().unwrap(), rr.try_recv().unwrap()), (10, 10));
    let permits = reserve_raw_pair(&lt, &rt).unwrap();
    drop(permits);
    assert_eq!((lt.capacity(), rt.capacity()), (1, 1));
}

use crate::{
    media::encoder::EncoderBackend, proto::ps_rpc::video_codec_config::VideoCodecType,
};

fn config() -> VideoEncoderConfig {
    VideoEncoderConfig {
        backend: EncoderBackend::Qsv,
        device: Some("/dev/dri/renderD999999".into()),
        codec: VideoCodecType::KH265,
        width: 256,
        height: 256,
        bitrate_kbps: 8_000,
        qsv_low_power: false,
        ..Default::default()
    }
}

#[test]
fn native_requires_enabled_and_resolved_sdr_qsv() {
    let mut cfg = config();
    assert!(!eligible(&cfg, false));
    assert_eq!(eligible(&cfg, true), cfg!(native_qsv));
    cfg.bit_depth_10 = true;
    assert!(!eligible(&cfg, true));
    cfg.bit_depth_10 = false;
    cfg.codec = VideoCodecType::KAv1;
    assert!(!eligible(&cfg, true));
    cfg.codec = VideoCodecType::KH264;
    assert_eq!(eligible(&cfg, true), cfg!(native_qsv));
    cfg.backend = EncoderBackend::Vpl;
    assert_eq!(eligible(&cfg, true), cfg!(native_vpl));
    cfg.codec = VideoCodecType::KH265;
    assert_eq!(eligible(&cfg, true), cfg!(native_vpl));
    cfg.codec = VideoCodecType::KAv1;
    assert_eq!(eligible(&cfg, true), cfg!(native_vpl));
    cfg.backend = EncoderBackend::Nvenc;
    assert!(!eligible(&cfg, true));
    cfg.backend = EncoderBackend::Qsv;
    cfg.device = None;
    assert!(!eligible(&cfg, true));
}

#[test]
fn delayed_packets_keep_pose_and_idr_and_reject_bad_pts() {
    let mut q = PoseQueue::default();
    q.push(21, true).unwrap();
    q.push(22, false).unwrap();
    assert_eq!(q.take(0).unwrap(), (21, true));
    assert_eq!(q.take(1).unwrap(), (22, false));
    assert!(q.take(2).is_err());
    for i in 0..8 {
        q.push(i, false).unwrap();
    }
    assert!(q.push(8, false).is_err());
    assert!(q.take(3).is_err());
}

#[test]
fn watchdog_ignores_idle_capture_and_only_counts_submitted_pairs() {
    let mut p = Progress::default();
    let mut now = Instant::now();
    for _ in 0..24 {
        assert!(!p.stalled(now));
        now += Duration::from_millis(100);
    }
    p.submitted(now);
    now += Duration::from_secs(30);
    assert!(!p.stalled(now));
    for _ in 0..14 {
        now += Duration::from_millis(100);
        assert!(!p.stalled(now));
    }
    p.completed(now);
    now += Duration::from_millis(100);
    assert!(!p.stalled(now));
    p.submitted(now);
    for _ in 0..14 {
        now += Duration::from_millis(100);
        assert!(!p.stalled(now));
    }
    assert!(p.stalled(now + Duration::from_millis(100)));
}

#[tokio::test]
async fn full_inputs_without_native_output_skip_hung_driver_and_recover_in_software() {
    let (stop, stop_rx) = watch::channel(false);
    let (_rate, rate_rx) = watch::channel(config().bitrate_kbps);
    let (l, lr) = mpsc::channel(2);
    let (r, rr) = mpsc::channel(2);
    let (workers, mut launched) = mpsc::unbounded_channel();
    let (output, mut received) = mpsc::unbounded_channel();
    let (dmabuf_stop, _dmabuf_stop_rx) = watch::channel(false);
    let task = tokio::spawn(run(
        Backend::Native,
        config(),
        [lr, rr],
        [0, 1].map(|_| mpsc::channel(1).1),
        stop_rx,
        rate_rx,
        [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
        Arc::new(AtomicBool::new(false)),
        dmabuf_stop,
        move |backend, _, _, _, _, _| {
            let (input, raw) = mpsc::channel(1);
            let (tx, output) = mpsc::channel(8);
            let (hang, done) = tokio::sync::oneshot::channel();
            workers.send((backend, tx, raw, hang)).unwrap();
            Worker {
                input,
                output: OutputRx::Ffmpeg(output),
                done: Some(done),
                prepackaged: false,
            }
        },
        |_| {},
        move |_, [(_, lm), (_, rm)], joint, _| {
            output
                .send((lm.frame_index, rm.frame_index, joint))
                .unwrap();
            true
        },
    ));
    let feeder = tokio::spawn(async move {
        for i in 1.. {
            if l.send((RawEyeFrame::Shm(vec![0; 4].into()), meta(i))).await.is_err()
                || r.send((RawEyeFrame::Shm(vec![0; 4].into()), meta(i))).await.is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        // Keep both endpoints and completion handles open without reading.
        let (a, old_l, _lr, _lh) = launched.recv().await.unwrap();
        let (b, old_r, _rr, _rh) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Native; 2]);
        let (a, sl, mut li, _ls) = launched.recv().await.unwrap();
        let (b, sr, mut ri, _rs) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Software; 2]);
        assert!(old_l.is_closed() && old_r.is_closed());
        let (_, (lm, _)) = li.recv().await.unwrap();
        let (_, (rm, _)) = ri.recv().await.unwrap();
        assert_eq!(lm.frame_index, rm.frame_index);
        sl.send(packet(lm.frame_index, true)).await.unwrap();
        sr.send(packet(rm.frame_index, true)).await.unwrap();
        assert_eq!(
            received.recv().await,
            Some((lm.frame_index, rm.frame_index, true))
        );
        stop.send_replace(true);
        feeder.await.unwrap();
        task.await.unwrap();
    })
    .await
    .expect("native watchdog failed to switch");
}

fn meta(frame_index: u32) -> FramePoseMeta {
    FramePoseMeta {
        frame_index,
        pose: Default::default(),
        pose_ts: 1,
        capture_ns: 1,
        capture_ms: 1,
        captured_at: None,
        gaze: [0.5, 0.5],
    }
}

#[tokio::test]
async fn drain_to_newest_pair_drops_stale_unencoded_frames_and_returns_buffers_to_pool() {
    let pool = Arc::new(ShmBufferPool::default());
    let (lt, mut lr) = mpsc::channel::<Raw>(3);
    let (rt, mut rr) = mpsc::channel::<Raw>(3);
    for i in 1..=3u32 {
        let mut lbuf = pool.acquire();
        let mut rbuf = pool.acquire();
        lbuf.bytes_mut().resize(16, i as u8);
        rbuf.bytes_mut().resize(16, i as u8);
        let (lp, rp) = reserve_raw_pair(&lt, &rt).unwrap();
        lp.send((RawEyeFrame::Shm(lbuf), meta(i)));
        rp.send((RawEyeFrame::Shm(rbuf), meta(i)));
    }
    let first = (lr.recv().await.unwrap(), rr.recv().await.unwrap());
    let (((l_frame, lm), (r_frame, rm)), dropped) =
        drain_to_newest_pair(first, &mut lr, &mut rr)
            .await
            .unwrap();
    assert_eq!(dropped, 2);
    assert_eq!((lm.frame_index, rm.frame_index), (3, 3));
    assert!(matches!(l_frame, RawEyeFrame::Shm(ref b) if b[0] == 3));
    assert!(matches!(r_frame, RawEyeFrame::Shm(ref b) if b[0] == 3));
    // Dropped stale frames returned all 4 buffers to the bounded pool (cap 8).
    assert_eq!(pool.free.lock().unwrap().len(), 4);
}

fn packet(index: u32, idr: bool) -> FfmpegPacket {
    let header = if idr { 0x26 } else { 0x02 };
    (
        Bytes::from(vec![0, 0, 1, header, 1, 0x80, 42]),
        Some((meta(index), idr)),
    )
}

#[tokio::test]
async fn single_eye_failure_retires_both_queues_until_matching_idrs() {
    let (stop, stop_rx) = watch::channel(false);
    let (_rate, rate_rx) = watch::channel(config().bitrate_kbps);
    let (_raw, raw_rx) = mpsc::channel(1);
    let (_raw2, raw_rx2) = mpsc::channel(1);
    let (workers, mut launched) = mpsc::unbounded_channel();
    let (admitted, mut logged) = mpsc::unbounded_channel();
    let (dmabuf_stop, _dmabuf_stop_rx) = watch::channel(false);
    let task = tokio::spawn(run(
        Backend::Native,
        config(),
        [raw_rx, raw_rx2],
        [0, 1].map(|_| mpsc::channel(1).1),
        stop_rx,
        rate_rx,
        [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
        Arc::new(AtomicBool::new(false)),
        dmabuf_stop,
        move |backend, _, cancelled, _, eye, _| {
            let (input, raw) = mpsc::channel(1);
            let (tx, output) = mpsc::channel(8);
            workers.send((backend, eye, tx, cancelled, raw)).unwrap();
            Worker {
                input,
                output: OutputRx::Ffmpeg(output),
                done: None,
                prepackaged: false,
            }
        },
        |channels| assert_eq!(channels, [5, 7]),
        move |channels, [(_, l), (_, r)], joint, _| {
            assert_eq!(channels, [5, 7]);
            assert_eq!(l.frame_index, r.frame_index);
            admitted.send((l.frame_index, joint)).unwrap();
            true
        },
    ));
    tokio::time::timeout(Duration::from_secs(3), async {
        let (a, _, left, retired, _in_l) = launched.recv().await.unwrap();
        let (b, _, right, _, _in_r) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Native; 2]);
        right.send(packet(1, true)).await.unwrap();
        tokio::task::yield_now().await;
        assert!(logged.try_recv().is_err());
        left.send(packet(1, true)).await.unwrap();
        assert_eq!(logged.recv().await, Some((1, true)));
        left.send(packet(2, false)).await.unwrap();
        right.send(packet(2, false)).await.unwrap();
        assert_eq!(logged.recv().await, Some((2, false)));
        // Eye 1 dies after eye 0 already queued another complete picture.
        left.send(packet(3, true)).await.unwrap();
        drop(right);
        let (a, _, l, _, _l) = launched.recv().await.unwrap();
        let (b, _, r, _, _r) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Ffmpeg; 2]);
        assert!(*retired.borrow() && left.is_closed());
        l.send(packet(3, false)).await.unwrap();
        r.send(packet(3, true)).await.unwrap();
        l.send(packet(4, false)).await.unwrap();
        r.send(packet(4, false)).await.unwrap();
        l.send(packet(5, true)).await.unwrap();
        r.send(packet(5, true)).await.unwrap();
        assert_eq!(logged.recv().await, Some((5, true)));
        // Even two IDRs cannot form a pair across distinct captures.
        l.send(packet(6, true)).await.unwrap();
        r.send(packet(7, true)).await.unwrap();
        let (a, _, sl, _, _sl) = launched.recv().await.unwrap();
        let (b, _, sr, _, _sr) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Software; 2]);
        sl.send(packet(8, true)).await.unwrap();
        sr.send(packet(8, true)).await.unwrap();
        assert_eq!(logged.recv().await, Some((8, true)));
        stop.send_replace(true);
        task.await.unwrap();
    })
    .await
    .expect("paired handoff stalled");
}

#[tokio::test]
#[ignore = "requires FFmpeg with libx265"]
async fn invalid_qsv_node_falls_back_to_ffmpeg_with_a_fresh_idr() {
    let cfg = config();
    let (stop, stop_rx) = watch::channel(false);
    let (_rate, rate_rx) = watch::channel(cfg.bitrate_kbps);
    let (l, lr) = mpsc::channel(2);
    let (r, rr) = mpsc::channel(2);
    let (output, mut received) = mpsc::unbounded_channel();
    let (dmabuf_stop, _dmabuf_stop_rx) = watch::channel(false);
    let task = tokio::spawn(run(
        Backend::Native,
        cfg,
        [lr, rr],
        [0, 1].map(|_| mpsc::channel(1).1),
        stop_rx,
        rate_rx,
        [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
        Arc::new(AtomicBool::new(false)),
        dmabuf_stop,
        move |backend, cfg, stop, rate, eye, dmabuf_failed| {
            start(backend, cfg, stop, rate, eye, dmabuf_failed, None)
        },
        |_| {},
        move |_, [(_, lm), (_, rm)], joint, _| {
            output
                .send((lm.frame_index, rm.frame_index, joint))
                .unwrap();
            true
        },
    ));
    let pool = Arc::new(ShmBufferPool::default());
    let input = tokio::spawn(async move {
        for i in 1.. {
            let mut left = pool.acquire();
            let mut right = pool.acquire();
            left.bytes_mut().resize(256 * 256 * 4, 80);
            right.bytes_mut().resize(256 * 256 * 4, 140);
            // Reused slots might previously have belonged to the other eye.
            left.bytes_mut().fill(80);
            right.bytes_mut().fill(140);
            if l.send((RawEyeFrame::Shm(left), meta(i))).await.is_err()
                || r.send((RawEyeFrame::Shm(right), meta(i))).await.is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        let (a, b, joint) = received.recv().await.unwrap();
        assert!(joint && a == b);
        let (c, d, _) = received.recv().await.unwrap();
        assert!(c > a && c == d);
        stop.send_replace(true);
        input.await.unwrap();
        task.await.unwrap();
    })
    .await
    .expect("software fallback stalled");
}

#[tokio::test]
async fn dmabuf_failure_retries_native_shm_once_before_escalating() {
    let (stop, stop_rx) = watch::channel(false);
    let (_rate, rate_rx) = watch::channel(config().bitrate_kbps);
    let (_raw_l, lr) = mpsc::channel(1);
    let (_raw_r, rr) = mpsc::channel(1);
    let (workers, mut launched) = mpsc::unbounded_channel();
    let dmabuf_failed = Arc::new(AtomicBool::new(false));
    let (dmabuf_stop, dmabuf_stop_rx) = watch::channel(false);
    let task = tokio::spawn(run(
        Backend::Native,
        config(),
        [lr, rr],
        [0, 1].map(|_| mpsc::channel(1).1),
        stop_rx,
        rate_rx,
        [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
        Arc::clone(&dmabuf_failed),
        dmabuf_stop,
        move |backend, _, _, _, _, failed| {
            let (input, raw) = mpsc::channel(1);
            let (tx, output) = mpsc::channel(8);
            workers.send((backend, tx, raw, failed)).unwrap();
            Worker {
                input,
                output: OutputRx::Ffmpeg(output),
                done: None,
                prepackaged: false,
            }
        },
        |_| {},
        |_, _, _, _| true,
    ));
    tokio::time::timeout(Duration::from_secs(3), async {
        // Generation 1: Native DMA-BUF fails -> sets dmabuf_failed -> retries Native (SHM)
        let (a, tx_l, _rl, flag) = launched.recv().await.unwrap();
        let (b, tx_r, _rr, _) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Native; 2]);
        assert!(!*dmabuf_stop_rx.borrow());
        flag.store(true, Ordering::Release);
        drop((tx_l, tx_r));

        // Generation 2: Native SHM is tried with dmabuf_stop == true
        let (a, tx_l, _rl, _) = launched.recv().await.unwrap();
        let (b, tx_r, _rr, _) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Native; 2]);
        assert!(*dmabuf_stop_rx.borrow());
        drop((tx_l, tx_r));

        // Generation 3: escalates to Ffmpeg (does not loop on Native)
        let (a, _, _rl, _) = launched.recv().await.unwrap();
        let (b, _, _rr, _) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Ffmpeg; 2]);
        stop.send_replace(true);
        task.await.unwrap();
    })
    .await
    .expect("DMA-BUF -> native SHM -> FFmpeg fallback failed");
}

#[tokio::test]
async fn low_power_fault_retries_standard_native_qsv_once() {
    let (stop, stop_rx) = watch::channel(false);
    let (_rate, rate_rx) = watch::channel(config().bitrate_kbps);
    let (_raw_l, lr) = mpsc::channel(1);
    let (_raw_r, rr) = mpsc::channel(1);
    let (workers, mut launched) = mpsc::unbounded_channel();
    let (dmabuf_stop, _dmabuf_stop_rx) = watch::channel(false);
    let mut cfg = config();
    cfg.qsv_low_power = true;
    let task = tokio::spawn(run(
        Backend::Native,
        cfg,
        [lr, rr],
        [0, 1].map(|_| mpsc::channel(1).1),
        stop_rx,
        rate_rx,
        [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
        Arc::new(AtomicBool::new(false)),
        dmabuf_stop,
        move |backend, cfg, _, _, _, _| {
            let (input, raw) = mpsc::channel(1);
            let (tx, output) = mpsc::channel(8);
            workers.send((backend, cfg.qsv_low_power, tx, raw)).unwrap();
            Worker {
                input,
                output: OutputRx::Ffmpeg(output),
                done: None,
                prepackaged: false,
            }
        },
        |_| {},
        |_, _, _, _| true,
    ));
    tokio::time::timeout(Duration::from_secs(3), async {
        let (a, lp_a, tx_l, _rl) = launched.recv().await.unwrap();
        let (b, lp_b, tx_r, _rr) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Native; 2]);
        assert_eq!([lp_a, lp_b], [true, true]);
        drop((tx_l, tx_r));

        let (a, lp_a, tx_l, _rl) = launched.recv().await.unwrap();
        let (b, lp_b, tx_r, _rr) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Native; 2]);
        assert_eq!([lp_a, lp_b], [false, false]);
        drop((tx_l, tx_r));

        let (a, _, _, _rl) = launched.recv().await.unwrap();
        let (b, _, _, _rr) = launched.recv().await.unwrap();
        assert_eq!([a, b], [Backend::Ffmpeg; 2]);
        stop.send_replace(true);
        task.await.unwrap();
    })
    .await
    .expect("low_power -> standard QSV -> FFmpeg fallback failed");
}

#[test]
fn pack_native_packet_reuses_slab_preserves_wire_and_patches_index_in_place() {
    use crate::media::dynamic_packet::VideoPacketFormat;
    use crate::proto::ps_rpc::package_config::PackageType;
    use crate::vr::session::{StereoWire, VrTrackingHub, package_shm_eye_parts};

    let hub = VrTrackingHub::new();
    let mut slab = bytes::BytesMut::with_capacity(VR_AU_SLAB_BYTES);
    let slab_start = slab.as_ptr() as usize;
    let slab_end = slab_start + slab.capacity();
    let au = [0u8, 0, 0, 1, 0x26, 0x01, 0xDE, 0xAD, 0xBE, 0xEF];

    for fmt in [
        VideoPacketFormat {
            kind: PackageType::KDynamicExtension,
            legacy_dynamic: true,
        },
        VideoPacketFormat {
            kind: PackageType::KDynamic,
            legacy_dynamic: false,
        },
        VideoPacketFormat {
            kind: PackageType::KDynamic,
            legacy_dynamic: true,
        },
        VideoPacketFormat {
            kind: PackageType::KRaw,
            legacy_dynamic: false,
        },
    ] {
        let prepack = (fmt, Arc::clone(&hub));
        let (p1, m1) = pack_native_packet(
            &mut slab,
            VideoCodecType::KH265,
            &au,
            meta(11),
            true,
            Some(&prepack),
        );
        let (p2, m2) = pack_native_packet(
            &mut slab,
            VideoCodecType::KH265,
            &au,
            meta(12),
            true,
            Some(&prepack),
        );
        assert_eq!(m1.map(|(_, kf)| kf), Some(true));
        assert_eq!(m2.map(|(_, kf)| kf), Some(true));
        let ptr1 = p1.payload.as_ptr() as usize;
        let ptr2 = p2.payload.as_ptr() as usize;
        assert!(ptr1 >= slab_start && ptr1 + p1.payload.len() <= slab_end);
        assert_eq!(ptr2, ptr1 + p1.payload.len());
        assert!(ptr2 + p2.payload.len() <= slab_end);

        // Wire bytes match package_shm_eye_parts (ignoring dynamic clock ms mismatch by checking prefix len & frame index).
        if fmt.kind == PackageType::KRaw {
            assert!(p1.prefix.is_none());
            assert_eq!(p1.payload.as_ref(), &au);
        } else {
            let expected = package_shm_eye_parts(fmt, &hub, meta(11), Bytes::copy_from_slice(&au), 0);
            assert_eq!(
                p1.prefix.as_ref().map(|p| p.len()),
                expected.prefix.as_ref().map(|p| p.len())
            );
            assert_eq!(p1.payload.as_ref(), &au);

            // StereoWire rewrites frame_index in prefix[..4] without copying the slab payload.
            let mut wire = StereoWire::default();
            let ptr_before = (p1.payload.as_ptr(), p2.payload.as_ptr());
            let mut out_indices = None;
            let ok = wire.submit(false, true, fmt.kind, [p1, p2], |[l, r]| {
                assert_eq!((l.payload.as_ptr(), r.payload.as_ptr()), ptr_before);
                let li = u32::from_be_bytes(l.prefix.as_ref().unwrap().as_slice()[..4].try_into().unwrap());
                let ri = u32::from_be_bytes(r.prefix.as_ref().unwrap().as_slice()[..4].try_into().unwrap());
                out_indices = Some((li, ri));
                true
            });
            assert!(ok);
            assert_eq!(out_indices, Some((1, 1)));
        }
    }

    // Oversized AU bypasses the slab without growing slab capacity.
    let cap_before = slab.capacity();
    let big = vec![0x5Au8; VR_AU_SLAB_BYTES + 1024];
    let (p_big, _) = pack_native_packet(&mut slab, VideoCodecType::KH265, &big, meta(13), false, None);
    assert_eq!(p_big.payload.len(), big.len());
    assert_eq!(slab.capacity(), cap_before);
}

#[test]
#[ignore = "requires an Intel GPU with two HEVC Main QSV sessions"]
#[cfg(native_qsv)]
fn live_native_vr_qsv_stereo() {
    let mut cfg = config();
    (_, cfg.device) = crate::media::gpu::resolve_gpu(EncoderBackend::Qsv, None).unwrap();
    cfg.width = 1472;
    cfg.height = 1472;
    cfg.fps = 90;
    cfg.bitrate_kbps = 67_500;
    let mut eyes = [0, 1].map(|_| crate::desktop::VrQsv::open(&cfg).unwrap());
    let mut next = [0; 2];
    for i in 0..16 {
        let rgb = vec![i * 15; 1472 * 1472 * 4];
        for (eye, encoder) in eyes.iter_mut().enumerate() {
            if let Some((pts, au)) = encoder.encode(&rgb, i == 0 || i == 4).unwrap() {
                assert_eq!(pts, next[eye]);
                if pts == 0 || pts == 4 {
                    assert!(crate::media::encoder::is_vr_keyframe_au(cfg.codec, au));
                }
                next[eye] += 1;
            }
        }
    }
    assert!(
        next.iter().all(|n| *n >= 9),
        "excessive buffering: {next:?}"
    );
}

#[tokio::test]
async fn backpressure_keeps_newest_raw_pair_instead_of_dropping_it() {
    let (stop, stop_rx) = watch::channel(false);
    let (_rate, rate_rx) = watch::channel(config().bitrate_kbps);
    let (l, lr) = mpsc::channel(4);
    let (r, rr) = mpsc::channel(4);
    let (workers, mut launched) = mpsc::unbounded_channel();
    let (dmabuf_stop, _dmabuf_stop_rx) = watch::channel(false);
    let task = tokio::spawn(run(
        Backend::Native,
        config(),
        [lr, rr],
        [0, 1].map(|_| mpsc::channel(1).1),
        stop_rx,
        rate_rx,
        [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
        Arc::new(AtomicBool::new(false)),
        dmabuf_stop,
        move |backend, _, _, _, _, _| {
            let (input, raw) = mpsc::channel(1);
            let (tx, output) = mpsc::channel(8);
            let (done_tx, done) = tokio::sync::oneshot::channel();
            workers.send((backend, raw, tx, done_tx)).unwrap();
            Worker {
                input,
                output: OutputRx::Ffmpeg(output),
                done: Some(done),
                prepackaged: false,
            }
        },
        |_| {},
        |_, _, _, _| true,
    ));

    let (_, mut li, _ltx, _ldone) = launched.recv().await.unwrap();
    let (_, mut ri, _rtx, _rdone) = launched.recv().await.unwrap();

    // Send frame 1 (occupies the 1-slot worker input queues).
    l.send((RawEyeFrame::Shm(vec![1; 4].into()), meta(1))).await.unwrap();
    r.send((RawEyeFrame::Shm(vec![1; 4].into()), meta(1))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // While frame 1 blocks the worker inputs, push frames 2 and 3.
    l.send((RawEyeFrame::Shm(vec![2; 4].into()), meta(2))).await.unwrap();
    r.send((RawEyeFrame::Shm(vec![2; 4].into()), meta(2))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    l.send((RawEyeFrame::Shm(vec![3; 4].into()), meta(3))).await.unwrap();
    r.send((RawEyeFrame::Shm(vec![3; 4].into()), meta(3))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Drain frame 1; the next pair delivered must be newest frame 3, NOT dropped!
    let (_, (m1l, _)) = li.recv().await.unwrap();
    let (_, (m1r, _)) = ri.recv().await.unwrap();
    assert_eq!((m1l.frame_index, m1r.frame_index), (1, 1));

    let (_, (m2l, _)) = tokio::time::timeout(Duration::from_secs(1), li.recv())
        .await
        .unwrap()
        .unwrap();
    let (_, (m2r, _)) = tokio::time::timeout(Duration::from_secs(1), ri.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((m2l.frame_index, m2r.frame_index), (3, 3));

    let _ = stop.send(true);
    let _ = task.await;
}
