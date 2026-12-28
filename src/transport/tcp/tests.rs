use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};

use super::transport::{
    AdmissionWait, BusyPoll, TcpTickGate, diagnostic_dynamic_index,
    diagnostic_dynamic_index_packet, dial_tcp, run_writer_half, video_can_start,
};
use super::*;
use crate::transport::{
    TransportPacket, framing::PacketDecoder, framing::encode_reconnect_hello,
    speaker::{PriorityReceiver, SpeakerQueue},
};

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

use crate::transport::framing::encode_packet;
use bytes::BytesMut;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn lan_dial_only_falls_back_when_allowed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let missing = Some("pico-missing0");
    assert!(dial_tcp(addr, missing, false).await.is_err());
    let stream = dial_tcp(addr, missing, true).await.unwrap();
    assert_eq!(stream.peer_addr().unwrap(), addr);
}

fn stereo_pair(left: u8, right: u8) -> [TransportPacket; 2] {
    [
        TransportPacket::new(left, Bytes::from_static(b"left")),
        TransportPacket::new(right, Bytes::from_static(b"right")),
    ]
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
fn retiring_stereo_generation_preserves_unrelated_channels_and_requires_idr() {
    let q = Arc::new(QueuedVideoQueue::new());
    let sender = PeerSender::new_managed(
        mpsc::channel(1).0, q.clone(), "test".into(),
        Arc::new(Mutex::new(None)), watch::channel(0).1,
    );
    assert!(q.push_frame(TransportPacket::new(8, Bytes::new()), true));
    assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
    sender.retire_stereo([1, 3]);
    assert!(q.push_stereo_pair(stereo_pair(1, 2), false, 90));
    sender.retire_stereo([1, 2]);
    assert_eq!(q.try_pop().unwrap().pkt.channel, 8);
    assert!(q.try_pop().is_none());
    assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));
    assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
}

#[test]
fn stereo_queue_rejection_never_enqueues_only_one_eye() {
    let q = QueuedVideoQueue::new();
    assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));
    assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
    let initial_drops = q.feedback(&[1, 2]).dropped;
    for _ in 1..MAX_PER_CHANNEL_VIDEO_PACKETS {
        assert!(q.push_stereo_pair(stereo_pair(1, 2), false, 90));
    }
    assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));
    assert!(q.feedback(&[2]).needs_idr);
    assert_eq!(q.feedback(&[1, 2]).dropped, initial_drops + 2);
    assert_eq!(q.purge_channels(false).0, 0);
    assert!(q.try_pop().unwrap().is_keyframe);
    assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));
    assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
    let pair = q.try_pop().unwrap();
    assert!(pair.is_keyframe);
    assert_eq!(pair.pkt.channel, 1);
    assert_eq!(pair.mate.unwrap().channel, 2);
    assert!(q.try_pop().is_none());
}

#[test]
fn stereo_purge_and_socket_change_require_a_new_idr() {
    let q = QueuedVideoQueue::new();
    assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
    q.inner.lock().unwrap().channels.get_mut(&1).unwrap().items[0].enqueued_at =
        Instant::now() - Duration::from_millis(65);
    let (count, bytes, _, resync) = q.purge_if_stale(STALE_VIDEO_AGE);
    assert_eq!((count, bytes, resync), (2, 9, true));
    assert!(q.try_pop().is_none());
    assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));

    assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
    let in_flight = q.try_pop().unwrap();
    assert_eq!(in_flight.packet_count(), 2);
    // Reconnect after both eyes were pulled from the queue, but potentially
    // before both reached the wire; the empty queue still needs a keyframe.
    q.reset_after_reconnect();
    assert!(!q.push_stereo_pair(stereo_pair(1, 2), false, 90));
    assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
    assert!(q.try_pop().unwrap().is_keyframe);
}

#[test]
fn stereo_byte_budget_is_independent_for_each_eye() {
    let q = QueuedVideoQueue::new();
    let [left, mut right] = stereo_pair(1, 2);
    right.payload = Bytes::from(vec![0; MAX_PER_CHANNEL_VIDEO_BYTES + 1]);
    assert!(q.push_stereo_pair([left, right.clone()], true, 90));

    let [left, _] = stereo_pair(1, 2);
    assert!(!q.push_stereo_pair([left, right], false, 90));
    assert!(q.try_pop().unwrap().is_keyframe);
    assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
    assert_eq!(q.purge_after_dropped_frame(1, 2), (0, 0, 0, false));
    assert_eq!(q.try_pop().unwrap().packet_count(), 2);
}

#[test]
fn stereo_rebind_drops_old_pairs_without_flushing_unrelated_video() {
    let q = QueuedVideoQueue::new();
    assert!(q.push_stereo_pair(stereo_pair(1, 2), true, 90));
    assert!(q.push_frame(
        TransportPacket::new(5, Bytes::new()),
        true
    ));
    assert!(!q.push_stereo_pair(stereo_pair(1, 3), false, 90));
    assert!(q.push_stereo_pair(stereo_pair(1, 3), true, 90));
    let pair = q.try_pop().unwrap();
    assert_eq!(pair.pkt.channel, 1);
    assert_eq!(pair.mate.unwrap().channel, 3);
    assert_eq!(q.try_pop().unwrap().pkt.channel, 5);
    assert!(q.try_pop().is_none());
}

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

#[test]
fn feedback_is_read_only_and_stereo_uses_the_slower_eye() {
    let q = QueuedVideoQueue::new();
    let pkt = |channel| TransportPacket::new(channel, Bytes::from_static(b"frame"));
    assert!(q.push_desktop_frame(pkt(3), true, Some(60), true));
    assert!(q.push_frame(pkt(7), true));
    assert!(q.push_frame(pkt(8), true));
    let mut writes = [WriteWindow::default(); 256];
    writes[3].frames = 15;
    writes[7].frames = 21;
    writes[8] = WriteWindow { frames: 16, delayed: 4 };
    let info = TcpInfoSnapshot { rtt_us: 3_000, total_retrans: 9, ..Default::default() };
    q.sample_link(Some(info), 100, &mut writes);
    let pair = q.feedback(&[7, 8]);
    assert_eq!((pair.written, pair.delayed, pair.link.active_channels), (16, 4, 3));
    assert_eq!(q.feedback(&[7, 9]).written, 0);
    assert_eq!(q.feedback(&[3]).delayed, 0);
    assert_eq!(q.purge_channels(false).0, 2);
    assert!(q.feedback(&[7, 8]).needs_idr);
    assert!(!q.feedback(&[3]).needs_idr);
    assert_eq!(q.try_pop().unwrap().pkt.channel, 3);
    q.sample_link(None, 0, &mut writes);
    let empty = q.feedback(&[7, 8]);
    assert_eq!((empty.written, empty.delayed, empty.link.sampled_at), (0, 0, None));
    assert!(q.push_frame(pkt(7), true)); // reuse a VR channel for a desktop and back
    assert!(q.push_desktop_frame(pkt(7), true, Some(60), true));
    assert!(q.push_frame(pkt(7), true));
    assert_eq!(q.purge_channels(false).0, 1);
    q.reset_after_reconnect();
    let screen = q.feedback(&[3]);
    assert!(screen.needs_idr); // even the already drained channel
    assert_ne!(screen.link.generation, pair.link.generation);
    assert_eq!(screen.link.retrans, 0);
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
        TransportPacket::with_prefix(1, Some(left_prefix), Bytes::from_static(b"left")),
        TransportPacket::new(2, Bytes::from_static(b"right")),
    ];
    assert!(queue.push_stereo_pair(pair, true, 90));
    assert_eq!(queue.purge_all().1, 5 + 4 + 5);
    let pair = [
        TransportPacket::with_prefix(1, Some(left_prefix), Bytes::from_static(b"left")),
        TransportPacket::new(2, Bytes::from_static(b"right")),
    ];
    assert!(queue.push_stereo_pair(pair, true, 90));
    let (resync, _resync_rx) = watch::channel(0);
    let (cancel, cancel_rx) = watch::channel(false);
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
    let pkt = TransportPacket::with_prefix(3, Some(prefix), au.clone());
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
        TransportPacket::new(4, Bytes::from(vec![0u8; half - 64])),
        false,
        Some(60),
        false,
    ));
    let big_prefix = PacketPrefix::from_slice(&[0xAA; 64]).unwrap();
    assert!(q.push_desktop_frame(
        TransportPacket::with_prefix(4, Some(big_prefix), Bytes::from(vec![0u8; half])),
        false,
        Some(60),
        false,
    ));
    // Total is already MAX_PER_CHANNEL_VIDEO_BYTES; even a 1-byte follow-up P-frame
    // must be rejected because prefix bytes were counted.
    assert!(!q.push_desktop_frame(
        TransportPacket::new(4, Bytes::from_static(b"x")),
        false,
        Some(60),
        false,
    ));
    let (_, purged_bytes, _) = q.purge_all();
    assert_eq!(purged_bytes, (prefix.len() + au.len()) + MAX_PER_CHANNEL_VIDEO_BYTES);
}

#[test]
fn tcp_info_congestion_heuristic_detects_retrans_and_saturation() {
    let base = TcpInfoSnapshot {
        rtt_us: 8_000,
        unacked: 4,
        snd_cwnd: 32,
        total_retrans: 10,
    };
    let healthy = TcpInfoSnapshot {
        rtt_us: 50_000,
        unacked: 10,
        snd_cwnd: 32,
        total_retrans: 15, // delta = 5 < 16
    };
    assert!(!is_tcp_congested(Some(base), healthy));

    let retrans_spike = TcpInfoSnapshot {
        rtt_us: 15_000,
        unacked: 8,
        snd_cwnd: 32,
        total_retrans: 28, // delta = 18 >= 16
    };
    assert!(is_tcp_congested(Some(base), retrans_spike));

    let cwnd_saturated = TcpInfoSnapshot {
        rtt_us: 90_000, // 90ms RTT >= 80ms
        unacked: 29,
        snd_cwnd: 32, // 90.6% in-flight >= 90%
        total_retrans: 10,
    };
    assert!(is_tcp_congested(Some(base), cwnd_saturated));
}

#[test]
fn fresh_idr_is_never_rejected_and_supersedes_queued_frames() {
    let q = QueuedVideoQueue::new();
    let pkt = |b: u8| TransportPacket::new(9, Bytes::from(vec![b; 512]));

    // Fill the per-channel queue to its limit: an IDR encoded now must still be accepted,
    // otherwise the decoder never resyncs and the stream freezes until the next GOP.
    assert!(q.push_frame(pkt(1), true));
    for _ in 0..(MAX_PER_CHANNEL_VIDEO_PACKETS - 1) {
        assert!(q.push_frame(pkt(2), false));
    }
    assert!(q.push_frame(pkt(3), true));
    let first = q.try_pop().expect("queued IDR");
    assert_eq!(
        &first.pkt.payload[..1],
        &[3],
        "IDR must replace the stale queue"
    );

    // While gated, an IDR is accepted and un-gates the channel for the following P-frames.
    let q = QueuedVideoQueue::new();
    assert!(q.push_frame(pkt(1), true));
    for _ in 0..(MAX_PER_CHANNEL_VIDEO_PACKETS - 1) {
        assert!(q.push_frame(pkt(2), false));
    }
    assert!(!q.push_frame(pkt(3), false));
    assert!(q.take_overflowed());
    assert!(!q.push_frame(pkt(4), false));
    assert!(q.push_frame(pkt(5), true));
    assert!(q.push_frame(pkt(6), false));
    let head = q.try_pop().expect("IDR head");
    assert_eq!(&head.pkt.payload[..1], &[5]);
    let next = q.try_pop().expect("P-frame after IDR");
    assert_eq!(&next.pkt.payload[..1], &[6]);
}

#[test]
fn dropped_popped_frame_gates_only_its_channel_even_when_empty() {
    let q = QueuedVideoQueue::new();
    let pkt = |channel| TransportPacket::new(channel, Bytes::from_static(b"frame"));
    assert!(q.push_frame(pkt(3), true));
    assert!(q.push_frame(pkt(4), true));
    assert_eq!(q.try_pop().unwrap().pkt.channel, 3);
    assert_eq!(q.purge_after_dropped_frame(3, 1).0, 0);
    assert!(!q.push_frame(pkt(3), false));
    assert!(q.push_frame(pkt(4), false));
    assert!(q.take_overflowed());
    assert!(q.push_frame(pkt(3), true));
    assert!(q.push_frame(pkt(3), false));
}

#[test]
fn dropped_desktop_frame_preserves_a_new_recovery_gop() {
    for native in [false, true] {
        let q = QueuedVideoQueue::new();
        let pkt = |payload: &'static [u8]| TransportPacket::new(3, Bytes::from_static(payload));
        assert!(q.push_desktop_frame(pkt(b"initial IDR"), true, Some(90), native));
        assert!(q.try_pop().unwrap().is_keyframe);
        assert!(q.push_desktop_frame(pkt(b"expired P"), false, Some(90), native));
        assert!(!q.try_pop().unwrap().is_keyframe);
        assert!(q.push_desktop_frame(pkt(b"new IDR"), true, Some(90), native));
        assert!(q.push_desktop_frame(pkt(b"new P"), false, Some(90), native));
        assert_eq!(q.purge_after_dropped_frame(3, 1), (0, 0, 0, false));
        assert_eq!(q.inner.lock().unwrap().channels[&3].dropped, 1);
        assert!(!q.take_overflowed());
        assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), b"new IDR");
        assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), b"new P");
    }
}

#[test]
fn native_desktop_congestion_preserves_reference_prefix_and_other_displays() {
    let q = QueuedVideoQueue::new();
    let pkt = |channel| TransportPacket::new(channel, Bytes::from_static(b"frame"));
    assert!(q.push_desktop_frame(pkt(3), true, Some(90), true));
    assert!(q.try_pop().unwrap().is_keyframe);
    assert!(q.push_desktop_frame(pkt(3), false, Some(90), true));
    assert_eq!(q.feedback(&[3]).pending_frames, 1);
    assert!(!q.push_desktop_frame(pkt(3), false, Some(90), true));
    assert!(q.feedback(&[3]).needs_idr);
    assert!(q.push_desktop_frame(pkt(4), true, Some(90), true));
    assert_eq!(q.purge_channels(false).0, 0);
    assert_eq!(q.try_pop().unwrap().pkt.channel, 3);
    assert_eq!(q.try_pop().unwrap().pkt.channel, 4);
    assert!(!q.take_overflowed());
    assert!(q.push_desktop_frame(pkt(3), true, Some(90), true));
    assert!(q.try_pop().unwrap().is_keyframe);
    assert!(!q.purge_after_dropped_frame(3, 1).3);
    assert!(q.feedback(&[3]).needs_idr);
    assert!(!q.take_overflowed());
}

#[test]
fn desktop_queue_absorbs_short_bursts_and_keeps_decodable_prefix() {
    let q = QueuedVideoQueue::new();
    let pkt = |channel| TransportPacket::new(channel, Bytes::from_static(b"frame"));
    assert!(q.push_desktop_frame(pkt(3), true, Some(90), false));
    for _ in 0..3 { assert!(q.push_desktop_frame(pkt(3), false, Some(90), false)); }
    assert!(!q.push_desktop_frame(pkt(3), false, Some(90), false));
    assert!(q.try_pop().unwrap().is_keyframe);
    for _ in 0..3 { assert!(!q.try_pop().unwrap().is_keyframe); }
    assert!(!q.push_desktop_frame(pkt(3), false, Some(90), false));
    assert!(q.push_desktop_frame(pkt(3), true, Some(90), false));
    assert!(q.try_pop().unwrap().is_keyframe);
    for _ in 0..3 { assert!(q.push_desktop_frame(pkt(3), false, Some(90), false)); }
    assert!(!q.push_desktop_frame(pkt(3), false, Some(90), false));
    assert_eq!(q.feedback(&[3]).pending_frames, 3);
    // A historical TCP_INFO spike must not purge a fresh desktop prefix.
    assert_eq!(q.purge_channels(false).0, 0);
    // Normal VR queue is unchanged.
    assert!(q.push_frame(pkt(4), true));
    for _ in 0..3 { assert!(q.push_frame(pkt(4), false)); }
}

#[test]
fn desktop_periodic_idr_preserves_fresh_prefix_and_recovers_after_loss() {
    for native in [false, true] {
        let q = QueuedVideoQueue::new();
        let pkt = |v| TransportPacket::new(3, Bytes::from(vec![v]));
        assert!(q.push_desktop_frame(pkt(1), true, Some(60), native));
        assert!(q.try_pop().unwrap().is_keyframe);
        assert!(q.push_desktop_frame(pkt(2), false, Some(60), native));
        assert!(q.push_desktop_frame(pkt(3), true, Some(60), native));
        assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), &[2]);
        assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), &[3]);

        assert!(q.push_desktop_frame(pkt(4), false, Some(60), native));
        assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), &[4]);
        assert!(q.push_desktop_frame(pkt(5), false, Some(60), native));
        assert!(q.push_desktop_frame(pkt(6), true, Some(60), native));
        let (count, bytes, _, resync) = q.purge_after_dropped_frame(3, 1);
        assert_eq!((count, bytes, resync), (1, 1, false));
        assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), &[6]);
        assert!(!q.feedback(&[3]).needs_idr);

        assert!(q.push_desktop_frame(pkt(7), false, Some(60), native));
        assert!(q.push_desktop_frame(pkt(8), true, Some(60), native));
        q.inner.lock().unwrap().channels.get_mut(&3).unwrap().items.front_mut().unwrap().enqueued_at =
            Instant::now() - Duration::from_millis(80);
        assert_eq!(q.purge_if_stale(STALE_VIDEO_AGE).0, 1);
        assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), &[8]);
    }
}

#[tokio::test]
async fn video_wait_is_cancel_safe_and_does_not_remove_frame() {
    let q = QueuedVideoQueue::new();
    assert!(tokio::time::timeout(Duration::from_millis(5), q.wait_pending()).await.is_err());
    assert!(q.push_frame(TransportPacket::new(7, Bytes::from_static(b"video")), true));
    assert!(q.wait_pending().await);
    assert!(q.wait_pending().await);
    assert_eq!(q.try_pop().unwrap().pkt.payload.as_ref(), b"video");
    q.close();
    assert!(!q.wait_pending().await);
}

#[test]
fn video_admission_reserves_socket_headroom_for_active_audio() {
    assert!(video_can_start(false, u32::MAX));
    assert!(video_can_start(true, 0));
    assert!(video_can_start(true, AUDIO_VIDEO_UNSENT_LIMIT));
    assert!(!video_can_start(true, AUDIO_VIDEO_UNSENT_LIMIT + 1));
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

#[test]
fn desktop_frame_expiry_tracks_refresh_rate() {
    assert_eq!(desktop_frame_age(60), Duration::from_micros(50_000));
    assert_eq!(desktop_frame_age(90), Duration::from_micros(33_333));
    assert_eq!(desktop_frame_age(120), Duration::from_micros(25_000));
    assert_eq!(desktop_frame_age(165), Duration::from_micros(25_000));
    let q = QueuedVideoQueue::new();
    let pkt = TransportPacket::new(3, Bytes::from_static(b"frame"));
    assert!(q.push_desktop_frame(pkt, false, Some(90), false));
    {
        let mut g = q.inner.lock().unwrap();
        g.channels.get_mut(&3).unwrap().items.front_mut().unwrap().enqueued_at =
            Instant::now() - Duration::from_millis(45);
    }
    assert_eq!(q.purge_if_stale(STALE_VIDEO_AGE).0, 1);
    assert!(q.try_pop().is_none());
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
#[cfg(target_os = "linux")]
fn busy_poll_changes_only_on_media_transitions() {
    let now = Instant::now();
    let mut busy = BusyPoll { adaptive: true, active: true, last_media: now };
    let later = now + Duration::from_secs(2);
    assert_eq!(busy.update(now, false), None);
    assert_eq!(busy.update(later, false), Some(0));
    assert_eq!(busy.update(later, false), None);
    assert_eq!(busy.update(later, true), Some(50));
    assert_eq!(busy.update(later, true), None);
    busy.adaptive = false;
    assert_eq!(busy.update(later + Duration::from_secs(5), false), None);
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
    assert!(!should_split_stereo_for_audio(false, 512 * 1024, 512 * 1024, 1024));
    assert!(!should_split_stereo_for_audio(true, 16 * 1024, 16 * 1024, 0));
    assert!(should_split_stereo_for_audio(true, 40 * 1024, 40 * 1024, 0));
    assert!(should_split_stereo_for_audio(true, 1024, 1024, 1));
}

#[test]
fn desktop_drain_isolated_by_channel() {
    let q = QueuedVideoQueue::new();
    for channel in [3, 4] {
        assert!(q.push_frame(TransportPacket::new(channel, Bytes::from_static(b"idr")), true));
        assert!(!q.wait_drained(channel, Duration::ZERO));
    }
    {
        let g = q.inner.lock().unwrap();
        assert!(!Arc::ptr_eq(g.channels[&3].drained.as_ref().unwrap(), g.channels[&4].drained.as_ref().unwrap()));
    }
    assert_eq!(q.try_pop().unwrap().pkt.channel, 3);
    assert!(q.wait_drained(3, Duration::ZERO));
    assert!(!q.wait_drained(4, Duration::ZERO));
}

#[test]
fn desktop_drain_handles_pop_purge_reset_and_timeout() {
    let q = QueuedVideoQueue::new();
    for action in 0..4 {
        assert!(q.push_frame(TransportPacket::new(3, Bytes::from_static(b"idr")), true));
        assert!(q.wait_drained(4, Duration::ZERO));
        assert!(!q.wait_drained(3, Duration::ZERO));
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| q.wait_drained(3, Duration::from_secs(2)));
            match action {
                0 => { q.try_pop().unwrap(); }
                1 => { q.purge_all(); }
                2 => q.reset_after_reconnect(),
                _ => q.close(),
            }
            assert!(waiter.join().unwrap());
        });
        assert!(q.wait_drained(3, Duration::ZERO));
    }
}

#[test]
fn queued_video_queue_purge_all_and_keyframe_gating() {
    let q = QueuedVideoQueue::new();
    // Send initial IDR on channel 3
    assert!(q.push_frame(
        TransportPacket::new(3, Bytes::from(vec![0u8; 1024])),
        true
    ));
    for i in 1..4u8 {
        assert!(q.push_frame(
            TransportPacket::new(3, Bytes::from(vec![i; 1024])),
            false
        ));
    }
    let (cnt, bytes, _) = q.purge_all();
    assert_eq!(cnt, 4);
    assert_eq!(bytes, 4096);
    assert!(q.try_pop().is_none());

    // Orphaned P-frame after purge is dropped until IDR arrives
    assert!(!q.push_frame(
        TransportPacket::new(3, Bytes::from(vec![9u8; 512])),
        false
    ));
    // Next IDR unlocks channel
    assert!(q.push_frame(
        TransportPacket::new(3, Bytes::from(vec![7u8; 512])),
        true
    ));
    assert!(q.try_pop().is_some());

    // Fill channel 4 past MAX_PER_CHANNEL_VIDEO_PACKETS with P-frames -> overflow gates channel
    assert!(q.push_frame(
        TransportPacket::new(4, Bytes::from(vec![1u8; 256])),
        true
    ));
    for _ in 0..(MAX_PER_CHANNEL_VIDEO_PACKETS - 1) {
        assert!(q.push_frame(
            TransportPacket::new(4, Bytes::from(vec![2u8; 256])),
            false
        ));
    }
    assert!(!q.push_frame(
        TransportPacket::new(4, Bytes::from(vec![3u8; 256])),
        false
    ));
    assert!(q.take_overflowed());
    assert!(!q.push_frame(
        TransportPacket::new(4, Bytes::from(vec![4u8; 256])),
        false
    ));
    assert!(q.push_frame(
        TransportPacket::new(4, Bytes::from(vec![5u8; 256])),
        true
    ));
    assert!(q.try_pop().is_some());
}

#[tokio::test]
async fn transparent_prc1_reconnect_preserves_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let registry = TcpReconnectRegistry::new();

    // Spawn server accept loop using accept_tcp_with_reconnect
    let reg_srv = registry.clone();
    let (srv_sess_tx, mut srv_sess_rx) = mpsc::channel(4);
    let srv_task = tokio::spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                break;
            };
            let r = reg_srv.clone();
            let stx = srv_sess_tx.clone();
            tokio::spawn(async move {
                if let Ok(Some(pair)) = accept_tcp_with_reconnect(stream, peer, r).await {
                    let _ = stx.send(pair).await;
                }
            });
        }
    });

    // Client connects with initial PRC1 token
    let token = 0x1122_3344_5566_7788u64;
    let mut c1 = TcpStream::connect(addr).await.unwrap();
    c1.write_all(&encode_reconnect_hello(token)).await.unwrap();
    let mut wire = BytesMut::new();
    encode_packet(0, b"msg-before-drop", &mut wire).unwrap();
    c1.write_all(&wire).await.unwrap();

    let (srv_sender, mut srv_rx) =
        tokio::time::timeout(Duration::from_secs(2), srv_sess_rx.recv())
            .await
            .unwrap()
            .unwrap();
    let mut resync_rx = srv_sender.subscribe_resync().unwrap();
    let p1 = tokio::time::timeout(Duration::from_secs(2), srv_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&p1.payload[..], b"msg-before-drop");

    // Simulate abrupt Wi-Fi drop on client socket #1
    let before_drop = srv_sender.audio_epoch();
    drop(c1);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Client reconnects on a brand-new TCP socket with the SAME PRC1 token
    let mut c2 = TcpStream::connect(addr).await.unwrap();
    c2.write_all(&encode_reconnect_hello(token)).await.unwrap();
    wire.clear();
    encode_packet(0, b"msg-after-reconnect", &mut wire).unwrap();
    c2.write_all(&wire).await.unwrap();

    // Same existing session receives post-reconnect packet & triggers keyframe resync!
    let p2 = tokio::time::timeout(Duration::from_secs(2), srv_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&p2.payload[..], b"msg-after-reconnect");
    assert!(*resync_rx.borrow_and_update() >= 1);

    // A capture started on the first socket must not reach the second one.
    assert!(!srv_sender.try_send_audio_at(before_drop, 7, Bytes::from_static(b"old")).unwrap());

    // Server reply also arrives on client socket #2
    srv_sender
        .send(0, Bytes::from_static(b"reply-on-c2"))
        .await
        .unwrap();
    let mut dec = PacketDecoder::new();
    let mut buf = [0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(2), c2.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    dec.push(&buf[..n]);
    let reply = dec.decode_next().unwrap().unwrap();
    assert_eq!(&reply.payload[..], b"reply-on-c2");

    // No second PeerSession was created
    assert!(srv_sess_rx.try_recv().is_err());

    drop(c2);
    drop(srv_rx);
    srv_task.abort();
}

#[tokio::test]
async fn rpc_first_dial_starts_with_connect_peer_service() {
    use crate::proto::ps_rpc::{ConnectPeerServiceReq, Request};
    use crate::session::{PeerSession, ServerConfig};
    use crate::vr::session::VrTrackingHub;
    use prost::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = connect_tcp_with_recovery(addr, false).await.unwrap();
    let (mut socket, _) = listener.accept().await.unwrap();
    let session = PeerSession::new(ServerConfig::default(), tx, VrTrackingHub::new())
        .with_rpc_first_dial(true);
    let task = tokio::spawn(session.run(rx, true));
    tokio::time::timeout(Duration::from_secs(3), async {
        assert_eq!(socket.read_u8().await.unwrap(), 0);
        let len = socket.read_u32().await.unwrap() as usize;
        assert!((2..=65536).contains(&len));
        let mut payload = vec![0; len];
        socket.read_exact(&mut payload).await.unwrap();
        assert_eq!(payload[0], 0x30);
        let rpc = Request::decode(&payload[1..]).unwrap();
        assert_eq!(rpc.cmd_id, 101);
        let req = ConnectPeerServiceReq::decode(&rpc.body[..]).unwrap();
        assert!(req.device_info.is_some() && req.service_info.is_some());
        assert!(!req.connection_id.is_empty());
    })
    .await
    .unwrap();
    task.abort();
}

#[tokio::test]
async fn client_connect_tcp_recovers_transparently_with_prc1() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Accept initial connection, verify PRC1 + first msg, then forcibly close it,
    // then accept the automatic reconnect socket with the SAME PRC1 token!
    let srv = tokio::spawn(async move {
        let (mut s1, _) = listener.accept().await.unwrap();
        let tok1 = peek_reconnect_hello(&mut s1)
            .await
            .unwrap()
            .expect("initial PRC1 token");
        let mut dec = PacketDecoder::new();
        let mut buf = [0u8; 256];
        let n = s1.read(&mut buf).await.unwrap();
        dec.push(&buf[..n]);
        let p1 = dec.decode_next().unwrap().unwrap();
        assert_eq!(&p1.payload[..], b"hello-1");
        // Drop socket #1 to trigger client-side 5s transparent recovery
        drop(s1);

        let (mut s2, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let tok2 = peek_reconnect_hello(&mut s2)
            .await
            .unwrap()
            .expect("reconnect PRC1 token");
        assert_eq!(tok1, tok2);

        let mut wire = BytesMut::new();
        encode_packet(0, b"welcome-back", &mut wire).unwrap();
        s2.write_all(&wire).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let (client_tx, mut client_rx) = connect_tcp_with_prc1(addr, true).await.unwrap();
    let mut resync_rx = client_tx.subscribe_resync().unwrap();
    client_tx
        .send(0, Bytes::from_static(b"hello-1"))
        .await
        .unwrap();

    let back = tokio::time::timeout(Duration::from_secs(3), client_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&back.payload[..], b"welcome-back");
    assert!(*resync_rx.borrow_and_update() >= 1);

    drop(client_rx);
    srv.await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_tcp_qos_and_tcp_info_work_on_loopback() {
    use std::os::unix::io::AsRawFd;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept_task = tokio::spawn(async move { listener.accept().await.unwrap() });
    let client = TcpStream::connect(addr).await.unwrap();
    let (_server, _) = accept_task.await.unwrap();

    configure_tcp_stream(&client);
    let info =
        read_tcp_info(client.as_raw_fd()).expect("TCP_INFO should succeed on Linux socket");
    assert!(info.snd_cwnd > 0);
}
