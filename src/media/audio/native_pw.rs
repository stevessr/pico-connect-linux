use super::*;
use std::cell::UnsafeCell;
use std::ffi::{CString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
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
    pub(super) gain_lr_bits: std::sync::atomic::AtomicU64,
    pub(super) overruns: std::sync::atomic::AtomicU64,
    pub(super) wake_fd: OwnedFd,
    pub(super) signaled: AtomicBool,
    pub(super) dead: Notify,
}

/// Keeps `CaptureShared` (and its `wake_fd`) alive for the entire lifetime of Tokio's `AsyncFd`
/// registration so `AsyncFd::drop` always deregisters from epoll before `OwnedFd` closes the fd.
pub(super) struct CaptureWakeFd(pub(super) Arc<CaptureShared>);

impl AsRawFd for CaptureWakeFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0.wake_fd.as_raw_fd()
    }
}

impl CaptureShared {
    pub(super) fn new(channel: Arc<AtomicU8>, paused: Arc<AtomicBool>) -> std::io::Result<Self> {
        // SAFETY: creating a new non-blocking close-on-exec Linux eventfd.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a freshly created owned descriptor.
        let wake_fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let unity = Self::pack_gains(1.0, 1.0);
        Ok(Self {
            ring: SpscRing::new(),
            reset_to_idx: std::sync::atomic::AtomicU64::new(0),
            channel,
            paused,
            gain_lr_bits: std::sync::atomic::AtomicU64::new(unity),
            overruns: std::sync::atomic::AtomicU64::new(0),
            wake_fd,
            signaled: AtomicBool::new(false),
            dead: Notify::new(),
        })
    }

    /// Wait-free, RT-safe wakeup for the PipeWire `on_process` thread.
    /// Coalesces repeated wakes into a single non-blocking `eventfd` write until the consumer
    /// drains and clears `signaled`.
    #[inline]
    pub(super) fn signal_wake(&self) {
        if !self.signaled.load(Ordering::Acquire) && !self.signaled.swap(true, Ordering::AcqRel) {
            let val: u64 = 1;
            // SAFETY: `wake_fd` is a valid non-blocking eventfd owned by `self` and kept alive
            // until after `pico_pw_capture_close` returns. Ignore `EAGAIN` (already saturated).
            let _ = unsafe {
                libc::write(
                    self.wake_fd.as_raw_fd(),
                    (&val as *const u64).cast::<c_void>(),
                    std::mem::size_of::<u64>(),
                )
            };
        }
    }

    /// Drain the `eventfd` counter in a single non-blocking read (without `EFD_SEMAPHORE`,
    /// reading resets the counter atomically to 0, avoiding a redundant trailing `EAGAIN` syscall).
    pub(super) fn drain_wake_fd(&self) -> std::io::Result<()> {
        let fd = self.wake_fd.as_raw_fd();
        let mut val: u64 = 0;
        loop {
            // SAFETY: `fd` is a valid non-blocking eventfd owned by `self` and `val` is 8 bytes.
            let n = unsafe {
                libc::read(
                    fd,
                    (&mut val as *mut u64).cast::<c_void>(),
                    std::mem::size_of::<u64>(),
                )
            };
            if n >= 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(());
            }
            return Err(err);
        }
    }

    #[inline]
    pub(super) fn pack_gains(gain_l: f32, gain_r: f32) -> u64 {
        (u64::from(gain_l.to_bits()) << 32) | u64::from(gain_r.to_bits())
    }

    pub(super) fn gains(&self) -> (f32, f32) {
        let packed = self.gain_lr_bits.load(Ordering::Relaxed);
        (
            f32::from_bits((packed >> 32) as u32),
            f32::from_bits(packed as u32),
        )
    }
}

extern "C" fn capture_volume_cb(userdata: *mut c_void, gain_l: f32, gain_r: f32) {
    if userdata.is_null() {
        return;
    }
    // SAFETY: `userdata` lives until `pico_pw_capture_close` finishes stopping the stream.
    let shared = unsafe { &*(userdata as *const CaptureShared) };
    shared
        .gain_lr_bits
        .store(CaptureShared::pack_gains(gain_l, gain_r), Ordering::Relaxed);
}

pub(super) fn push_capture_bytes(shared: &CaptureShared, data: &[u8]) {
    if shared.channel.load(Ordering::Relaxed) == 0 || shared.paused.load(Ordering::Relaxed) {
        shared
            .reset_to_idx
            .store(shared.ring.write_pos(), Ordering::Release);
        return;
    }
    let prev = shared.ring.producer_used();
    let written = shared.ring.push_aligned(data, MIC_SAMPLE_BYTES);
    if written < data.len() {
        shared.overruns.fetch_add(1, Ordering::Relaxed);
    }
    if written > 0
        && ((prev < AUDIO_FRAME_BYTES && prev + written >= AUDIO_FRAME_BYTES)
            || shared.ring.producer_used() >= AUDIO_FRAME_BYTES)
    {
        // Pair with the consumer's `SeqCst` fence after clearing `signaled` so a concurrent
        // drain cannot miss a full frame that just entered the ring.
        std::sync::atomic::fence(Ordering::SeqCst);
        shared.signal_wake();
    }
}

extern "C" fn capture_push_cb(userdata: *mut c_void, src: *const u8, bytes: usize) {
    if userdata.is_null() || src.is_null() || bytes == 0 {
        return;
    }
    // SAFETY: `userdata` lives until `pico_pw_capture_close` finishes stopping the stream.
    let shared = unsafe { &*(userdata as *const CaptureShared) };
    let data = unsafe { std::slice::from_raw_parts(src, bytes) };
    push_capture_bytes(shared, data);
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
