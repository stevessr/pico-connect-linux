use super::*;

#[test]
fn desktop_encoder_is_reported_only_for_an_admitted_current_generation() {
    use crate::media::encoder::EncoderBackend;
    let (ctrl, _ctrl_rx) = mpsc::channel(1);
    let (video, mut rx) = mpsc::channel(1);
    let observation = DesktopEncoderObservation::default();
    let peer = PeerSender::new(ctrl, video, "test".into(), false)
        .observing_desktop_encoder(observation.clone());
    let intel = peer.for_desktop_encoder(EncoderBackend::Qsv, Some("/dev/dri/renderD999999"));
    assert!(observation.current().is_none());
    assert!(peer.try_send_video(7, Bytes::from_static(b"fill")));
    assert!(!intel.try_send_desktop_frame(7, Bytes::from_static(b"rejected"), true, 60));
    assert!(observation.current().is_none());
    rx.try_recv().unwrap();
    assert!(intel.try_send_desktop_frame(7, Bytes::from_static(b"encoded"), true, 60));
    let route = observation.current().unwrap();
    assert_eq!(route.backend, EncoderBackend::Qsv);
    assert_eq!(route.label.as_deref(), Some("/dev/dri/renderD999999"));
    rx.try_recv().unwrap();

    let fallback = peer.for_desktop_encoder(EncoderBackend::Software, None);
    assert!(observation.current().is_none());
    assert!(fallback.try_send_native_desktop_frame(7, Bytes::from_static(b"fresh"), true, 60));
    drop(intel);
    assert_eq!(observation.current().unwrap().backend, EncoderBackend::Software);
    drop(fallback);
    assert!(observation.current().is_none());
}

#[test]
fn desktop_pause_only_fences_current_output_and_cannot_purge_replacement() {
    use crate::media::{dynamic_packet::VideoPacketFormat, encoder::EncoderBackend};
    use crate::proto::ps_rpc::package_config::PackageType;

    let q = Arc::new(QueuedVideoQueue::new());
    let peer = PeerSender::new_managed(
        mpsc::channel(1).0, q.clone(), "test".into(),
        Arc::new(Mutex::new(None)), watch::channel(0).1,
    );
    let format = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
    let packet = |n| format.serialize_extensions(n, &[], b"au");
    let observation = DesktopEncoderObservation::new(format);
    let worker = peer.observing_desktop_encoder(observation.clone());
    let old = worker.for_desktop_encoder(EncoderBackend::Qsv, None);
    let other = peer.observing_desktop_encoder(DesktopEncoderObservation::new(format));
    assert!(old.try_send_native_desktop_frame(3, packet(41), true, 90));
    assert!(other.try_send_desktop_frame(4, packet(9), true, 60));
    assert!(worker.pause_desktop_encoder(3));
    assert!(!old.try_send_native_desktop_frame(3, packet(42), true, 90));
    let resumed = worker.for_desktop_encoder(EncoderBackend::Qsv, None);
    assert!(!resumed.try_send_native_desktop_frame(3, packet(42), false, 90));
    assert_eq!(q.try_pop().unwrap().pkt.channel, 4);
    assert!(q.try_pop().is_none());
    assert!(resumed.try_send_native_desktop_frame(3, packet(42), true, 90));
    let next = peer.restart_desktop_encoder(&observation, 3);
    let replacement = peer.observing_desktop_encoder(next);
    assert_eq!(replacement.desktop_start_index(), 43);
    assert!(replacement.try_send_desktop_frame(3, packet(43), true, 90));
    assert!(!worker.pause_desktop_encoder(3));
    assert_eq!(q.try_pop().unwrap().pkt.payload, packet(43));
}

#[test]
fn usb_stereo_backpressure_cannot_admit_only_one_eye() {
    let (peer, mut rx, _fb) = PeerSender::usb(mpsc::channel(1).0, "usb".into(), UsbLinkSpeed::HighSpeed);
    let queue = |n: u8| peer.try_send_stereo_pair(
        (5, Bytes::from(vec![n, 0])), (7, Bytes::from(vec![n, 1])), true, 90);
    assert!(queue(1));
    let first = rx.try_recv().unwrap().into_current().unwrap();
    assert_eq!((first.channel, first.payload.as_ref()), (5, &[1,0][..]));
    assert!(!queue(2));
    let mate = rx.try_recv().unwrap().into_current().unwrap();
    assert_eq!((mate.channel, mate.payload.as_ref()), (7, &[1,1][..]));
    assert!(rx.try_recv().is_err());
    assert!(queue(3));
}

#[test]
fn usb_video_feedback_tracks_drops_slow_writes_and_audio_pressure() {
    let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
    let (mut peer, mut rx, fb) =
        PeerSender::usb(ctrl_tx, "usb".into(), UsbLinkSpeed::HighSpeed);
    let writer = peer.priority_receiver(ctrl_rx);
    assert_eq!(peer.usb_link_speed(), Some(UsbLinkSpeed::HighSpeed));
    assert!(peer.try_send_stereo_pair(
        (5, Bytes::from_static(b"l1")),
        (7, Bytes::from_static(b"r1")),
        true,
        90,
    ));
    // Queue capacity is 2; next stereo pair is rejected and counted once.
    assert!(!peer.try_send_stereo_pair(
        (5, Bytes::from_static(b"l2")),
        (7, Bytes::from_static(b"r2")),
        false,
        90,
    ));
    assert!(rx.try_recv().is_ok());
    assert!(rx.try_recv().is_ok());
    fb.record_video_write(Duration::from_millis(15), 10);
    fb.record_video_write(Duration::from_millis(10), 30);
    fb.record_video_write(Duration::from_millis(5), 5);
    for _ in 0..10 {
        assert!(peer.try_send_audio(3, Bytes::from_static(b"pcm")).unwrap());
    }
    writer.speaker.record_write(Duration::from_millis(25));
    let snap = peer.usb_video_feedback().unwrap();
    assert_eq!(snap.written, 3);
    assert_eq!(snap.dropped, 1);
    assert_eq!(snap.slow_writes, 2);
    assert_eq!(snap.last_write_us, 5_000);
    assert_eq!(snap.audio_dropped, 2);
    assert_eq!(snap.audio_late_writes, 1);
    drop(writer);
}

#[test]
fn desktop_restart_usb_drops_retired_packets_before_bulk_out() {
    let (peer, mut rx, _fb) = PeerSender::usb(mpsc::channel(1).0, "usb".into(), UsbLinkSpeed::SuperSpeed);
    let old = DesktopEncoderObservation::default();
    let sender = peer.observing_desktop_encoder(old.clone());
    assert!(sender.try_send_desktop_frame(5, Bytes::from_static(b"old"), true, 60));
    let next = peer.restart_desktop_encoder(&old, 5);
    assert!(rx.try_recv().unwrap().into_current().is_none());
    assert!(!sender.try_send_desktop_frame(5, Bytes::from_static(b"late"), true, 60));
    let sender = peer.observing_desktop_encoder(next);
    assert!(!sender.try_send_desktop_frame(5, Bytes::from_static(b"P"), false, 60));
    assert!(sender.try_send_desktop_frame(5, Bytes::from_static(b"IDR"), true, 60));
    assert_eq!(rx.try_recv().unwrap().into_current().unwrap().payload.as_ref(), b"IDR");
}

#[test]
fn desktop_restart_fences_late_encoders_and_keeps_each_stream_sequence() {
    use crate::media::{dynamic_packet::VideoPacketFormat, encoder::EncoderBackend};
    use crate::proto::ps_rpc::package_config::PackageType;

    let q = Arc::new(QueuedVideoQueue::new());
    let peer = PeerSender::new_managed(
        mpsc::channel(1).0, q.clone(), "test".into(),
        Arc::new(Mutex::new(None)), watch::channel(0).1,
    );
    let format = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
    let packet = |n| format.serialize_extensions(n, &[], b"au");
    let observation = DesktopEncoderObservation::new(format);
    let worker = peer.observing_desktop_encoder(observation.clone());
    let old = worker.for_desktop_encoder(EncoderBackend::Qsv, None);
    let other = peer.observing_desktop_encoder(DesktopEncoderObservation::new(format));
    assert!(old.try_send_native_desktop_frame(3, packet(41), true, 90));
    assert!(other.try_send_desktop_frame(4, packet(9), true, 60));
    let next = peer.restart_desktop_encoder(&observation, 3);
    let replacement = peer.observing_desktop_encoder(next.clone());
    assert_eq!(replacement.desktop_start_index(), 42);
    assert_eq!(other.desktop_start_index(), 10);
    assert_eq!(q.try_pop().unwrap().pkt.channel, 4);
    assert!(q.try_pop().is_none());
    assert!(!old.try_send_native_desktop_frame(3, packet(42), true, 90));
    let stale_fallback = worker.for_desktop_encoder(EncoderBackend::Software, None);
    assert!(!stale_fallback.try_send_desktop_frame(3, packet(42), true, 90));
    assert!(!replacement.try_send_desktop_frame(3, packet(42), false, 90));
    assert!(replacement.try_send_desktop_frame(3, packet(42), true, 90));
    assert!(!old.try_send_native_desktop_frame(3, packet(43), false, 90));
    assert_eq!(q.try_pop().unwrap().pkt.payload, packet(42));
    assert!(q.try_pop().is_none());
    assert_eq!(replacement.desktop_start_index(), 43);
    assert_eq!(peer.observing_desktop_encoder(DesktopEncoderObservation::new(format)).desktop_start_index(), 1);
    assert_eq!(peer.video_counts(3).0, 2);
    assert!(!q.take_overflowed());
}

#[test]
fn desktop_restart_wraps_dynamic_but_never_parses_raw_video() {
    use crate::media::dynamic_packet::VideoPacketFormat;
    use crate::proto::ps_rpc::package_config::PackageType;
    let (tx, mut rx) = mpsc::channel(1);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
    for (kind, payload, wanted) in [
        (PackageType::KDynamic, Bytes::copy_from_slice(&u32::MAX.to_be_bytes()), 0),
        (PackageType::KRaw, Bytes::from_static(b"raw"), 1),
    ] {
        let old = DesktopEncoderObservation::new(VideoPacketFormat { kind, legacy_dynamic: true });
        let sender = peer.observing_desktop_encoder(old.clone());
        assert!(sender.try_send_desktop_frame(7, payload.clone(), true, 60));
        assert_eq!(rx.try_recv().unwrap().payload, payload);
        let replacement = peer.observing_desktop_encoder(peer.restart_desktop_encoder(&old, 7));
        assert_eq!(replacement.desktop_start_index(), wanted);
        assert!(!replacement.try_send_desktop_frame(7, payload, false, 60));
    }
}

#[test]
fn unbound_desktop_never_writes_rpc() {
    let (tx, mut rx) = mpsc::channel(1);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
    assert!(!peer.try_send_native_desktop_frame(0, Bytes::from_static(b"idr"), true, 60));
    assert!(rx.try_recv().is_err());
    assert!(!peer.defer_unbound_desktop(3));
    assert!(!PeerSender::benchmark_sink((0, 0)).defer_unbound_desktop(0));
}

#[test]
fn prefixed_desktop_observation_and_diagnostics_read_prefix_bytes() {
    use crate::media::dynamic_packet::{DynamicExtension, VideoPacketFormat};
    use crate::proto::ps_rpc::package_config::PackageType;
    use crate::transport::PacketPrefix;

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
    let prefix = fmt.extensions_header_prefix(41, &exts).unwrap();
    let au = Bytes::from_static(&[0, 0, 0, 1, 0x40, 0x01]);
    let pkt = OutboundPacket::with_prefix(3, Some(prefix), au.clone());
    assert_eq!(diagnostic_dynamic_index_packet(&pkt), Some(41));

    let q = Arc::new(QueuedVideoQueue::new());
    let peer = PeerSender::new_managed(
        mpsc::channel(1).0,
        q.clone(),
        "test".into(),
        Arc::new(Mutex::new(None)),
        watch::channel(0).1,
    );
    let obs = DesktopEncoderObservation::new(fmt);
    let sender = peer.observing_desktop_encoder(obs.clone());
    assert!(sender.try_send_desktop_frame_prefixed(3, Some(prefix), au.clone(), true, 60));
    assert_eq!(sender.desktop_start_index(), 42);
    assert_eq!(peer.video_counts(3), (1, (prefix.len() + au.len()) as u64));

    // Byte budget accounting must include prefix bytes.
    // Keep the front item <= MAX_PER_CHANNEL_VIDEO_BYTES / 2 so byte_limit stays
    // MAX_PER_CHANNEL_VIDEO_BYTES (rather than expanding to MAX_KEYFRAME_BYTES).
    let half = MAX_PER_CHANNEL_VIDEO_BYTES / 2;
    assert!(q.push_desktop_frame(
        OutboundPacket::new(4, Bytes::from(vec![0u8; half - 64])),
        false,
        Some(60),
        false,
    ));
    let big_prefix = PacketPrefix::from_slice(&[0xAA; 64]).unwrap();
    assert!(q.push_desktop_frame(
        OutboundPacket::with_prefix(4, Some(big_prefix), Bytes::from(vec![0u8; half])),
        false,
        Some(60),
        false,
    ));
    // Total is already MAX_PER_CHANNEL_VIDEO_BYTES; even a 1-byte follow-up P-frame
    // must be rejected because prefix bytes were counted.
    assert!(!q.push_desktop_frame(
        OutboundPacket::new(4, Bytes::from_static(b"x")),
        false,
        Some(60),
        false,
    ));
    let popped = q.try_pop().unwrap();
    assert_eq!(popped.pkt.channel, 3);
    assert_eq!(popped.pkt.payload.as_ptr(), au.as_ptr());
    let (_, purged_bytes, _) = q.purge_all();
    assert_eq!(purged_bytes, MAX_PER_CHANNEL_VIDEO_BYTES);
}

#[test]
fn diagnostic_wire_index_checks_extension_boundaries() {
    use crate::media::dynamic_packet::{DynamicExtension, serialize_dynamic_extension_packet};
    let exts = [
        DynamicExtension::TimeStatics {
            pose_generated_timestamp_ns: 0, capture_start_timestamp_ns: 0, present_time_cost_ns: 0,
        },
        DynamicExtension::CodecInfo { start_timestamp_ms: 1, finish_timestamp_ms: 2 },
    ];
    for au in [&[0, 0, 1, 0x65][..], &[0, 0, 0, 1, 0x40, 1]] {
        let pkt = serialize_dynamic_extension_packet(42, &exts, au);
        assert_eq!(diagnostic_dynamic_index(&pkt), Some(42));
        for len in 0..=pkt.len() - au.len() {
            assert_eq!(diagnostic_dynamic_index(&pkt[..len]), None);
        }
        let mut invalid = pkt.to_vec();
        invalid[7..11].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(diagnostic_dynamic_index(&invalid), None);
        assert_eq!(diagnostic_dynamic_index(au), None);
    }
}

#[test]
fn diagnostic_wire_index_recognizes_legacy_header() {
    let mut p = vec![0u8; 48];
    p[..4].copy_from_slice(&1u32.to_be_bytes());
    p[16..20].copy_from_slice(&1f32.to_le_bytes());
    p.extend_from_slice(&[0, 0, 0, 1, 0x40, 1]);
    assert_eq!(diagnostic_dynamic_index(&p), Some(1));
    assert_eq!(diagnostic_dynamic_index(&p[48..]), None);
    p[16..20].fill(0);
    assert_eq!(diagnostic_dynamic_index(&p), None);
}
