//! Strictly opt-in NVIDIA Vulkan Video. No codec SDK or child encoder.
mod annex;
mod worker;
use super::{
    capture::{native_transform, package_desktop_au_slice},
    native_desktop::PwFrame,
    native_screencopy::Capture,
    vulkan_nv12::{VulkanNv12Context, VulkanNv12Stream, drm_fourcc_to_vk},
};
use crate::{
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{CaptureSource, EncoderBackend, VideoEncoderConfig},
    },
    proto::ps_rpc::video_codec_config::VideoCodecType,
    transport::tcp::{PeerSender, RecoveryWrites, VulkanAdmission},
};
use anyhow::{Context, Result, ensure};
use bytes::{Bytes, BytesMut};
use std::{
    ffi::{CStr, OsString, c_char, c_void},
    os::fd::BorrowedFd,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

#[repr(C)]
pub(super) struct Handles {
    pub instance: *mut c_void,
    pub phys: *mut c_void,
    pub device: *mut c_void,
    pub compute_family: u32,
    pub encode_family: u32,
    pub buffer: u64,
    pub pitch: u32,
}

unsafe extern "C" {
    fn pico_video_open(
        handles: Handles,
        w: u32,
        h: u32,
        fps: u32,
        kbps: u32,
        error: *mut c_char,
    ) -> *mut c_void;
    fn pico_video_frame(
        encoder: *mut c_void,
        idr: bool,
        data: *mut *const u8,
        prefix: *mut *const u8,
        prefix_len: *mut usize,
        error: *mut c_char,
    ) -> usize;
    fn pico_video_close(encoder: *mut c_void);
}

fn selected(uuid: &str, cfg: &VideoEncoderConfig, source: CaptureSource) -> Result<[u8; 16]> {
    ensure!(
        matches!(source, CaptureSource::Auto | CaptureSource::Screencopy),
        "Vulkan Video requires Wayland screencopy"
    );
    ensure!(
        matches!(cfg.backend, EncoderBackend::Auto | EncoderBackend::Nvenc),
        "conflicting GPU backend"
    );
    ensure!(
        cfg.codec == VideoCodecType::KH264 && !cfg.bit_depth_10,
        "Vulkan Video requires H.264 SDR 8-bit"
    );
    ensure!(
        (1..=crate::refresh_rate::MAX_DESKTOP_FPS).contains(&cfg.fps) && cfg.gop == cfg.fps,
        "Vulkan Video requires a one-second GOP at the negotiated desktop rate"
    );
    let id = super::nvidia_budget::parse_nvml_uuid(uuid).context("invalid NVIDIA GPU UUID")?;
    ensure!(
        cfg.device
            .as_ref()
            .is_none_or(|d| d.eq_ignore_ascii_case(uuid)),
        "configured encoder device does not match PICO_VULKAN_VIDEO"
    );
    Ok(id)
}

// One worker owns both queues. Close the C++ session before dropping the
// stream: the latter owns the borrowed NV12 buffer and Vulkan device.
struct Encoder {
    raw: *mut c_void,
    stream: VulkanNv12Stream,
    fps: u32,
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { pico_video_close(self.raw) }
    }
}

impl Encoder {
    fn new(ctx: Arc<VulkanNv12Context>, cfg: &VideoEncoderConfig, pad: u32) -> Result<Self> {
        ensure!(ctx.color_shader, "BT.709 shader not built");
        let (mut stream, _unused_export) = VulkanNv12Stream::new(ctx, cfg.width, cfg.height, pad)?;
        stream.color_flags = 2;
        let mut error = [0; 256];
        let raw = unsafe {
            pico_video_open(
                stream.video_handles(),
                stream.padded_w,
                cfg.height,
                cfg.fps,
                cfg.bitrate_kbps,
                error.as_mut_ptr(),
            )
        };
        ensure!(
            !raw.is_null(),
            "Vulkan Video init: {}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(Self {
            raw,
            stream,
            fps: cfg.fps,
        })
    }

    fn frame(&mut self, force: bool, format: VideoPacketFormat, index: u32) -> Result<Packet> {
        let mut error = [0; 256];
        let mut data = std::ptr::null();
        let mut prefix = std::ptr::null();
        let mut prefix_len = 0;
        let len = unsafe {
            pico_video_frame(
                self.raw,
                force,
                &mut data,
                &mut prefix,
                &mut prefix_len,
                error.as_mut_ptr(),
            )
        };
        ensure!(
            !data.is_null()
                && prefix_len <= 65536
                && (1..=16 * 1024 * 1024 - prefix_len).contains(&len)
                && (prefix_len == 0 || !prefix.is_null()),
            "Vulkan Video output ({len}): {}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        // SAFETY: the encode fence and host barrier completed, and the C++
        // feedback bounds check passed. Neither mapping nor parameter sets
        // can be reused until this exclusive call returns an owned packet.
        let picture = unsafe { std::slice::from_raw_parts(data, len) };
        let headers = if prefix_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(prefix, prefix_len) }
        };
        let bytes = pack(format, index, headers, picture);
        let au_len = prefix_len + len;
        let key = annex::validate(
            &bytes[bytes.len() - au_len..],
            force,
            self.stream.padded_w,
            self.stream.dst_h,
            self.fps,
        )?;
        ensure!(
            key == !headers.is_empty(),
            "Vulkan Video unexpected parameter sets"
        );
        Ok(Packet { bytes, key, au_len })
    }
}

struct Packet {
    bytes: Bytes,
    key: bool,
    au_len: usize,
}

fn pack(format: VideoPacketFormat, index: u32, headers: &[u8], picture: &[u8]) -> Bytes {
    if headers.is_empty() {
        return package_desktop_au_slice(format, index, picture);
    }
    // Only IDR needs a prefix. Keep legacy timestamp/extension logic shared;
    // the small protocol header contains no bitstream bytes.
    let wire = package_desktop_au_slice(format, index, &[]);
    let mut out = BytesMut::with_capacity(wire.len() + headers.len() + picture.len());
    out.extend_from_slice(&wire);
    out.extend_from_slice(headers);
    out.extend_from_slice(picture);
    out.freeze()
}

// The capture and its bounded DMA-BUF import cache live on the encoder thread.
fn screencopy(
    ctx: &VulkanNv12Context,
    output: &str,
    fps: u32,
) -> Result<impl FnMut(&mut VulkanNv12Stream) -> Result<bool> + use<>> {
    let transform = super::backend::primary()
        .output_transform(output)
        .as_deref()
        .and_then(native_transform)
        .context("unknown output transform")?;
    let (bgra, rgba) = ctx.dma_modifiers();
    let dma = std::env::var_os("PICO_NATIVE_DMABUF").is_none_or(|v| v != "0");
    let mut capture = Capture::open(
        output,
        fps,
        dma && bgra.contains(&0),
        dma && rgba.contains(&0),
    )?;
    let mut slots = std::collections::HashMap::new();
    Ok(move |stream: &mut VulkanNv12Stream| {
        let mut f: PwFrame = unsafe { std::mem::zeroed() };
        if capture.next_with_timeout(&mut f, 10)? {
            let (fmt, swap) = drm_fourcc_to_vk(f.fourcc).context("unsupported screen format")?;
            if f.fd >= 0 {
                let mut poll = libc::pollfd {
                    fd: f.fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                ensure!(
                    unsafe { libc::poll(&mut poll, 1, 20) } == 1 && poll.revents == libc::POLLIN,
                    "DMA-BUF not ready"
                );
                let mut stat: libc::stat = unsafe { std::mem::zeroed() };
                ensure!(
                    unsafe { libc::fstat(f.fd, &mut stat) } == 0,
                    "DMA-BUF fstat failed"
                );
                let key = (
                    stat.st_dev,
                    stat.st_ino,
                    f.offset,
                    f.width,
                    f.height,
                    f.stride,
                    f.modifier,
                    f.fourcc,
                );
                let slot = if let Some(&slot) = slots.get(&key) {
                    slot
                } else {
                    ensure!(slots.len() < 8, "DMA-BUF pool changed");
                    let fd = unsafe { BorrowedFd::borrow_raw(f.fd) };
                    let slot = stream.add_dmabuf_slot(
                        fd, f.width, f.height, f.stride, f.offset, f.modifier, fmt,
                    )?;
                    slots.insert(key, slot);
                    slot
                };
                stream.convert_dmabuf(slot, transform, capture.inverted(), swap, None)?;
            } else {
                ensure!(!f.pixels.is_null(), "missing screencopy pixels");
                let pixels = unsafe { std::slice::from_raw_parts(f.pixels, f.len) };
                stream.convert_shm(
                    pixels,
                    f.width,
                    f.height,
                    f.stride,
                    fmt,
                    transform,
                    capture.inverted(),
                    swap,
                )?;
            }
            Ok(true)
        } else {
            Ok(false)
        }
    })
}

// Aggregate host wall times only: no captured data, output names, user
// identifiers, GPU timestamps or implied headset delivery.
#[derive(Default)]
struct Window {
    writes: Option<Arc<RecoveryWrites>>,
    captured: u64,
    capture_time: Duration,
    pressure: u64,
    encoded: u64,
    encode_time: Duration,
    rejected: u64,
    stale: u64,
    late_requests: u64,
    late_p_drops: u64,
    stale_link: u64,
    recovery_since: Option<Instant>,
    recovered: u64,
    recovery_time: Duration,
    recovery_max: Duration,
    feedback: u64,
    repeated_feedback: u64,
}

impl Window {
    fn sample(&mut self, captured: bool, elapsed: Duration, pressured: bool) {
        if captured {
            self.captured += 1;
            self.capture_time += elapsed;
            self.pressure += u64::from(pressured);
        }
    }

    fn admitted(&self) -> u64 {
        self.encoded - self.rejected - self.stale - self.late_p_drops
    }

    fn need_idr(&mut self) {
        self.recovery_since.get_or_insert_with(Instant::now);
    }

    // Count observed one-slot messages, not polls of the persistent TCP gate.
    fn feedback_request(&mut self) {
        self.feedback += 1;
        self.repeated_feedback += u64::from(self.recovery_since.is_some());
        self.need_idr();
    }

    fn discard(&mut self, changed: bool, late: bool, key: bool) -> bool {
        self.late_requests += u64::from(late);
        if late {
            self.feedback_request();
        }
        if changed {
            self.need_idr();
        }
        if changed {
            self.stale += 1;
        } else if late && !key {
            self.late_p_drops += 1;
        } else {
            return false;
        }
        true
    }

    fn record(&mut self, outcome: VulkanAdmission, key: bool) {
        if outcome != VulkanAdmission::Queued {
            self.rejected += 1;
            self.stale_link += u64::from(outcome == VulkanAdmission::StaleLink);
            self.need_idr();
        } else if key && let Some(start) = self.recovery_since.take() {
            self.recovered += 1;
            let elapsed = start.elapsed();
            self.recovery_time += elapsed;
            self.recovery_max = self.recovery_max.max(elapsed);
        }
    }

    fn report(&mut self, elapsed: Duration, channel: u8) {
        let (written, unfinished, outstanding) =
            self.writes.as_ref().map(|s| s.totals()).unwrap_or_default();
        let seconds = elapsed.as_secs_f64();
        let mean_ms = |total: Duration, n: u64| total.as_secs_f64() * 1000.0 / n.max(1) as f64;
        tracing::info!(
            channel,
            tcp_recovery_tracked = self.writes.is_some(),
            tcp_recovery_written_total = written,
            tcp_recovery_unfinished_total = unfinished,
            tcp_recovery_outstanding = outstanding,
            capture_fps = self.captured as f64 / seconds,
            encode_fps = self.encoded as f64 / seconds,
            queued_fps = self.admitted() as f64 / seconds,
            capture_convert_ms = mean_ms(self.capture_time, self.captured),
            encode_validate_ms = mean_ms(self.encode_time, self.encoded),
            deferred = self.pressure,
            rejected = self.rejected,
            channel_changed = self.stale,
            idr_feedback = self.feedback,
            feedback_while_pending = self.repeated_feedback,
            recovery_max_ms = self.recovery_max.as_secs_f64() * 1000.0,
            late_idr_requests = self.late_requests,
            late_p_drops = self.late_p_drops,
            stale_link_rejected = self.stale_link,
            recovery_idr_queued = self.recovered,
            recovery_mean_ms = mean_ms(self.recovery_time, self.recovered),
            recovery_pending = self.recovery_since.is_some(),
            recovery_pending_ms = self
                .recovery_since
                .map_or(0, |t| t.elapsed().as_millis() as u64),
            "Vulkan Video desktop (host, not headset)"
        );
        *self = Self {
            writes: self.writes.take(),
            recovery_since: self.recovery_since,
            ..Self::default()
        };
    }
}

// A stop, failed worker or task cancellation can end the stream before
// the periodic report. Don't infer admission for a packet still in flight.
#[derive(Default)]
struct Monitor {
    channel: u8,
    window: Window,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let w = &self.window;
        let (written, unfinished, outstanding) =
            w.writes.as_ref().map(|s| s.totals()).unwrap_or_default();
        if w.recovery_since.is_none()
            && w.recovered == 0
            && written == 0
            && unfinished == 0
            && outstanding == 0
        {
            return;
        }
        tracing::info!(
            channel = self.channel,
            tcp_recovery_tracked = w.writes.is_some(),
            tcp_recovery_written_total = written,
            tcp_recovery_unfinished_total = unfinished,
            tcp_recovery_outstanding = outstanding,
            idr_feedback = w.feedback,
            feedback_while_pending = w.repeated_feedback,
            late_idr_requests = w.late_requests,
            late_p_drops = w.late_p_drops,
            rejected = w.rejected,
            stale_link_rejected = w.stale_link,
            recovery_idr_queued = w.recovered,
            recovery_max_ms = w.recovery_max.as_secs_f64() * 1000.0,
            recovery_pending = w.recovery_since.is_some(),
            recovery_pending_ms = w
                .recovery_since
                .map_or(0, |t| t.elapsed().as_millis() as u64),
            "Vulkan Video recovery at stream end (partial window, host only)"
        );
    }
}

// Only admitted packets own a wire index. Keep this cursor in lockstep
// with DesktopGeneration::next_index, which a replacement worker inherits.
struct Wire {
    next: u32,
    force: bool,
}

impl Wire {
    fn send(
        &mut self,
        sender: &PeerSender,
        ch: u8,
        packet: Packet,
        fps: u32,
        generation: u64,
        recovery: Option<&Arc<RecoveryWrites>>,
    ) -> Result<VulkanAdmission> {
        ensure!(!self.force || packet.key, "missing recovery IDR");
        let accepted =
            sender.admit_vulkan_frame(ch, packet.bytes, packet.key, fps, generation, recovery)?;
        self.force = accepted != VulkanAdmission::Queued;
        if !self.force {
            self.next = self.next.wrapping_add(1);
        }
        Ok(accepted)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    uuid: OsString,
    output: Option<String>,
    cfg: VideoEncoderConfig,
    source: CaptureSource,
    pad: u32,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    format: VideoPacketFormat,
    stop: watch::Receiver<bool>,
    keys: mpsc::Receiver<()>,
) -> Result<()> {
    let uuid = uuid.to_str().context("non-UTF8 GPU UUID")?;
    let id = selected(uuid, &cfg, source)?;
    let output = output.context("no screencopy target")?;
    let sender = sender.for_vulkan_video(uuid);
    let fps = cfg.fps;
    let name = output.clone();
    // The driver worker receives no sender, socket or session references.
    // Only the session task can commit a completed access unit to the wire.
    let worker = worker::Worker::start(move || {
        let ctx = VulkanNv12Context::exclusive_video(id)?;
        let mut encoder = Encoder::new(ctx.clone(), &cfg, pad)?;
        let mut capture = screencopy(&ctx, &name, fps)?;
        let mut cached = false;
        let mut dirty = false;
        let mut last = Instant::now() - Duration::from_secs(1);
        Ok(move |(admit, force, index): (bool, bool, u32)| {
            let start = Instant::now();
            let captured = capture(&mut encoder.stream)?;
            let elapsed = start.elapsed();
            if captured {
                cached = true;
                dirty = true;
            }
            if !admit
                || !cached
                || (!dirty
                    && last.elapsed() < Duration::from_millis(if force { 100 } else { 1000 }))
            {
                return Ok((captured, elapsed, None));
            }
            let start = Instant::now();
            let packet = encoder.frame(force, format, index)?;
            let encode = start.elapsed();
            dirty = false;
            last = Instant::now();
            Ok((captured, elapsed, Some((packet, encode))))
        })
    })?;
    pump(worker, sender, channel, fps, stop, keys).await
}

type FrameWorker = worker::Worker<(bool, bool, u32), (bool, Duration, Option<(Packet, Duration)>)>;

async fn pump(
    mut worker: FrameWorker,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    fps: u32,
    mut stop: watch::Receiver<bool>,
    mut keys: mpsc::Receiver<()>,
) -> Result<()> {
    let mut wire = Wire {
        next: sender.desktop_start_index(),
        force: true,
    };
    let mut previous = 0;
    let mut logged = false;
    let mut monitor = Monitor::default();
    let stats = &mut monitor.window;
    stats.writes = sender.vulkan_write_monitor();
    let mut since = Instant::now();
    let mut deadline = Duration::from_secs(8);
    loop {
        if since.elapsed() >= Duration::from_secs(5) {
            stats.report(since.elapsed(), previous);
            since = Instant::now();
        }
        let ch = channel.load(Ordering::Acquire);
        monitor.channel = ch;
        let (ready, needs_idr, generation) = sender.vulkan_ready(ch)?;
        let admit = ch != 0 && ready;
        wire.force |= previous != ch || needs_idr;
        let previous_channel = previous;
        previous = ch;
        // Desktop feedback is a one-slot mailbox, not a count of IDRs.
        let requested = keys.try_recv().is_ok();
        wire.force |= requested;
        if requested {
            stats.feedback_request();
        }
        if needs_idr || (logged && previous_channel != ch) {
            stats.need_idr();
        }
        let Some(response) = worker
            .step((admit, wire.force, wire.next), &mut stop, deadline)
            .await?
        else {
            return Ok(());
        };
        deadline = Duration::from_secs(3);
        let (captured, elapsed, frame) = response;
        stats.sample(captured, elapsed, !admit && ch != 0);
        let Some((packet, encode)) = frame else {
            continue;
        };
        stats.encoded += 1;
        stats.encode_time += encode;
        if *stop.borrow() || stop.has_changed().is_err() {
            return Ok(());
        }
        // A decoder can request resync while the worker is encoding. Sample
        // once more before admission: a completed IDR can satisfy the request,
        // but its dependent P cannot. Requests after this check stay queued.
        let resync = keys.try_recv().is_ok();
        if stats.discard(channel.load(Ordering::Acquire) != ch, resync, packet.key) {
            wire.force = true;
            continue;
        }
        let bytes = packet.au_len;
        let key = packet.key;
        let recovery = stats
            .writes
            .as_ref()
            .filter(|_| key && stats.recovery_since.is_some());
        let outcome = wire.send(&sender, ch, packet, fps, generation, recovery)?;
        stats.record(outcome, key);
        if outcome != VulkanAdmission::Queued {
            continue;
        }
        if !logged {
            tracing::info!(
                channel = ch,
                fps,
                bytes,
                "Vulkan Video H.264 first AU queued"
            );
            logged = true;
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> VideoEncoderConfig {
        VideoEncoderConfig {
            codec: VideoCodecType::KH264,
            backend: EncoderBackend::Auto,
            width: 640,
            height: 358,
            fps: 60,
            bitrate_kbps: 4000,
            ..Default::default()
        }
    }

    #[test]
    fn idle_polls_and_deferred_capture_are_not_packet_drops() {
        let mut stats = Window::default();
        stats.sample(false, Duration::from_millis(10), true);
        stats.sample(true, Duration::from_millis(2), true);
        stats.sample(true, Duration::from_millis(3), false);
        assert_eq!((stats.captured, stats.pressure), (2, 1));
        assert_eq!(stats.capture_time, Duration::from_millis(5));
        stats.encoded = 5;
        stats.stale = 1;
        stats.rejected = 2;
        assert_eq!(stats.admitted(), 2);
        stats.report(Duration::from_secs(5), 4);
        assert_eq!(
            (stats.captured, stats.pressure, stats.admitted()),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn late_key_request_suppresses_inflight_p_but_accepts_current_idr() -> Result<()> {
        use crate::proto::ps_rpc::package_config::PackageType;
        use crate::transport::tcp::DesktopEncoderObservation;
        for usb in [false, true] {
            let format = VideoPacketFormat {
                kind: PackageType::KDynamic,
                legacy_dynamic: true,
            };
            let (peer, mut read) = PeerSender::vulkan_test_link(usb);
            let sender = peer.observing_desktop_encoder(DesktopEncoderObservation::new(format));
            let (request, keys) = mpsc::channel(1);
            let (lifetime, stop) = watch::channel(false);
            let done = lifetime.clone();
            let channel = Arc::new(AtomicU8::new(5));
            let target = channel.clone();
            let (seen, arrivals) = std::sync::mpsc::channel();
            let worker = worker::Worker::start(move || {
                let mut turn = 0;
                Ok(move |(admit, force, index): (bool, bool, u32)| {
                    // Drain the previous turn synchronously. TCP may have observed
                    // the pending frame before we popped it; allow one idle turn.
                    if let Some(pkt) = read() {
                        seen.send((
                            pkt.channel,
                            u32::from_be_bytes(pkt.payload[..4].try_into()?),
                            pkt.payload[48],
                        ))?;
                    }
                    if !admit {
                        return Ok((false, Duration::ZERO, None));
                    }
                    match turn {
                        0 => ensure!(force && index == 1),
                        1 => {
                            ensure!(!force && index == 2);
                            request.try_send(())?;
                        }
                        2 => {
                            ensure!(force && index == 2);
                            request.try_send(())?;
                        }
                        3 => {
                            ensure!(!force && index == 3);
                            target.store(6, Ordering::Release);
                        }
                        4 => ensure!(force && index == 3),
                        _ => {
                            done.send(true)?;
                            return Ok((false, Duration::ZERO, None));
                        }
                    }
                    let bytes = pack(format, index, &[], &[turn]);
                    turn += 1;
                    let packet = Packet {
                        bytes,
                        key: force,
                        au_len: 1,
                    };
                    Ok((true, Duration::ZERO, Some((packet, Duration::ZERO))))
                })
            })?;
            tokio::time::timeout(
                Duration::from_secs(3),
                pump(worker, sender, channel, 90, stop, keys),
            )
            .await??;
            assert_eq!(
                arrivals.try_iter().collect::<Vec<_>>(),
                [(5, 1, 0), (5, 2, 2), (6, 3, 4)],
                "USB={usb}"
            );
        }
        Ok(())
    }

    #[test]
    fn packet_owns_only_the_reported_span_across_encoder_reuse() {
        use crate::proto::ps_rpc::package_config::PackageType;
        for kind in [
            PackageType::KRaw,
            PackageType::KDynamic,
            PackageType::KDynamicExtension,
        ] {
            let format = VideoPacketFormat {
                kind,
                legacy_dynamic: true,
            };
            let mut memory = [0xa5; 128];
            let mut retained = Vec::new();
            for (index, offset) in [0usize, 19, 8, 0].into_iter().enumerate() {
                let headers: &[u8] = if index % 2 == 0 { b"sps-pps" } else { &[] };
                let picture = &mut memory[offset..offset + 64];
                picture.fill(index as u8);
                let expected =
                    package_desktop_au_slice(format, index as u32, &[headers, picture].concat());
                let bytes = pack(format, index as u32, headers, picture);
                retained.push((bytes, expected));
                memory.fill(0x5a);
            }
            for (actual, expected) in retained {
                assert_eq!(actual, expected);
            }
        }
    }

    // Run manually with --run-ignored only --no-capture. Synthetic mapped
    // memory; compares CPU packet handoff only, not GPU or transport time.
    #[test]
    #[ignore]
    fn packet_copy_bench() {
        use crate::proto::ps_rpc::package_config::PackageType;
        use std::hint::black_box;
        let format = VideoPacketFormat {
            kind: PackageType::KDynamic,
            legacy_dynamic: true,
        };
        for size in [65536, 1048576] {
            let mapped = vec![42u8; size];
            let n = 67108864 / size;
            let mut scratch = Vec::with_capacity(size);
            for round in 0..6 {
                let old = round % 2 == 0;
                let start = Instant::now();
                for i in 0..n {
                    let bytes = if old {
                        scratch.clear();
                        scratch.extend_from_slice(black_box(&mapped));
                        let owned = black_box(&scratch).to_vec();
                        package_desktop_au_slice(format, i as u32, black_box(&owned))
                    } else {
                        pack(format, i as u32, &[], black_box(&mapped))
                    };
                    black_box(bytes);
                }
                eprintln!(
                    "size={size} old={old} ns/frame={}",
                    start.elapsed().as_nanos() / n as u128
                );
            }
        }
    }

    #[test]
    fn recovery_peak_and_feedback_survive_repeated_gates() {
        let mut w = Window::default();
        w.feedback_request();
        for _ in 0..10 {
            w.need_idr();
        }
        assert_eq!((w.feedback, w.repeated_feedback), (1, 0));
        w.report(Duration::from_secs(5), 4);
        w.recovery_since = Some(Instant::now() - Duration::from_secs(6));
        assert!(!w.discard(false, true, true));
        assert_eq!((w.feedback, w.repeated_feedback), (1, 1));
        w.encoded = 2;
        w.record(VulkanAdmission::Queued, true);
        let first = w.recovery_time;
        assert!(first >= Duration::from_secs(6));
        w.feedback_request();
        w.record(VulkanAdmission::Queued, true);
        assert_eq!(w.recovered, 2);
        assert_eq!(w.recovery_max, first.max(w.recovery_time - first));
        w.report(Duration::from_secs(5), 4);
        assert_eq!(
            (w.recovery_max, w.feedback, w.repeated_feedback),
            (Duration::ZERO, 0, 0)
        );
    }

    #[test]
    fn recovery_only_counts_admitted_idr_and_survives_window_boundary() {
        let mut w = Window::default();
        w.encoded = 4;
        w.record(VulkanAdmission::Queued, true); // startup
        assert!(w.discard(false, true, false));
        assert!(w.discard(true, true, false));
        let start = w.recovery_since.unwrap();
        w.record(VulkanAdmission::StaleLink, true);
        assert_eq!(
            (w.admitted(), w.stale, w.late_p_drops, w.late_requests),
            (1, 1, 1, 2)
        );
        assert_eq!((w.recovered, w.stale_link, w.rejected), (0, 1, 1));
        w.report(Duration::from_secs(5), 5);
        assert_eq!(w.recovery_since, Some(start));
        w.encoded = 3;
        w.record(VulkanAdmission::Rejected, true);
        assert!(!w.discard(false, true, true));
        w.record(VulkanAdmission::Queued, true);
        w.record(VulkanAdmission::Queued, true); // periodic
        assert_eq!(
            (w.recovered, w.stale_link, w.rejected, w.admitted()),
            (1, 0, 1, 2)
        );
        assert!(w.recovery_since.is_none());
    }

    #[test]
    fn rejected_frame_reuses_wire_index_on_recovery_and_wraps_only_once() {
        use crate::proto::ps_rpc::package_config::PackageType;
        use crate::transport::tcp::DesktopEncoderObservation;
        for kind in [PackageType::KDynamic, PackageType::KDynamicExtension] {
            let format = VideoPacketFormat {
                kind,
                legacy_dynamic: true,
            };
            let (tx, mut rx) = mpsc::channel(1);
            let sender = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false)
                .observing_desktop_encoder(DesktopEncoderObservation::new(format));
            let mut wire = Wire {
                next: u32::MAX - 1,
                force: true,
            };
            let packet = |index, data: &[u8], key| Packet {
                bytes: pack(format, index, &[], data),
                key,
                au_len: data.len(),
            };
            assert!(
                wire.send(&sender, 3, packet(wire.next, b"first", true), 90, 0, None)
                    .unwrap()
                    == VulkanAdmission::Queued
            );
            // A different producer may consume the final slot after preflight.
            assert!(
                wire.send(&sender, 3, packet(wire.next, b"lost", false), 90, 0, None)
                    .unwrap()
                    == VulkanAdmission::Rejected
            );
            assert!(wire.force);
            assert_eq!(wire.next, u32::MAX);
            assert_eq!(wire.next, sender.desktop_start_index());
            assert_eq!(
                &rx.try_recv().unwrap().payload[..4],
                &(u32::MAX - 1).to_be_bytes()
            );
            assert!(
                wire.send(
                    &sender,
                    3,
                    packet(wire.next, b"recovery", true),
                    90,
                    0,
                    None
                )
                .unwrap()
                    == VulkanAdmission::Queued
            );
            assert_eq!(
                &rx.try_recv().unwrap().payload[..4],
                &u32::MAX.to_be_bytes()
            );
            assert_eq!(wire.next, 0);
            assert_eq!(wire.next, sender.desktop_start_index());
            assert!(!wire.force);
            drop(rx);
            assert!(sender.vulkan_ready(3).is_err());
        }
    }

    #[test]
    fn strict_selection() {
        let uuid = "GPU-11112222-3333-4444-aaaa-bbbbccccdddd";
        let mut cfg = config();
        let check = |cfg: &VideoEncoderConfig| selected(uuid, cfg, CaptureSource::Auto);
        assert!(check(&cfg).is_ok());
        assert!(selected("0", &cfg, CaptureSource::Auto).is_err());
        assert!(selected(uuid, &cfg, CaptureSource::PipeWire).is_err());
        cfg.device = Some("/dev/dri/renderD128".into());
        assert!(check(&cfg).is_err());
        cfg.device = None;
        cfg.bit_depth_10 = true;
        assert!(check(&cfg).is_err());
        cfg.bit_depth_10 = false;
        cfg.codec = VideoCodecType::KH265;
        assert!(check(&cfg).is_err());
    }

    #[test]
    fn negotiated_gop_must_match_the_encoder_rate() {
        let uuid = "GPU-11112222-3333-4444-aaaa-bbbbccccdddd";
        let mut cfg = config();
        for fps in [60, 90, 120, 165, 240, 0, 241] {
            cfg.fps = fps;
            cfg.gop = fps;
            assert_eq!(
                selected(uuid, &cfg, CaptureSource::Auto).is_ok(),
                (1..=240).contains(&fps)
            );
            cfg.gop += 1;
            assert!(selected(uuid, &cfg, CaptureSource::Auto).is_err());
        }
    }

    #[test]
    fn never_select_first_gpu_for_an_unknown_uuid() {
        assert!(VulkanNv12Context::exclusive_video([0; 16]).is_err());
    }

    #[test]
    #[ignore = "requires NVIDIA Vulkan Video H.264 and PICO_VULKAN_VIDEO=GPU-UUID"]
    fn real_encode() -> Result<()> {
        let mut cfg = config();
        if let Ok(rate) = std::env::var("PICO_VK_TEST_FPS") {
            cfg.fps = rate.parse()?;
            ensure!(matches!(cfg.fps, 60 | 90 | 120 | 165), "smoke fps: 60, 90, 120 or 165");
            cfg.gop = cfg.fps;
        }
        let id = selected(
            &std::env::var("PICO_VULKAN_VIDEO")?,
            &cfg,
            CaptureSource::Auto,
        )?;
        let ctx = VulkanNv12Context::exclusive_video(id)?;
        let mut encoder = Encoder::new(ctx.clone(), &cfg, 0)?;
        // An invalid live-screen selector must not turn the run into a
        // synthetic one while the decoder oracle still reports live success.
        let mut screen = std::env::var_os("PICO_VK_TEST_SCREEN")
            .map(|output| {
                let name = output.to_str().context("non-UTF8 PICO_VK_TEST_SCREEN")?;
                ensure!(!name.trim().is_empty(), "empty PICO_VK_TEST_SCREEN");
                screencopy(&ctx, name, cfg.fps)
            })
            .transpose()?;
        let (fmt, swap) = drm_fourcc_to_vk(super::super::gbm::DRM_FORMAT_XRGB8888).unwrap();
        let mut pixels = vec![0; (cfg.width * cfg.height * 4) as usize];
        let mut result = Vec::new();
        for i in 0..cfg.fps + 4 {
            if let Some(grab) = &mut screen {
                let start = Instant::now();
                while !grab(&mut encoder.stream)? {
                    ensure!(
                        start.elapsed() < Duration::from_secs(3),
                        "no screencopy frame; play a video on the test screen"
                    );
                }
            } else {
                // XRGB8888 is B,G,R,X in memory on little-endian Linux.
                let gray = ((i * 3) % 256) as u8;
                let bars = [
                    [0, 0, 255, 255],
                    [0, 255, 0, 255],
                    [255, 0, 0, 255],
                    [gray, gray, gray, 255],
                ];
                for (j, pixel) in pixels.chunks_exact_mut(4).enumerate() {
                    pixel.copy_from_slice(&bars[(j % 640) / 160]);
                }
                encoder.stream.convert_shm(
                    &pixels,
                    cfg.width,
                    cfg.height,
                    cfg.width * 4,
                    fmt,
                    0,
                    false,
                    swap,
                )?;
            }
            let format = VideoPacketFormat {
                kind: crate::proto::ps_rpc::package_config::PackageType::KRaw,
                legacy_dynamic: false,
            };
            let packet = encoder.frame(i == cfg.fps + 2, format, i)?;
            assert_eq!(packet.key, [0, cfg.fps, cfg.fps + 2].contains(&i));
            result.extend_from_slice(&packet.bytes);
        }
        if let Some(path) = std::env::var_os("PICO_VK_TEST_OUTPUT") {
            use std::io::Write;
            std::fs::File::create_new(path)?.write_all(&result)?;
        }
        Ok(())
    }
}
