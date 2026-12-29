use super::*;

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
    q.inner.lock().unwrap().channel_mut(1).unwrap().items[0].enqueued_at =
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
        assert_eq!(q.inner.lock().unwrap().channel(3).unwrap().dropped, 1);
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
        q.inner.lock().unwrap().channel_mut(3).unwrap().items.front_mut().unwrap().enqueued_at =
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
        g.channel_mut(3).unwrap().items.front_mut().unwrap().enqueued_at =
            Instant::now() - Duration::from_millis(45);
    }
    assert_eq!(q.purge_if_stale(STALE_VIDEO_AGE).0, 1);
    assert!(q.try_pop().is_none());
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
        assert!(!Arc::ptr_eq(g.channel(3).unwrap().drained.as_ref().unwrap(), g.channel(4).unwrap().drained.as_ref().unwrap()));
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

#[test]
fn byte_limit_only_expands_for_large_keyframe_head() {
    let large = MAX_PER_CHANNEL_VIDEO_BYTES / 2 + 1;
    let followup = MAX_PER_CHANNEL_VIDEO_BYTES / 2;

    // A large queued P-frame keeps byte_limit at MAX_PER_CHANNEL_VIDEO_BYTES.
    let q = QueuedVideoQueue::new();
    assert!(q.push_desktop_frame(
        OutboundPacket::new(3, Bytes::from(vec![1u8; large])),
        false,
        Some(60),
        false,
    ));
    assert!(!q.push_desktop_frame(
        OutboundPacket::new(3, Bytes::from(vec![2u8; followup])),
        false,
        Some(60),
        false,
    ));

    // A large queued keyframe expands byte_limit to MAX_KEYFRAME_BYTES.
    let q = QueuedVideoQueue::new();
    assert!(q.push_desktop_frame(
        OutboundPacket::new(3, Bytes::from(vec![1u8; large])),
        true,
        Some(60),
        false,
    ));
    assert!(q.push_desktop_frame(
        OutboundPacket::new(3, Bytes::from(vec![2u8; followup])),
        false,
        Some(60),
        false,
    ));
}

#[test]
fn stereo_byte_limit_only_expands_for_large_keyframe_head() {
    let large = MAX_PER_CHANNEL_VIDEO_BYTES / 2 + 1;
    let followup = MAX_PER_CHANNEL_VIDEO_BYTES / 2;
    let pair = |ch_l, ch_r, len, fill| {
        [
            OutboundPacket::new(ch_l, Bytes::from(vec![fill; len])),
            OutboundPacket::new(ch_r, Bytes::from(vec![fill; len])),
        ]
    };

    // Pop the initial IDR so a large P-frame sits at the front of the queue;
    // byte_limit must remain MAX_PER_CHANNEL_VIDEO_BYTES.
    let q = QueuedVideoQueue::new();
    assert!(q.push_stereo_pair(pair(1, 2, 16, 0), true, 90));
    assert!(q.try_pop().unwrap().is_keyframe);
    assert!(q.push_stereo_pair(pair(1, 2, large, 1), false, 90));
    assert!(!q.push_stereo_pair(pair(1, 2, followup, 2), false, 90));

    // A large queued stereo keyframe expands per-eye byte_limit to MAX_KEYFRAME_BYTES.
    let q = QueuedVideoQueue::new();
    assert!(q.push_stereo_pair(pair(1, 2, large, 1), true, 90));
    assert!(q.push_stereo_pair(pair(1, 2, followup, 2), false, 90));
}

#[test]
fn lock_free_desktop_feedback_matches_locked_state_across_push_pop_purge_and_sample() {
    let q = QueuedVideoQueue::new();
    let pkt = |b: u8| TransportPacket::new(3, Bytes::from(vec![b; 64]));
    let f0 = q.desktop_feedback_fast(3);
    assert_eq!((f0.pending_frames, f0.dropped, f0.needs_idr, f0.queue_age_us, f0.link.rtt_us), (0, 0, false, 0, 0));

    assert!(q.push_desktop_frame(pkt(1), true, Some(60), true));
    let f1 = q.desktop_feedback_fast(3);
    assert_eq!((f1.pending_frames, f1.dropped, f1.needs_idr), (1, 0, false));

    let mut writes = [WriteWindow::default(); 256];
    q.sample_link(Some(TcpInfoSnapshot { rtt_us: 4_200, ..Default::default() }), 0, &mut writes);
    assert_eq!(q.desktop_feedback_fast(3).link.rtt_us, 4_200);

    // Pop drains pending_frames to 0.
    assert!(q.try_pop().is_some());
    let f2 = q.desktop_feedback_fast(3);
    assert_eq!((f2.pending_frames, f2.queue_age_us, f2.needs_idr), (0, 0, false));

    // Purge sets needs_idr and increments dropped.
    assert!(q.push_desktop_frame(pkt(2), false, Some(60), true));
    assert_eq!(q.purge_all().0, 1);
    let f3 = q.desktop_feedback_fast(3);
    assert_eq!((f3.pending_frames, f3.dropped, f3.needs_idr), (0, 1, true));

    // Reconnect resets rtt_us to 0 and keeps needs_idr gated.
    q.reset_after_reconnect();
    let f4 = q.desktop_feedback_fast(3);
    assert_eq!((f4.pending_frames, f4.needs_idr, f4.link.rtt_us), (0, true, 0));
}
