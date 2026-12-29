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
        volume_cb: extern "C" fn(*mut c_void, f32, f32),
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

pub(super) struct NativeMicStream {
    ptr: *mut c_void,
    // Dropped only after `pico_pw_mic_close` has returned.
    _state: Box<MicCallbackState>,
}

// SAFETY: PipeWire stream handle is synchronized via pw_thread_loop inside native_audio.c.
unsafe impl Send for NativeMicStream {}

impl NativeMicStream {
    pub(super) fn open(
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

pub(super) struct CaptureShared {
    pub(super) ring: SpscRing,
    pub(super) reset_to_idx: std::sync::atomic::AtomicU64,
    pub(super) channel: Arc<AtomicU8>,
    pub(super) paused: Arc<AtomicBool>,
    pub(super) gain_l_bits: std::sync::atomic::AtomicU32,
    pub(super) gain_r_bits: std::sync::atomic::AtomicU32,
    pub(super) overruns: std::sync::atomic::AtomicU64,
    pub(super) wake: Notify,
    pub(super) dead: Notify,
}

impl CaptureShared {
    pub(super) fn new(channel: Arc<AtomicU8>, paused: Arc<AtomicBool>) -> Self {
        let unity = 1.0_f32.to_bits();
        Self {
            ring: SpscRing::new(),
            reset_to_idx: std::sync::atomic::AtomicU64::new(0),
            channel,
            paused,
            gain_l_bits: std::sync::atomic::AtomicU32::new(unity),
            gain_r_bits: std::sync::atomic::AtomicU32::new(unity),
            overruns: std::sync::atomic::AtomicU64::new(0),
            wake: Notify::new(),
            dead: Notify::new(),
        }
    }

    pub(super) fn gains(&self) -> (f32, f32) {
        (
            f32::from_bits(self.gain_l_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.gain_r_bits.load(Ordering::Relaxed)),
        )
    }
}

extern "C" fn capture_volume_cb(userdata: *mut c_void, gain_l: f32, gain_r: f32) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` lives until `pico_pw_capture_close` finishes stopping the stream.
    let shared = unsafe { &*(userdata as *const CaptureShared) };
    shared.gain_l_bits.store(gain_l.to_bits(), Ordering::Relaxed);
    shared.gain_r_bits.store(gain_r.to_bits(), Ordering::Relaxed);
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

pub(super) struct NativeCaptureStream {
    ptr: *mut c_void,
    // Keep shared alive until after `pico_pw_capture_close` finishes.
    _shared: Arc<CaptureShared>,
}

// SAFETY: PipeWire stream handle is synchronized via pw_thread_loop inside native_audio.c.
unsafe impl Send for NativeCaptureStream {}

impl NativeCaptureStream {
    pub(super) fn open(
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
                capture_volume_cb,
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
