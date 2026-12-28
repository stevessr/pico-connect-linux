//! Audio streaming matching `ps_engine::AudioSenderDynamic` & `AudioReceiverDynamic`.
//!
//! Verified from `BuildAudioStreamParam` & `AudioSenderDynamic::SendAudioData`:
//! - Format: PCM (`kPcm = 1`), 48000 Hz, 16-bit signed little-endian (`s16le`), 2 channels (stereo).
//! - Wire framing: raw PCM chunks sent directly over the allocated audio channel.
//! - Linux integration:
//!   - PC -> HMD speaker: by default a null sink ("PICO Headset") is made the default output while
//!     streaming and its monitor is recorded with `pw-cat`, so audio plays only in the headset.
//!     With `keep_pc_output` it instead records the current default sink's monitor (audio plays
//!     on both).
//! - HMD mic -> PC: a virtual `module-null-sink` with `media.class=Audio/Source/Virtual`
//!   ("PICO Headset Microphone"), fed directly by a native PipeWire `pw_stream`
//!   (`src/media/native_audio.c`) backed by a low-latency adaptive jitter buffer.
//!   Earlier `module-pipe-source` devices are automatically migrated in place.
//!   Both devices are pipewire-pulse modules (`pactl`) that are never removed at runtime: they
//!   are created on first use, reused afterwards (also by a restarted server), and only removed
//!   by hand (`manage_devices`). Apps whose device disappears (VRChat under Proton) hang.
//!   Sessions only switch the defaults; previous defaults are restored on stop (and on the next
//!   start if the server died while streaming).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use bytes::Bytes;
#[cfg(any(not(native_desktop), test))]
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::transport::tcp::PeerSender;
use crate::vr::steamvr_bridge::pico_data_dir;

mod devices;
pub use devices::{DeviceAction, DeviceStatus, drain_audio, manage_devices};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_SAMPLE_DEPTH: u32 = 16;
/// 10 ms frame = 480 samples * 2 ch * 2 bytes = 1920 bytes
pub const AUDIO_FRAME_BYTES: usize = 1920;

/// PipeWire node names of the virtual headset devices.
pub const HEADSET_SPEAKER_NODE: &str = "pico_headset_speaker";
pub const HEADSET_MIC_NODE: &str = "pico_headset_mic";

// ---- default device switching (refcounted, crash-safe) -------------------------------------


mod mic;
mod routing;
#[cfg(test)]
mod tests;
pub(crate) use mic::MIC_INBOX_PACKETS;
pub use routing::recover_audio_routing;
use mic::*;
use routing::*;
#[cfg(test)]
use tests::SpeakerFramer;

mod native_pw_audio {
    use super::*;
    use std::cell::UnsafeCell;
    use std::ffi::{CString, c_char, c_int, c_void};
    use tokio::sync::Notify;

    unsafe extern "C" {
        fn pico_pw_mic_open(
            target_node: *const c_char,
            rate: u32,
            channels: u32,
            latency_frames: u32,
            pull_cb: extern "C" fn(*mut c_void, *mut u8, usize),
            streaming_cb: extern "C" fn(*mut c_void, c_int),
            dead_cb: extern "C" fn(*mut c_void),
            userdata: *mut c_void,
        ) -> *mut c_void;
        fn pico_pw_mic_close(ptr: *mut c_void);

        fn pico_pw_capture_open(
            target_node: *const c_char,
            rate: u32,
            channels: u32,
            latency_frames: u32,
            push_cb: extern "C" fn(*mut c_void, *const u8, usize),
            dead_cb: extern "C" fn(*mut c_void),
            userdata: *mut c_void,
        ) -> *mut c_void;
        fn pico_pw_capture_close(ptr: *mut c_void);
    }

    struct MicCallbackState {
        // PipeWire guarantees single-threaded `on_process` invocations per stream.
        consumer: UnsafeCell<MicConsumer>,
        shared: Arc<MicShared>,
        dead: Arc<Notify>,
    }

    // SAFETY: `consumer` is accessed exclusively from the stream's single RT callback thread;
    // `shared` and `dead` are Sync.
    unsafe impl Sync for MicCallbackState {}

    extern "C" fn mic_pull_cb(userdata: *mut c_void, dst: *mut u8, bytes: usize) {
        if userdata.is_null() || dst.is_null() || bytes == 0 {
            return;
        }
        // SAFETY: `userdata` lives until `pico_pw_mic_close` finishes stopping the stream,
        // and PipeWire invokes `on_process` strictly single-threaded.
        let state = unsafe { &*(userdata as *const MicCallbackState) };
        let out = unsafe { std::slice::from_raw_parts_mut(dst, bytes) };
        let consumer = unsafe { &mut *state.consumer.get() };
        consumer.pull(out, std::time::Instant::now());
    }

    extern "C" fn mic_streaming_cb(userdata: *mut c_void, streaming: c_int) {
        if userdata.is_null() {
            return;
        }
        // SAFETY: `userdata` lives until `pico_pw_mic_close` finishes stopping the stream.
        let state = unsafe { &*(userdata as *const MicCallbackState) };
        state.shared.streaming.store(streaming != 0, Ordering::Release);
    }

    extern "C" fn mic_dead_cb(userdata: *mut c_void) {
        if userdata.is_null() {
            return;
        }
        // SAFETY: `userdata` lives until `pico_pw_mic_close` finishes stopping the stream.
        let state = unsafe { &*(userdata as *const MicCallbackState) };
        state.dead.notify_one();
    }

    pub struct NativeMicStream {
        ptr: *mut c_void,
        // Dropped only after `pico_pw_mic_close` has returned.
        _state: Box<MicCallbackState>,
    }

    // SAFETY: PipeWire stream handle is synchronized via pw_thread_loop inside native_audio.c.
    unsafe impl Send for NativeMicStream {}

    impl NativeMicStream {
        pub fn open(
            target_node: &str,
            rate: u32,
            channels: u32,
            latency_frames: u32,
            shared: Arc<MicShared>,
            dead: Arc<Notify>,
        ) -> Option<Self> {
            let target = CString::new(target_node).ok()?;
            let mut state = Box::new(MicCallbackState {
                consumer: UnsafeCell::new(MicConsumer::new(Arc::clone(&shared))),
                shared,
                dead,
            });
            let userdata = (&mut *state as *mut MicCallbackState).cast::<c_void>();
            // SAFETY: callbacks only access `state` while the stream is alive; Drop closes first.
            let ptr = unsafe {
                pico_pw_mic_open(
                    target.as_ptr(),
                    rate,
                    channels,
                    latency_frames,
                    mic_pull_cb,
                    mic_streaming_cb,
                    mic_dead_cb,
                    userdata,
                )
            };
            if ptr.is_null() {
                return None;
            }
            Some(Self { ptr, _state: state })
        }
    }

    impl Drop for NativeMicStream {
        fn drop(&mut self) {
            // SAFETY: `ptr` is valid and non-null, and `_state` is dropped after this returns.
            unsafe {
                pico_pw_mic_close(self.ptr);
            }
        }
    }

    pub struct CaptureShared {
        pub ring: SpscRing,
        pub reset_to_idx: std::sync::atomic::AtomicU64,
        pub channel: Arc<AtomicU8>,
        pub paused: Arc<AtomicBool>,
        pub overruns: std::sync::atomic::AtomicU64,
        pub wake: Notify,
        pub dead: Notify,
    }

    impl CaptureShared {
        pub fn new(channel: Arc<AtomicU8>, paused: Arc<AtomicBool>) -> Self {
            Self {
                ring: SpscRing::new(),
                reset_to_idx: std::sync::atomic::AtomicU64::new(0),
                channel,
                paused,
                overruns: std::sync::atomic::AtomicU64::new(0),
                wake: Notify::new(),
                dead: Notify::new(),
            }
        }
    }

    extern "C" fn capture_push_cb(userdata: *mut c_void, src: *const u8, bytes: usize) {
        if userdata.is_null() || src.is_null() || bytes == 0 {
            return;
        }
        // SAFETY: `userdata` lives until `pico_pw_capture_close` finishes stopping the stream.
        let shared = unsafe { &*(userdata as *const CaptureShared) };
        if shared.channel.load(Ordering::Relaxed) == 0 || shared.paused.load(Ordering::Relaxed) {
            shared
                .reset_to_idx
                .store(shared.ring.write_pos(), Ordering::Release);
            return;
        }
        let data = unsafe { std::slice::from_raw_parts(src, bytes) };
        let prev = shared.ring.producer_used();
        let written = shared.ring.push_aligned(data, MIC_SAMPLE_BYTES);
        if written < data.len() {
            shared.overruns.fetch_add(1, Ordering::Relaxed);
        }
        if prev < AUDIO_FRAME_BYTES && prev + written >= AUDIO_FRAME_BYTES {
            shared.wake.notify_one();
        }
    }

    extern "C" fn capture_dead_cb(userdata: *mut c_void) {
        if userdata.is_null() {
            return;
        }
        // SAFETY: `userdata` lives until `pico_pw_capture_close` finishes stopping the stream.
        let shared = unsafe { &*(userdata as *const CaptureShared) };
        shared.dead.notify_one();
    }

    pub struct NativeCaptureStream {
        ptr: *mut c_void,
        // Keep shared alive until after `pico_pw_capture_close` finishes.
        _shared: Arc<CaptureShared>,
    }

    // SAFETY: PipeWire stream handle is synchronized via pw_thread_loop inside native_audio.c.
    unsafe impl Send for NativeCaptureStream {}

    impl NativeCaptureStream {
        pub fn open(
            target_node: Option<&str>,
            rate: u32,
            channels: u32,
            latency_frames: u32,
            shared: Arc<CaptureShared>,
        ) -> Option<Self> {
            let target_c = target_node.and_then(|s| CString::new(s).ok());
            let target_ptr = target_c.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
            let userdata = Arc::as_ptr(&shared).cast_mut().cast::<c_void>();
            // SAFETY: callbacks only access `shared` while the stream is alive; Drop closes first.
            let ptr = unsafe {
                pico_pw_capture_open(
                    target_ptr,
                    rate,
                    channels,
                    latency_frames,
                    capture_push_cb,
                    capture_dead_cb,
                    userdata,
                )
            };
            if ptr.is_null() {
                return None;
            }
            Some(Self { ptr, _shared: shared })
        }
    }

    impl Drop for NativeCaptureStream {
        fn drop(&mut self) {
            // SAFETY: `ptr` is valid and non-null, and `_shared` is dropped after this returns.
            unsafe {
                pico_pw_capture_close(self.ptr);
            }
        }
    }
}

/// Write PCM to a non-blocking pipe without ever blocking. Chunks of at most `PIPE_BUF` bytes
/// (a multiple of the 4-byte stereo frame) are written atomically, so a full pipe drops whole
/// chunks and never misaligns samples. Returns the bytes dropped, or an error if the pipe broke.
#[cfg(any(not(native_desktop), test))]
fn write_mic_pcm(fd: std::os::fd::RawFd, pcm: &[u8]) -> std::io::Result<usize> {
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
                let target = headset_sink.then_some(HEADSET_SPEAKER_NODE);
                let shared = Arc::new(native_pw_audio::CaptureShared::new(
                    Arc::clone(&channel),
                    Arc::clone(&paused),
                ));
                let latency_frames = target_audio_latency_frames(sender.is_usb());
                if let Some(stream) = native_pw_audio::NativeCaptureStream::open(
                    target,
                    AUDIO_SAMPLE_RATE,
                    AUDIO_CHANNELS,
                    latency_frames,
                    Arc::clone(&shared),
                ) {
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
                    let publish = tokio::spawn(publish_audio_nodes());
                    let mut slab = bytes::BytesMut::with_capacity(8 * AUDIO_FRAME_BYTES);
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
                            _ = shared.wake.notified() => {
                                let reset_to = shared.reset_to_idx.load(Ordering::Acquire);
                                if shared.ring.advance_read_to(reset_to) {
                                    slab.clear();
                                }
                                let ch = channel.load(Ordering::Relaxed);
                                if ch == 0 || paused.load(Ordering::Relaxed) {
                                    let avail = shared.ring.consumer_available();
                                    shared.ring.skip_up_to(avail);
                                    slab.clear();
                                    continue;
                                }
                                let epoch = sender.audio_epoch();
                                let mut closed = false;
                                while shared.ring.consumer_available() >= AUDIO_FRAME_BYTES {
                                    if slab.capacity() < AUDIO_FRAME_BYTES {
                                        slab.reserve(8 * AUDIO_FRAME_BYTES);
                                    }
                                    let ok = shared.ring.pop_exact_into(&mut slab, AUDIO_FRAME_BYTES);
                                    debug_assert!(ok);
                                    match sender.try_send_audio_at(epoch, ch, slab.split().freeze()) {
                                        Ok(true) => admitted += 1,
                                        Ok(false) => rejected += 1,
                                        Err(_) => {
                                            closed = true;
                                            break;
                                        }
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
                    drop(stream);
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
                        let publish = tokio::spawn(publish_audio_nodes());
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
async fn forward_speaker(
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
                    let s = native_pw_audio::NativeMicStream::open(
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

