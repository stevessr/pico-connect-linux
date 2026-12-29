use std::collections::HashMap;
use std::io::IoSlice;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::watch;
use tracing::{debug, trace, warn};

use super::bump_resync;
#[cfg(target_os = "linux")]
use super::{effective_tcp_busy_poll_us, set_busy_poll};
use super::super::queue::QueuedVideoPacket;
use super::super::{
    AUDIO_VIDEO_UNSENT_LIMIT, QueuedVideoQueue, STALE_VIDEO_AGE, TCP_INFO_POLL_INTERVAL,
    TCP_PURGE_COOLDOWN, TcpInfoSnapshot, WriteWindow, is_tcp_congested, read_tcp_info,
    should_split_stereo_for_audio, tcp_unsent_bytes,
};
use crate::transport::{
    OutboundPacket, framing::packet_header, speaker::{PriorityReceiver, SpeakerQueue},
};

const TCP_IDLE_POLL_TIMEOUT: Duration = Duration::from_secs(2);

pub(in crate::transport::tcp) struct TcpTickGate {
    active: bool,
    last_media: Instant,
}

impl TcpTickGate {
    pub(in crate::transport::tcp) fn new(now: Instant) -> Self {
        Self { active: true, last_media: now }
    }

    pub(in crate::transport::tcp) fn on_media(&mut self, now: Instant) -> bool {
        self.last_media = now;
        let resumed = !self.active;
        self.active = true;
        resumed
    }

    pub(in crate::transport::tcp) fn on_tick(&mut self, now: Instant, has_work: bool) -> bool {
        self.active = has_work
            || now.saturating_duration_since(self.last_media) < TCP_IDLE_POLL_TIMEOUT;
        self.active
    }
}

#[cfg(target_os = "linux")]
pub(in crate::transport::tcp) struct BusyPoll {
    pub(in crate::transport::tcp) adaptive: bool,
    pub(in crate::transport::tcp) active: bool,
    pub(in crate::transport::tcp) target_us: i32,
    pub(in crate::transport::tcp) last_media: Instant,
}

#[cfg(target_os = "linux")]
impl BusyPoll {
    pub(in crate::transport::tcp) fn update(&mut self, now: Instant, media: bool) -> Option<i32> {
        if !self.adaptive { return None; }
        if media { self.last_media = now; }
        let active = now.saturating_duration_since(self.last_media) < Duration::from_secs(2);
        if active == self.active { return None; }
        self.active = active;
        Some(if active { self.target_us } else { 0 })
    }
}

#[cfg(target_os = "linux")]
fn write_half_raw_fd(w: &OwnedWriteHalf) -> std::os::unix::io::RawFd {
    use std::os::unix::io::AsRawFd;
    w.as_ref().as_raw_fd()
}

#[cfg(not(target_os = "linux"))]
fn write_half_raw_fd(_w: &OwnedWriteHalf) -> i32 {
    -1
}

// Walk the extension headers without allocating or copying an encoded AU.
// Require at least one known, correctly sized field to avoid guessing indices
// from arbitrary raw NALs. Unknown TLVs can accompany known fields.
fn diagnostic_extension_offset(payload: &[u8]) -> Option<usize> {
    let count = *payload.get(4)?;
    let mut known = false;
    let mut pos: usize = 5;
    for _ in 0..count {
        let header = payload.get(pos..)?.first_chunk::<6>()?;
        let kind = u16::from_be_bytes([header[0], header[1]]);
        let size = u32::from_be_bytes(header[2..].try_into().ok()?) as usize;
        match (kind, size) {
            (1, 28) | (2, 24) | (3, 16) | (9, 8) => known = true,
            (1..=3 | 9, _) => return None,
            _ => {}
        }
        pos = (pos + 6).checked_add(size)?;
        if pos > payload.len() { return None; }
    }
    known.then_some(pos)
}

// Require a recognized Dynamic or DynamicExtension header and Annex-B AU.
pub(in crate::transport::tcp) fn diagnostic_dynamic_index(payload: &[u8]) -> Option<u32> {
    let annex_b = |offset| payload.get(offset..).is_some_and(|p|
        p.starts_with(&[0, 0, 0, 1]) || p.starts_with(&[0, 0, 1]));
    if diagnostic_extension_offset(payload).is_some_and(annex_b) {
        return Some(u32::from_be_bytes(*payload.first_chunk::<4>()?));
    }
    if !annex_b(48) && !annex_b(60) { return None; }
    // A plausible quaternion is required as well; raw Annex-B and other
    // formats may coincidentally contain a start code at either offset.
    let orientation = payload.get(4..20)?;
    let norm: f32 = orientation.chunks_exact(4).map(|v| {
        let f = f32::from_le_bytes(v.try_into().unwrap());
        f * f
    }).sum();
    if !(0.5..=1.5).contains(&norm) { return None; }
    Some(u32::from_be_bytes(payload.first_chunk::<4>().copied()?))
}

pub(in crate::transport::tcp) fn diagnostic_dynamic_index_packet(pkt: &OutboundPacket) -> Option<u32> {
    let prefix = pkt.prefix_slice();
    if prefix.is_empty() {
        return diagnostic_dynamic_index(&pkt.payload);
    }
    let mut buf = [0u8; 4 + crate::transport::MAX_PACKET_PREFIX];
    let mut n = 0;
    for part in [prefix, pkt.payload.as_ref()] {
        let take = (buf.len() - n).min(part.len());
        buf[n..n + take].copy_from_slice(&part[..take]);
        n += take;
        if n == buf.len() {
            break;
        }
    }
    diagnostic_dynamic_index(&buf[..n])
}

pub(in crate::transport::tcp) fn video_can_start(audio_active: bool, unsent_bytes: u32) -> bool {
    !audio_active || unsent_bytes <= AUDIO_VIDEO_UNSENT_LIMIT
}

// Readiness uses TCP_NOTSENT_LOWAT, which is higher than the PCM guard.
// Back off only after several probes without progress. A PCM/RPC arrival
// cancels the enclosing select branch and resets the backoff.
#[derive(Default)]
pub(in crate::transport::tcp) struct AdmissionWait {
    previous: Option<u32>,
    stalled: u8,
}

impl AdmissionWait {
    pub(in crate::transport::tcp) fn next(&mut self, unsent: u32) -> Duration {
        if self.previous.replace(unsent).is_some_and(|last| unsent >= last) {
            self.stalled = self.stalled.saturating_add(1);
        } else {
            self.stalled = 0;
        }
        Duration::from_millis(if self.stalled >= 3 { 2 } else { 1 })
    }
}

async fn next_writable_video(
    writer: &OwnedWriteHalf, raw_fd: i32, queue: &QueuedVideoQueue, speaker: &SpeakerQueue,
) -> std::io::Result<Option<(QueuedVideoPacket, Option<u32>)>> {
    // This entire wait is inside the biased writer select. A newly ready
    // RPC or PCM packet cancels it before we remove a video AU from its queue.
    let mut wait = AdmissionWait::default();
    while queue.wait_pending().await {
        writer.writable().await?;
        let audio_active = speaker.recently_active(Instant::now());
        let sampled_unsent = if audio_active { Some(tcp_unsent_bytes(raw_fd)) } else { None };
        let unsent = sampled_unsent.unwrap_or(0);
        if video_can_start(audio_active, unsent) {
            if let Some(packet) = queue.try_pop() {
                return Ok(Some((packet, sampled_unsent)));
            }
            // A producer may have retired or purged the queued frame.
            continue;
        }
        // Only poll while a backed-up socket actually needs to drain.
        // No fixed delay on the healthy path, no busy spinning.
        tokio::time::sleep(wait.next(unsent)).await;
    }
    Ok(None)
}

const MAX_PRIORITY_BATCH_PKTS: usize = 16;
const MAX_PRIORITY_BATCH_BYTES: usize = 64 * 1024;

#[inline]
fn is_cancelled(cancelled: &AtomicBool, cancel_rx: &watch::Receiver<bool>) -> bool {
    cancelled.load(Ordering::Acquire)
        || cancel_rx
            .has_changed()
            .map_or(true, |changed| changed && *cancel_rx.borrow())
}

#[inline]
fn advance_iovs<'a>(iovs: &mut [IoSlice<'a>], idx: &mut usize, mut n: usize) {
    while *idx < iovs.len() && n > 0 {
        let len = iovs[*idx].len();
        if n >= len {
            n -= len;
            *idx += 1;
        } else {
            iovs[*idx].advance(n);
            n = 0;
        }
    }
    while *idx < iovs.len() && iovs[*idx].is_empty() {
        *idx += 1;
    }
}

/// Write `iovs` (whose lengths sum to `total_bytes`) via a synchronous `try_write_vectored`
/// fast path, falling back to `tokio::select!` (`cancel_rx` vs `writer.writable()`) only on
/// `WouldBlock` or partial writes. Returns `Ok(true)` when all bytes were written, or
/// `Ok(false)` when cancelled.
async fn write_iovs_with_fast_path(
    writer: &OwnedWriteHalf,
    iovs: &mut [IoSlice<'_>],
    total_bytes: usize,
    cancelled: &AtomicBool,
    cancel_rx: &mut watch::Receiver<bool>,
) -> std::io::Result<bool> {
    if total_bytes == 0 {
        return Ok(true);
    }
    if is_cancelled(cancelled, cancel_rx) {
        return Ok(false);
    }
    let mut remaining = total_bytes;
    let mut idx = 0usize;
    while idx < iovs.len() && iovs[idx].is_empty() {
        idx += 1;
    }

    // Fast path: non-blocking vectored write without constructing async select/watch futures.
    loop {
        match writer.try_write_vectored(&iovs[idx..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => {
                remaining = remaining.saturating_sub(n);
                if remaining == 0 {
                    return Ok(true);
                }
                advance_iovs(iovs, &mut idx, n);
                break;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => return Err(e),
        }
    }

    // Async fallback for WouldBlock or partial write: stay cancellable during socket drain.
    while remaining > 0 {
        let ready = tokio::select! {
            biased;
            _ = cancel_rx.wait_for(|c| *c) => return Ok(false),
            res = writer.writable() => res,
        };
        ready?;
        match writer.try_write_vectored(&iovs[idx..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => {
                remaining = remaining.saturating_sub(n);
                if remaining == 0 {
                    return Ok(true);
                }
                advance_iovs(iovs, &mut idx, n);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

pub(in crate::transport::tcp) async fn run_writer_half(
    mut writer: OwnedWriteHalf,
    mut ctrl_rx: PriorityReceiver,
    video_queue: Arc<QueuedVideoQueue>,
    resync_tx: watch::Sender<u64>,
    mut cancel_rx: watch::Receiver<bool>,
    cancelled: Arc<AtomicBool>,
    peer_addr: String,
) -> (PriorityReceiver, bool) {
    let raw_fd = write_half_raw_fd(&writer);
    let now = Instant::now();
    let mut tick_gate = TcpTickGate::new(now);
    #[cfg(target_os = "linux")]
    let target_us = effective_tcp_busy_poll_us();
    #[cfg(target_os = "linux")]
    let mut busy = BusyPoll {
        adaptive: std::env::var_os("PICO_TCP_BUSY_POLL_US").is_none() && target_us > 0,
        active: target_us > 0,
        target_us,
        last_media: now,
    };
    let mut timings = HashMap::<u8, [crate::media::timing::Samples; 3]>::new();
    let mut writes = [WriteWindow::default(); 256];
    let mut tcp_tick = tokio::time::interval(TCP_INFO_POLL_INTERVAL);
    tcp_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut prev_info: Option<TcpInfoSnapshot> = None;
    let mut last_purge: Option<Instant> = None;
    let mut session_closed = false;

    // Once dequeued, finish both eyes on this connection, even across
    // a purge. Keep control/audio priority between the two wire packets.
    let mut pending_eye: Option<(OutboundPacket, Instant)> = None;
    let mut last_video_write: [Option<Instant>; 256] = [None; 256];
    let speaker = Arc::clone(&ctrl_rx.speaker);
    let mut last_audio_write: Option<Instant> = None;
    loop {
        // Short-circuit via `tick_gate.active` so the active media hot path
        // takes zero extra queue locks.
        let poll_tcp = tick_gate.active
            || pending_eye.is_some()
            || video_queue.has_pending_or_overflowed();
        let (pkt, mut mate_pkt, video_since, sampled_unsent) = tokio::select! {
            biased;
            res = cancel_rx.changed() => {
                if res.is_err() || *cancel_rx.borrow() {
                    break;
                }
                continue;
            }
            c = ctrl_rx.recv_timed() => match c {
                Some(first) => {
                    // Coalesce immediately-ready control/speaker packets (strict ctrl > speaker
                    // priority via `try_recv_timed`) into one stack `[IoSlice; 32]` writev batch.
                    let mut batch: [Option<(crate::transport::TransportPacket, [u8; 5], Option<Instant>)>; MAX_PRIORITY_BATCH_PKTS] =
                        std::array::from_fn(|_| None);
                    let mut batch_len = 0usize;
                    let mut batch_bytes = 0usize;
                    let mut any_audio = false;
                    let mut next = Some(first);
                    while let Some((p, at)) = next {
                        match packet_header(p.channel, p.payload.len()) {
                            Ok(hdr) => {
                                any_audio |= at.is_some();
                                batch_bytes += 5 + p.payload.len();
                                batch[batch_len] = Some((p, hdr, at));
                                batch_len += 1;
                            }
                            Err(e) => {
                                warn!(peer = %peer_addr, err = %e, "{}", crate::i18n::tr("encode error", "编码错误"));
                            }
                        }
                        if batch_len >= MAX_PRIORITY_BATCH_PKTS || batch_bytes >= MAX_PRIORITY_BATCH_BYTES {
                            break;
                        }
                        next = ctrl_rx.try_recv_timed();
                    }
                    if batch_len == 0 {
                        continue;
                    }
                    let write_started = any_audio.then(Instant::now);
                    if let Some(now) = write_started {
                        if tick_gate.on_media(now) {
                            tcp_tick.reset();
                        }
                        #[cfg(target_os = "linux")]
                        if let Some(us) = busy.update(now, true) {
                            set_busy_poll(raw_fd, us);
                        }
                    }
                    let mut iovs = [IoSlice::new(&[]); MAX_PRIORITY_BATCH_PKTS * 2];
                    let mut iov_len = 0usize;
                    for slot in &batch[..batch_len] {
                        let (p, hdr, _) = slot.as_ref().unwrap();
                        iovs[iov_len] = IoSlice::new(hdr.as_slice());
                        iov_len += 1;
                        if !p.payload.is_empty() {
                            iovs[iov_len] = IoSlice::new(p.payload.as_ref());
                            iov_len += 1;
                        }
                    }
                    trace!(
                        peer = %peer_addr,
                        packets = batch_len,
                        bytes = batch_bytes,
                        "{}", crate::i18n::tr("TCP TX priority batch", "TCP 发送优先批次")
                    );
                    match write_iovs_with_fast_path(
                        &writer,
                        &mut iovs[..iov_len],
                        batch_bytes,
                        &cancelled,
                        &mut cancel_rx,
                    ).await {
                        Ok(true) => {}
                        Ok(false) => {
                            debug!(peer = %peer_addr, "{}", crate::i18n::tr("[reconnect-diag] cancelled in-flight TCP write", "[reconnect-diag] 已取消进行中的 TCP 写入"));
                            break;
                        }
                        Err(e) => {
                            debug!(peer = %peer_addr, "{}", crate::tr_fmt!("TCP write error: {e}", "TCP 写入错误：{e}"));
                            break;
                        }
                    }
                    if any_audio {
                        let completed = Instant::now();
                        for slot in &batch[..batch_len] {
                            let (p, _, audio_at) = slot.as_ref().unwrap();
                            if let Some(since) = *audio_at {
                                speaker.record_write(completed.saturating_duration_since(since));
                                if tracing::enabled!(target: "pico_connect_linux::wire_audio", tracing::Level::TRACE) {
                                    trace!(target: "pico_connect_linux::wire_audio",
                                        channel = p.channel, bytes = p.payload.len(),
                                        gap_us = ?last_audio_write.map(|last| completed.saturating_duration_since(last).as_micros() as u64),
                                        queue_us = write_started.unwrap_or(completed).saturating_duration_since(since).as_micros() as u64,
                                        write_us = completed.saturating_duration_since(write_started.unwrap_or(completed)).as_micros() as u64,
                                        unsent_bytes = tcp_unsent_bytes(raw_fd), "audio socket write completed");
                                }
                                last_audio_write = Some(completed);
                            }
                        }
                    }
                    continue;
                }
                None => {
                    session_closed = true;
                    break;
                }
            },
            ready = writer.writable(), if pending_eye.is_some() => {
                if let Err(e) = ready {
                    debug!(peer = %peer_addr, err = %e, "TCP stereo mate socket readiness failed");
                    break;
                }
                // Keep stereo ordering; let ready RPC/PCM run while waiting
                // for the mate's socket, but never drop an already-started pair.
                let (pkt, since) = pending_eye.take().unwrap();
                (pkt, None, since, None)
            }
            // Never replay missed samples in a burst after a blocked socket write.
            _ = tcp_tick.tick(), if poll_tcp => {
                tcp_tick.reset();
                let tick_now = Instant::now();
                #[cfg(target_os = "linux")]
                if let Some(us) = busy.update(tick_now, false) {
                    set_busy_poll(raw_fd, us);
                }
                let tcp_info = read_tcp_info(raw_fd);
                video_queue.sample_link(tcp_info, tcp_unsent_bytes(raw_fd), &mut writes);
                let cooldown_ok = last_purge.is_none_or(|t| t.elapsed() >= TCP_PURGE_COOLDOWN);
                if cooldown_ok && video_queue.take_overflowed() {
                    warn!(
                        peer = %peer_addr,
                        "{}",
                        crate::i18n::tr("[ABR] video queue overflowed; requesting keyframe", "[ABR] 视频队列溢出；正在请求关键帧")
                    );
                    last_purge = Some(Instant::now());
                    bump_resync(&resync_tx);
                    continue;
                }
                // 1. Drop stale queued video if head-of-queue aged past STALE_VIDEO_AGE
                let (stale_cnt, stale_bytes, oldest_ms, global_resync) = video_queue.purge_if_stale(STALE_VIDEO_AGE);
                if stale_cnt > 0 {
                    if !cooldown_ok && global_resync {
                        video_queue.overflowed.store(true, Ordering::Release);
                    } else if global_resync {
                        warn!(
                            peer = %peer_addr,
                            dropped = stale_cnt,
                            bytes = stale_bytes,
                            oldest_age_ms = oldest_ms,
                            "{}",
                            crate::i18n::tr("[ABR] purged stale queued video frames", "[ABR] 已清理队列中的过期视频帧")
                        );
                        last_purge = Some(Instant::now());
                        bump_resync(&resync_tx);
                    }
                    continue;
                }
                // 2. Poll Linux kernel TCP_INFO for RTT/cwnd saturation or retransmit spikes
                if let Some(cur) = tcp_info {
                    if is_tcp_congested(prev_info, cur) && cooldown_ok {
                        let (cnt, bytes, oldest) = video_queue.purge_channels(false);
                        if cnt > 0 {
                            warn!(
                                peer = %peer_addr,
                                rtt_ms = cur.rtt_us / 1000,
                                unacked = cur.unacked,
                                cwnd = cur.snd_cwnd,
                                retrans = cur.total_retrans,
                                dropped = cnt,
                                bytes,
                                oldest_age_ms = oldest,
                                "{}",
                                crate::i18n::tr("[ABR] TCP_INFO congestion detected; purged queued media & requesting keyframe", "[ABR] 检测到 TCP_INFO 拥塞；已清理排队媒体数据并请求关键帧")
                            );
                            last_purge = Some(Instant::now());
                            bump_resync(&resync_tx);
                        }
                    }
                    prev_info = Some(cur);
                }
                if !tick_gate.on_tick(
                    tick_now,
                    pending_eye.is_some() || video_queue.has_pending_or_overflowed(),
                ) {
                    // Drop stale TCP_INFO baseline so retransmits accrued during idle
                    // standby do not trigger a false congestion purge upon resuming.
                    prev_info = None;
                }
                continue;
            }
            v = next_writable_video(&writer, raw_fd, &video_queue, &speaker), if pending_eye.is_none() => match v {
                Ok(Some((q, sampled_unsent))) => {
                    if q.enqueued_at.elapsed() > q.max_age {
                        let (extra, extra_bytes, _, global_resync) = video_queue.purge_after_dropped_frame(q.pkt.channel, q.packet_count());
                        let cooldown_ok = last_purge.is_none_or(|t| t.elapsed() >= TCP_PURGE_COOLDOWN);
                        if cooldown_ok && global_resync {
                            warn!(
                                peer = %peer_addr,
                                dropped = extra + q.packet_count(),
                                bytes = extra_bytes + q.payload_bytes(),
                                oldest_age_ms = q.enqueued_at.elapsed().as_millis() as u64,
                                "{}",
                                crate::i18n::tr("[ABR] dropped stale video frame(s) & requesting keyframe", "[ABR] 已丢弃过期视频帧并请求关键帧")
                            );
                            last_purge = Some(Instant::now());
                            bump_resync(&resync_tx);
                        }
                        continue;
                    }
                    (q.pkt, q.mate, q.enqueued_at, sampled_unsent)
                }
                Ok(None) => {
                    session_closed = true;
                    break;
                }
                Err(e) => {
                    debug!(peer = %peer_addr, err = %e, "TCP socket readiness failed");
                    break;
                }
            },
        };

        let header = match packet_header(pkt.channel, pkt.total_len()) {
            Ok(header) => header,
            Err(e) => {
                warn!(peer = %peer_addr, err = %e, "{}", crate::i18n::tr("encode error", "编码错误"));
                if let Some(mate) = mate_pkt {
                    pending_eye = Some((mate, video_since));
                }
                continue;
            }
        };
        let write_started = Instant::now();
        if let Some(mate_len) = mate_pkt.as_ref().map(OutboundPacket::total_len)
            && {
                let audio_active = speaker.recently_active(write_started);
                let unsent = if audio_active {
                    sampled_unsent.unwrap_or_else(|| tcp_unsent_bytes(raw_fd))
                } else {
                    0
                };
                let rtt_us = prev_info.map_or(0, |i| i.rtt_us);
                should_split_stereo_for_audio(
                    audio_active,
                    pkt.total_len(),
                    mate_len,
                    unsent,
                    rtt_us,
                )
            }
            && let Some(mate) = mate_pkt.take()
        {
            pending_eye = Some((mate, video_since));
        }
        let mate_header = match mate_pkt.as_ref() {
            Some(mate) => match packet_header(mate.channel, mate.total_len()) {
                Ok(h) => Some(h),
                Err(e) => {
                    warn!(peer = %peer_addr, err = %e, "{}", crate::i18n::tr("stereo mate encode error", "双目配对帧编码错误"));
                    None
                }
            },
            None => None,
        };
        if tick_gate.on_media(write_started) {
            tcp_tick.reset();
        }
        #[cfg(target_os = "linux")]
        if let Some(us) = busy.update(write_started, true) {
            set_busy_poll(raw_fd, us);
        }
        // Coalesce single packet (or stereo pair: hdr1 + prefix1 + eye1 + hdr2 + prefix2 + eye2)
        // into one writev syscall without copying payloads into a staging buffer.
        let mut iovs = [IoSlice::new(&[]); 6];
        let mut iov_len = 0usize;
        let mut total_bytes = 5 + pkt.total_len();
        iovs[iov_len] = IoSlice::new(header.as_slice());
        iov_len += 1;
        let prefix = pkt.prefix_slice();
        if !prefix.is_empty() {
            iovs[iov_len] = IoSlice::new(prefix);
            iov_len += 1;
        }
        if !pkt.payload.is_empty() {
            iovs[iov_len] = IoSlice::new(pkt.payload.as_ref());
            iov_len += 1;
        }
        if let (Some(mate), Some(mhdr)) = (mate_pkt.as_ref(), mate_header.as_ref()) {
            total_bytes += 5 + mate.total_len();
            iovs[iov_len] = IoSlice::new(mhdr.as_slice());
            iov_len += 1;
            let mprefix = mate.prefix_slice();
            if !mprefix.is_empty() {
                iovs[iov_len] = IoSlice::new(mprefix);
                iov_len += 1;
            }
            if !mate.payload.is_empty() {
                iovs[iov_len] = IoSlice::new(mate.payload.as_ref());
                iov_len += 1;
            }
            trace!(
                peer = %peer_addr,
                ch_l = pkt.channel, len_l = pkt.total_len(),
                ch_r = mate.channel, len_r = mate.total_len(),
                "TCP TX stereo pair writev"
            );
        } else {
            trace!(
                peer = %peer_addr,
                channel = pkt.channel,
                len = pkt.total_len(),
                "{}", crate::i18n::tr("TCP TX", "TCP 发送")
            );
        }
        match write_iovs_with_fast_path(
            &writer,
            &mut iovs[..iov_len],
            total_bytes,
            &cancelled,
            &mut cancel_rx,
        ).await {
            Ok(true) => {}
            Ok(false) => {
                debug!(peer = %peer_addr, "{}", crate::i18n::tr("[reconnect-diag] cancelled in-flight TCP write", "[reconnect-diag] 已取消进行中的 TCP 写入"));
                break;
            }
            Err(e) => {
                debug!(peer = %peer_addr, "{}", crate::tr_fmt!("TCP write error: {e}", "TCP 写入错误：{e}"));
                break;
            }
        }
        let completed = Instant::now();
        let channel = pkt.channel as usize;
        if crate::media::timing::enabled() {
            let [queue, write, total] = timings.entry(pkt.channel).or_default();
            total.record("tcp_total", &peer_addr, pkt.channel, completed.saturating_duration_since(video_since).as_micros() as u64);
            queue.record("tcp_queue", &peer_addr, pkt.channel, write_started.saturating_duration_since(video_since).as_micros() as u64);
            write.record("tcp_write", &peer_addr, pkt.channel, completed.saturating_duration_since(write_started).as_micros() as u64);
        }
        let delayed = u32::from(completed.saturating_duration_since(video_since) >= Duration::from_millis(15));
        let window = &mut writes[channel];
        window.frames += 1;
        window.delayed += delayed;
        if tracing::enabled!(target: "pico_connect_linux::wire_video", tracing::Level::TRACE) {
            let index = diagnostic_dynamic_index_packet(&pkt);
            let gap_us = last_video_write[channel].map(|last| completed.saturating_duration_since(last).as_micros() as u64);
            trace!(target: "pico_connect_linux::wire_video",
                channel = pkt.channel, frame_index = ?index, bytes = pkt.total_len(),
                gap_us = ?gap_us,
                queue_us = write_started.saturating_duration_since(video_since).as_micros() as u64,
                write_us = completed.saturating_duration_since(write_started).as_micros() as u64,
                unsent_bytes = tcp_unsent_bytes(raw_fd), "video socket write completed");
        }
        last_video_write[channel] = Some(completed);
        if let (Some(mate), Some(_)) = (mate_pkt.as_ref(), mate_header.as_ref()) {
            let mch = mate.channel as usize;
            let mwin = &mut writes[mch];
            mwin.frames += 1;
            mwin.delayed += delayed;
            last_video_write[mch] = Some(completed);
        }
    }

    if session_closed {
        let _ = writer.shutdown().await;
    }
    (ctrl_rx, session_closed)
}
