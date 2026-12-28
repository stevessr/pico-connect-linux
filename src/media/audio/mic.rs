use super::*;

/// Target PipeWire stream latency in frames (10 ms @ 48 kHz = 480 frames).
#[cfg(native_desktop)]
pub(super) const AUDIO_LATENCY_FRAMES: u32 = 480;

#[cfg(any(native_desktop, test))]
pub(super) fn target_audio_latency_frames_with_override(usb: bool, env_override: Option<u32>) -> u32 {
    if let Some(frames) = env_override {
        return frames.clamp(128, 960);
    }
    #[cfg(native_desktop)]
    let default_net = AUDIO_LATENCY_FRAMES;
    #[cfg(not(native_desktop))]
    let default_net = 480;
    if usb { 240 } else { default_net }
}

#[cfg(native_desktop)]
pub(super) fn target_audio_latency_frames(usb: bool) -> u32 {
    let env_override = std::env::var("PICO_AUDIO_LATENCY_FRAMES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok());
    target_audio_latency_frames_with_override(usb, env_override)
}

/// A full session inbox may have lost live packets to
/// try_send, so don't play its old contents after a slow device setup or a stalled task.
pub(crate) const MIC_INBOX_PACKETS: usize = 64;
pub(super) const MIC_SAMPLE_BYTES: usize = (AUDIO_CHANNELS * AUDIO_SAMPLE_DEPTH / 8) as usize;

/// Initial/minimum jitter cushion (20 ms = 2 packets = 3,840 bytes on Wi-Fi; 10 ms on USB).
pub(super) const MIC_MIN_PREFILL: usize = 2 * AUDIO_FRAME_BYTES;
pub(super) const MIC_USB_MIN_PREFILL: usize = AUDIO_FRAME_BYTES;
/// Maximum adaptive jitter cushion (40 ms = 4 packets = 7,680 bytes).
pub(super) const MIC_MAX_PREFILL: usize = 4 * AUDIO_FRAME_BYTES;
/// Extra ring headroom above effective prefill before trimming oldest audio (40 ms).
pub(super) const MIC_EXTRA_HEADROOM: usize = 4 * AUDIO_FRAME_BYTES;
/// Fixed preallocated ring capacity constant kept unused removal clean.
#[allow(dead_code)]
pub(super) const MIC_RING_CAPACITY: usize = 16 * AUDIO_FRAME_BYTES;
/// Linear ramp length for click-free discontinuities (2 ms at 48 kHz).
pub(super) const MIC_RAMP_FRAMES: usize = 96;
/// Drop stale partial ring audio after silence / transport stall longer than this.
pub(super) const MIC_STALE_GAP: std::time::Duration = std::time::Duration::from_millis(120);
/// Window for clock-drift floor tracking before gently trimming excess buffered frames.
pub(super) const MIC_DRIFT_WINDOW: std::time::Duration = std::time::Duration::from_secs(4);
/// Clean playback duration required before stepping adaptive prefill down by 10 ms.
pub(super) const MIC_PREFILL_DECAY: std::time::Duration = std::time::Duration::from_secs(30);
/// Only raise adaptive prefill when an underrun happens during active incoming audio.
pub(super) const MIC_ACTIVE_PUSH_WINDOW: std::time::Duration = std::time::Duration::from_millis(80);

pub(super) fn ramp_from_sample(pcm: &mut [u8], prev: [i16; 2]) {
    let frames = (pcm.len() / MIC_SAMPLE_BYTES).min(MIC_RAMP_FRAMES);
    if frames == 0 {
        return;
    }
    let denom = frames as i32;
    for (i, frame) in pcm.chunks_exact_mut(MIC_SAMPLE_BYTES).take(frames).enumerate() {
        let weight = (i + 1) as i32;
        for (c, sample) in frame.chunks_exact_mut(2).enumerate() {
            let current = i32::from(i16::from_le_bytes([sample[0], sample[1]]));
            let blended = (i32::from(prev[c]) * (denom - weight) + current * weight) / denom;
            sample.copy_from_slice(&(blended as i16).to_le_bytes());
        }
    }
}

pub(super) fn fade_out_to_zero(pcm: &mut [u8]) {
    let frames = (pcm.len() / MIC_SAMPLE_BYTES).min(MIC_RAMP_FRAMES);
    if frames == 0 {
        return;
    }
    let start = pcm.len() - frames * MIC_SAMPLE_BYTES;
    let denom = frames as i32;
    for (i, frame) in pcm[start..].chunks_exact_mut(MIC_SAMPLE_BYTES).enumerate() {
        let weight = (frames - 1 - i) as i32;
        for sample in frame.chunks_exact_mut(2) {
            let current = i32::from(i16::from_le_bytes([sample[0], sample[1]]));
            let faded = (current * weight) / denom;
            sample.copy_from_slice(&(faded as i16).to_le_bytes());
        }
    }
}

pub(super) fn read_last_stereo_sample(pcm: &[u8]) -> [i16; 2] {
    if pcm.len() < MIC_SAMPLE_BYTES {
        return [0, 0];
    }
    let tail = &pcm[pcm.len() - MIC_SAMPLE_BYTES..];
    [
        i16::from_le_bytes([tail[0], tail[1]]),
        i16::from_le_bytes([tail[2], tail[3]]),
    ]
}

/// Power-of-2 capacity for wait-free SPSC audio byte rings (~341 ms of 48 kHz s16le stereo).
pub(super) const AUDIO_SPSC_CAP: usize = 65_536;
pub(super) const AUDIO_SPSC_MASK: usize = AUDIO_SPSC_CAP - 1;
pub(super) const _: () = assert!(AUDIO_SPSC_CAP.is_power_of_two());

#[repr(align(64))]
pub(super) struct CacheAlignedU64(std::sync::atomic::AtomicU64);

/// Cache-line-aligned, wait-free, single-producer single-consumer byte ring.
///
/// Safety invariant: at most one thread calls producer methods (`push_*`, `write_pos`,
/// `producer_used`) and at most one thread calls consumer methods (`pop_*`, `skip_up_to`,
/// `advance_read_to`, `read_pos`, `consumer_available`) concurrently.
pub(super) struct SpscRing {
    pub(super) buf: Box<[std::cell::UnsafeCell<u8>]>,
    pub(super) write_idx: CacheAlignedU64,
    pub(super) read_idx: CacheAlignedU64,
}

// SAFETY: Access to disjoint ring slots is strictly serialized between one producer and
// one consumer via Acquire/Release ordering on `write_idx` and `read_idx`.
unsafe impl Send for SpscRing {}
unsafe impl Sync for SpscRing {}

impl SpscRing {
    pub(super) fn new() -> Self {
        let mut v = Vec::with_capacity(AUDIO_SPSC_CAP);
        for _ in 0..AUDIO_SPSC_CAP {
            v.push(std::cell::UnsafeCell::new(0));
        }
        Self {
            buf: v.into_boxed_slice(),
            write_idx: CacheAlignedU64(std::sync::atomic::AtomicU64::new(0)),
            read_idx: CacheAlignedU64(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    #[inline]
    pub(super) fn write_pos(&self) -> u64 {
        self.write_idx.0.load(Ordering::Relaxed)
    }

    #[inline]
    pub(super) fn producer_used(&self) -> usize {
        let w = self.write_idx.0.load(Ordering::Relaxed);
        let r = self.read_idx.0.load(Ordering::Acquire);
        w.wrapping_sub(r) as usize
    }

    #[inline]
    pub(super) fn consumer_available(&self) -> usize {
        let r = self.read_idx.0.load(Ordering::Relaxed);
        let w = self.write_idx.0.load(Ordering::Acquire);
        w.wrapping_sub(r) as usize
    }

    #[inline]
    unsafe fn write_bytes_at(&self, pos: u64, src: &[u8]) {
        let base = (pos as usize) & AUDIO_SPSC_MASK;
        let first = src.len().min(AUDIO_SPSC_CAP - base);
        let base_ptr = self.buf.as_ptr();
        // SAFETY: caller ensured `src.len() <= free_space`, so `[base..]` is owned by producer.
        unsafe {
            let dst0 = (*base_ptr.add(base)).get();
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst0, first);
            let rem = src.len() - first;
            if rem > 0 {
                let dst_wrap = (*base_ptr).get();
                std::ptr::copy_nonoverlapping(src.as_ptr().add(first), dst_wrap, rem);
            }
        }
    }

    #[inline]
    unsafe fn read_bytes_at(&self, pos: u64, dst: &mut [u8]) {
        let base = (pos as usize) & AUDIO_SPSC_MASK;
        let first = dst.len().min(AUDIO_SPSC_CAP - base);
        let base_ptr = self.buf.as_ptr();
        // SAFETY: caller ensured `dst.len() <= available`, so `[base..]` is owned by consumer.
        unsafe {
            let src0 = (*base_ptr.add(base)).get().cast_const();
            std::ptr::copy_nonoverlapping(src0, dst.as_mut_ptr(), first);
            let rem = dst.len() - first;
            if rem > 0 {
                let src_wrap = (*base_ptr).get().cast_const();
                std::ptr::copy_nonoverlapping(src_wrap, dst.as_mut_ptr().add(first), rem);
            }
        }
    }

    /// Producer: write the entire slice or nothing.
    pub(super) fn push_exact(&self, src: &[u8]) -> bool {
        let w = self.write_idx.0.load(Ordering::Relaxed);
        let r = self.read_idx.0.load(Ordering::Acquire);
        let used = w.wrapping_sub(r) as usize;
        if src.len() > AUDIO_SPSC_CAP - used {
            return false;
        }
        // SAFETY: `src.len() <= AUDIO_SPSC_CAP - used`.
        unsafe { self.write_bytes_at(w, src) };
        self.write_idx
            .0
            .store(w.wrapping_add(src.len() as u64), Ordering::Release);
        true
    }

    /// Producer: write as many complete `align`-byte units as fit; returns bytes written.
    #[cfg(any(native_desktop, test))]
    pub(super) fn push_aligned(&self, src: &[u8], align: usize) -> usize {
        let w = self.write_idx.0.load(Ordering::Relaxed);
        let r = self.read_idx.0.load(Ordering::Acquire);
        let free = AUDIO_SPSC_CAP - (w.wrapping_sub(r) as usize);
        let n = (src.len().min(free) / align) * align;
        if n == 0 {
            return 0;
        }
        // SAFETY: `n <= free`.
        unsafe { self.write_bytes_at(w, &src[..n]) };
        self.write_idx
            .0
            .store(w.wrapping_add(n as u64), Ordering::Release);
        n
    }

    /// Consumer: read `dst.len()` bytes if available.
    pub(super) fn pop_exact(&self, dst: &mut [u8]) -> bool {
        let r = self.read_idx.0.load(Ordering::Relaxed);
        let w = self.write_idx.0.load(Ordering::Acquire);
        if dst.len() > w.wrapping_sub(r) as usize {
            return false;
        }
        // SAFETY: `dst.len() <= w - r`.
        unsafe { self.read_bytes_at(r, dst) };
        self.read_idx
            .0
            .store(r.wrapping_add(dst.len() as u64), Ordering::Release);
        true
    }

    /// Consumer: append `len` bytes into `dst` without zero-filling spare capacity.
    #[cfg(native_desktop)]
    pub(super) fn pop_exact_into(&self, dst: &mut bytes::BytesMut, len: usize) -> bool {
        let r = self.read_idx.0.load(Ordering::Relaxed);
        let w = self.write_idx.0.load(Ordering::Acquire);
        if len > w.wrapping_sub(r) as usize {
            return false;
        }
        if dst.capacity() - dst.len() < len {
            dst.reserve(len);
        }
        let base = (r as usize) & AUDIO_SPSC_MASK;
        let first = len.min(AUDIO_SPSC_CAP - base);
        let base_ptr = self.buf.as_ptr();
        let old_len = dst.len();
        let dst_ptr = dst.spare_capacity_mut().as_mut_ptr().cast::<u8>();
        // SAFETY: `len <= w - r`, `spare_capacity_mut().len() >= len`, and all
        // `len` bytes are initialized by `copy_nonoverlapping` before `set_len`.
        unsafe {
            let src0 = (*base_ptr.add(base)).get().cast_const();
            std::ptr::copy_nonoverlapping(src0, dst_ptr, first);
            let rem = len - first;
            if rem > 0 {
                let src_wrap = (*base_ptr).get().cast_const();
                std::ptr::copy_nonoverlapping(src_wrap, dst_ptr.add(first), rem);
            }
            dst.set_len(old_len + len);
        }
        self.read_idx
            .0
            .store(r.wrapping_add(len as u64), Ordering::Release);
        true
    }

    /// Consumer: advance read index by up to `n` bytes; returns bytes skipped.
    pub(super) fn skip_up_to(&self, n: usize) -> usize {
        let r = self.read_idx.0.load(Ordering::Relaxed);
        let w = self.write_idx.0.load(Ordering::Acquire);
        let skip = n.min(w.wrapping_sub(r) as usize);
        if skip > 0 {
            self.read_idx
                .0
                .store(r.wrapping_add(skip as u64), Ordering::Release);
        }
        skip
    }

    /// Consumer: jump `read_idx` forward to `target` if `r < target <= w`.
    /// Returns `true` if `read_idx` actually advanced.
    pub(super) fn advance_read_to(&self, target: u64) -> bool {
        let r = self.read_idx.0.load(Ordering::Relaxed);
        let w = self.write_idx.0.load(Ordering::Acquire);
        let delta = target.wrapping_sub(r);
        let avail = w.wrapping_sub(r);
        if delta != 0 && delta <= avail {
            self.read_idx.0.store(target, Ordering::Release);
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct MicJitterStats {
    pub(super) underruns: u64,
    pub(super) overruns: u64,
    pub(super) drift_trims: u64,
    pub(super) prefill_bytes: usize,
    pub(super) buffered_bytes: usize,
}

pub(super) struct MicShared {
    pub(super) ring: SpscRing,
    pub(super) reset_to_idx: std::sync::atomic::AtomicU64,
    pub(super) streaming: AtomicBool,
    pub(super) min_prefill: usize,
    pub(super) epoch_origin: std::time::Instant,
    pub(super) last_push_ns: std::sync::atomic::AtomicU64,
    pub(super) underruns: std::sync::atomic::AtomicU64,
    pub(super) overruns: std::sync::atomic::AtomicU64,
    pub(super) drift_trims: std::sync::atomic::AtomicU64,
    pub(super) prefill_bytes: std::sync::atomic::AtomicUsize,
    pub(super) buffered_bytes: std::sync::atomic::AtomicUsize,
}

impl MicShared {
    #[cfg(test)]
    pub(super) fn new(streaming: bool) -> Self {
        Self::new_with_prefill(streaming, MIC_MIN_PREFILL)
    }

    pub(super) fn new_with_prefill(streaming: bool, min_prefill: usize) -> Self {
        let clamped = min_prefill.clamp(AUDIO_FRAME_BYTES, MIC_MAX_PREFILL);
        Self {
            ring: SpscRing::new(),
            reset_to_idx: std::sync::atomic::AtomicU64::new(0),
            streaming: AtomicBool::new(streaming),
            min_prefill: clamped,
            epoch_origin: std::time::Instant::now(),
            last_push_ns: std::sync::atomic::AtomicU64::new(u64::MAX),
            underruns: std::sync::atomic::AtomicU64::new(0),
            overruns: std::sync::atomic::AtomicU64::new(0),
            drift_trims: std::sync::atomic::AtomicU64::new(0),
            prefill_bytes: std::sync::atomic::AtomicUsize::new(clamped),
            buffered_bytes: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[inline]
    pub(super) fn record_push(&self, now: std::time::Instant) {
        let ns = now
            .saturating_duration_since(self.epoch_origin)
            .as_nanos()
            .min(u128::from(u64::MAX - 1)) as u64;
        self.last_push_ns.store(ns, Ordering::Release);
    }

    #[inline]
    pub(super) fn push_was_recent(&self, now: std::time::Instant, window: std::time::Duration) -> bool {
        let last = self.last_push_ns.load(Ordering::Acquire);
        if last == u64::MAX {
            return false;
        }
        let now_ns = now
            .saturating_duration_since(self.epoch_origin)
            .as_nanos()
            .min(u128::from(u64::MAX - 1)) as u64;
        now_ns.saturating_sub(last) <= window.as_nanos() as u64
    }

    pub(super) fn stats(&self) -> MicJitterStats {
        MicJitterStats {
            underruns: self.underruns.load(Ordering::Relaxed),
            overruns: self.overruns.load(Ordering::Relaxed),
            drift_trims: self.drift_trims.load(Ordering::Relaxed),
            prefill_bytes: self.prefill_bytes.load(Ordering::Relaxed),
            buffered_bytes: self.buffered_bytes.load(Ordering::Relaxed),
        }
    }
}

/// Producer half of the lock-free headset microphone jitter buffer (Tokio receiver task).
pub(super) struct MicProducer {
    pub(super) shared: Arc<MicShared>,
    pub(super) staging: Vec<u8>,
    pub(super) last_push: Option<std::time::Instant>,
}

impl MicProducer {
    pub(super) fn new(shared: Arc<MicShared>) -> Self {
        let cap = shared.min_prefill;
        Self {
            shared,
            staging: Vec::with_capacity(cap),
            last_push: None,
        }
    }

    /// Push a batch of incoming PCM packets without taking any lock. Returns bytes discarded.
    pub(super) fn push(&mut self, packets: &[Bytes], now: std::time::Instant) -> usize {
        let received: usize = packets.iter().map(Bytes::len).sum();
        if packets.len() == MIC_INBOX_PACKETS {
            let dropped = received + self.staging.len();
            self.staging.clear();
            self.shared
                .reset_to_idx
                .store(self.shared.ring.write_pos(), Ordering::Release);
            self.last_push = Some(now);
            self.shared.record_push(now);
            return dropped;
        }

        let mut dropped = 0;
        if self
            .last_push
            .is_some_and(|prev| now.saturating_duration_since(prev) >= MIC_STALE_GAP)
        {
            dropped += self.staging.len();
            self.staging.clear();
            self.shared
                .reset_to_idx
                .store(self.shared.ring.write_pos(), Ordering::Release);
        }

        let valid = |p: &Bytes| {
            !p.is_empty() && p.len().is_multiple_of(MIC_SAMPLE_BYTES) && p.len() <= AUDIO_SPSC_CAP
        };

        let streaming = self.shared.streaming.load(Ordering::Acquire);
        let mut any_valid = false;
        let min_prefill = self.shared.min_prefill;
        if !streaming {
            for p in packets {
                if !valid(p) {
                    dropped += p.len();
                    continue;
                }
                any_valid = true;
                if p.len() >= min_prefill {
                    let start = (p.len() - min_prefill) & !(MIC_SAMPLE_BYTES - 1);
                    dropped += self.staging.len() + start;
                    self.staging.clear();
                    self.staging.extend_from_slice(&p[start..]);
                } else {
                    let total = self.staging.len() + p.len();
                    if total > min_prefill {
                        let excess = (total - min_prefill) & !(MIC_SAMPLE_BYTES - 1);
                        let drop = excess.min(self.staging.len());
                        self.staging.drain(..drop);
                        dropped += drop;
                    }
                    self.staging.extend_from_slice(p);
                }
            }
        } else {
            if !self.staging.is_empty() {
                if !self.shared.ring.push_exact(&self.staging) {
                    dropped += self.staging.len();
                    self.shared.overruns.fetch_add(1, Ordering::Relaxed);
                }
                self.staging.clear();
            }
            for p in packets {
                if !valid(p) {
                    dropped += p.len();
                    continue;
                }
                any_valid = true;
                if !self.shared.ring.push_exact(p) {
                    dropped += p.len();
                    self.shared.overruns.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        if any_valid {
            self.last_push = Some(now);
            self.shared.record_push(now);
        }
        dropped
    }

    pub(super) fn stats(&self) -> MicJitterStats {
        let mut s = self.shared.stats();
        if !self.shared.streaming.load(Ordering::Relaxed) {
            s.buffered_bytes = self.staging.len();
        }
        s
    }
}

/// Wait-free RT consumer half of the headset microphone jitter buffer (`mic_pull_cb`).
pub(super) struct MicConsumer {
    pub(super) shared: Arc<MicShared>,
    pub(super) priming: bool,
    pub(super) discontinuity: bool,
    pub(super) last_sample: [i16; 2],
    pub(super) prefill: usize,
    pub(super) max_quantum: usize,
    pub(super) last_underrun: Option<std::time::Instant>,
    pub(super) drift_window_start: Option<std::time::Instant>,
    pub(super) drift_min_level: usize,
}

impl MicConsumer {
    pub(super) fn new(shared: Arc<MicShared>) -> Self {
        let min_prefill = shared.min_prefill;
        Self {
            shared,
            priming: true,
            discontinuity: true,
            last_sample: [0, 0],
            prefill: min_prefill,
            max_quantum: 0,
            last_underrun: None,
            drift_window_start: None,
            drift_min_level: usize::MAX,
        }
    }

    pub(super) fn effective_prefill(&self) -> usize {
        self.prefill
            .max((self.max_quantum + AUDIO_FRAME_BYTES).min(AUDIO_SPSC_CAP / 2))
            & !(MIC_SAMPLE_BYTES - 1)
    }

    pub(super) fn max_buffered(&self) -> usize {
        (self.effective_prefill() + MIC_EXTRA_HEADROOM).min(AUDIO_SPSC_CAP)
            & !(MIC_SAMPLE_BYTES - 1)
    }

    pub(super) fn reset_state(&mut self) {
        self.priming = true;
        self.discontinuity = true;
        self.drift_window_start = None;
        self.drift_min_level = usize::MAX;
    }

    /// Fill `dst` with stereo s16le PCM for one PipeWire RT cycle (wait-free, zero alloc).
    pub(super) fn pull(&mut self, dst: &mut [u8], now: std::time::Instant) {
        let req = dst.len() & !(MIC_SAMPLE_BYTES - 1);
        if req < dst.len() {
            dst[req..].fill(0);
        }
        if req == 0 {
            return;
        }
        self.max_quantum = self.max_quantum.max(req);
        let eff_prefill = self.effective_prefill();

        let reset_to = self.shared.reset_to_idx.load(Ordering::Acquire);
        if self.shared.ring.advance_read_to(reset_to) {
            self.reset_state();
        }

        let max_buf = self.max_buffered();
        let mut avail = self.shared.ring.consumer_available();
        if avail > max_buf {
            let target = (eff_prefill + AUDIO_FRAME_BYTES).min(AUDIO_SPSC_CAP);
            let excess = avail.saturating_sub(target) & !(MIC_SAMPLE_BYTES - 1);
            if self.shared.ring.skip_up_to(excess) > 0 {
                self.discontinuity = true;
                self.shared.overruns.fetch_add(1, Ordering::Relaxed);
                self.drift_window_start = None;
                self.drift_min_level = usize::MAX;
                avail = self.shared.ring.consumer_available();
            }
        }

        if self.priming {
            if avail < eff_prefill {
                dst[..req].fill(0);
                self.last_sample = [0, 0];
                self.shared.prefill_bytes.store(eff_prefill, Ordering::Relaxed);
                self.shared.buffered_bytes.store(avail, Ordering::Relaxed);
                return;
            }
            self.priming = false;
            self.discontinuity = true;
            self.drift_window_start = Some(now);
            self.drift_min_level = usize::MAX;
        }

        if avail >= req {
            let ok = self.shared.ring.pop_exact(&mut dst[..req]);
            debug_assert!(ok);
            if self.discontinuity {
                ramp_from_sample(&mut dst[..req], self.last_sample);
                self.discontinuity = false;
            }
            self.last_sample = read_last_stereo_sample(&dst[..req]);
            let remaining = self.shared.ring.consumer_available();

            // Track the lowest post-pull fill over 4 s so sustained clock drift is trimmed
            // smoothly without false-triggering on transient Wi-Fi bursts.
            match self.drift_window_start {
                None => {
                    self.drift_window_start = Some(now);
                    self.drift_min_level = remaining;
                }
                Some(start) => {
                    self.drift_min_level = self.drift_min_level.min(remaining);
                    if now.saturating_duration_since(start) >= MIC_DRIFT_WINDOW {
                        if self.drift_min_level >= eff_prefill + 2 * AUDIO_FRAME_BYTES {
                            let trim =
                                (self.drift_min_level - eff_prefill) & !(MIC_SAMPLE_BYTES - 1);
                            if self.shared.ring.skip_up_to(trim) > 0 {
                                self.discontinuity = true;
                                self.shared.drift_trims.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        self.drift_window_start = Some(now);
                        self.drift_min_level = usize::MAX;
                    }
                }
            }

            if let Some(last_u) = self.last_underrun
                && now.saturating_duration_since(last_u) >= MIC_PREFILL_DECAY
                && self.prefill > self.shared.min_prefill
            {
                self.prefill = self
                    .prefill
                    .saturating_sub(AUDIO_FRAME_BYTES)
                    .max(self.shared.min_prefill);
                self.last_underrun = Some(now);
            }
            self.shared
                .prefill_bytes
                .store(self.effective_prefill(), Ordering::Relaxed);
            self.shared
                .buffered_bytes
                .store(self.shared.ring.consumer_available(), Ordering::Relaxed);
        } else {
            let take = avail & !(MIC_SAMPLE_BYTES - 1);
            if take > 0 {
                let ok = self.shared.ring.pop_exact(&mut dst[..take]);
                debug_assert!(ok);
                if self.discontinuity {
                    ramp_from_sample(&mut dst[..take], self.last_sample);
                }
                fade_out_to_zero(&mut dst[..take]);
            }
            dst[take..req].fill(0);
            self.last_sample = [0, 0];
            self.reset_state();
            self.shared.underruns.fetch_add(1, Ordering::Relaxed);
            if self.shared.push_was_recent(now, MIC_ACTIVE_PUSH_WINDOW) {
                self.prefill = (self.prefill + AUDIO_FRAME_BYTES).min(MIC_MAX_PREFILL);
                self.last_underrun = Some(now);
            }
            self.shared
                .prefill_bytes
                .store(self.effective_prefill(), Ordering::Relaxed);
            self.shared
                .buffered_bytes
                .store(self.shared.ring.consumer_available(), Ordering::Relaxed);
        }
    }
}

