use super::*;

#[cfg(test)]
#[test]
fn stereo_handoff_owns_both_wire_indices_even_when_driver_resets() {
    let mut wire = StereoWire::default();
    let kind = PackageType::KDynamicExtension;
    let pair = |n: u32| [1u8, 2].map(|eye| {
        let mut packet = n.to_be_bytes().to_vec();
        packet.push(eye);
        EyePacket::unprefixed(Bytes::from(packet))
    });
    let mut delivered = vec![];
    let mut enqueue = |eyes: [EyePacket; 2]| { delivered.push(eyes.map(|e| e.to_bytes())); true };
    assert!(wire.submit(false, true, kind, pair(41), &mut enqueue));
    assert!(wire.submit(false, false, kind, pair(42), &mut enqueue));
    assert!(!wire.submit(true, false, kind, pair(9), &mut enqueue));
    assert!(!wire.submit(true, true, kind, pair(10), |_| false));
    assert!(wire.submit(true, true, kind, pair(11), &mut enqueue));
    assert!(!wire.submit(false, true, kind, pair(43), &mut enqueue));
    assert!(wire.submit(true, true, kind, pair(0), &mut enqueue));
    assert!(wire.submit(true, false, kind, pair(1), &mut enqueue));
    assert_eq!(delivered, (1..=5).map(|n| pair(n).map(|e| e.to_bytes())).collect::<Vec<_>>());
    assert!(wire.submit(true, true, PackageType::KRaw, pair(99), |p| {
        p.map(|e| e.to_bytes()) == pair(99).map(|e| e.to_bytes())
    }));
    wire.last = u32::MAX;
    assert!(wire.submit(true, true, kind, pair(777), |p| {
        p.map(|e| e.to_bytes()) == pair(1).map(|e| e.to_bytes())
    }));
    let mut order = DriverOrder::default();
    assert!(order.accept(97,true));
    assert!(!order.accept(97,false));
    assert!(!order.accept(96,false));
    assert!(!order.accept(99,false));
    assert!(order.accept(0,true));
    assert!(order.accept(1,false));
}

#[cfg(test)]
#[test]
fn stereo_wire_patches_prefixed_index_without_copying_shared_slab() {
    let hub = VrTrackingHub::new();
    let format = VideoPacketFormat {
        kind: PackageType::KDynamicExtension,
        legacy_dynamic: true,
    };
    let mut slab = BytesMut::from(&b"left-au-bytes-right-au-bytes"[..]);
    let left_raw = slab.split_to(13).freeze();
    let right_raw = slab.split().freeze();
    let left_ptr = left_raw.as_ptr();
    let right_ptr = right_raw.as_ptr();
    let meta = FramePoseMeta {
        frame_index: 99,
        pose: Default::default(),
        pose_ts: 123,
        capture_ns: 456,
        capture_ms: 456,
        captured_at: None,
        gaze: [0.4, 0.6],
    };
    let left_pkt = package_shm_eye_parts(format, &hub, meta, left_raw.clone(), 9);
    let right_pkt = package_shm_eye_parts(format, &hub, meta, right_raw.clone(), 9);
    assert_eq!(left_pkt.payload.as_ptr(), left_ptr);
    assert_eq!(right_pkt.payload.as_ptr(), right_ptr);
    assert_eq!(
        left_pkt.to_bytes(),
        package_shm_eye_slice(format, &hub, meta, &left_raw, 9)
    );

    let mut wire = StereoWire { direct: true, last: 77 };
    assert!(wire.submit(true, false, format.kind, [left_pkt, right_pkt], |eyes| {
        assert_eq!(eyes[0].payload.as_ptr(), left_ptr);
        assert_eq!(eyes[1].payload.as_ptr(), right_ptr);
        for eye in eyes {
            let p = eye.prefix.expect("expected dynamic extension prefix");
            assert_eq!(&p.as_slice()[..4], &78u32.to_be_bytes());
        }
        true
    }));
    hub.shutdown();
}

#[cfg(test)]
#[test]
fn stereo_reconnect_only_updates_the_serial_of_dynamic_headers() {
    let hub = VrTrackingHub::new();
    for legacy_dynamic in [false,true] {
        for kind in [PackageType::KDynamic,PackageType::KDynamicExtension,PackageType::KRaw] {
            let format = VideoPacketFormat {kind,legacy_dynamic};
            let meta = FramePoseMeta {frame_index:1,pose:Default::default(),pose_ts:123,capture_ns:456,capture_ms:456,captured_at:None,gaze:[0.4,0.6]};
            let packet = package_shm_eye(format,&hub,meta,Bytes::from_static(b"raw-picture"),9);
            assert_eq!(
                package_shm_eye_slice(format, &hub, meta, b"raw-picture", 9),
                packet
            );
            let mut wire = StereoWire {direct:true,last:77};
            let mut gate = EncodedStereoGate::default();
            let mut order = DriverOrder::default();
            let channels = [4,5];
            assert!(!gate.admit(channels,channels,false));
            assert!(order.accept(1,true) && gate.admit(channels,channels,true));
            let pair = [
                EyePacket::unprefixed(packet.clone()),
                EyePacket::unprefixed(packet.clone()),
            ];
            assert!(wire.submit(true,true,kind,pair,|eyes| {
                for eye in eyes {
                    let bytes = eye.to_bytes();
                    if kind == PackageType::KRaw {
                        assert_eq!(bytes.as_ref(),b"raw-picture");
                    } else {
                        assert_eq!(bytes[..4],78u32.to_be_bytes());
                        assert_eq!(bytes[4..],packet[4..]);
                    }
                }
                true
            }));
        }
    }
    hub.shutdown();
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires FFmpeg with libx265"]
async fn shm_fallback_pipeline_produces_hevc_access_units_in_wire_order() {
    let (tx, mut rx) = mpsc::channel(16);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
    let (stop, stop_rx) = watch::channel(false);
    let (lk, lkr) = mpsc::channel(1);
    let (_rk, rkr) = mpsc::channel(1);
    let fmt = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
    let cfg = VideoEncoderConfig {
        backend: crate::media::encoder::EncoderBackend::Software,
        codec: crate::proto::ps_rpc::video_codec_config::VideoCodecType::KH265,
        width: 320, height: 320, fps: 60, gop: 120, ..Default::default()
    };
    let hub = VrTrackingHub::new();

    spawn_vr_stereo_streamer(Arc::new(AtomicU8::new(5)), Arc::new(AtomicU8::new(7)),
        fmt, VrFrameSource::TestScene, cfg, hub.clone(), peer, lkr, rkr, stop_rx);
    tokio::time::timeout(Duration::from_secs(12), async {
        let mut ids = vec![];
        let mut order = vec![];
        for n in 1..=36 {
            let mut eyes = [None; 2];
            for _ in 0..2 {
                let pkt = rx.recv().await.unwrap();
                let (index, _, au) = crate::media::dynamic_packet::parse_dynamic_extension_packet(&pkt.payload).unwrap();
                let key = is_vr_keyframe_au(crate::proto::ps_rpc::video_codec_config::VideoCodecType::KH265, au);
                let eye = match pkt.channel {5=>0, 7=>1, _=>panic!("bad channel")};
                order.push((pkt.channel,index));
                eyes[eye] = Some((index, key));
            }
            assert_eq!(eyes[0], eyes[1], "unpaired at {n}: {order:?}");
            let (idx, key) = eyes[0].unwrap();
            assert_eq!(idx,n);
            if key { ids.push(n); }
            if n==18 { lk.send(()).await.unwrap(); }
        }
        assert!(ids[0] == 1 && ids.iter().any(|n| *n > 18), "missing joint recovery IDR: {ids:?}");
        assert!(order.chunks_exact(2).all(|pair| pair[0].0 == 5 && pair[1].0 == 7));
    }).await.expect("stereo fallback stalled");
    stop.send_replace(true);
    hub.shutdown();
}

#[cfg(test)]
#[test]
fn encoded_stereo_requires_a_joint_idr_after_reconnect_rebind_or_drop() {
    let mut gate = EncodedStereoGate::default();
    let a = [7, 8];
    let b = [7, 9];
    assert!(!gate.admit(a, a, false));
    assert!(gate.admit(a, a, true));
    assert!(gate.admit(a, a, false));
    assert!(!gate.admit(a, b, true));
    assert!(!gate.admit(b, b, false));
    assert!(gate.admit(b, b, true));
    assert!(!gate.admit([0, 9], [0, 9], true));
    assert!(!gate.admit(b, b, false));
    assert!(gate.admit(b, b, true));

    let now = Instant::now();
    assert!(gate.request_due(now));
    assert!(!gate.admit(b, b, false));
    assert!(!gate.request_due(now + Duration::from_millis(30)));
    assert!(gate.request_due(now + Duration::from_millis(150)));
    assert!(gate.admit(b, b, true));
    assert!(!EncodedStereoGate::default().admit(b, b, false));
}

#[cfg(test)]
#[tokio::test]
async fn direct_socket_reconnect_keeps_pair_order_and_rejects_retired_fallback() {
    use tokio::{io::AsyncWriteExt, net::UnixStream};
    async fn send(s: &mut UnixStream, index: u32, key: [bool; 2], marker: u8, count: usize) {
        for (eye, idr) in key.into_iter().take(count).enumerate() {
            let mut packet = [0u8; 106];
            let words = [ENCODED_MAGIC, eye as u32, index, 2, 320, 320, 2, u32::from(idr)];
            for (dst, word) in packet[..32].chunks_exact_mut(4).zip(words) {
                dst.copy_from_slice(&word.to_ne_bytes());
            }
            packet[104..].copy_from_slice(&[eye as u8, marker]);
            s.write_all(&packet).await.unwrap();
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vr.sock");
    let wire = Arc::new(std::sync::Mutex::new(StereoWire { direct: false, last: 40 }));
    let hub = VrTrackingHub::new();
    let (tx, mut rx) = mpsc::channel(32);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
    let (stop, stop_rx) = watch::channel(false);
    let (_lk, left) = mpsc::channel(1);
    let (_rk, right) = mpsc::channel(1);
    let fmt = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
    let cfg = VideoEncoderConfig {
        backend: crate::media::encoder::EncoderBackend::Nvenc, ..Default::default()
    };
    spawn_vr_stereo_streamer_at(
        Arc::new(AtomicU8::new(5)), Arc::new(AtomicU8::new(7)), fmt,
        VrFrameSource::SteamVrOnly, cfg, hub.clone(), peer, left, right, stop_rx,
        Some(path.clone()), wire.clone(),
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while !path.exists() { tokio::task::yield_now().await; }
        let mut s = UnixStream::connect(&path).await.unwrap();
        send(&mut s, 98, [true; 2], 1, 2).await;
        send(&mut s, 99, [false; 2], 2, 2).await;
        send(&mut s, 100, [false; 2], 3, 1).await; // EOF between eyes
        drop(s);
        let mut s = UnixStream::connect(&path).await.unwrap();
        send(&mut s, 1, [false; 2], 4, 2).await;
        send(&mut s, 2, [true, false], 5, 2).await;
        send(&mut s, 3, [true; 2], 6, 2).await;
        send(&mut s, 4, [false; 2], 7, 2).await;
        for (serial, marker) in [(41, 1), (42, 2), (43, 6), (44, 7)] {
            for (channel, eye) in [(5, 0), (7, 1)] {
                let pkt = rx.recv().await.unwrap();
                let (idx, _, au) = crate::media::dynamic_packet::parse_dynamic_extension_packet(&pkt.payload).unwrap();
                assert_eq!((pkt.channel, idx, au), (channel, serial, &[eye, marker][..]));
            }
            assert!(!wire.lock().unwrap().submit(
                false, true, PackageType::KRaw, [EyePacket::unprefixed(Bytes::new()), EyePacket::unprefixed(Bytes::new())],
                |_| panic!("retired encoder took over"),
            ));
        }
    }).await.unwrap();
    stop.send_replace(true);
    hub.stop_encoded_receiver().await.unwrap();
    hub.shutdown();
}

#[test]
fn synthetic_rgba_fully_overwrites_reused_shm_buffer() {
    let mut pooled = vec![13; 4*8*8];
    let ptr = pooled.as_ptr();
    let mut fresh = Vec::new();
    render_vr_horizon_frame(8, 8, &[0.0, 0.0, 0.0, 1.0], -0.5, 5, &mut pooled);
    render_vr_horizon_frame(8, 8, &[0.0, 0.0, 0.0, 1.0], -0.5, 5, &mut fresh);
    assert_eq!(pooled, fresh);
    assert_eq!(ptr, pooled.as_ptr());
    assert!(pooled.chunks_exact(4).all(|p| p[3] == 255));
}

#[tokio::test]
async fn restart_encoded_socket_retires_stalled_client_and_preserves_replacement() {
    use tokio::net::UnixStream;
    let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let hub = VrTrackingHub::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        let (stop, rx) = watch::channel(false);
        let (ready, bound) = tokio::sync::oneshot::channel();
        let (accepted, reading) = tokio::sync::oneshot::channel();
        hub.spawn_encoded_receiver(path.clone(), rx, move |listener| async move {
            ready.send(()).unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            accepted.send(()).unwrap();
            stream.read_exact(&mut [0; 32]).await.unwrap();
        });
        bound.await.unwrap();
        let _stalled = UnixStream::connect(&path).await.unwrap();
        reading.await.unwrap();
        // The session stop alone must end the read, even with a live sender.
        stop.send(true).unwrap();
        let receiver = hub.encoded_receiver.lock().unwrap().take().unwrap();
        receiver.task.await.unwrap();
        assert!(!path.exists());

        let (_stop, rx) = watch::channel(false);
        for _ in 0..2 {
            let (ready, bound) = tokio::sync::oneshot::channel();
            hub.spawn_encoded_receiver(path.clone(), rx.clone(), move |listener| async move {
                ready.send(()).unwrap();
                let _client = listener.accept().await.unwrap();
                std::future::pending::<()>().await;
            });
            bound.await.unwrap();
            let _client = UnixStream::connect(&path).await.unwrap();
        }
        hub.stop_encoded_receiver().await.unwrap();
        assert!(!path.exists());
    }).await.unwrap();
    hub.shutdown();
}

#[test]
fn ffmpeg_coalesces_rate_changes_and_recovers_slower_than_backoff() {
    assert!(!fallback_rate_due(50_000, 40_000, Duration::from_millis(999)));
    assert!(fallback_rate_due(50_000, 40_000, Duration::from_secs(1)));
    assert!(!fallback_rate_due(40_000, 50_000, Duration::from_secs(3)));
    assert!(fallback_rate_due(40_000, 50_000, Duration::from_secs(4)));
    assert!(!fallback_rate_due(40_000, 40_000, Duration::from_secs(10)));
}

/// Use a private file, not the active SteamVR session's shared-memory path.
#[tokio::test]
#[ignore = "requires FFmpeg with libx265; run explicitly in desktop CI"]
async fn shm_fallback_pipeline_produces_hevc_access_units() {
    use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
    use crate::media::encoder::EncoderBackend;
    use crate::vr::steamvr_bridge::{SteamVrShmReader, SHM_HEADER_SIZE, SHM_MAGIC};
    use std::os::unix::fs::{DirBuilderExt, FileExt};

    struct TestDir(std::path::PathBuf);
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const EYE: usize = 128;
    const WIDTH: usize = EYE * 2;
    const STRIDE: usize = WIDTH * 4;
    let dir = std::env::temp_dir().join(format!("pico-shm-test-{}", uuid::Uuid::new_v4()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let dir = TestDir(dir);
    let path = dir.0.join("vr-frames.shm");
    let mut reader = SteamVrShmReader::open_path(&path).unwrap();
    let writer = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    for (offset, value) in [
        (0, SHM_MAGIC), (4, 1), (16, WIDTH as u32), (20, EYE as u32),
        (24, STRIDE as u32), (28, 1),
    ] {
        writer.write_all_at(&value.to_ne_bytes(), offset).unwrap();
    }

    let cfg = VideoEncoderConfig {
        width: EYE as u32,
        height: EYE as u32,
        fps: 60,
        codec: VideoCodecType::KH265,
        backend: EncoderBackend::Software,
        gop: 60,
        ..Default::default()
    };
    let (stop, stop_rx) = watch::channel(false);
    let (_rate_tx, rate_rx) = watch::channel(cfg.bitrate_kbps);
    let mut eyes = std::array::from_fn::<_, 2, _>(|_| {
        let (raw, raw_rx) = mpsc::channel(2);
        let (encoded, output) = mpsc::channel(32);
        let (request, keyframes) = mpsc::channel(1);
        spawn_rate_controlled_encoder(
            cfg.clone(), "rgb0", raw_rx, encoded, keyframes, stop_rx.clone(), rate_rx.clone(),
        );
        (raw, output, request)
    });
    let mut rgba = vec![0u8; STRIDE * EYE];
    tokio::time::timeout(Duration::from_secs(12), async {
        for n in 1..=16u64 {
            for row in rgba.chunks_exact_mut(STRIDE) {
                row[..EYE * 4].fill(n as u8);
                row[EYE * 4..].fill(128 + n as u8);
            }
            writer.write_all_at(&(2 * n - 1).to_ne_bytes(), 8).unwrap();
            writer.write_all_at(&rgba, SHM_HEADER_SIZE as u64).unwrap();
            writer.write_all_at(&(2 * n).to_ne_bytes(), 8).unwrap();
            let (left, right, ..) = reader.try_read_stereo_rgba(EYE, EYE).unwrap();
            assert_eq!((left[0], right[0]), (n as u8, 128 + n as u8));
            eyes[0].0.send((left, n)).await.unwrap();
            eyes[1].0.send((right, n)).await.unwrap();
        }
        for (_, output, _) in &mut eyes {
            for n in 1..=3 {
                let (au, pose) = output.recv().await.expect("SHM encoder exited");
                assert_eq!(pose, Some(n));
                assert_eq!(is_vr_keyframe_au(VideoCodecType::KH265, &au), n == 1);
            }
        }
    }).await.expect("software SHM-to-HEVC pipeline stalled");
    stop.send_replace(true);
    for (_, output, _) in &mut eyes {
        while output.recv().await.is_some() {}
    }
}

#[tokio::test]
async fn read_exact_into_bytes_mut_handles_chunks_boundaries_and_eof() {
    use tokio::io::AsyncWriteExt;

    let (mut client, mut server) = tokio::io::duplex(32);
    let writer = tokio::spawn(async move {
        for chunk in [b"abc".as_slice(), b"defg".as_slice(), b"NEXT!".as_slice()] {
            server.write_all(chunk).await.unwrap();
            tokio::task::yield_now().await;
        }
    });

    let mut buf = BytesMut::with_capacity(11);
    buf.extend_from_slice(b"HDR:");
    read_exact_into_bytes_mut(&mut client, &mut buf, 7).await.unwrap();
    assert_eq!(&buf[..], b"HDR:abcdefg");

    let mut tail = BytesMut::with_capacity(5);
    read_exact_into_bytes_mut(&mut client, &mut tail, 5).await.unwrap();
    assert_eq!(&tail[..], b"NEXT!");

    writer.await.unwrap();

    // Unexpected EOF when fewer bytes than requested remain.
    let mut short = std::io::Cursor::new(b"xy".as_slice());
    let mut out = BytesMut::with_capacity(4);
    let err = read_exact_into_bytes_mut(&mut short, &mut out, 4)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[tokio::test]
async fn ensure_bytes_mut_coalesces_back_to_back_frames_and_handles_eof() {
    use bytes::Buf;
    use tokio::io::AsyncWriteExt;

    let (mut client, mut server) = tokio::io::duplex(64);
    let writer = tokio::spawn(async move {
        server
            .write_all(b"HDR1left!HDR2right!!")
            .await
            .unwrap();
    });

    let mut slab = BytesMut::with_capacity(64);
    ensure_bytes_mut(&mut client, &mut slab, 4).await.unwrap();
    assert_eq!(&slab[..4], b"HDR1");
    slab.advance(4);

    ensure_bytes_mut(&mut client, &mut slab, 5).await.unwrap();
    let left = slab.split_to(5).freeze();
    assert_eq!(&left[..], b"left!");

    ensure_bytes_mut(&mut client, &mut slab, 4).await.unwrap();
    assert_eq!(&slab[..4], b"HDR2");
    slab.advance(4);

    ensure_bytes_mut(&mut client, &mut slab, 7).await.unwrap();
    let right = slab.split_to(7).freeze();
    assert_eq!(&right[..], b"right!!");
    assert!(slab.is_empty());

    writer.await.unwrap();

    let mut short = std::io::Cursor::new(b"ab".as_slice());
    let mut out = BytesMut::with_capacity(8);
    let err = ensure_bytes_mut(&mut short, &mut out, 5).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
}
