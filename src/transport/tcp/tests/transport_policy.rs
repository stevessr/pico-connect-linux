use super::*;

#[tokio::test]
async fn stereo_writer_keeps_two_wire_packets_and_control_priority() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    let (_, write_half) = server.into_split();
    let (ctrl, ctrl_rx) = mpsc::channel(4);
    ctrl.send(TransportPacket::new(7, Bytes::from_static(b"control")))
    .await
    .unwrap();
    let queue = Arc::new(QueuedVideoQueue::new());
    assert!(queue.push_stereo_pair(stereo_pair(1, 2), true, 90));
    let (resync, _resync_rx) = watch::channel(0);
    let (cancel, cancel_rx) = watch::channel(false);
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ctrl_rx = PriorityReceiver {
        ctrl: ctrl_rx,
        speaker: Arc::new(SpeakerQueue::default()),
    };
    let writer = tokio::spawn(run_writer_half(
        write_half,
        ctrl_rx,
        queue,
        resync,
        cancel_rx,
        Arc::clone(&cancelled),
        "test".into(),
    ));
    let mut expected = BytesMut::new();
    encode_packet(7, b"control", &mut expected).unwrap();
    encode_packet(1, b"left", &mut expected).unwrap();
    encode_packet(2, b"right", &mut expected).unwrap();
    let mut actual = vec![0; expected.len()];
    tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut actual))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&expected[..], actual);
    cancel.send(true).unwrap();
    assert!(!writer.await.unwrap().1);
}

#[tokio::test]
async fn multiplexed_desktop_writes_preserve_wire_bytes_across_short_reads() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (stream, addr) = listener.accept().await.unwrap();
    let (sender, _rx) = spawn_tcp_transport(stream, addr);
    let mut expected = BytesMut::new();
    for ch in 3..=5 {
        let payload = Bytes::from(vec![ch; 192 * 1024 + ch as usize]);
        encode_packet(ch, &payload, &mut expected).unwrap();
        assert!(sender.try_send_desktop_frame(ch, payload, true, 60));
    }
    let mut got = vec![0; expected.len()];
    tokio::time::timeout(Duration::from_secs(5), async {
        for part in got.chunks_mut(4093) {
            client.read_exact(part).await.unwrap();
        }
    }).await.unwrap();
    assert!(got == expected.as_ref());
}

#[tokio::test]
async fn prefixed_desktop_and_stereo_writes_frame_total_length_over_tcp() {
    use crate::media::dynamic_packet::{DynamicExtension, VideoPacketFormat};
    use crate::proto::ps_rpc::package_config::PackageType;
    use crate::transport::PacketPrefix;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (stream, addr) = listener.accept().await.unwrap();
    let (sender, _rx) = spawn_tcp_transport(stream, addr);

    let fmt = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
    let exts = [
        DynamicExtension::TimeStatics {
            pose_generated_timestamp_ns: 0,
            capture_start_timestamp_ns: 0,
            present_time_cost_ns: 0,
        },
        DynamicExtension::CodecInfo {
            start_timestamp_ms: 0,
            finish_timestamp_ms: 0,
        },
    ];
    let prefix = fmt.extensions_header_prefix(42, &exts).unwrap();
    let au = Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88, 0x99]);
    let full = fmt.serialize_extensions(42, &exts, &au);

    assert!(sender.try_send_desktop_frame_prefixed(5, Some(prefix), au.clone(), true, 60));
    assert_eq!(sender.video_counts(5), (1, full.len() as u64));

    let mut expected = BytesMut::new();
    encode_packet(5, &full, &mut expected).unwrap();
    let mut actual = vec![0u8; expected.len()];
    tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut actual))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual, expected.as_ref());

    // Also verify stereo writev path with prefix on left eye only.
    drop(sender);

    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client2 = TcpStream::connect(listener2.local_addr().unwrap()).await.unwrap();
    let (server2, _) = listener2.accept().await.unwrap();
    let (_, write_half2) = server2.into_split();
    let (_ctrl, ctrl_rx) = mpsc::channel(4);
    let queue = Arc::new(QueuedVideoQueue::new());
    let left_prefix = PacketPrefix::from_slice(&[0, 0, 0, 7, 0]).unwrap();
    let pair = [
        OutboundPacket::with_prefix(1, Some(left_prefix), Bytes::from_static(b"left")),
        OutboundPacket::new(2, Bytes::from_static(b"right")),
    ];
    assert!(queue.push_stereo_pair(pair, true, 90));
    assert_eq!(queue.purge_all().1, 5 + 4 + 5);
    let pair = [
        OutboundPacket::with_prefix(1, Some(left_prefix), Bytes::from_static(b"left")),
        OutboundPacket::new(2, Bytes::from_static(b"right")),
    ];
    assert!(queue.push_stereo_pair(pair, true, 90));
    let (resync, _resync_rx) = watch::channel(0);
    let (cancel, cancel_rx) = watch::channel(false);
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ctrl_rx = PriorityReceiver {
        ctrl: ctrl_rx,
        speaker: Arc::new(SpeakerQueue::default()),
    };
    let writer = tokio::spawn(run_writer_half(
        write_half2,
        ctrl_rx,
        queue,
        resync,
        cancel_rx,
        Arc::clone(&cancelled),
        "test".into(),
    ));
    let mut expected2 = BytesMut::new();
    encode_packet(1, &[0, 0, 0, 7, 0, b'l', b'e', b'f', b't'], &mut expected2).unwrap();
    encode_packet(2, b"right", &mut expected2).unwrap();
    let mut actual2 = vec![0u8; expected2.len()];
    tokio::time::timeout(Duration::from_secs(2), client2.read_exact(&mut actual2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual2, expected2.as_ref());
    cancel.send(true).unwrap();
    assert!(!writer.await.unwrap().1);
}

#[test]
fn tcp_info_congestion_heuristic_detects_retrans_and_saturation() {
    let base = TcpInfoSnapshot {
        rtt_us: 8_000,
        unacked: 4,
        snd_cwnd: 32,
        total_retrans: 10,
        ..Default::default()
    };
    let healthy = TcpInfoSnapshot {
        rtt_us: 50_000,
        unacked: 10,
        snd_cwnd: 32,
        total_retrans: 15, // delta = 5 < 16
        ..Default::default()
    };
    assert!(!is_tcp_congested(Some(base), healthy));

    let retrans_spike = TcpInfoSnapshot {
        rtt_us: 15_000,
        unacked: 8,
        snd_cwnd: 32,
        total_retrans: 28, // delta = 18 >= 16
        ..Default::default()
    };
    assert!(is_tcp_congested(Some(base), retrans_spike));

    let cwnd_saturated = TcpInfoSnapshot {
        rtt_us: 90_000, // 90ms RTT >= 80ms
        unacked: 29,
        snd_cwnd: 32, // 90.6% in-flight >= 90%
        total_retrans: 10,
        ..Default::default()
    };
    assert!(is_tcp_congested(Some(base), cwnd_saturated));
}

#[test]
fn video_admission_reserves_socket_headroom_for_active_audio() {
    assert!(video_can_start(false, u32::MAX));
    assert!(video_can_start(true, 0));
    assert!(video_can_start(true, AUDIO_VIDEO_UNSENT_LIMIT));
    assert!(!video_can_start(true, AUDIO_VIDEO_UNSENT_LIMIT + 1));
}

#[test]
#[cfg(target_os = "linux")]
fn busy_poll_changes_only_on_media_transitions() {
    let now = Instant::now();
    for target_us in [50, 100] {
        let mut busy = BusyPoll { adaptive: true, active: true, target_us, last_media: now };
        let later = now + Duration::from_secs(2);
        assert_eq!(busy.update(now, false), None);
        assert_eq!(busy.update(later, false), Some(0));
        assert_eq!(busy.update(later, false), None);
        assert_eq!(busy.update(later, true), Some(target_us));
        assert_eq!(busy.update(later, true), None);
        busy.adaptive = false;
        assert_eq!(busy.update(later + Duration::from_secs(5), false), None);
    }
    let mut off = BusyPoll { adaptive: false, active: false, target_us: 0, last_media: now };
    assert_eq!(off.update(now + Duration::from_secs(2), true), None);
}

#[test]
fn desktop_low_buffer_runtime_toggle() {
    if std::env::var_os("PICO_DESKTOP_LOW_BUFFER").is_none() {
        crate::transport::tcp::set_desktop_low_buffer(false);
        assert!(!crate::transport::tcp::desktop_low_buffer());
        crate::transport::tcp::set_desktop_low_buffer(true);
        assert!(crate::transport::tcp::desktop_low_buffer());
    }
}

#[test]
fn tcp_tick_gate_pauses_after_idle_and_resumes_on_media() {
    let now = Instant::now();
    let mut gate = TcpTickGate::new(now);
    assert!(gate.on_tick(now, false));
    assert!(gate.on_tick(now + Duration::from_millis(1999), false));
    let idle = now + Duration::from_secs(2);
    assert!(gate.on_tick(idle, true));
    assert!(!gate.on_tick(idle, false));
    assert!(gate.on_media(idle + Duration::from_secs(1)));
    assert!(!gate.on_media(idle + Duration::from_secs(1)));
    assert!(gate.on_tick(idle + Duration::from_secs(2), false));
    assert!(!gate.on_tick(idle + Duration::from_secs(3), false));
}

#[test]
fn audio_guard_backoff_requires_sustained_stall() {
    let mut wait = AdmissionWait::default();
    let delays = [90, 90, 90, 90, 91, 80].map(|kb| wait.next(kb * 1024).as_millis());
    assert_eq!(delays, [1, 1, 1, 2, 2, 1]);
}

#[test]
fn stereo_split_policy_only_preempts_when_audio_active_and_large_or_backed_up() {
    assert!(!should_split_stereo_for_audio(false, 512 * 1024, 512 * 1024, 1024, 0));
    assert!(!should_split_stereo_for_audio(true, 16 * 1024, 16 * 1024, 0, 0));
    assert!(should_split_stereo_for_audio(true, 40 * 1024, 40 * 1024, 0, 0));
    assert!(should_split_stereo_for_audio(true, 40 * 1024, 40 * 1024, 0, 5_000));
    assert!(!should_split_stereo_for_audio(true, 96 * 1024, 96 * 1024, 0, 1_500));
    assert!(should_split_stereo_for_audio(true, 160 * 1024, 160 * 1024, 0, 1_500));
    assert!(should_split_stereo_for_audio(true, 1024, 1024, 1, 500));
}

#[tokio::test]
async fn coalesced_priority_batch_preserves_ctrl_before_speaker_order_and_wire_framing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    let (_, write_half) = server.into_split();
    let (ctrl, ctrl_rx) = mpsc::channel(32);
    let speaker = Arc::new(SpeakerQueue::default());
    // Queue 4 control packets (including an empty payload) and 3 speaker PCM packets before spawning writer.
    let ctrl_payloads: [&[u8]; 4] = [b"ctrl-1", b"", b"ctrl-3", b"ctrl-4"];
    for (i, payload) in ctrl_payloads.iter().enumerate() {
        ctrl.send(TransportPacket::new(i as u8, Bytes::copy_from_slice(payload)))
            .await
            .unwrap();
    }
    let pcm_payloads: [Vec<u8>; 3] = [vec![0x11; 1920], vec![0x22; 1920], vec![0x33; 1920]];
    for pcm in &pcm_payloads {
        assert!(speaker.push(
            speaker.epoch(),
            TransportPacket::new(9, Bytes::copy_from_slice(pcm)),
        ));
    }
    let queue = Arc::new(QueuedVideoQueue::new());
    let (resync, _resync_rx) = watch::channel(0);
    let (cancel, cancel_rx) = watch::channel(false);
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = tokio::spawn(run_writer_half(
        write_half,
        PriorityReceiver {
            ctrl: ctrl_rx,
            speaker: Arc::clone(&speaker),
        },
        queue,
        resync,
        cancel_rx,
        Arc::clone(&cancelled),
        "test".into(),
    ));

    let mut expected = BytesMut::new();
    for (i, payload) in ctrl_payloads.iter().enumerate() {
        encode_packet(i as u8, payload, &mut expected).unwrap();
    }
    for pcm in &pcm_payloads {
        encode_packet(9, pcm, &mut expected).unwrap();
    }
    let mut actual = vec![0u8; expected.len()];
    tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut actual))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual, expected.as_ref());
    assert!(!speaker.has_pending());
    cancelled.store(true, std::sync::atomic::Ordering::Release);
    cancel.send(true).unwrap();
    assert!(!writer.await.unwrap().1);
}
