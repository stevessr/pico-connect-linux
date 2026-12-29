use super::*;

/// Frames arbitrary PipeWire capture chunks into exact `AUDIO_FRAME_BYTES` PCM packets.
pub(super) struct SpeakerFramer {
    buf: Vec<u8>,
}

impl SpeakerFramer {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4 * AUDIO_FRAME_BYTES),
        }
    }

    fn clear(&mut self) {
        self.buf.clear();
    }

    fn push(&mut self, mut src: &[u8], mut emit: impl FnMut(Bytes)) {
        while !src.is_empty() {
            if self.buf.is_empty() && src.len() >= AUDIO_FRAME_BYTES {
                emit(Bytes::copy_from_slice(&src[..AUDIO_FRAME_BYTES]));
                src = &src[AUDIO_FRAME_BYTES..];
                continue;
            }
            let need = AUDIO_FRAME_BYTES - self.buf.len();
            let take = need.min(src.len());
            self.buf.extend_from_slice(&src[..take]);
            src = &src[take..];
            if self.buf.len() == AUDIO_FRAME_BYTES {
                emit(Bytes::copy_from_slice(&self.buf));
                self.buf.clear();
            }
        }
    }
}

#[cfg(native_desktop)]

mod speaker_tests {
    use super::*;
    use crate::transport::tcp::spawn_tcp_transport;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn fragmented_monitor_pcm_reaches_tcp_only_on_active_remote_channel() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (server, addr) = listener.accept().await.unwrap();
        let (sender, _rx) = spawn_tcp_transport(server, addr);
        let (stop, mut rx) = watch::channel(Some(false));
        let ch = AtomicU8::new(0);
        let paused = AtomicBool::new(false);
        let silence = [0u8; AUDIO_FRAME_BYTES];
        forward_speaker(&silence[..], &sender, &ch, &paused, &mut rx).await;
        ch.store(9, Ordering::Relaxed);
        paused.store(true, Ordering::Relaxed);
        forward_speaker(&silence[..], &sender, &ch, &paused, &mut rx).await;
        paused.store(false, Ordering::Relaxed);
        let pcm: Vec<u8> = (0..AUDIO_FRAME_BYTES).map(|i| i as u8).collect();
        let (mut source, capture) = tokio::io::duplex(73);
        let work = forward_speaker(capture, &sender, &ch, &paused, &mut rx);
        let check = async {
            source.write_all(&pcm).await.unwrap();
            let mut frame = [0u8; 5 + AUDIO_FRAME_BYTES];
            client.read_exact(&mut frame).await.unwrap();
            assert_eq!(&frame[..5], &[9, 0, 0, 7, 128]);
            assert_eq!(&frame[5..], &pcm);
            source.write_all(&pcm[..17]).await.unwrap();
            stop.send(None).unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let (reason, ()) = tokio::join!(work, check);
            assert_eq!(reason, "stopped");
        }).await.unwrap();
    }
}

/// Spawn headset microphone receiver (HMD mic -> "PICO Headset Microphone" input device).

mod tests {
    use super::*;

    /// Lock-free test harness wrapping `MicProducer` + `MicConsumer`.
    struct MicJitterBuffer {
        producer: MicProducer,
        consumer: MicConsumer,
    }

    impl MicJitterBuffer {
        fn new() -> Self {
            Self::with_streaming(true)
        }

        fn with_streaming(streaming: bool) -> Self {
            let shared = Arc::new(MicShared::new(streaming));
            Self {
                producer: MicProducer::new(Arc::clone(&shared)),
                consumer: MicConsumer::new(shared),
            }
        }

        fn push(&mut self, packets: &[Bytes], now: std::time::Instant) -> usize {
            self.producer.push(packets, now)
        }

        fn pull(&mut self, dst: &mut [u8], now: std::time::Instant) {
            self.consumer.pull(dst, now);
        }

        fn effective_prefill(&self) -> usize {
            self.consumer.effective_prefill()
        }

        fn max_buffered(&self) -> usize {
            self.consumer.max_buffered()
        }

        fn prefill(&self) -> usize {
            self.consumer.prefill
        }

        fn stats(&self) -> MicJitterStats {
            self.producer.stats()
        }
    }

    fn constant_pcm(sample: i16, len: usize) -> Bytes {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len / MIC_SAMPLE_BYTES {
            out.extend_from_slice(&sample.to_le_bytes());
            out.extend_from_slice(&sample.to_le_bytes());
        }
        Bytes::from(out)
    }

    fn sample_at(buf: &[u8], frame: usize) -> i16 {
        let o = frame * MIC_SAMPLE_BYTES;
        i16::from_le_bytes([buf[o], buf[o + 1]])
    }

    #[test]
    fn playback_falls_back_only_to_non_headset_sinks() {
        let sinks = "0\tpico_headset_speaker\tVirtual\n1\tanalog\tDriver\n2\thdmi\tDriver\n3\tpico_headset_mic\tVirtual";
        assert_eq!(previous_sink(sinks, Some("hdmi")), Some("hdmi"));
        assert_eq!(previous_sink(sinks, Some("removed")), Some("analog"));
        assert_eq!(previous_sink("0\tpico_headset_speaker\n1\tpico_headset_mic", None), None);
    }

    #[test]
    fn mic_jitter_prefills_20ms_and_fades_in_from_silence() {
        let mut jb = MicJitterBuffer::new();
        let now = std::time::Instant::now();
        let mut out = vec![9u8; AUDIO_FRAME_BYTES];

        // First 10 ms packet stays primed -> silence output.
        assert_eq!(jb.push(&[constant_pcm(10_000, AUDIO_FRAME_BYTES)], now), 0);
        jb.pull(&mut out, now);
        assert!(out.iter().all(|&b| b == 0));

        // Second 10 ms packet meets 20 ms prefill -> starts playing with a 2 ms ramp from 0.
        assert_eq!(jb.push(&[constant_pcm(10_000, AUDIO_FRAME_BYTES)], now), 0);
        jb.pull(&mut out, now);
        assert!(sample_at(&out, 0) > 0 && sample_at(&out, 0) < 1_000);
        assert_eq!(sample_at(&out, MIC_RAMP_FRAMES - 1), 10_000);
        assert_eq!(sample_at(&out, 479), 10_000);

        // Next pull continues seamlessly with no ramp.
        jb.pull(&mut out, now);
        assert_eq!(sample_at(&out, 0), 10_000);
        assert_eq!(jb.stats().underruns, 0);
    }

    #[test]
    fn target_audio_latency_frames_prefers_5ms_on_usb() {
        assert_eq!(target_audio_latency_frames_with_override(true, None), 240);
        assert_eq!(target_audio_latency_frames_with_override(false, None), 480);
        assert_eq!(target_audio_latency_frames_with_override(true, Some(320)), 320);
        assert_eq!(target_audio_latency_frames_with_override(false, Some(64)), 128);
        assert_eq!(target_audio_latency_frames_with_override(false, Some(2000)), 960);
    }

    #[test]
    fn mic_usb_starts_with_10ms_prefill() {
        let shared = Arc::new(MicShared::new_with_prefill(true, MIC_USB_MIN_PREFILL));
        let consumer = MicConsumer::new(Arc::clone(&shared));
        assert_eq!(shared.min_prefill, MIC_USB_MIN_PREFILL);
        assert_eq!(consumer.effective_prefill(), MIC_USB_MIN_PREFILL);
        let wifi = Arc::new(MicShared::new(true));
        let wifi_consumer = MicConsumer::new(Arc::clone(&wifi));
        assert_eq!(wifi_consumer.effective_prefill(), MIC_MIN_PREFILL);
    }

    #[test]
    fn mic_jitter_raises_effective_prefill_for_large_quantum() {
        let mut jb = MicJitterBuffer::new();
        let now = std::time::Instant::now();
        let mut big_quantum = vec![0u8; 1024 * MIC_SAMPLE_BYTES]; // 4096 bytes (~21.3 ms)

        // Discover quantum size while priming.
        jb.pull(&mut big_quantum, now);
        assert!(big_quantum.iter().all(|&b| b == 0));
        assert!(jb.effective_prefill() >= big_quantum.len() + AUDIO_FRAME_BYTES);

        // 30 ms (3 packets = 5760 bytes) is still below 4096 + 1920 = 6016 bytes.
        assert_eq!(
            jb.push(&[constant_pcm(5000, 3 * AUDIO_FRAME_BYTES)], now),
            0
        );
        jb.pull(&mut big_quantum, now);
        assert!(big_quantum.iter().all(|&b| b == 0));

        // 4th packet unblocks and satisfies the full 4096-byte pull without underrun.
        assert_eq!(jb.push(&[constant_pcm(5000, AUDIO_FRAME_BYTES)], now), 0);
        jb.pull(&mut big_quantum, now);
        assert_eq!(sample_at(&big_quantum, MIC_RAMP_FRAMES), 5000);
        assert_eq!(jb.stats().underruns, 0);
    }

    #[test]
    fn mic_jitter_discards_full_inbox_and_stale_gaps_preserving_alignment() {
        let mut jb = MicJitterBuffer::new();
        let now = std::time::Instant::now();
        let pkt = constant_pcm(1234, AUDIO_FRAME_BYTES);

        // Full try_send inbox discards the entire batch and schedules reset_to_idx so the
        // RT consumer skips any stale bytes already queued in the ring without taking a lock.
        let mut out = vec![0u8; AUDIO_FRAME_BYTES];
        assert_eq!(jb.push(std::slice::from_ref(&pkt), now), 0);
        let full = vec![pkt.clone(); MIC_INBOX_PACKETS];
        assert_eq!(jb.push(&full, now), MIC_INBOX_PACKETS * AUDIO_FRAME_BYTES);
        jb.pull(&mut out, now);
        assert_eq!(jb.stats().buffered_bytes, 0);

        // Stale gap drops leftover ring audio, ignores malformed/oversized packets,
        // and keeps stereo s16le alignment.
        assert_eq!(jb.push(std::slice::from_ref(&pkt), now), 0);
        let resumed = now + MIC_STALE_GAP + std::time::Duration::from_millis(1);
        let bad = Bytes::from_static(&[1, 2, 3]);
        let huge = Bytes::from(vec![0u8; AUDIO_SPSC_CAP + MIC_SAMPLE_BYTES]);
        let discarded = bad.len() + huge.len();
        assert_eq!(
            jb.push(&[bad, constant_pcm(2000, AUDIO_FRAME_BYTES), huge], resumed),
            discarded
        );
        // Pull consumes reset_to_idx (dropping the stale packet) and primes on the fresh packet.
        jb.pull(&mut out, resumed);
        assert_eq!(jb.stats().buffered_bytes, AUDIO_FRAME_BYTES);
        assert_eq!(
            jb.push(&[constant_pcm(2000, AUDIO_FRAME_BYTES)], resumed),
            0
        );
        jb.pull(&mut out, resumed);
        assert_eq!(sample_at(&out, MIC_RAMP_FRAMES), 2000);
    }

    #[test]
    fn mic_jitter_overflow_caps_oldest_and_crossfades() {
        let mut jb = MicJitterBuffer::new();
        let now = std::time::Instant::now();
        let mut out = vec![0u8; AUDIO_FRAME_BYTES];

        // Prime and emit positive samples so last_sample = +20000.
        assert_eq!(
            jb.push(&[constant_pcm(20_000, 2 * AUDIO_FRAME_BYTES)], now),
            0
        );
        jb.pull(&mut out, now);
        assert_eq!(sample_at(&out, 479), 20_000);

        // Flood with negative samples beyond max_buffered -> consumer drops oldest, crossfades from +20000.
        let flood: Vec<_> = (0..12).map(|_| constant_pcm(-20_000, AUDIO_FRAME_BYTES)).collect();
        jb.push(&flood, now);
        jb.pull(&mut out, now);
        assert!(jb.stats().overruns > 0);
        assert!(jb.stats().buffered_bytes <= jb.max_buffered());
        assert!(sample_at(&out, 0) > 15_000);
        assert_eq!(sample_at(&out, MIC_RAMP_FRAMES - 1), -20_000);
    }

    #[test]
    fn mic_jitter_paused_staging_and_spsc_wraparound() {
        let mut jb = MicJitterBuffer::with_streaming(false);
        let now = std::time::Instant::now();
        // While PipeWire is not streaming, staging retains only the newest 20 ms cushion.
        let dropped = jb.push(
            &[
                constant_pcm(111, AUDIO_FRAME_BYTES),
                constant_pcm(222, AUDIO_FRAME_BYTES),
                constant_pcm(333, AUDIO_FRAME_BYTES),
            ],
            now,
        );
        assert_eq!(dropped, AUDIO_FRAME_BYTES);
        assert_eq!(jb.stats().buffered_bytes, MIC_MIN_PREFILL);
        assert_eq!(jb.producer.shared.ring.consumer_available(), 0);

        // Once streaming begins, staging flushes immediately with fresh samples (222 then 333).
        jb.producer.shared.streaming.store(true, Ordering::Release);
        jb.push(&[], now);
        let mut out = vec![0u8; AUDIO_FRAME_BYTES];
        jb.pull(&mut out, now);
        assert_eq!(sample_at(&out, MIC_RAMP_FRAMES), 222);
        jb.pull(&mut out, now);
        assert_eq!(sample_at(&out, 0), 333);

        // Force SPSC wrap-around across the 64 KiB boundary with zero corruption.
        let ring = SpscRing::new();
        let chunk = vec![0x5Au8; 10_000];
        let mut out_chunk = vec![0u8; 10_000];
        for i in 0..16u8 {
            let pat = vec![i.wrapping_add(1); 10_000];
            assert_eq!(ring.push_aligned(&pat, MIC_SAMPLE_BYTES), pat.len());
            assert!(ring.pop_exact(&mut out_chunk));
            assert_eq!(out_chunk, pat);
        }
        assert!(ring.push_exact(&chunk));
        assert_eq!(ring.consumer_available(), chunk.len());
        assert!(ring.pop_exact(&mut out_chunk));
        assert_eq!(out_chunk, chunk);
    }

    #[test]
    fn mic_jitter_underrun_fades_out_adapts_prefill_and_decays() {
        let mut jb = MicJitterBuffer::new();
        let t0 = std::time::Instant::now();
        let mut out = vec![0u8; AUDIO_FRAME_BYTES];

        // Start playing at 20 ms prefill (leaves 1 packet buffered), drain that packet,
        // then feed only half a packet so the next pull hits a partial underrun.
        jb.push(&[constant_pcm(12_000, 2 * AUDIO_FRAME_BYTES)], t0);
        jb.pull(&mut out, t0);
        jb.pull(&mut out, t0 + std::time::Duration::from_millis(10));
        jb.push(&[constant_pcm(12_000, AUDIO_FRAME_BYTES / 2)], t0 + std::time::Duration::from_millis(15));

        // Partial pull triggers underrun: fades tail smoothly to zero, bumps prefill to 30 ms.
        let t1 = t0 + std::time::Duration::from_millis(20);
        jb.pull(&mut out, t1);
        assert_eq!(sample_at(&out, 0), 12_000);
        let tail_start = (AUDIO_FRAME_BYTES / 2) / MIC_SAMPLE_BYTES;
        assert!(sample_at(&out, tail_start - 1).abs() < 200);
        assert!(out[AUDIO_FRAME_BYTES / 2..].iter().all(|&b| b == 0));
        assert_eq!(jb.stats().underruns, 1);
        assert_eq!(jb.prefill(), 3 * AUDIO_FRAME_BYTES);

        // After 30 s of steady playback, prefill decays back down to 20 ms.
        let t_later = t1 + MIC_PREFILL_DECAY;
        jb.push(&[constant_pcm(12_000, 3 * AUDIO_FRAME_BYTES)], t_later);
        jb.pull(&mut out, t_later);
        assert_eq!(jb.prefill(), MIC_MIN_PREFILL);
    }

    #[test]
    fn mic_jitter_drift_trim_triggers_only_on_sustained_surplus() {
        let mut jb = MicJitterBuffer::new();
        let t0 = std::time::Instant::now();
        let mut out = vec![0u8; AUDIO_FRAME_BYTES];
        let step = std::time::Duration::from_millis(10);

        // Start with 5 packets (50 ms) buffered while prefill is 20 ms.
        jb.push(&[constant_pcm(1000, 5 * AUDIO_FRAME_BYTES)], t0);
        jb.pull(&mut out, t0);
        assert_eq!(jb.stats().drift_trims, 0);

        // Sustain 40 ms post-pull reserve across the 4 s drift window (10 ms cadence).
        for i in 1..400u32 {
            let t = t0 + step * i;
            jb.push(&[constant_pcm(1000, AUDIO_FRAME_BYTES)], t);
            jb.pull(&mut out, t);
            assert_eq!(jb.stats().drift_trims, 0);
        }

        let t_end = t0 + MIC_DRIFT_WINDOW;
        jb.push(&[constant_pcm(1000, AUDIO_FRAME_BYTES)], t_end);
        jb.pull(&mut out, t_end);
        assert_eq!(jb.stats().drift_trims, 1);
        assert!(jb.stats().buffered_bytes <= jb.effective_prefill() + AUDIO_FRAME_BYTES);
    }

    #[test]
    fn speaker_framer_handles_arbitrary_quanta_and_clear() {
        let mut framer = SpeakerFramer::new();
        let mut frames = Vec::new();
        // 1024 bytes (256 frames) + 4096 bytes (1024 frames) + 640 bytes (160 frames) = 5760 = 3 * 1920.
        let full: Vec<u8> = (0..(3 * AUDIO_FRAME_BYTES)).map(|i| (i % 251) as u8).collect();
        framer.push(&full[..1024], |f| frames.push(f));
        assert!(frames.is_empty());
        framer.push(&full[1024..5120], |f| frames.push(f));
        assert_eq!(frames.len(), 2);
        framer.push(&full[5120..], |f| frames.push(f));
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].as_ref(), &full[..AUDIO_FRAME_BYTES]);
        assert_eq!(frames[1].as_ref(), &full[AUDIO_FRAME_BYTES..2 * AUDIO_FRAME_BYTES]);
        assert_eq!(frames[2].as_ref(), &full[2 * AUDIO_FRAME_BYTES..]);

        // Clearing discards partial frame so audio after pause never splices old bytes.
        framer.push(&full[..17], |_| panic!("should not emit partial frame"));
        framer.clear();
        frames.clear();
        framer.push(&full[..AUDIO_FRAME_BYTES], |f| frames.push(f));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].as_ref(), &full[..AUDIO_FRAME_BYTES]);
    }

    #[test]
    fn mic_writes_drop_whole_chunks_instead_of_blocking() {
        const TEST_PIPE_BYTES: libc::c_int = 32768;
        let mut fds = [0; 2];
        // SAFETY: plain pipe/fcntl calls on fds owned by this test.
        unsafe {
            assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK), 0);
            libc::fcntl(fds[1], libc::F_SETPIPE_SZ, TEST_PIPE_BYTES);
        }
        let pcm = vec![7u8; AUDIO_FRAME_BYTES];
        let mut written = 0;
        let mut dropped = 0;
        // Nobody reads: the pipe fills up and later writes must drop, not block.
        for _ in 0..64 {
            let d = write_mic_pcm(fds[1], &pcm).unwrap();
            written += pcm.len() - d;
            dropped += d;
        }
        assert!(written > 0 && written <= TEST_PIPE_BYTES as usize);
        assert!(dropped > 0);
        assert_eq!(written % 4, 0, "stereo s16 frames stay aligned");
        // SAFETY: closing our own fds.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn speaker_gain_handles_unity_mute_ramp_balance_and_boost_clamping() {
        let make_frame = |l: i16, r: i16, frames: usize| -> Vec<u8> {
            let mut buf = Vec::with_capacity(frames * MIC_SAMPLE_BYTES);
            for _ in 0..frames {
                buf.extend_from_slice(&l.to_le_bytes());
                buf.extend_from_slice(&r.to_le_bytes());
            }
            buf
        };
        let mut gain = SpeakerGain::new();

        // Unity leaves arbitrary bytes bit-identical.
        let orig: Vec<u8> = (0..AUDIO_FRAME_BYTES).map(|i| (i * 37) as u8).collect();
        let mut buf = orig.clone();
        gain.apply_s16le(&mut buf, 1.0, 1.0);
        assert_eq!(buf, orig);

        // Mute transition ramps monotonically down over RAMP_FRAMES (96 frames).
        let mut buf = make_frame(10_000, 10_000, 120);
        gain.apply_s16le(&mut buf, 0.0, 0.0);
        let first = sample_at(&buf, 0);
        assert!(first > 9_000 && first < 10_000, "first={first}");
        for i in 1..SpeakerGain::RAMP_FRAMES {
            assert!(sample_at(&buf, i) <= sample_at(&buf, i - 1));
        }
        assert_eq!(sample_at(&buf, SpeakerGain::RAMP_FRAMES - 1), 0);
        assert!(buf[SpeakerGain::RAMP_FRAMES * MIC_SAMPLE_BYTES..].iter().all(|&b| b == 0));

        // Steady silence stays all zero.
        let mut buf = make_frame(12_345, -12_345, 16);
        gain.apply_s16le(&mut buf, 0.0, 0.0);
        assert!(buf.iter().all(|&b| b == 0));

        // L/R balance ramps cleanly and converges to 50% L / 25% R.
        let mut buf = make_frame(20_000, 20_000, 120);
        gain.apply_s16le(&mut buf, 0.5, 0.25);
        let tail_l = i16::from_le_bytes([buf[119 * 4], buf[119 * 4 + 1]]);
        let tail_r = i16::from_le_bytes([buf[119 * 4 + 2], buf[119 * 4 + 3]]);
        assert_eq!((tail_l, tail_r), (10_000, 5_000));

        // Boost saturates cleanly to i16::MAX / i16::MIN without wrapping.
        let mut buf = make_frame(20_000, -20_000, 120);
        gain.apply_s16le(&mut buf, 2.5, 2.5);
        let max_l = i16::from_le_bytes([buf[119 * 4], buf[119 * 4 + 1]]);
        let min_r = i16::from_le_bytes([buf[119 * 4 + 2], buf[119 * 4 + 3]]);
        assert_eq!((max_l, min_r), (i16::MAX, i16::MIN));

        // Non-finite gains sanitize to unity (1.0); negative sanitizes to 0.0.
        gain.snap(f32::NAN, f32::INFINITY);
        let mut buf = make_frame(4_321, -4_321, 8);
        let expected = buf.clone();
        gain.apply_s16le(&mut buf, f32::NAN, f32::INFINITY);
        assert_eq!(buf, expected);

        gain.snap(-1.0, -0.5);
        let mut buf = make_frame(4_321, -4_321, 8);
        gain.apply_s16le(&mut buf, -1.0, -0.5);
        assert!(buf.iter().all(|&b| b == 0));

        // snap() updates immediately without ramp.
        gain.snap(0.5, 0.5);
        let mut buf = make_frame(10_000, 10_000, 4);
        gain.apply_s16le(&mut buf, 0.5, 0.5);
        assert_eq!(sample_at(&buf, 0), 5_000);
    }

    #[cfg(native_desktop)]
    #[tokio::test]
    async fn capture_eventfd_coalesces_wakes_and_avoids_lost_wakeups() {
        use tokio::io::Interest;
        use tokio::io::unix::AsyncFd;

        let ch = Arc::new(AtomicU8::new(5));
        let paused = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(native_pw::CaptureShared::new(Arc::clone(&ch), Arc::clone(&paused)).unwrap());
        // SAFETY: `CaptureWakeFd` holds an `Arc<CaptureShared>` owning `wake_fd` until after drop.
        let wake = unsafe {
            AsyncFd::register_with_interest(
                native_pw::CaptureWakeFd(Arc::clone(&shared)),
                Interest::READABLE,
            )
            .unwrap()
        };

        // Sub-frame push must not signal eventfd yet.
        let half = vec![0x11u8; AUDIO_FRAME_BYTES / 2];
        native_pw::push_capture_bytes(&shared, &half);
        assert!(!shared.signaled.load(Ordering::Acquire));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(15), wake.readable()).await.is_err());

        // Completing a full frame signals once; subsequent pushes coalesce while `signaled` stays true.
        native_pw::push_capture_bytes(&shared, &half);
        assert!(shared.signaled.load(Ordering::Acquire));
        let full = vec![0x22u8; AUDIO_FRAME_BYTES];
        native_pw::push_capture_bytes(&shared, &full);
        assert!(shared.signaled.load(Ordering::Acquire));

        let mut guard = tokio::time::timeout(std::time::Duration::from_millis(200), wake.readable())
            .await
            .unwrap()
            .unwrap();
        let _ = guard.try_io(|inner| inner.get_ref().0.drain_wake_fd());
        guard.clear_ready();
        // After draining and clearing readiness, `wake.readable()` must block instead of spinning.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(15), wake.readable())
                .await
                .is_err()
        );
        let mut out = [0u8; AUDIO_FRAME_BYTES];
        assert!(shared.ring.pop_exact(&mut out));
        assert_eq!(&out[..AUDIO_FRAME_BYTES / 2], &half[..]);
        assert!(shared.ring.pop_exact(&mut out));
        assert_eq!(&out[..], &full[..]);

        // Simulate concurrent push arriving while `signaled` is still true (coalesced, no eventfd write),
        // then consumer clears `signaled`, fences, and re-checks the ring.
        native_pw::push_capture_bytes(&shared, &full);
        shared.signaled.store(false, Ordering::Release);
        std::sync::atomic::fence(Ordering::SeqCst);
        assert!(shared.ring.consumer_available() >= AUDIO_FRAME_BYTES);
        assert!(shared.ring.pop_exact(&mut out));
        assert_eq!(shared.ring.consumer_available(), 0);

        // Next push after clearing `signaled` must re-arm eventfd cleanly.
        native_pw::push_capture_bytes(&shared, &full);
        let mut guard2 = tokio::time::timeout(std::time::Duration::from_millis(200), wake.readable())
            .await
            .unwrap()
            .unwrap();
        let _ = guard2.try_io(|inner| inner.get_ref().0.drain_wake_fd());
        guard2.clear_ready();
        assert!(shared.ring.pop_exact(&mut out));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(15), wake.readable())
                .await
                .is_err()
        );
        drop(wake);
        drop(shared);
    }

    #[test]
    fn speaker_gain_steady_q14_matches_unity_half_and_clamps_without_overflow() {
        let mut gain = SpeakerGain::new();
        gain.snap(1.0, 0.5);
        let samples: [i16; 8] = [-32768, -1000, -1, 0, 1, 1000, 16384, 32767];
        let mut buf = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            buf.extend_from_slice(&s.to_le_bytes());
        }
        gain.apply_s16le(&mut buf, 1.0, 0.5);
        for i in 0..4 {
            let l = i16::from_le_bytes([buf[i * 4], buf[i * 4 + 1]]);
            let r = i16::from_le_bytes([buf[i * 4 + 2], buf[i * 4 + 3]]);
            assert_eq!(l, samples[i * 2]);
            let exp_r = ((i32::from(samples[i * 2 + 1]) * 8192 + 8192) >> 14) as i16;
            assert_eq!(r, exp_r);
        }
        // Max boost (4.0) on i16 extremes must clamp cleanly with zero overflow.
        let mut ext = Vec::new();
        ext.extend_from_slice(&i16::MIN.to_le_bytes());
        ext.extend_from_slice(&i16::MAX.to_le_bytes());
        gain.snap(4.0, 4.0);
        gain.apply_s16le(&mut ext, 4.0, 4.0);
        assert_eq!(i16::from_le_bytes([ext[0], ext[1]]), i16::MIN);
        assert_eq!(i16::from_le_bytes([ext[2], ext[3]]), i16::MAX);
    }
}
