//! One PC -> HMD PCM stream per peer. Never replay a long FIFO of sound after
//! a blocked video write. This bounds pending PCM only, not a write in flight
//! or anything already buffered by the kernel or headset.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc};

use super::TransportPacket;

// Keep eight 10 ms PCM packets, without adding a fixed playback delay.
// A video write can briefly block the shared socket; 40 ms was not
// enough headroom for the observed PipeWire/TCP bursts.
const FRAMES: usize = 8;
const MAX_AGE: Duration = Duration::from_millis(80);
const RAMP_FRAMES: usize = 96; // 2 ms at 48 kHz, interleaved stereo s16le

fn audio_reserve_kbps() -> u32 {
    static RESERVE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *RESERVE.get_or_init(|| {
        std::env::var("PICO_AUDIO_RESERVE_KBPS").ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(3_000).clamp(2_000, 4_000)
    })
}

fn reserve_per_lane(total: u32, active_lanes: u32) -> u32 {
    if active_lanes == 0 { 0 } else { total.div_ceil(active_lanes) }
}

#[derive(Default)]
struct PendingAudio {
    items: VecDeque<(Instant, TransportPacket)>,
    discontinuity: bool,
    last: Option<(u8, [i16; 2])>,
}

// On actual packet loss, soften the discontinuity between the last
// emitted PCM sample and the next surviving packet. Do not modify the
// normal PCM path or insert additional audio/latency.
fn smooth_pcm_boundary(packet: &mut TransportPacket, state: &mut PendingAudio) {
    if packet.payload.len() != crate::media::audio::AUDIO_FRAME_BYTES {
        state.last = None;
        state.discontinuity = false;
        return;
    }
    if state.discontinuity {
        if let Some((ch, prev)) = state.last
            && ch == packet.channel
        {
            let mut pcm = packet.payload.to_vec();
            for (i, frame) in pcm.chunks_exact_mut(4).take(RAMP_FRAMES).enumerate() {
                let weight = (i + 1) as i32;
                let denominator = RAMP_FRAMES as i32;
                for (c, sample) in frame.chunks_exact_mut(2).enumerate() {
                    let current = i32::from(i16::from_le_bytes([sample[0], sample[1]]));
                    let blended = (i32::from(prev[c]) * (denominator - weight)
                        + current * weight) / denominator;
                    sample.copy_from_slice(&(blended as i16).to_le_bytes());
                }
            }
            packet.payload = pcm.into();
        }
        state.discontinuity = false;
    }
    let tail = &packet.payload[packet.payload.len() - 4..];
    state.last = Some((packet.channel, [
        i16::from_le_bytes([tail[0], tail[1]]),
        i16::from_le_bytes([tail[2], tail[3]]),
    ]));
}

pub(super) struct SpeakerQueue {
    pending: Mutex<PendingAudio>,
    has_pending: AtomicBool,
    ready: Notify,
    epoch: AtomicU64,
    dropped: AtomicU64,
    expired: AtomicU64,
    late_writes: AtomicU64,
    // Zero means audio paused/stopped; otherwise number of negotiated video lanes.
    reservation_lanes: std::sync::atomic::AtomicU32,
    created_at: Instant,
    // 0 = never enqueued / reset; otherwise elapsed_us(now) starting at 1.
    last_enqueued_us: AtomicU64,
}

impl Default for SpeakerQueue {
    fn default() -> Self {
        Self {
            pending: Mutex::new(PendingAudio::default()),
            has_pending: AtomicBool::new(false),
            ready: Notify::new(),
            epoch: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            expired: AtomicU64::new(0),
            late_writes: AtomicU64::new(0),
            reservation_lanes: std::sync::atomic::AtomicU32::new(0),
            created_at: Instant::now(),
            last_enqueued_us: AtomicU64::new(0),
        }
    }
}

impl SpeakerQueue {
    #[inline]
    fn elapsed_us(&self, now: Instant) -> u64 {
        1u64.saturating_add(
            now.saturating_duration_since(self.created_at)
                .as_micros()
                .min(u128::from(u64::MAX - 1)) as u64,
        )
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(super) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub(super) fn set_reservation_lanes(&self, lanes: u32) {
        self.reservation_lanes.store(lanes, Ordering::Release);
    }

    pub(super) fn reserved_kbps_per_lane(&self) -> u32 {
        reserve_per_lane(audio_reserve_kbps(), self.reservation_lanes.load(Ordering::Acquire))
    }

    pub(super) fn expired(&self) -> u64 {
        self.expired.load(Ordering::Relaxed)
    }

    // These counters are monotonic for the peer lifetime; ABR samples deltas.
    pub(super) fn late_writes(&self) -> u64 {
        self.late_writes.load(Ordering::Relaxed)
    }

    pub(super) fn record_write(&self, elapsed: Duration) {
        if elapsed >= Duration::from_millis(20) {
            self.late_writes.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(super) fn oldest_age_us(&self, now: Instant) -> u32 {
        if !self.has_pending.load(Ordering::Acquire) {
            return 0;
        }
        self.pending.lock().unwrap().items.front().map_or(0, |(at, _)| {
            now.saturating_duration_since(*at).as_micros().min(u128::from(u32::MAX)) as u32
        })
    }

    pub(super) fn recently_active(&self, now: Instant) -> bool {
        let last = self.last_enqueued_us.load(Ordering::Acquire);
        last != 0 && self.elapsed_us(now).saturating_sub(last) < 100_000
    }

    pub(super) fn reset(&self) {
        let mut q = self.pending.lock().unwrap();
        *q = PendingAudio::default();
        self.has_pending.store(false, Ordering::Release);
        self.last_enqueued_us.store(0, Ordering::Release);
        self.epoch.fetch_add(1, Ordering::Release);
    }

    pub(super) fn push(&self, epoch: u64, packet: TransportPacket) -> bool {
        let mut q = self.pending.lock().unwrap();
        if self.epoch() != epoch {
            return false;
        }
        if q.items.len() == FRAMES {
            q.items.pop_front();
            q.discontinuity = true;
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        let wake = q.items.is_empty();
        let now = Instant::now();
        self.last_enqueued_us.store(self.elapsed_us(now), Ordering::Release);
        q.items.push_back((now, packet));
        self.has_pending.store(true, Ordering::Release);
        drop(q);
        if wake {
            self.ready.notify_one();
        }
        true
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn has_pending(&self) -> bool {
        self.has_pending.load(Ordering::Acquire)
    }

    fn pop_timed(&self, now: Instant) -> Option<(TransportPacket, Instant)> {
        if !self.has_pending.load(Ordering::Acquire) {
            return None;
        }
        let mut q = self.pending.lock().unwrap();
        while let Some((at, mut packet)) = q.items.pop_front() {
            if now.saturating_duration_since(at) < MAX_AGE {
                self.has_pending.store(!q.items.is_empty(), Ordering::Release);
                smooth_pcm_boundary(&mut packet, &mut q);
                return Some((packet, at));
            }
            q.discontinuity = true;
            self.expired.fetch_add(1, Ordering::Relaxed);
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.has_pending.store(false, Ordering::Release);
        None
    }

    #[inline]
    fn pop_timed_now(&self) -> Option<(TransportPacket, Instant)> {
        if !self.has_pending.load(Ordering::Acquire) {
            return None;
        }
        self.pop_timed(Instant::now())
    }

    #[cfg(test)]
    fn pop(&self, now: Instant) -> Option<TransportPacket> {
        self.pop_timed(now).map(|(packet, _)| packet)
    }

    async fn recv(&self) -> (TransportPacket, Instant) {
        loop {
            if let Some(packet) = self.pop_timed_now() {
                return packet;
            }
            // Exactly one writer. notify_one retains a permit if a push races this await.
            self.ready.notified().await;
        }
    }
}

/// Shared by the TCP and USB writers. Control close is the lifetime signal;
/// a speaker queue must never keep the session alive.
pub(super) struct PriorityReceiver {
    pub(super) ctrl: mpsc::Receiver<TransportPacket>,
    pub(super) speaker: Arc<SpeakerQueue>,
}

impl PriorityReceiver {
    #[cfg(test)]
    pub(super) async fn recv(&mut self) -> Option<TransportPacket> {
        self.recv_timed().await.map(|(packet, _)| packet)
    }

    pub(super) async fn recv_timed(&mut self) -> Option<(TransportPacket, Option<Instant>)> {
        tokio::select! {
            biased;
            packet = self.ctrl.recv() => packet.map(|p| (p, None)),
            (packet, at) = self.speaker.recv() => Some((packet, Some(at))),
        }
    }

    pub(super) fn try_recv_timed(&mut self) -> Option<(TransportPacket, Option<Instant>)> {
        if let Ok(packet) = self.ctrl.try_recv() {
            return Some((packet, None));
        }
        self.speaker
            .pop_timed_now()
            .map(|(packet, at)| (packet, Some(at)))
    }
}

impl Drop for PriorityReceiver {
    fn drop(&mut self) {
        self.ctrl.close();
        self.speaker.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::tcp::PeerSender;
    use bytes::Bytes;

    #[tokio::test]
    async fn stalled_writer_keeps_latest_pcm_in_order_and_reserves_all_control_slots() {
        let (ctrl, rx) = mpsc::channel(1);
        let (video, _rx) = mpsc::channel(1);
        let mut peer = PeerSender::new(ctrl, video, "test".into(), true);
        let mut writer = peer.priority_receiver(rx);
        for n in 0..100u8 {
            assert!(peer.try_send_audio(7, Bytes::from(vec![n; 1920])).unwrap());
        }
        assert_eq!(peer.audio_drops(), (100 - FRAMES) as u64);
        assert!(peer.try_send_ctrl(0, Bytes::from_static(b"RPC")).unwrap());
        assert_eq!(writer.recv().await.unwrap().payload.as_ref(), b"RPC");
        for n in (100 - FRAMES) as u8..100u8 {
            let p = writer.speaker.pop(Instant::now()).unwrap();
            assert_eq!(p.channel, 7);
            assert_eq!(p.payload.as_ref(), &[n; 1920]);
        }
        assert!(writer.speaker.pop(Instant::now()).is_none());
        drop(writer);
        assert!(peer.try_send_audio(7, Bytes::new()).is_err());
    }

    #[test]
    fn short_video_stall_keeps_all_pcm_in_order_without_fixed_delay() {
        let q = SpeakerQueue::default();
        let now = Instant::now();
        for i in 0..6u8 {
            assert!(q.push(q.epoch(), TransportPacket::new(
                3,
                Bytes::from(vec![i; 1920]),
            )));
        }
        for i in 0..6u8 {
            let packet = q.pop(now + Duration::from_millis(60)).unwrap();
            assert_eq!(packet.payload.as_ref(), &[i; 1920]);
        }
        assert_eq!(q.dropped(), 0);
        assert!(q.pop(now).is_none());
    }

    #[test]
    fn loss_softens_pcm_jump_only_on_first_surviving_packet() {
        let q = SpeakerQueue::default();
        let pcm = |left: i16, right: i16| {
            let mut data = Vec::with_capacity(1920);
            for _ in 0..480 {
                data.extend_from_slice(&left.to_le_bytes());
                data.extend_from_slice(&right.to_le_bytes());
            }
            TransportPacket::new(3, data.into())
        };
        let original = pcm(30000, -30000);
        assert!(q.push(q.epoch(), original.clone()));
        assert_eq!(q.pop(Instant::now()).unwrap().payload, original.payload);
        let next = pcm(-30000, 30000);
        for _ in 0..=FRAMES { assert!(q.push(q.epoch(), next.clone())); }
        assert_eq!(q.dropped(), 1);
        let first = q.pop(Instant::now()).unwrap().payload;
        let left = i16::from_le_bytes([first[0], first[1]]);
        let right = i16::from_le_bytes([first[2], first[3]]);
        assert!(left > 28000 && right < -28000);
        assert_eq!(&first[(RAMP_FRAMES - 1) * 4..], &next.payload[(RAMP_FRAMES - 1) * 4..]);
        assert_eq!(q.pop(Instant::now()).unwrap().payload, next.payload);
        q.reset();
        assert!(q.push(q.epoch(), original.clone()));
        assert_eq!(q.pop(Instant::now()).unwrap().payload, original.payload);
    }

    #[test]
    fn bandwidth_reservation_is_shared_once_per_connection() {
        assert_eq!(reserve_per_lane(3_000, 0), 0);
        assert_eq!(reserve_per_lane(3_000, 1), 3_000);
        assert_eq!(reserve_per_lane(3_000, 2), 1_500);
        assert_eq!(reserve_per_lane(3_000, 3), 1_000);
        assert_eq!(reserve_per_lane(4_000, 5), 800);
        assert_eq!(reserve_per_lane(2_000, 3), 667);
        let q = SpeakerQueue::default();
        q.set_reservation_lanes(3);
        let share = q.reserved_kbps_per_lane();
        assert!((2_000..=4_002).contains(&(share * 3)));
        q.reset(); // TCP reconnect is not an audio pause.
        assert_eq!(q.reserved_kbps_per_lane(), share);
        q.set_reservation_lanes(0);
        assert_eq!(q.reserved_kbps_per_lane(), 0);
    }

    #[test]
    fn audio_pressure_reports_live_age_and_completed_write_delay() {
        let q = SpeakerQueue::default();
        let packet = TransportPacket::new(3, Bytes::from_static(b"pcm"));
        assert!(q.push(q.epoch(), packet));
        assert!(q.oldest_age_us(Instant::now() + Duration::from_millis(25)) >= 25_000);
        q.record_write(Duration::from_millis(19));
        q.record_write(Duration::from_millis(20));
        q.record_write(Duration::from_millis(40));
        assert_eq!(q.late_writes(), 2);
        assert!(q.pop(Instant::now()).is_some());
        assert_eq!(q.oldest_age_us(Instant::now()), 0);
        q.reset();
        assert_eq!(q.late_writes(), 2);
    }

    #[test]
    fn expiry_and_epoch_fence_even_if_no_new_frame_arrives() {
        let q = SpeakerQueue::default();
        let packet = TransportPacket::new(
            3,
            Bytes::from_static(b"pcm"),
        );
        let old = q.epoch();
        assert!(q.push(old, packet.clone()));
        assert!(q.pop(Instant::now() + MAX_AGE).is_none());
        assert_eq!(q.dropped(), 1);
        assert_eq!(q.expired(), 1);
        assert!(q.recently_active(Instant::now()));
        assert!(!q.recently_active(Instant::now() + Duration::from_millis(100)));
        assert!(q.push(old, packet.clone()));
        q.reset();
        assert!(!q.recently_active(Instant::now()));
        assert!(!q.push(old, packet.clone()));
        assert!(q.pop(Instant::now()).is_none());
        assert!(q.push(q.epoch(), packet));
        assert!(q.pop(Instant::now()).is_some());
    }

    #[test]
    fn speaker_queue_atomic_has_pending_tracks_push_pop_expiry_and_reset() {
        let q = SpeakerQueue::default();
        assert!(!q.has_pending());
        assert!(q.pop_timed_now().is_none());

        let pkt = TransportPacket::new(3, Bytes::from_static(b"pcm"));
        assert!(q.push(q.epoch(), pkt.clone()));
        assert!(q.has_pending());
        assert!(q.push(q.epoch(), pkt.clone()));
        assert!(q.has_pending());

        // Popping first item leaves one pending.
        assert!(q.pop(Instant::now()).is_some());
        assert!(q.has_pending());
        // Popping last item clears has_pending.
        assert!(q.pop(Instant::now()).is_some());
        assert!(!q.has_pending());

        // Expiry clears has_pending.
        assert!(q.push(q.epoch(), pkt.clone()));
        assert!(q.has_pending());
        assert!(q.pop(Instant::now() + MAX_AGE).is_none());
        assert!(!q.has_pending());

        // Reset clears has_pending.
        assert!(q.push(q.epoch(), pkt));
        assert!(q.has_pending());
        q.reset();
        assert!(!q.has_pending());
        assert_eq!(q.oldest_age_us(Instant::now()), 0);
    }
}
