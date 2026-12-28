use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::Bytes;
use tokio::sync::{mpsc, watch};

use super::{QueuedVideoQueue, VideoNetworkFeedback, desktop_low_buffer};
use crate::transport::{
    CHANNEL_RPC_MAIN, OutboundPacket, PacketPrefix, TransportPacket,
    speaker::{PriorityReceiver, SpeakerQueue},
};

#[derive(Clone)]
enum VideoTx {
    Usb(mpsc::Sender<UsbVideo>),
    Mpsc(mpsc::Sender<TransportPacket>),
    Managed(Arc<QueuedVideoQueue>),
}

/// Bulk OUT may be occupied with an earlier frame during a desktop
/// handover. Discard queued packets at dequeue, never mid-USB-frame.
pub(in crate::transport) struct UsbVideo {
    packet: OutboundPacket,
    desktop: Option<(DesktopEncoderObservation, u64)>,
}

impl UsbVideo {
    pub(in crate::transport) fn into_current(self) -> Option<OutboundPacket> {
        if let Some((observation, epoch)) = self.desktop {
            let state = observation.0.lock().unwrap();
            if state.retired || state.attempt != epoch { return None; }
        }
        Some(self.packet)
    }
}

/// One admission gate per output and capture generation. Retiring the gate
/// and enqueueing a packet are mutually exclusive, including across fallback
/// encoder attempts. Already-written bytes are never revoked.
#[derive(Clone, Default)]
pub(crate) struct DesktopEncoderObservation(Arc<Mutex<DesktopGeneration>>);

#[derive(Default)]
struct DesktopGeneration {
    attempt: u64,
    device: Option<crate::media::gpu::DesktopEncoderDevice>,
    retired: bool,
    waiting_for_idr: bool,
    // Raw transports carry no sequence header.
    next_index: Option<u32>,
}

impl DesktopEncoderObservation {
    pub(crate) fn new(format: crate::media::dynamic_packet::VideoPacketFormat) -> Self {
        use crate::proto::ps_rpc::package_config::PackageType;
        Self(Arc::new(Mutex::new(DesktopGeneration {
            next_index: (format.kind != PackageType::KRaw).then_some(1),
            ..Default::default()
        })))
    }

    pub(crate) fn current(&self) -> Option<crate::media::gpu::DesktopEncoderDevice> {
        self.0.lock().ok()?.device.clone()
    }

    pub(crate) fn retire(&self) {
        let mut state = self.0.lock().unwrap();
        state.retired = true;
        state.device = None;
    }

    fn begin(&self, device: crate::media::gpu::DesktopEncoderDevice) -> Arc<DesktopEncoderTag> {
        let mut state = self.0.lock().unwrap();
        state.attempt = state.attempt.wrapping_add(1);
        state.device = None;
        Arc::new(DesktopEncoderTag {
            owner: self.clone(), epoch: state.attempt, device,
        })
    }
}

struct DesktopEncoderTag {
    owner: DesktopEncoderObservation,
    epoch: u64,
    device: crate::media::gpu::DesktopEncoderDevice,
}

impl Drop for DesktopEncoderTag {
    fn drop(&mut self) {
        let mut state = self.owner.0.lock().unwrap();
        if state.attempt == self.epoch { state.device = None; }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbLinkSpeed {
    HighSpeed,
    SuperSpeed,
    Unknown,
}

impl UsbLinkSpeed {
    pub fn label(self) -> &'static str {
        match self {
            Self::HighSpeed => "USB 2.0 (480 Mbps)",
            Self::SuperSpeed => "USB 3.x (SuperSpeed)",
            Self::Unknown => "USB",
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct UsbVideoFeedback {
    pub(crate) written: u64,
    pub(crate) dropped: u64,
    pub(crate) slow_writes: u64,
    pub(crate) last_write_us: u32,
    pub(crate) audio_dropped: u64,
    pub(crate) audio_late_writes: u64,
    pub(crate) audio_queue_age_us: u32,
}

#[derive(Default)]
pub(in crate::transport) struct UsbLinkFeedback {
    written_video: AtomicU64,
    dropped_video: AtomicU64,
    slow_writes: AtomicU64,
    last_write_us: AtomicU32,
}

impl UsbLinkFeedback {
    pub(in crate::transport) fn record_video_write(&self, elapsed: Duration, max_chunk_ms: u64) {
        self.written_video.fetch_add(1, Ordering::Relaxed);
        self.last_write_us.store(
            elapsed.as_micros().min(u128::from(u32::MAX)) as u32,
            Ordering::Relaxed,
        );
        if elapsed >= Duration::from_millis(12) || max_chunk_ms >= 25 {
            self.slow_writes.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_video_drop(&self) {
        self.dropped_video.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> UsbVideoFeedback {
        UsbVideoFeedback {
            written: self.written_video.load(Ordering::Relaxed),
            dropped: self.dropped_video.load(Ordering::Relaxed),
            slow_writes: self.slow_writes.load(Ordering::Relaxed),
            last_write_us: self.last_write_us.load(Ordering::Relaxed),
            ..Default::default()
        }
    }
}

/// Handle for sending multiplexed packets to a connected peer (TCP or USB).
/// Uses a dedicated high-priority control/audio queue and a small bounded video queue
/// so congested video never head-of-line blocks KeepAlive, ClockSync, haptics, or audio.
#[derive(Clone)]
pub struct PeerSender {
    speaker: Option<Arc<SpeakerQueue>>,
    ctrl_tx: mpsc::Sender<TransportPacket>,
    video_tx: VideoTx,
    peer_addr: String,
    local_addr: Arc<Mutex<Option<SocketAddr>>>,
    usb_speed: Option<UsbLinkSpeed>,
    usb_feedback: Option<Arc<UsbLinkFeedback>>,
    resync_rx: Option<watch::Receiver<u64>>,
    video_counters: Arc<[(AtomicU64, AtomicU64); 256]>,
    desktop_encode_us: Arc<[AtomicU64; 256]>,
    // Local desktop benchmark sink only. Its dummy channels are disconnected.
    pub(crate) benchmark_origin: Option<(u32, u32)>,
    desktop_observation: Option<DesktopEncoderObservation>,
    desktop_encoder: Option<Arc<DesktopEncoderTag>>,
}

impl PeerSender {
    pub(crate) fn benchmark_sink(origin: (u32, u32)) -> Self {
        let mut sink = Self::new(mpsc::channel(1).0, mpsc::channel(1).0, String::new(), false);
        sink.benchmark_origin = Some(origin);
        sink
    }

    pub fn new(
        ctrl_tx: mpsc::Sender<TransportPacket>,
        video_tx: mpsc::Sender<TransportPacket>,
        peer_addr: String,
        is_usb: bool,
    ) -> Self {
        Self {
            speaker: None,
            ctrl_tx,
            video_tx: VideoTx::Mpsc(video_tx),
            peer_addr,
            local_addr: Arc::new(Mutex::new(None)),
            usb_speed: is_usb.then_some(UsbLinkSpeed::Unknown),
            usb_feedback: is_usb.then(|| Arc::new(UsbLinkFeedback::default())),
            resync_rx: None,
            benchmark_origin: None,
            desktop_observation: None,
            desktop_encoder: None,
            video_counters: Arc::new(std::array::from_fn(|_| (AtomicU64::new(0), AtomicU64::new(0)))),
            desktop_encode_us: Arc::new(std::array::from_fn(|_| AtomicU64::new(0))),
        }
    }

    pub(in crate::transport) fn usb(
        ctrl_tx: mpsc::Sender<TransportPacket>,
        peer_addr: String,
        speed: UsbLinkSpeed,
    ) -> (Self, mpsc::Receiver<UsbVideo>, Arc<UsbLinkFeedback>) {
        let (tx, rx) = mpsc::channel(2);
        let feedback = Arc::new(UsbLinkFeedback::default());
        let mut peer = Self::new(ctrl_tx, mpsc::channel(1).0, peer_addr, true);
        peer.video_tx = VideoTx::Usb(tx);
        peer.usb_speed = Some(speed);
        peer.usb_feedback = Some(Arc::clone(&feedback));
        (peer, rx, feedback)
    }

    pub(super) fn new_managed(
        ctrl_tx: mpsc::Sender<TransportPacket>,
        video_queue: Arc<QueuedVideoQueue>,
        peer_addr: String,
        local_addr: Arc<Mutex<Option<SocketAddr>>>,
        resync_rx: watch::Receiver<u64>,
    ) -> Self {
        Self {
            speaker: None,
            ctrl_tx,
            video_tx: VideoTx::Managed(video_queue),
            peer_addr,
            local_addr,
            usb_speed: None,
            usb_feedback: None,
            resync_rx: Some(resync_rx),
            benchmark_origin: None,
            desktop_observation: None,
            desktop_encoder: None,
            video_counters: Arc::new(std::array::from_fn(|_| (AtomicU64::new(0), AtomicU64::new(0)))),
            desktop_encode_us: Arc::new(std::array::from_fn(|_| AtomicU64::new(0))),
        }
    }

    pub(crate) fn desktop_start_index(&self) -> u32 {
        self.desktop_observation.as_ref()
            .and_then(|obs| obs.0.lock().unwrap().next_index)
            .unwrap_or(1)
    }

    /// Same stream_id, new capture worker. A previous worker may still own
    /// an already-sampled remote channel, so zeroing its atomic isn't enough.
    pub(crate) fn restart_desktop_encoder(
        &self, old: &DesktopEncoderObservation, channel: u8,
    ) -> DesktopEncoderObservation {
        let mut state = old.0.lock().unwrap();
        state.retired = true;
        state.device = None;
        self.clear_desktop_channel(channel);
        DesktopEncoderObservation(Arc::new(Mutex::new(DesktopGeneration {
            next_index: state.next_index,
            waiting_for_idr: true,
            ..Default::default()
        })))
    }

    // Caller holds the generation lock: a retiring worker must never
    // purge a replacement stream that has already acquired the channel.
    pub(crate) fn clear_desktop_channel(&self, channel: u8) {
        if channel != 0 && let VideoTx::Managed(queue) = &self.video_tx {
            let mut q = queue.inner.lock().unwrap();
            if !q.stereo_channels.is_some_and(|pair| pair.contains(&channel)) {
                q.clear_channel(channel, true);
                q.rr_order.retain(|&ch| ch != channel);
                queue.has_pending.store(q.has_pending(), Ordering::Release);
            }
        }
    }

    #[cfg(any(native_qsv, test))]
    pub(crate) fn pause_desktop_encoder(&self, channel: u8) -> bool {
        let Some(observation) = &self.desktop_observation else { return true; };
        let mut state = observation.0.lock().unwrap();
        if state.retired {
            return false;
        }
        state.attempt = state.attempt.wrapping_add(1);
        state.device = None;
        state.waiting_for_idr = true;
        self.clear_desktop_channel(channel);
        true
    }

    pub(crate) fn observing_desktop_encoder(&self, observation: DesktopEncoderObservation) -> Self {
        let mut sender = self.clone();
        sender.desktop_observation = Some(observation);
        sender
    }

    pub(crate) fn for_desktop_encoder(&self, backend: crate::media::encoder::EncoderBackend, device: Option<&str>) -> Self {
        let mut sender = self.clone();
        sender.desktop_encoder = self.desktop_observation.as_ref().map(|o| {
            o.begin(crate::media::gpu::desktop_encoder_device(backend, device))
        });
        sender
    }

    pub(crate) fn record_desktop_encode_us(&self, channel: u8, encode_us: u64) {
        if encode_us == 0 {
            return;
        }
        crate::media::timing::encode(self.peer_addr(), channel, encode_us);
        let slot = &self.desktop_encode_us[channel as usize];
        let prev = slot.load(Ordering::Relaxed);
        let next = if prev == 0 {
            encode_us
        } else {
            (prev.saturating_mul(3).saturating_add(encode_us)) / 4
        };
        slot.store(next, Ordering::Relaxed);
    }

    pub(crate) fn desktop_encode_us(&self, channel: u8) -> u64 {
        self.desktop_encode_us[channel as usize].load(Ordering::Relaxed)
    }

    // Channel zero is RPC, not video. Keep benchmark counting sinks usable
    // before negotiation and bound the delay on a real channel rebind.
    pub(crate) fn defer_unbound_desktop(&self, channel: u8) -> bool {
        if channel != 0 || self.benchmark_origin.is_some() { return false; }
        std::thread::sleep(Duration::from_millis(5));
        true
    }

    /// Bounded to allow cancellation and channel changes even on stalled TCP.
    pub(crate) fn wait_desktop_drain(&self, channel: u8, budget: Duration) -> bool {
        match &self.video_tx {
            VideoTx::Managed(q) => q.wait_drained(channel, budget.min(Duration::from_millis(5))),
            _ => true,
        }
    }

    // Per-frame checks do not consume audio pressure. Only sample the speaker
    // queue on ABR ticks; still read the live IDR gate before submission.
    pub(crate) fn desktop_feedback(&self, ch: u8, abr_tick: bool) -> Option<VideoNetworkFeedback> {
        if abr_tick {
            return self.video_network_feedback(&[ch]);
        }
        match &self.video_tx {
            VideoTx::Managed(q) => Some(q.feedback(&[ch])),
            _ => None,
        }
    }

    pub(crate) fn video_network_feedback(&self, channels: &[u8]) -> Option<VideoNetworkFeedback> {
        match &self.video_tx {
            VideoTx::Managed(q) => {
                let mut feedback = q.feedback(channels);
                if let Some(speaker) = &self.speaker {
                    feedback.audio_queue_age_us = speaker.oldest_age_us(Instant::now());
                    feedback.audio_dropped = speaker.dropped();
                    feedback.audio_late_writes = speaker.late_writes();
                    feedback.audio_reserve_kbps = speaker.reserved_kbps_per_lane();
                }
                Some(feedback)
            }
            VideoTx::Mpsc(_) | VideoTx::Usb(_) => None,
        }
    }

    pub fn peer_addr(&self) -> &str {
        &self.peer_addr
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr.lock().ok().and_then(|g| *g)
    }

    pub(crate) fn usb_video_feedback(&self) -> Option<UsbVideoFeedback> {
        let mut feedback = self.usb_feedback.as_ref()?.snapshot();
        if let Some(speaker) = &self.speaker {
            feedback.audio_dropped = speaker.dropped();
            feedback.audio_late_writes = speaker.late_writes();
            feedback.audio_queue_age_us = speaker.oldest_age_us(Instant::now());
        }
        Some(feedback)
    }

    pub fn is_usb(&self) -> bool {
        self.usb_speed.is_some()
    }

    pub fn usb_link_speed(&self) -> Option<UsbLinkSpeed> {
        self.usb_speed
    }

    /// Subscribe to transport keyframe-resync events (fired on `TCP_INFO` congestion purge or
    /// transparent `PRC1` TCP reconnect).
    pub fn subscribe_resync(&self) -> Option<watch::Receiver<u64>> {
        self.resync_rx.clone()
    }

    /// Explicitly drop all queued video frames (`DropQueuedMediaData` equivalent).
    /// Returns `(dropped_packets, dropped_bytes, oldest_age_ms)`.
    pub fn drop_queued_media(&self) -> (usize, usize, u64) {
        match &self.video_tx {
            VideoTx::Managed(q) => q.purge_all(),
            VideoTx::Mpsc(_) | VideoTx::Usb(_) => (0, 0, 0),
        }
    }

    /// Send a packet reliably on the high-priority control/RPC queue.
    pub async fn send(&self, channel: u8, payload: Bytes) -> Result<()> {
        self.ctrl_tx
            .send(TransportPacket::new(channel, payload))
            .await
            .map_err(|_| anyhow::anyhow!("transport control channel closed"))
    }

    /// Non-blocking send on the control queue (for periodic KeepAlive/ClockSync so
    /// `PeerSession::run` can NEVER deadlock draining `in_rx` if USB/TCP OUT stalls).
    /// Returns `Err` only when the transport is closed; `Ok(false)` if congested.
    pub fn try_send_ctrl(&self, channel: u8, payload: Bytes) -> Result<bool> {
        match self.ctrl_tx.try_send(TransportPacket::new(channel, payload)) {
            Ok(()) => Ok(true),
            Err(mpsc::error::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(anyhow::anyhow!("transport control channel closed"))
            }
        }
    }

    /// Install before cloning the peer. Plain channel-only peers keep the legacy API.
    pub(in crate::transport) fn priority_receiver(&mut self, ctrl: mpsc::Receiver<TransportPacket>) -> PriorityReceiver {
        let speaker = Arc::new(SpeakerQueue::default());
        self.speaker = Some(Arc::clone(&speaker));
        PriorityReceiver { ctrl, speaker }
    }

    pub(crate) fn set_audio_reservation_lanes(&self, lanes: u32) {
        if !self.is_usb() && let Some(speaker) = &self.speaker {
            speaker.set_reservation_lanes(lanes);
        }
    }

    pub(crate) fn reset_audio(&self) {
        if let Some(q) = &self.speaker {
            q.reset();
        }
    }

    pub(crate) fn audio_epoch(&self) -> u64 {
        self.speaker.as_ref().map_or(0, |q| q.epoch())
    }

    pub(crate) fn audio_drops(&self) -> u64 {
        self.speaker.as_ref().map_or(0, |q| q.dropped())
    }

    pub(crate) fn audio_expired(&self) -> u64 {
        self.speaker.as_ref().map_or(0, |q| q.expired())
    }

    pub fn try_send_audio(&self, channel: u8, payload: Bytes) -> Result<bool> {
        self.try_send_audio_at(self.audio_epoch(), channel, payload)
    }

    pub(crate) fn try_send_audio_at(&self, epoch: u64, channel: u8, payload: Bytes) -> Result<bool> {
        if self.ctrl_tx.is_closed() {
            return Err(anyhow::anyhow!("transport control channel closed"));
        }
        // Channel zero is reserved for RPC; the speaker starts unassigned.
        if channel == CHANNEL_RPC_MAIN {
            return Ok(false);
        }
        if let Some(q) = &self.speaker {
            return Ok(q.push(epoch, TransportPacket::new(channel, payload)));
        }
        if self.ctrl_tx.capacity() < 240 {
            return Ok(false);
        }
        self.try_send_ctrl(channel, payload)
    }

    /// Debug aid: with `PICO_DUMP_VIDEO_DIR` set, append the first packets of each video channel to
    /// `<dir>/ch<N>.bin` so the exact bytes a headset receives can be inspected offline.
    pub(super) fn dump_video_packet(channel: u8, prefix: &[u8], payload: &[u8]) {
        use std::io::Write;
        use std::sync::OnceLock;
        static DIR: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
        static WRITTEN: OnceLock<std::sync::Mutex<std::collections::HashMap<u8, usize>>> =
            OnceLock::new();
        const MAX_PACKETS_PER_CHANNEL: usize = 240;
        const MAX_BYTES_PER_CHANNEL: usize = 32 * 1024 * 1024;
        let dir = DIR.get_or_init(|| {
            std::env::var_os("PICO_DUMP_VIDEO_DIR").map(std::path::PathBuf::from)
        });
        let Some(dir) = dir else { return };
        let written = WRITTEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
        let Ok(mut written) = written.lock() else { return };
        let path = dir.join(format!("ch{channel}.bin"));
        let already = std::fs::metadata(&path).map(|m| m.len() as usize).unwrap_or(0);
        if written.get(&channel).copied().unwrap_or(0) >= MAX_PACKETS_PER_CHANNEL
            || already >= MAX_BYTES_PER_CHANNEL
        {
            return;
        }
        *written.entry(channel).or_insert(0) += 1;
        drop(written);
        let mut f = match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => f,
            Err(_) => return,
        };
        let total = prefix.len() + payload.len();
        let _ = f.write_all(&(total as u32).to_be_bytes());
        if !prefix.is_empty() {
            let _ = f.write_all(prefix);
        }
        let _ = f.write_all(payload);
    }

    /// Cumulative encoded packets/bytes accepted by the video queue, not network ACKs.
    pub(crate) fn video_counts(&self, channel: u8) -> (u64,u64) {
        let (frames, bytes) = &self.video_counters[channel as usize];
        (frames.load(Ordering::Relaxed), bytes.load(Ordering::Relaxed))
    }

    #[inline]
    fn account_video(&self, channel: u8, len: usize, accepted: bool) -> bool {
        if accepted {
            let (frames, bytes) = &self.video_counters[channel as usize];
            frames.fetch_add(1, Ordering::Relaxed);
            bytes.fetch_add(len as u64, Ordering::Relaxed);
        }
        accepted
    }

    /// Non-blocking send on the small bounded video queue (drops stale frame under congestion).
    pub fn try_send_video(&self, channel: u8, payload: Bytes) -> bool {
        self.try_send_video_prefixed(channel, None, payload)
    }

    /// Non-blocking send on the small bounded video queue with an optional stack prefix
    /// prepended on the wire without copying `payload`.
    pub(crate) fn try_send_video_prefixed(
        &self,
        channel: u8,
        prefix: Option<PacketPrefix>,
        payload: Bytes,
    ) -> bool {
        let pkt = OutboundPacket::with_prefix(channel, prefix, payload);
        Self::dump_video_packet(channel, pkt.prefix_slice(), &pkt.payload);
        let len = pkt.total_len();
        let accepted = match &self.video_tx {
            VideoTx::Usb(tx) => {
                let ok = tx.try_send(UsbVideo {
                    packet: pkt, desktop: None,
                }).is_ok();
                if !ok && let Some(fb) = &self.usb_feedback {
                    fb.record_video_drop();
                }
                ok
            }
            VideoTx::Mpsc(tx) => tx.try_send(pkt.into_transport_packet()).is_ok(),
            VideoTx::Managed(q) => q.push(pkt),
        };
        self.account_video(channel, len, accepted)
    }

    /// Desktop-specific low-buffer path; VR and generic video retain their queue policy.
    pub fn try_send_desktop_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool, fps: u32) -> bool {
        self.send_desktop_frame(channel, None, payload, is_keyframe, fps, false)
    }

    /// Desktop-specific low-buffer path with an optional stack prefix prepended on the wire
    /// without copying `payload`.
    pub(crate) fn try_send_desktop_frame_prefixed(
        &self,
        channel: u8,
        prefix: Option<PacketPrefix>,
        payload: Bytes,
        is_keyframe: bool,
        fps: u32,
    ) -> bool {
        self.send_desktop_frame(channel, prefix, payload, is_keyframe, fps, false)
    }

    pub(crate) fn try_send_native_desktop_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool, fps: u32) -> bool {
        self.send_desktop_frame(channel, None, payload, is_keyframe, fps, true)
    }

    fn send_desktop_frame(
        &self,
        channel: u8,
        prefix: Option<PacketPrefix>,
        payload: Bytes,
        is_keyframe: bool,
        fps: u32,
        native: bool,
    ) -> bool {
        let pkt = OutboundPacket::with_prefix(channel, prefix, payload);
        let len = pkt.total_len();
        if self.benchmark_origin.is_some() {
            // Count complete encoded access units, then discard immediately.
            // In particular never honor PICO_DUMP_VIDEO_DIR for local samples.
            return self.account_video(channel, len, true);
        }
        if channel == 0 { return false; }
        // Keep optional packet dumping outside the handover lock. Lock order
        // is always generation -> managed queue, never the reverse.
        Self::dump_video_packet(channel, pkt.prefix_slice(), &pkt.payload);
        let mut gate = self.desktop_observation.as_ref().map(|o| o.0.lock().unwrap());
        let mut next_index = None;
        if let Some(state) = gate.as_ref() {
            if state.retired || (state.waiting_for_idr && !is_keyframe)
                || self.desktop_encoder.as_ref().is_some_and(|tag| tag.epoch != state.attempt)
            {
                return false;
            }
            if state.next_index.is_some() {
                // Dynamic and DynamicExtension both start with a BE32 frame
                // index. Track admissions, not async encoder submissions.
                let Some(header) = pkt.first_4_bytes() else { return false; };
                next_index = Some(u32::from_be_bytes(header).wrapping_add(1));
            }
        }
        let accepted = match &self.video_tx {
            VideoTx::Usb(tx) => {
                let ok = tx.try_send(UsbVideo {
                    packet: pkt,
                    desktop: self.desktop_observation.clone().zip(gate.as_ref().map(|state| state.attempt)),
                }).is_ok();
                if !ok && let Some(fb) = &self.usb_feedback {
                    fb.record_video_drop();
                }
                ok
            }
            VideoTx::Mpsc(tx) => tx.try_send(pkt.into_transport_packet()).is_ok(),
            VideoTx::Managed(q) => q.push_desktop_frame(
                pkt, is_keyframe, desktop_low_buffer().then_some(fps), native,
            ),
        };
        if accepted && let Some(state) = gate.as_mut() {
            state.next_index = next_index;
            state.waiting_for_idr = false;
            if state.device.is_none() && let Some(tag) = &self.desktop_encoder {
                state.device = Some(tag.device.clone());
            }
        }
        self.account_video(channel, len, accepted)
    }

    /// Retire only this encoder generation's still-bound pair. The writer
    /// finishes a dequeued mate before taking another video item.
    pub(crate) fn retire_stereo(&self, channels: [u8; 2]) {
        if let VideoTx::Managed(q) = &self.video_tx {
            let mut state = q.inner.lock().unwrap();
            if state.stereo_channels == Some(channels) {
                state.clear_stereo_binding();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn try_send_stereo_pair(
        &self, left: (u8, Bytes), right: (u8, Bytes), keyframe: bool, fps: u32,
    ) -> bool {
        self.try_send_stereo_pair_prefixed(
            (left.0, None, left.1),
            (right.0, None, right.1),
            keyframe,
            fps,
        )
    }

    pub(crate) fn try_send_stereo_pair_prefixed(
        &self,
        left: (u8, Option<PacketPrefix>, Bytes),
        right: (u8, Option<PacketPrefix>, Bytes),
        keyframe: bool,
        fps: u32,
    ) -> bool {
        let pair = [
            OutboundPacket::with_prefix(left.0, left.1, left.2),
            OutboundPacket::with_prefix(right.0, right.1, right.2),
        ];
        if pair[0].channel == 0 || pair[1].channel == 0 || pair[0].channel == pair[1].channel {
            return false;
        }
        for pkt in &pair { Self::dump_video_packet(pkt.channel, pkt.prefix_slice(), &pkt.payload); }
        let sizes = [(pair[0].channel, pair[0].total_len()), (pair[1].channel, pair[1].total_len())];
        let accepted = match &self.video_tx {
            VideoTx::Managed(q) => q.push_stereo_pair(pair, keyframe, fps),
            VideoTx::Usb(tx) => match tx.try_reserve_many(2) {
                Ok(permits) => {
                    for (permit, packet) in permits.zip(pair) {
                        permit.send(UsbVideo { packet, desktop: None });
                    }
                    true
                }
                Err(_) => {
                    if let Some(fb) = &self.usb_feedback {
                        fb.record_video_drop();
                    }
                    false
                }
            },
            VideoTx::Mpsc(tx) => match tx.try_reserve_many(2) {
                Ok(permits) => {
                    for (permit, pkt) in permits.zip(pair) {
                        permit.send(pkt.into_transport_packet());
                    }
                    true
                }
                Err(_) => false,
            },
        };
        for (channel, len) in sizes { self.account_video(channel, len, accepted); }
        accepted
    }

    /// Non-blocking keyframe-aware send on the bounded video queue.
    ///
    /// On TCP managed queues, once a channel overflows or is purged, orphaned P-frames are
    /// dropped until `is_keyframe == true` arrives so decoders do not stall waiting for the GOP.
    pub fn try_send_video_frame(&self, channel: u8, payload: Bytes, is_keyframe: bool) -> bool {
        let pkt = OutboundPacket::new(channel, payload);
        Self::dump_video_packet(channel, pkt.prefix_slice(), &pkt.payload);
        let len = pkt.total_len();
        let accepted = match &self.video_tx {
            VideoTx::Usb(tx) => {
                let ok = tx.try_send(UsbVideo {
                    packet: pkt, desktop: None,
                }).is_ok();
                if !ok && let Some(fb) = &self.usb_feedback {
                    fb.record_video_drop();
                }
                ok
            }
            VideoTx::Mpsc(tx) => tx.try_send(pkt.into_transport_packet()).is_ok(),
            VideoTx::Managed(q) => q.push_frame(pkt, is_keyframe),
        };
        self.account_video(channel, len, accepted)
    }
}
