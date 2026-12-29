use super::*;
#[cfg(native_desktop)]
use super::native_pw;
#[cfg(any(not(native_desktop), test))]
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

use crate::transport::tcp::PeerSender;

/// Write PCM to a non-blocking pipe without ever blocking. Chunks of at most `PIPE_BUF` bytes
/// (a multiple of the 4-byte stereo frame) are written atomically, so a full pipe drops whole
/// chunks and never misaligns samples. Returns the bytes dropped, or an error if the pipe broke.
#[cfg(any(not(native_desktop), test))]
pub(in crate::media::audio) fn write_mic_pcm(fd: std::os::fd::RawFd, pcm: &[u8]) -> std::io::Result<usize> {
    const CHUNK: usize = libc::PIPE_BUF;
    const _: () = assert!(CHUNK.is_multiple_of(MIC_SAMPLE_BYTES));
    debug_assert!(pcm.len().is_multiple_of(MIC_SAMPLE_BYTES));
    let mut dropped = 0;
    for chunk in pcm.chunks(CHUNK) {
        loop {
            // SAFETY: `chunk` is a valid buffer for its whole length.
            let n = unsafe { libc::write(fd, chunk.as_ptr().cast(), chunk.len()) };
            if n == chunk.len() as isize {
                break;
            }
            if n >= 0 {
                // Nonblocking writes <= PIPE_BUF are atomic; fail closed if not a pipe.
                return Err(std::io::Error::other("short microphone pipe write"));
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => {
                    dropped += chunk.len();
                    break;
                }
                _ => return Err(err),
            }
        }
    }
    Ok(dropped)
}

/// Click-free stereo `s16le` gain/mute processor applied to captured speaker PCM.
/// Unity `(1.0, 1.0)` is a zero-cost no-op and steady silence `(0.0, 0.0)` uses `fill(0)`.
pub(in crate::media::audio) struct SpeakerGain {
    cur_l: f32,
    cur_r: f32,
}

impl SpeakerGain {
    pub(in crate::media::audio) const RAMP_FRAMES: usize = 96; // 2 ms @ 48 kHz

    pub(in crate::media::audio) fn new() -> Self {
        Self { cur_l: 1.0, cur_r: 1.0 }
    }

    fn sanitize_gain(g: f32) -> f32 {
        if !g.is_finite() {
            return 1.0;
        }
        let g = g.clamp(0.0, 4.0);
        if (g - 1.0).abs() < 1e-4 {
            1.0
        } else if g < 1e-5 {
            0.0
        } else {
            g
        }
    }

    /// Snap immediately to the current target gain (used while paused or unbound).
    pub(in crate::media::audio) fn snap(&mut self, target_l: f32, target_r: f32) {
        self.cur_l = Self::sanitize_gain(target_l);
        self.cur_r = Self::sanitize_gain(target_r);
    }

    pub(in crate::media::audio) fn apply_s16le(&mut self, pcm: &mut [u8], target_l: f32, target_r: f32) {
        let tl = Self::sanitize_gain(target_l);
        let tr = Self::sanitize_gain(target_r);
        if self.cur_l == 1.0 && self.cur_r == 1.0 && tl == 1.0 && tr == 1.0 {
            return;
        }
        if self.cur_l == 0.0 && self.cur_r == 0.0 && tl == 0.0 && tr == 0.0 {
            pcm.fill(0);
            return;
        }
        let start_l = self.cur_l;
        let start_r = self.cur_r;
        let frames = pcm.len() / MIC_SAMPLE_BYTES;
        if frames == 0 {
            return;
        }
        let ramp = if start_l != tl || start_r != tr {
            frames.min(Self::RAMP_FRAMES)
        } else {
            0
        };
        if ramp > 0 {
            let inv_ramp = 1.0 / (ramp as f32);
            let mut last_l = start_l;
            let mut last_r = start_r;
            let ramp_bytes = ramp * MIC_SAMPLE_BYTES;
            for (i, frame) in pcm[..ramp_bytes].chunks_exact_mut(MIC_SAMPLE_BYTES).enumerate() {
                let frac = (i + 1) as f32 * inv_ramp;
                let gl = if start_l != tl { start_l + (tl - start_l) * frac } else { tl };
                let gr = if start_r != tr { start_r + (tr - start_r) * frac } else { tr };
                last_l = gl;
                last_r = gr;
                let l = i16::from_le_bytes([frame[0], frame[1]]) as f32;
                let r = i16::from_le_bytes([frame[2], frame[3]]) as f32;
                let ol = (l * gl).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                let or = (r * gr).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                frame[0..2].copy_from_slice(&ol.to_le_bytes());
                frame[2..4].copy_from_slice(&or.to_le_bytes());
            }
            self.cur_l = if frames >= Self::RAMP_FRAMES { tl } else { last_l };
            self.cur_r = if frames >= Self::RAMP_FRAMES { tr } else { last_r };
        }
        let tail = &mut pcm[ramp * MIC_SAMPLE_BYTES..frames * MIC_SAMPLE_BYTES];
        if !tail.is_empty() {
            // Q14 fixed-point stays overflow-free in i32 for gain in [0.0, 4.0]:
            // max |i16::MIN * 65536 + 8192| <= i32::MAX, exact at 0.0 and 1.0.
            const Q14_SHIFT: u32 = 14;
            const Q14_SCALE: f32 = (1 << Q14_SHIFT) as f32;
            const Q14_HALF: i32 = 1 << (Q14_SHIFT - 1);
            let gl_q = (tl * Q14_SCALE).round() as i32;
            let gr_q = (tr * Q14_SCALE).round() as i32;
            if gl_q == 0 && gr_q == 0 {
                tail.fill(0);
            } else {
                for frame in tail.chunks_exact_mut(MIC_SAMPLE_BYTES) {
                    let l = i32::from(i16::from_le_bytes([frame[0], frame[1]]));
                    let r = i32::from(i16::from_le_bytes([frame[2], frame[3]]));
                    let ol = ((l * gl_q + Q14_HALF) >> Q14_SHIFT).clamp(-32768, 32767) as i16;
                    let or = ((r * gr_q + Q14_HALF) >> Q14_SHIFT).clamp(-32768, 32767) as i16;
                    frame[0..2].copy_from_slice(&ol.to_le_bytes());
                    frame[2..4].copy_from_slice(&or.to_le_bytes());
                }
            }
        }
    }
}

/// Spawn desktop audio capture (PC -> HMD speaker) on `channel`.
pub fn spawn_audio_sender(
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    paused: Arc<AtomicBool>,
    mut stop_rx: watch::Receiver<Option<bool>>,
) {
    tokio::spawn(async move {
        loop {
            let Ok(Some(keep_pc)) = stop_rx.wait_for(Option::is_some).await.map(|r| *r) else { break };
            let lock = devices_lock().lock().await;
            match stop_rx.has_changed() {
                Err(_) => break,
                Ok(true) => continue,
                Ok(false) => (),
            }
            let _lease = devices::Lease::acquire(&lock);
            let headset_sink = !keep_pc && devices::ensure_device(DefaultKind::Sink,devices::automatic())
                .await.unwrap_or_else(|err| { warn!(%err, "headset output unavailable"); false });
            drop(lock);
            if !matches!(stop_rx.has_changed(), Ok(false)) { continue; }
            #[cfg(native_desktop)]
            {
                use tokio::io::Interest;
                use tokio::io::unix::AsyncFd;

                let target = headset_sink.then_some(HEADSET_SPEAKER_NODE);
                let shared_and_wake = native_pw::CaptureShared::new(
                    Arc::clone(&channel),
                    Arc::clone(&paused),
                )
                .map(Arc::new)
                .and_then(|shared| {
                    // SAFETY: `CaptureWakeFd` holds an `Arc<CaptureShared>` owning `wake_fd`, so
                    // the fd stays open until after `AsyncFd::drop` deregisters it from epoll.
                    let wake = unsafe {
                        AsyncFd::register_with_interest(
                            native_pw::CaptureWakeFd(Arc::clone(&shared)),
                            Interest::READABLE,
                        )?
                    };
                    Ok((shared, wake))
                });
                let latency_frames = target_audio_latency_frames(sender.is_usb());
                let opened = match shared_and_wake {
                    Ok((shared, wake)) => native_pw::NativeCaptureStream::open(
                        target,
                        AUDIO_SAMPLE_RATE,
                        AUDIO_CHANNELS,
                        latency_frames,
                        Arc::clone(&shared),
                    )
                    .map(|stream| (shared, wake, stream)),
                    Err(err) => {
                        warn!(%err, "failed creating PipeWire capture eventfd");
                        None
                    }
                };
                if let Some((shared, wake, stream)) = opened {
                    info!(
                        channel = channel.load(Ordering::Relaxed),
                        headset_only = headset_sink,
                        latency_frames,
                        "{}",
                        crate::i18n::tr(
                            "started native PipeWire desktop audio capture (48kHz s16le 2ch)",
                            "已启动原生 PipeWire 桌面音频采集 (48kHz s16le 2ch)",
                        )
                    );
                    if headset_sink {
                        acquire_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                    }
                    let publish = tokio::spawn(publish_audio_nodes(headset_sink));
                    let mut slab = bytes::BytesMut::with_capacity(8 * AUDIO_FRAME_BYTES);
                    let mut gain = SpeakerGain::new();
                    let mut admitted = 0u64;
                    let mut rejected = 0u64;
                    let mut previous_drops = sender.audio_drops();
                    let mut previous_expired = sender.audio_expired();
                    let mut previous_overruns = shared.overruns.load(Ordering::Relaxed);
                    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(10));
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    ticker.tick().await;
                    let reason = loop {
                        tokio::select! {
                            biased;
                            _ = stop_rx.changed() => break "stopped",
                            _ = shared.dead.notified() => break "native PipeWire capture ended",
                            res = wake.readable() => {
                                let mut guard = match res {
                                    Ok(g) => g,
                                    Err(_) => break "native PipeWire capture wakeup failed",
                                };
                                let drain_res = guard.try_io(|inner| inner.get_ref().0.drain_wake_fd());
                                // `drain_wake_fd()` returns `Ok(())` on both drain and `WouldBlock`,
                                // so clear Tokio's cached edge-triggered readiness explicitly while
                                // `shared.signaled` is still true (preventing a 100% CPU busy-spin).
                                guard.clear_ready();
                                if let Ok(Err(err)) = drain_res {
                                    warn!(%err, "PipeWire capture eventfd read failed");
                                    break "native PipeWire capture wakeup failed";
                                }
                                let mut closed = false;
                                loop {
                                    let reset_to = shared.reset_to_idx.load(Ordering::Acquire);
                                    if shared.ring.advance_read_to(reset_to) {
                                        slab.clear();
                                    }
                                    let ch = channel.load(Ordering::Relaxed);
                                    if ch == 0 || paused.load(Ordering::Relaxed) {
                                        let (gl, gr) = shared.gains();
                                        gain.snap(gl, gr);
                                        let avail = shared.ring.consumer_available();
                                        shared.ring.skip_up_to(avail);
                                        slab.clear();
                                    } else {
                                        let epoch = sender.audio_epoch();
                                        while shared.ring.consumer_available() >= AUDIO_FRAME_BYTES {
                                            if slab.capacity() < AUDIO_FRAME_BYTES {
                                                slab.reserve(8 * AUDIO_FRAME_BYTES);
                                            }
                                            let ok = shared.ring.pop_exact_into(&mut slab, AUDIO_FRAME_BYTES);
                                            debug_assert!(ok);
                                            let mut frame = slab.split();
                                            let (gl, gr) = shared.gains();
                                            gain.apply_s16le(&mut frame, gl, gr);
                                            match sender.try_send_audio_at(epoch, ch, frame.freeze()) {
                                                Ok(true) => admitted += 1,
                                                Ok(false) => rejected += 1,
                                                Err(_) => {
                                                    closed = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    if closed {
                                        break;
                                    }
                                    // Clear coalesce flag and fence before re-checking the ring so a
                                    // concurrent RT push cannot observe `signaled == true` while we miss it.
                                    shared.signaled.store(false, Ordering::Release);
                                    std::sync::atomic::fence(Ordering::SeqCst);
                                    if shared.ring.consumer_available() < AUDIO_FRAME_BYTES
                                        || stop_rx.has_changed().unwrap_or(true)
                                    {
                                        break;
                                    }
                                }
                                if closed {
                                    break "transport closed";
                                }
                            }
                            _ = ticker.tick() => {
                                let ch = channel.load(Ordering::Relaxed);
                                let current = sender.audio_drops();
                                let expired = sender.audio_expired();
                                let overruns = shared.overruns.load(Ordering::Relaxed);
                                let queue_dropped = current.wrapping_sub(previous_drops);
                                let age_dropped = expired.wrapping_sub(previous_expired);
                                let ring_overruns = overruns.wrapping_sub(previous_overruns);
                                let dropped = queue_dropped + rejected;
                                if dropped > 0 || ring_overruns > 0 {
                                    warn!(channel = ch, admitted, dropped, queue_dropped, expired = age_dropped, overflow = queue_dropped.saturating_sub(age_dropped), ring_overruns, rejected, "{}", crate::i18n::tr("desktop audio frames dropped in the last 10 s", "过去 10 秒内发生桌面音频丢帧"));
                                } else if admitted > 0 {
                                    debug!(channel = ch, admitted, "{}", crate::i18n::tr("desktop audio frames queued in the last 10 s", "过去 10 秒内入队的桌面音频帧"));
                                }
                                previous_drops = current;
                                previous_expired = expired;
                                previous_overruns = overruns;
                                (admitted, rejected) = (0, 0);
                            }
                        }
                    };
                    publish.abort();
                    let _ = publish.await;
                    // Stop PipeWire RT callbacks first, then deregister epoll, then close eventfd.
                    drop(stream);
                    drop(wake);
                    drop(shared);
                    info!(
                        channel = channel.load(Ordering::Relaxed),
                        reason, "{}", crate::i18n::tr("PipeWire desktop audio capture stopped", "PipeWire 桌面音频采集已停止")
                    );
                    if headset_sink {
                        release_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                    }
                    if reason == "stopped" { continue; }
                } else {
                    warn!(
                        channel = channel.load(Ordering::Relaxed),
                        "{}",
                        crate::i18n::tr(
                            "native PipeWire capture unavailable; audio sender idle",
                            "原生 PipeWire 采集不可用；音频发送器处于空闲状态",
                        )
                    );
                }
            }
            #[cfg(not(native_desktop))]
            {
                let mut cmd = Command::new("pw-cat");
                cmd.args([
                    "--record",
                    "--raw",
                    "--format=s16",
                    "--rate=48000",
                    "--channels=2",
                    "--latency=10ms",
                    "-P",
                ]);
                // Record a sink's monitor: the "PICO Headset" sink apps play into, or (keep_pc_output)
                // whatever the PC plays on its default sink, whose speakers keep playing.
                cmd.arg("stream.capture.sink=true");
                if headset_sink {
                    cmd.arg(format!("--target={HEADSET_SPEAKER_NODE}"));
                }
                die_with_parent(&mut cmd);
                let child = cmd
                    .arg("-")
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .spawn();

                match child {
                    Ok(mut proc) => {
                        info!(
                            channel = channel.load(Ordering::Relaxed),
                            headset_only = headset_sink,
                            "{}",
                            crate::i18n::tr(
                                "started PipeWire desktop audio capture (48kHz s16le 2ch)",
                                "已启动 PipeWire 桌面音频采集 (48kHz s16le 2ch)",
                            )
                        );
                        if headset_sink {
                            acquire_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                        }
                        let publish = tokio::spawn(publish_audio_nodes(headset_sink));
                        let reason = forward_speaker(
                            proc.stdout.take().unwrap(), &sender, &channel, &paused, &mut stop_rx,
                        ).await;
                        publish.abort();
                        let _ = publish.await;
                        let _ = proc.kill().await;
                        info!(
                            channel = channel.load(Ordering::Relaxed),
                            reason, "{}", crate::i18n::tr("PipeWire desktop audio capture stopped", "PipeWire 桌面音频采集已停止")
                        );
                        if headset_sink {
                            release_default(DefaultKind::Sink, HEADSET_SPEAKER_NODE).await;
                        }
                        if reason == "stopped" { continue; }
                    }
                    Err(e) => {
                        warn!(
                            channel = channel.load(Ordering::Relaxed),
                            err = %e,
                            "{}",
                            crate::i18n::tr("pw-cat unavailable; audio sender idle", "pw-cat 不可用；音频发送器处于空闲状态")
                        );
                    }
                }
            }
            drop(_lease);
            // Capture EOF must not spin or re-acquire the default until resume.
            if stop_rx.changed().await.is_err() { break; }
        }
    });
}

/// Keep reading the monitor while paused or waiting for the remote channel.
/// Split owned PCM directly from a small slab instead of copying each frame.
#[cfg(any(not(native_desktop), test))]
pub(in crate::media::audio) async fn forward_speaker(
    mut capture: impl tokio::io::AsyncRead + Unpin,
    sender: &PeerSender,
    channel: &AtomicU8,
    paused: &AtomicBool,
    stop: &mut watch::Receiver<Option<bool>>,
) -> &'static str {
    let mut pcm = bytes::BytesMut::with_capacity(4 * AUDIO_FRAME_BYTES);
    let mut admitted = 0u64;
    let mut rejected = 0u64;
    let mut previous_drops = sender.audio_drops();
    let mut previous_expired = sender.audio_expired();
    let mut window = std::time::Instant::now();
    loop {
        let epoch = sender.audio_epoch();
        if stop.has_changed().unwrap_or(true) {
            return "stopped";
        }
        if pcm.capacity() < AUDIO_FRAME_BYTES {
            pcm.reserve(4 * AUDIO_FRAME_BYTES);
        }
        // Capture may fragment at any byte. Never send a partial frame or one
        // that crossed a pause, channel reassignment, stop or reconnect.
        let mut reader = (&mut capture).take(AUDIO_FRAME_BYTES as u64);
        while pcm.len() < AUDIO_FRAME_BYTES {
            tokio::select! {
                biased;
                _ = stop.changed() => return "stopped",
                res = reader.read_buf(&mut pcm) => match res {
                    Ok(0) => return "pw-cat capture ended",
                    Ok(_) => {}
                    Err(e) => {
                        debug!("{}", crate::tr_fmt!("PipeWire audio capture read failed: {e}", "读取 PipeWire 采集音频失败：{e}"));
                        return "pw-cat capture ended";
                    }
                }
            }
        }
        let ch = channel.load(Ordering::Relaxed);
        if ch == 0 || paused.load(Ordering::Relaxed) {
            pcm.clear();
            continue;
        }
        match sender.try_send_audio_at(epoch, ch, pcm.split().freeze()) {
            Ok(true) => admitted += 1,
            Ok(false) => rejected += 1,
            Err(_) => return "transport closed",
        }
        if window.elapsed() >= std::time::Duration::from_secs(10) {
            let current = sender.audio_drops();
            let expired = sender.audio_expired();
            let queue_dropped = current.wrapping_sub(previous_drops);
            let age_dropped = expired.wrapping_sub(previous_expired);
            let dropped = queue_dropped + rejected;
            if dropped > 0 {
                warn!(channel = ch, admitted, dropped, queue_dropped, expired = age_dropped, overflow = queue_dropped.saturating_sub(age_dropped), rejected, "{}", crate::i18n::tr("desktop audio frames dropped in the last 10 s", "过去 10 秒内发生桌面音频丢帧"));
            } else {
                debug!(channel = ch, admitted, "{}", crate::i18n::tr("desktop audio frames queued in the last 10 s", "过去 10 秒内入队的桌面音频帧"));
            }
            previous_drops = current;
            previous_expired = expired;
            (admitted, rejected) = (0, 0);
            window = std::time::Instant::now();
        }
    }
}


pub fn spawn_audio_receiver(
    mut rx: mpsc::Receiver<Bytes>,
    mut stop_rx: watch::Receiver<Option<bool>>,
    is_usb: bool,
) {
    tokio::spawn(async move {
        loop {
            let Ok(Some(keep_pc)) = stop_rx.wait_for(Option::is_some).await.map(|r| *r) else { break };
            let lock = devices_lock().lock().await;
            match stop_rx.has_changed() {
                Err(_) => break,
                Ok(true) => continue,
                Ok(false) => (),
            }
            // Don't replay the old session's microphone inbox on resume.
            for _ in 0..MIC_INBOX_PACKETS { if rx.try_recv().is_err() { break; } }
            let _lease = devices::Lease::acquire(&lock);
            let mic_ready = match devices::ensure_device(DefaultKind::Source, devices::automatic()).await {
                Ok(ready) => ready,
                Err(err) => {
                    warn!(%err, "microphone device unavailable");
                    false
                }
            };
            drop(lock);
            if stop_rx.has_changed().unwrap_or(true) { continue; }
            #[cfg(native_desktop)]
            {
                let min_prefill = if is_usb { MIC_USB_MIN_PREFILL } else { MIC_MIN_PREFILL };
                let shared = Arc::new(MicShared::new_with_prefill(false, min_prefill));
                let mut producer = MicProducer::new(Arc::clone(&shared));
                let dead = Arc::new(tokio::sync::Notify::new());
                let mic_latency_frames = target_audio_latency_frames(is_usb);
                let mut stream = if mic_ready {
                    let s = native_pw::NativeMicStream::open(
                        HEADSET_MIC_NODE,
                        AUDIO_SAMPLE_RATE,
                        AUDIO_CHANNELS,
                        mic_latency_frames,
                        Arc::clone(&shared),
                        Arc::clone(&dead),
                    );
                    if s.is_none() {
                        warn!("{}", crate::i18n::tr("native PipeWire microphone stream unavailable", "原生 PipeWire 麦克风流不可用"));
                    }
                    s
                } else {
                    None
                };
                let active = stream.is_some();
                if active {
                    info!(
                        default_input = !keep_pc,
                        "{}", crate::i18n::tr("started PICO headset microphone source", "已启动 PICO 头显麦克风音频源")
                    );
                    if !keep_pc {
                        acquire_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
                    }
                }
                let mut mic_bytes: u64 = 0;
                let mut dropped_bytes: u64 = 0;
                let mut win_start = std::time::Instant::now();
                let mut win_pkts: u32 = 0;
                let mut win_dropped: u64 = 0;
                let mut win_max_gap = std::time::Duration::ZERO;
                let mut last_pkt: Option<std::time::Instant> = None;
                let mut batch = Vec::with_capacity(MIC_INBOX_PACKETS);

                loop {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => break,
                        _ = dead.notified(), if stream.is_some() => {
                            warn!("{}", crate::i18n::tr("headset microphone PipeWire stream stopped", "头显麦克风 PipeWire 流已停止"));
                            stream = None;
                        }
                        count = rx.recv_many(&mut batch, MIC_INBOX_PACKETS) => {
                            if count == 0 { break; }
                            if mic_bytes == 0 {
                                debug!(bytes = batch[0].len(), "{}", crate::i18n::tr("first headset microphone audio received", "已收到首包头显麦克风音频"));
                            }
                            mic_bytes += batch.iter().map(Bytes::len).sum::<usize>() as u64;
                            let now = std::time::Instant::now();
                            if let Some(prev) = last_pkt.replace(now) {
                                win_max_gap = win_max_gap.max(now - prev);
                            }
                            win_pkts += count as u32;
                            let dropped = producer.push(&batch, now);
                            dropped_bytes += dropped as u64;
                            win_dropped += dropped as u64;
                            if now - win_start >= std::time::Duration::from_secs(10) {
                                let stats = producer.stats();
                                debug!(
                                    packets = win_pkts,
                                    dropped_bytes = win_dropped,
                                    underruns = stats.underruns,
                                    overruns = stats.overruns,
                                    drift_trims = stats.drift_trims,
                                    prefill_ms = (stats.prefill_bytes / MIC_SAMPLE_BYTES) as u64 * 1000 / AUDIO_SAMPLE_RATE as u64,
                                    buffered_ms = (stats.buffered_bytes / MIC_SAMPLE_BYTES) as u64 * 1000 / AUDIO_SAMPLE_RATE as u64,
                                    max_gap_ms = win_max_gap.as_millis() as u64,
                                    "{}", crate::i18n::tr("headset microphone 10 s stats", "头显麦克风统计（最近 10 秒）")
                                );
                                win_start = now;
                                win_pkts = 0;
                                win_dropped = 0;
                                win_max_gap = std::time::Duration::ZERO;
                            }
                            batch.clear();
                        }
                    }
                }
                if active && !keep_pc {
                    release_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
                }
                drop(stream);
                if rx.is_closed() { break; }
                debug!(
                    mic_bytes,
                    dropped_bytes, "{}", crate::i18n::tr("headset microphone receiver stopped", "头显麦克风接收已停止")
                );
            }
            #[cfg(not(native_desktop))]
            {
                use std::os::fd::AsRawFd;
                let mut proc_opt = if mic_ready {
                    let mut cmd = Command::new("pw-cat");
                    cmd.args([
                        "--playback",
                        "--raw",
                        "--format=s16",
                        "--rate=48000",
                        "--channels=2",
                        "--latency=10ms",
                        "-P",
                        "node.autoconnect=false node.name=pico-headset-mic-feed",
                        "-",
                    ]);
                    die_with_parent(&mut cmd);
                    cmd.stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                        .map_err(|e| warn!(err = %e, "{}", crate::i18n::tr("pw-cat unavailable for headset microphone", "pw-cat 不可用，头显麦克风未启动")))
                        .ok()
                } else {
                    None
                };
                let link_task = proc_opt.as_ref().map(|_| {
                    tokio::spawn(async {
                        let (mut fl, mut fr) = (false, false);
                        for _ in 0..20 {
                            if !fl {
                                fl = Command::new("pw-link")
                                    .args([
                                        "pico-headset-mic-feed:output_FL",
                                        &format!("{HEADSET_MIC_NODE}:input_FL"),
                                    ])
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .kill_on_drop(true)
                                    .status()
                                    .await
                                    .is_ok_and(|s| s.success());
                            }
                            if !fr {
                                fr = Command::new("pw-link")
                                    .args([
                                        "pico-headset-mic-feed:output_FR",
                                        &format!("{HEADSET_MIC_NODE}:input_FR"),
                                    ])
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .kill_on_drop(true)
                                    .status()
                                    .await
                                    .is_ok_and(|s| s.success());
                            }
                            if fl && fr {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    })
                });
                let stdin = proc_opt.as_mut().and_then(|p| p.stdin.take());
                let mut mic_fd = stdin.as_ref().map(|s| s.as_raw_fd());
                if let Some(fd) = mic_fd {
                    // SAFETY: plain fcntl calls on a pipe fd we own.
                    unsafe {
                        let flags = libc::fcntl(fd, libc::F_GETFL);
                        if flags >= 0 {
                            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                        }
                        libc::fcntl(fd, libc::F_SETPIPE_SZ, 32768);
                    }
                }
                if proc_opt.is_some() {
                    info!(
                        default_input = !keep_pc,
                        "{}", crate::i18n::tr("started PICO headset microphone source", "已启动 PICO 头显麦克风音频源")
                    );
                    if !keep_pc {
                        acquire_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
                    }
                }
                let mut mic_bytes: u64 = 0;
                let mut dropped_bytes: u64 = 0;
                let mut win_start = std::time::Instant::now();
                let mut win_pkts: u32 = 0;
                let mut win_dropped: u64 = 0;
                let mut win_max_gap = std::time::Duration::ZERO;
                let mut last_pkt: Option<std::time::Instant> = None;
                let mut batch = Vec::with_capacity(MIC_INBOX_PACKETS);

                loop {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => break,
                        count = rx.recv_many(&mut batch, MIC_INBOX_PACKETS) => {
                            if count == 0 { break; }
                            if mic_bytes == 0 {
                                debug!(bytes = batch[0].len(), "{}", crate::i18n::tr("first headset microphone audio received", "已收到首包头显麦克风音频"));
                            }
                            mic_bytes += batch.iter().map(Bytes::len).sum::<usize>() as u64;
                            let now = std::time::Instant::now();
                            if let Some(prev) = last_pkt.replace(now) {
                                win_max_gap = win_max_gap.max(now - prev);
                            }
                            win_pkts += count as u32;
                            if let Some(fd) = mic_fd {
                                if batch.len() == MIC_INBOX_PACKETS {
                                    let d = batch.iter().map(Bytes::len).sum::<usize>() as u64;
                                    dropped_bytes += d;
                                    win_dropped += d;
                                } else {
                                    for p in &batch {
                                        if p.is_empty() || !p.len().is_multiple_of(MIC_SAMPLE_BYTES) {
                                            dropped_bytes += p.len() as u64;
                                            win_dropped += p.len() as u64;
                                            continue;
                                        }
                                        match write_mic_pcm(fd, p) {
                                            Ok(n) => {
                                                dropped_bytes += n as u64;
                                                win_dropped += n as u64;
                                            }
                                            Err(e) => {
                                                debug!("{}", crate::tr_fmt!("headset microphone pipe closed: {e}", "头显麦克风管道已关闭：{e}"));
                                                mic_fd = None;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            if now - win_start >= std::time::Duration::from_secs(10) {
                                debug!(
                                    packets = win_pkts,
                                    dropped_bytes = win_dropped,
                                    max_gap_ms = win_max_gap.as_millis() as u64,
                                    "{}", crate::i18n::tr("headset microphone 10 s stats", "头显麦克风统计（最近 10 秒）")
                                );
                                win_start = now;
                                win_pkts = 0;
                                win_dropped = 0;
                                win_max_gap = std::time::Duration::ZERO;
                            }
                            batch.clear();
                        }
                    }
                }
                if proc_opt.is_some() && !keep_pc {
                    release_default(DefaultKind::Source, HEADSET_MIC_NODE).await;
                }
                if let Some(task) = link_task {
                    task.abort();
                    let _ = task.await;
                }
                drop(stdin);
                if let Some(mut p) = proc_opt {
                    let _ = p.kill().await;
                }
                if rx.is_closed() { break; }
                debug!(
                    mic_bytes,
                    dropped_bytes, "{}", crate::i18n::tr("headset microphone receiver stopped", "头显麦克风接收已停止")
                );
            }
        }
    });
}
