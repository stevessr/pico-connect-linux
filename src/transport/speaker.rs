//! One PC -> HMD PCM stream per peer. Never replay a long FIFO of sound after
//! a blocked video write. This bounds pending PCM only, not a write in flight
//! or anything already buffered by the kernel or headset.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc};

use super::TransportPacket;

const FRAMES: usize = 4; // absorb PipeWire bursts of 10 ms frames
const MAX_AGE: Duration = Duration::from_millis(40);

#[derive(Default)]
pub(super) struct SpeakerQueue {
    pending: Mutex<VecDeque<(Instant, TransportPacket)>>,
    ready: Notify,
    epoch: AtomicU64,
    dropped: AtomicU64,
}

impl SpeakerQueue {
    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(super) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub(super) fn reset(&self) {
        let mut q = self.pending.lock().unwrap();
        q.clear();
        self.epoch.fetch_add(1, Ordering::Release);
    }

    pub(super) fn push(&self, epoch: u64, packet: TransportPacket) -> bool {
        let mut q = self.pending.lock().unwrap();
        if self.epoch() != epoch {
            return false;
        }
        if q.len() == FRAMES {
            q.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        let wake = q.is_empty();
        q.push_back((Instant::now(), packet));
        drop(q);
        if wake {
            self.ready.notify_one();
        }
        true
    }

    fn pop(&self, now: Instant) -> Option<TransportPacket> {
        let mut q = self.pending.lock().unwrap();
        while let Some((at, packet)) = q.pop_front() {
            if now.saturating_duration_since(at) < MAX_AGE {
                return Some(packet);
            }
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        None
    }

    async fn recv(&self) -> TransportPacket {
        loop {
            if let Some(packet) = self.pop(Instant::now()) {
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
    pub(super) async fn recv(&mut self) -> Option<TransportPacket> {
        tokio::select! {
            biased;
            packet = self.ctrl.recv() => packet,
            packet = self.speaker.recv() => Some(packet),
        }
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
        assert_eq!(peer.audio_drops(), 96);
        assert!(peer.try_send_ctrl(0, Bytes::from_static(b"RPC")).unwrap());
        assert_eq!(writer.recv().await.unwrap().payload.as_ref(), b"RPC");
        for n in 96..100u8 {
            let p = writer.speaker.pop(Instant::now()).unwrap();
            assert_eq!(p.channel, 7);
            assert_eq!(p.payload.as_ref(), &[n; 1920]);
        }
        assert!(writer.speaker.pop(Instant::now()).is_none());
        drop(writer);
        assert!(peer.try_send_audio(7, Bytes::new()).is_err());
    }

    #[test]
    fn expiry_and_epoch_fence_even_if_no_new_frame_arrives() {
        let q = SpeakerQueue::default();
        let packet = TransportPacket {
            channel: 3,
            payload: Bytes::from_static(b"pcm"),
        };
        let old = q.epoch();
        assert!(q.push(old, packet.clone()));
        assert!(q.pop(Instant::now() + MAX_AGE).is_none());
        assert_eq!(q.dropped(), 1);
        assert!(q.push(old, packet.clone()));
        q.reset();
        assert!(!q.push(old, packet.clone()));
        assert!(q.pop(Instant::now()).is_none());
        assert!(q.push(q.epoch(), packet));
        assert!(q.pop(Instant::now()).is_some());
    }
}
