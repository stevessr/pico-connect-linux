//! Wayland GBM -> VA VPP -> QSV. All live GPU handles belong to one worker.
use super::{
    capture::package_desktop_au_slice,
    native_screencopy::{Capture, QsvFrame},
};
use crate::{
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{VideoEncoderConfig, is_keyframe_au},
    },
    proto::ps_rpc::video_codec_config::VideoCodecType,
    transport::tcp::PeerSender,
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    os::fd::AsRawFd,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info};

unsafe extern "C" {
    fn pico_qsv_open(
        node: *const c_char,
        w: u32,
        h: u32,
        pad: u32,
        rotation: u32,
        hevc: i32,
        fps: i32,
        kbps: i32,
        bt601: i32,
        full: i32,
        p010: i32,
        low_power: i32,
        error: *mut c_char,
    ) -> *mut c_void;
    fn pico_qsv_bind(
        s: *mut c_void,
        fd: i32,
        w: u32,
        h: u32,
        stride: u32,
        drm: u32,
        error: *mut c_char,
    ) -> i32;
    fn pico_qsv_frame(
        s: *mut c_void,
        fresh: i32,
        idr: i32,
        data: *mut *const u8,
        error: *mut c_char,
    ) -> i32;
    fn pico_qsv_close(s: *mut c_void);
}

struct Encoder {
    raw: *mut c_void,
    input: Option<u64>,
    #[cfg(test)]
    bindings: usize,
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { pico_qsv_close(self.raw) }
    }
}

impl Encoder {
    fn open(cfg: &VideoEncoderConfig, pad: u32, rotation: u32, low_power: bool) -> Result<Self> {
        ensure!(
            rotation < 4
                && cfg.width <= 8192
                && cfg.height <= 8192
                && pad <= 64
                && (15..=144).contains(&cfg.fps)
                && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
                && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265),
            "unsupported QSV mode"
        );
        let node = CString::new(cfg.device.as_deref().context("missing QSV node")?)?;
        let mut error = [0; 256];
        let ptr = unsafe {
            pico_qsv_open(
                node.as_ptr(),
                cfg.width,
                cfg.height,
                pad,
                rotation,
                i32::from(cfg.codec == VideoCodecType::KH265),
                cfg.fps as i32,
                cfg.bitrate_kbps.clamp(500, 100_000) as i32,
                i32::from(cfg.qsv_color.bt601),
                i32::from(cfg.qsv_color.full_range),
                i32::from(cfg.bit_depth_10),
                i32::from(low_power),
                error.as_mut_ptr(),
            )
        };
        ensure!(
            !ptr.is_null(),
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(Self {
            raw: ptr,
            input: None,
            #[cfg(test)]
            bindings: 0,
        })
    }

    // The packet belongs to this encoder until the next mutable call.
    fn encode(&mut self, frame: Option<&QsvFrame<'_>>, idr: bool) -> Result<Option<&[u8]>> {
        let mut error = [0; 256];
        // Rebind only when capture has replaced its backing allocation.
        if let Some(f) = frame
            && self.input != Some(f.allocation)
        {
            let rc = unsafe {
                pico_qsv_bind(
                    self.raw,
                    f.fd.as_raw_fd(),
                    f.width,
                    f.height,
                    f.stride,
                    f.fourcc,
                    error.as_mut_ptr(),
                )
            };
            ensure!(
                rc == 0,
                "{}",
                unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
            );
            self.input = Some(f.allocation);
            #[cfg(test)]
            {
                self.bindings += 1;
            }
        }
        let mut data = std::ptr::null();
        let n = unsafe {
            pico_qsv_frame(
                self.raw,
                i32::from(frame.is_some()),
                i32::from(idr),
                &mut data,
                error.as_mut_ptr(),
            )
        };
        ensure!(
            n >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        if n == 0 {
            return Ok(None);
        }
        ensure!(
            !data.is_null() && n <= 16 * 1024 * 1024,
            "invalid QSV packet"
        );
        Ok(Some(unsafe {
            std::slice::from_raw_parts(data, n as usize)
        }))
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    let transform = super::backend::primary()
        .output_transform(output)
        .context("unknown transform")?;
    let rotation = super::capture::native_transform(&transform).context("unsupported rotation")?;
    with_native_retry(
        output,
        low_power_enabled(cfg, rotation),
        &stop,
        |low_power| {
            stream(
                output, cfg, pad, rotation, low_power, &sender, &channel, package, &stop, keyframe,
                index,
            )
        },
    )
}

fn with_native_retry(
    output: &str,
    low_power: bool,
    stop: &watch::Receiver<bool>,
    mut attempt: impl FnMut(bool) -> Result<()>,
) -> Result<()> {
    // Some drivers accept low_power at open but reject a later GOP. Recreate
    // the capture too: an idle display needs a fresh RGB frame for the IDR.
    // Preserve the transport index and retry only once, never on shutdown.
    if low_power {
        match attempt(true) {
            Ok(()) => return Ok(()),
            Err(_) if *stop.borrow() || stop.has_changed().is_err() => return Ok(()),
            Err(err) => {
                tracing::warn!(%output, %err, "retrying native QSV without low_power request")
            }
        }
    }
    attempt(false)
}

fn low_power_enabled(cfg: &VideoEncoderConfig, rotation: u32) -> bool {
    prefer_low_power(cfg, rotation)
        && std::env::var_os("PICO_QSV_LOW_POWER").is_none_or(|v| v != "0")
}

// Rotated portrait HEVC can return Invalid FrameType mid-stream in VDEnc.
// Only prefer it where it has shown a throughput benefit over regular QSV.
fn prefer_low_power(cfg: &VideoEncoderConfig, rotation: u32) -> bool {
    cfg.codec == VideoCodecType::KH265 && cfg.fps > 60 && rotation == 0 && cfg.width >= cfg.height
}

// Register only during a sustained damage wait. A permanent epoll subscription
// would wake the Tokio reactor for every frame on an otherwise synchronous path.
// The bool indicates an IDR request consumed here rather than by try_recv().
async fn wait_idle(
    fd: std::os::fd::BorrowedFd<'_>,
    stop: &mut watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    remaining: Duration,
    transport_changed: impl Fn() -> bool,
) -> std::io::Result<bool> {
    // SAFETY: BorrowedFd keeps the same Wayland socket open for this
    // registration, which cannot escape the future or outlive the borrow.
    let socket = unsafe {
        tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)?
    };
    let deadline = tokio::time::Instant::now() + remaining;
    loop {
        let next = deadline.min(tokio::time::Instant::now() + Duration::from_millis(100));
        tokio::select! {
            biased;
            _ = stop.changed() => return Ok(false),
            Some(()) = keyframe.recv() => return Ok(true),
            ready = socket.readable() => {
                // Leave the events for the Wayland queue; never read the fd here.
                drop(ready?);
                return Ok(false);
            }
            // Keep the registration until damage, heartbeat or a control change.
            _ = tokio::time::sleep_until(next) => {
                if next == deadline || transport_changed() { return Ok(false); }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    rotation: u32,
    low_power: bool,
    sender: &PeerSender,
    channel: &AtomicU8,
    package: VideoPacketFormat,
    stop: &watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    let node = cfg.device.as_deref().context("missing QSV device")?;
    let mut cap = Capture::open_qsv(output, cfg.fps, node, false)?;
    let mut encoder = Encoder::open(cfg, pad, rotation, low_power)?;
    let mut last_channel = 0;
    let mut need_idr = true;
    let mut report = Instant::now();
    let mut sent = 0;
    let mut deferred = 0;
    let mut encode_max_us = 0;
    let mut fresh = 0;
    let mut gap_max_us = 0;
    let mut last_fresh = None::<Instant>;
    let mut started = false;
    let mut buffered = 0;
    let mut last_encode = Instant::now();
    let mut waiting = false;
    let mut idle_stop = stop.clone();
    let mut idle_runtime = tokio::runtime::Handle::try_current().ok();
    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = channel.load(Ordering::Acquire);
        if ch != last_channel {
            need_idr = true;
            last_channel = ch;
        }
        if ch == 0 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        if keyframe.try_recv().is_ok() {
            need_idr = true;
        }
        if let Some(f) = sender.video_network_feedback(&[ch]) {
            need_idr |= f.needs_idr;
            if f.pending_frames > 0 {
                if !waiting {
                    deferred += 1;
                }
                waiting = true;
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
        }
        waiting = false;
        // An idle IDR can use the last completed GPU surface immediately;
        // still consume a fresh frame if Wayland has already delivered one.
        let urgent = started && (need_idr || last_encode.elapsed() >= Duration::from_secs(1));
        let frame = cap.next_qsv(if urgent { 0 } else { 10 })?;
        if frame.is_none() {
            if !started && buffered == 0 {
                continue;
            }
            let remaining = Duration::from_secs(1).saturating_sub(last_encode.elapsed());
            if !need_idr && !remaining.is_zero() {
                if let Some(rt) = &idle_runtime
                    && let Some(fd) = cap.idle_fd()
                {
                    match rt.block_on(wait_idle(fd, &mut idle_stop, keyframe, remaining, || {
                        channel.load(Ordering::Acquire) != ch
                            || sender
                                .video_network_feedback(&[ch])
                                .is_some_and(|f| f.needs_idr)
                    })) {
                        Ok(force) => need_idr |= force,
                        Err(err) => {
                            debug!(%err, "QSV idle notification unavailable; keeping bounded polls");
                            idle_runtime = None;
                        }
                    }
                }
                continue;
            }
        }
        last_encode = Instant::now();
        if frame.is_some() {
            fresh += 1;
            if let Some(prev) = last_fresh.replace(last_encode) {
                gap_max_us = gap_max_us.max(last_encode.duration_since(prev).as_micros() as u64);
            }
        }
        let Some(au) = encoder.encode(frame.as_ref(), need_idr)? else {
            buffered += 1;
            ensure!(buffered <= 8, "QSV returned no packets");
            continue;
        };
        encode_max_us = encode_max_us.max(last_encode.elapsed().as_micros() as u64);
        buffered = 0;
        let key = is_keyframe_au(cfg.codec, au);
        ensure!(!need_idr || key, "QSV did not honor forced IDR");
        if !started {
            info!(%output,%node,rotation,low_power,width=cfg.width,height=cfg.height,pad,fps=cfg.fps,codec=?cfg.codec,
                format=if cfg.bit_depth_10 {"P010"} else {"NV12"},
                matrix=if cfg.qsv_color.bt601 {"BT.601"} else {"BT.709"},
                full_range=cfg.qsv_color.full_range,
                "QSV DMA-BUF -> VA VPP -> direct QSV surface active");
            started = true;
        }
        // Stop may race a slow hardware encode during stream replacement.
        if *stop.borrow() || stop.has_changed().is_err() {
            break;
        }
        if channel.load(Ordering::Acquire) != ch {
            need_idr = true;
            continue;
        }
        let pkt = package_desktop_au_slice(package, *index, au);
        *index = index.wrapping_add(1);
        need_idr = !sender.try_send_native_desktop_frame(ch, pkt, key, cfg.fps);
        if !need_idr {
            sent += 1;
        }
        if report.elapsed() >= Duration::from_secs(5) {
            debug!(%output,accepted_fps=sent as f64/report.elapsed().as_secs_f64(),fresh,gap_max_us,encode_max_us,deferred,"QSV desktop cadence");
            report = Instant::now();
            sent = 0;
            deferred = 0;
            fresh = 0;
            gap_max_us = 0;
            encode_max_us = 0;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn idle_wait_wakes_for_input_idr_stop_and_timer() {
        use std::{
            io::{Read, Write},
            os::{fd::AsFd, unix::net::UnixStream},
        };
        let (mut socket, mut peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let (quit, mut stop) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(1);
        let wait = Duration::from_secs(1);
        let (wake, ()) = tokio::join!(
            wait_idle(socket.as_fd(), &mut stop, &mut rx, wait, || false),
            async {
                tokio::task::yield_now().await;
                peer.write_all(b"x").unwrap();
            }
        );
        assert!(!wake.unwrap());
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"x");
        tx.send(()).await.unwrap();
        assert!(
            wait_idle(socket.as_fd(), &mut stop, &mut rx, wait, || false)
                .await
                .unwrap()
        );
        assert!(rx.try_recv().is_err());
        drop(tx);
        assert!(
            !wait_idle(
                socket.as_fd(),
                &mut stop,
                &mut rx,
                Duration::from_millis(1),
                || false
            )
            .await
            .unwrap()
        );
        quit.send(true).unwrap();
        assert!(
            !wait_idle(socket.as_fd(), &mut stop, &mut rx, wait, || false)
                .await
                .unwrap()
        );
        assert!(!stop.has_changed().unwrap());
    }

    #[test]
    fn failed_low_power_retries_once_unless_stopped() {
        let (tx, stop) = watch::channel(false);
        let mut modes = Vec::new();
        let result = with_native_retry("test", true, &stop, |lp| {
            modes.push(lp);
            anyhow::bail!("encoder failure")
        });
        assert!(result.is_err());
        assert_eq!(modes, [true, false]);
        modes.clear();
        with_native_retry("test", true, &stop, |lp| {
            modes.push(lp);
            tx.send(true).unwrap();
            anyhow::bail!("stopped")
        })
        .unwrap();
        assert_eq!(modes, [true]);
    }

    #[test]
    fn low_power_is_limited_to_fast_landscape_hevc() {
        let mut cfg = VideoEncoderConfig {
            width: 1728,
            height: 1080,
            fps: 120,
            codec: VideoCodecType::KH265,
            ..Default::default()
        };
        assert!(prefer_low_power(&cfg, 0));
        assert!(!prefer_low_power(&cfg, 1));
        cfg.width = 900;
        assert!(!prefer_low_power(&cfg, 0));
        cfg.width = 1728;
        cfg.fps = 60;
        assert!(!prefer_low_power(&cfg, 0));
        cfg.fps = 120;
        cfg.codec = VideoCodecType::KH264;
        assert!(!prefer_low_power(&cfg, 0));
    }

    #[test]
    fn rejects_unsupported_modes_before_device_open() {
        let mut cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            fps: 60,
            codec: VideoCodecType::KH264,
            device: Some("/not-a-device".into()),
            ..Default::default()
        };
        for (rotation, depth, codec) in [
            (4, false, VideoCodecType::KH264),
            (0, true, VideoCodecType::KH264),
            (0, false, VideoCodecType::KAv1),
        ] {
            cfg.bit_depth_10 = depth;
            cfg.codec = codec;
            assert_eq!(
                Encoder::open(&cfg, 0, rotation, false)
                    .err()
                    .unwrap()
                    .to_string(),
                "unsupported QSV mode"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires Intel QSV and an active named Wayland output"]
    async fn live_qsv_worker() -> Result<()> {
        use crate::proto::ps_rpc::package_config::PackageType;
        let output = std::env::var("PICO_PROBE_OUTPUT")?;
        let (backend, device) =
            crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
        let cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            device,
            backend,
            fps: 60,
            bitrate_kbps: 4000,
            codec: VideoCodecType::KH264,
            ..Default::default()
        };
        let (ctrl, _) = mpsc::channel(1);
        let (tx, mut rx) = mpsc::channel(8);
        let sender = PeerSender::new(ctrl, tx, "local probe".into(), false);
        let (quit, stop) = watch::channel(false);
        let (force, mut keyframes) = mpsc::channel(1);
        let worker = tokio::task::spawn_blocking(move || {
            let mut index = 1;
            run(
                &output,
                &cfg,
                0,
                sender,
                Arc::new(AtomicU8::new(3)),
                VideoPacketFormat {
                    kind: PackageType::KRaw,
                    legacy_dynamic: false,
                },
                stop,
                &mut keyframes,
                &mut index,
            )
        });
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            let mut count = 0;
            while let Some(packet) = rx.recv().await {
                ensure!(packet.channel == 3, "wrong QSV channel");
                let key = is_keyframe_au(VideoCodecType::KH264, &packet.payload);
                if count == 0 {
                    ensure!(key, "missing initial IDR");
                }
                if count == 1 {
                    // Let a static screen enter the event-driven wait before
                    // requesting recovery. Drain already delivered packets.
                    let until = tokio::time::Instant::now() + Duration::from_millis(450);
                    while let Ok(Some(_)) = tokio::time::timeout_at(until, rx.recv()).await {}
                    force.send(()).await?;
                }
                if count >= 2 && key {
                    return Ok(());
                }
                count += 1;
            }
            anyhow::bail!("QSV stopped before recovery")
        })
        .await;
        let _ = quit.send(true);
        worker.await??;
        received?
    }

    #[test]
    #[ignore = "needs a named Wayland output and matching Intel render node"]
    fn live_qsv_dmabuf() -> Result<()> {
        let output = std::env::var("PICO_PROBE_OUTPUT")?;
        let fps = std::env::var("PICO_PROBE_FPS").map_or(Ok(60), |value| value.parse::<u32>())?;
        ensure!((15..=144).contains(&fps), "probe fps outside QSV range");
        let (_, device) =
            crate::media::gpu::resolve_gpu(crate::media::encoder::EncoderBackend::Qsv, None)?;
        let rotation = super::super::capture::native_transform(
            &super::super::backend::primary()
                .output_transform(&output)
                .context("transform")?,
        )
        .context("rotation")?;
        for (codec, bit_depth_10) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
        ] {
            let (width, height) = if rotation % 2 == 1 {
                (900, 1440)
            } else {
                (1728, 1080)
            };
            let cfg = VideoEncoderConfig {
                width,
                height,
                device: device.clone(),
                fps,
                bitrate_kbps: 4000,
                codec,
                bit_depth_10,
                ..Default::default()
            };
            let pad = 0;
            let mut cap = Capture::open_qsv(&output, fps, device.as_deref().unwrap(), true)?;
            let low_power = low_power_enabled(&cfg, rotation);
            let mut encoder = Encoder::open(&cfg, pad, rotation, low_power)?;
            let start = Instant::now();
            let mut arrivals = Vec::new();
            let mut encode_times = Vec::new();
            let mut keys = 0;
            let mut requested = false;
            while start.elapsed() < Duration::from_secs(8) {
                let Some(frame) = cap.next_qsv(10)? else {
                    continue;
                };
                let force = !requested && arrivals.len() >= 75;
                requested |= force;
                let encode_start = Instant::now();
                if let Some(au) = encoder.encode(if force { None } else { Some(&frame) }, force)? {
                    encode_times.push(encode_start.elapsed().as_micros());
                    let key = is_keyframe_au(codec, au);
                    if arrivals.is_empty() || force {
                        assert!(key);
                    }
                    keys += usize::from(key);
                    arrivals.push(Instant::now());
                }
            }
            ensure!(
                encoder.bindings == 1,
                "unexpected QSV rebinds: {}",
                encoder.bindings
            );
            ensure!(arrivals.len() > 80 && keys >= 2, "no sustained QSV stream");
            let mut gaps: Vec<_> = arrivals
                .windows(2)
                .map(|w| (w[1] - w[0]).as_micros())
                .collect();
            gaps.sort_unstable();
            encode_times.sort_unstable();
            eprintln!(
                "{output} {codec:?} ten_bit={bit_depth_10} {width}x{height}+{pad} DMA-BUF low_power={low_power} target={fps} fps={:.2} p95_us={} encode_p95_us={} over_budget={}/{} over25ms={}/{} keys={keys}",
                arrivals.len() as f64 / start.elapsed().as_secs_f64(),
                gaps[gaps.len() * 95 / 100],
                encode_times[encode_times.len() * 95 / 100],
                encode_times
                    .iter()
                    .filter(|&&n| n * u128::from(fps) > 1_000_000)
                    .count(),
                encode_times.len(),
                gaps.iter().filter(|&&n| n > 25000).count(),
                gaps.len()
            );
            // Recreate the capture with the same geometry and encoder. A reused
            // fd must not leave VPP sampling the retired desktop allocation.
            drop(cap);
            let mut replacement =
                Capture::open_qsv(&output, fps, device.as_deref().unwrap(), true)?;
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                ensure!(Instant::now() < deadline, "replacement capture timed out");
                if let Some(frame) = replacement.next_qsv(10)? {
                    let au = encoder
                        .encode(Some(&frame), true)?
                        .context("missing rebind IDR")?;
                    ensure!(is_keyframe_au(codec, au), "rebind did not produce an IDR");
                    assert_eq!(encoder.bindings, 2);
                    break;
                }
            }
        }
        Ok(())
    }
}
