use super::super::{
    EncodedStereoGate, EyePacket, FramePoseMeta, StereoWire, VrTrackingHub, now_ms,
    package_shm_eye_parts,
};
use super::{
    Backend, FfmpegPacket, Job, NATIVE_SLOTS, NativePacket, Raw, RawEyeFrame, ShmEyeBuffer,
    is_vr_encoded_keyframe,
};
use crate::{
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{EncoderBackend, VideoEncoderConfig, spawn_ffmpeg_worker},
    },
    proto::ps_rpc::video_codec_config::VideoCodecType,
    transport::tcp::PeerSender,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

const STALL: Duration = Duration::from_millis(1500);

pub(super) enum OutputRx {
    Native(mpsc::Receiver<NativePacket>),
    Ffmpeg(mpsc::Receiver<FfmpegPacket>),
}

impl OutputRx {
    pub(super) async fn recv(&mut self) -> Option<NativePacket> {
        match self {
            Self::Native(rx) => rx.recv().await,
            Self::Ffmpeg(rx) => rx
                .recv()
                .await
                .map(|(au, meta)| (EyePacket::unprefixed(au), meta)),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        match self {
            Self::Native(rx) => rx.is_closed(),
            Self::Ffmpeg(rx) => rx.is_closed(),
        }
    }
}

pub(super) struct Worker {
    pub(super) input: mpsc::Sender<Job>,
    pub(super) output: OutputRx,
    pub(super) done: Option<tokio::sync::oneshot::Receiver<()>>,
    /// True when the worker packaged native AU slices directly into `EyePacket`s
    /// and stored `is_keyframe` in the packet metadata flag.
    pub(super) prepackaged: bool,
}

#[derive(Debug, PartialEq)]
enum Exit {
    Stop,
    Reload,
    Fault,
    Stall,
}

#[derive(Default)]
pub(super) struct Progress {
    pending: usize,
    since: Option<Instant>,
    last_capture: Option<Instant>,
}

impl Progress {
    pub(super) fn submitted(&mut self, now: Instant) {
        self.pending += 1;
        self.since.get_or_insert(now);
    }

    pub(super) fn completed(&mut self, now: Instant) {
        self.pending = self.pending.saturating_sub(1);
        self.since = (self.pending != 0).then_some(now);
    }

    // Called only for live capture pairs, even if worker inputs are full.
    // Never charge time asleep, or time before any paired submission.
    pub(super) fn stalled(&mut self, now: Instant) -> bool {
        if self
            .last_capture
            .replace(now)
            .is_some_and(|t| now.duration_since(t) > Duration::from_millis(250))
        {
            self.since = (self.pending != 0).then_some(now);
        }
        self.since
            .is_some_and(|since| now.duration_since(since) >= STALL)
    }
}

pub(super) fn start(
    backend: Backend,
    cfg: &VideoEncoderConfig,
    stop: watch::Receiver<bool>,
    rate: watch::Receiver<u32>,
    eye: usize,
    dmabuf_failed: Arc<AtomicBool>,
    #[cfg_attr(not(any(native_qsv, native_vpl, native_svt_hevc)), allow(unused_variables))]
    prepack: Option<(VideoPacketFormat, Arc<VrTrackingHub>)>,
) -> Worker {
    let (input, raw) = mpsc::channel(1);
    let mut cfg = cfg.clone();
    #[allow(unused_mut)]
    let mut output_rx: Option<OutputRx> = None;
    #[allow(unused_mut)]
    let mut done = None;
    #[allow(unused_mut)]
    let mut prepackaged = false;
    if backend == Backend::Native {
        #[cfg(native_qsv)]
        if let Ok(slot) = NATIVE_SLOTS.try_acquire() {
            let (encoded, output) = mpsc::channel::<NativePacket>(8);
            output_rx = Some(OutputRx::Native(output));
            prepackaged = prepack.is_some();
            let (finished, wait) = tokio::sync::oneshot::channel();
            done = Some(wait);
            if let Err(err) = std::thread::Builder::new()
                .name(format!("vr-qsv-{eye}"))
                .spawn(move || {
                    crate::thread_sched::configure_realtime_media_thread("vr-qsv");
                    if let Err(err) = super::native::encode_native(
                        cfg,
                        raw,
                        encoded,
                        stop,
                        eye,
                        dmabuf_failed,
                        prepack,
                    ) {
                        tracing::warn!(eye, %err, "Native VR QSV eye failed");
                    }
                    drop(slot);
                    let _ = finished.send(());
                })
            {
                tracing::warn!(eye, %err, "Could not start VR QSV thread");
            }
        }
    } else if backend == Backend::NativeVpl {
        #[cfg(native_vpl)]
        if let Ok(slot) = NATIVE_SLOTS.try_acquire() {
            let (encoded, output) = mpsc::channel::<NativePacket>(8);
            output_rx = Some(OutputRx::Native(output));
            prepackaged = prepack.is_some();
            let (finished, wait) = tokio::sync::oneshot::channel();
            done = Some(wait);
            if let Err(err) = std::thread::Builder::new()
                .name(format!("vr-vpl-{eye}"))
                .spawn(move || {
                    crate::thread_sched::configure_realtime_media_thread("vr-vpl");
                    if let Err(err) = super::native::encode_native_vpl(
                        cfg,
                        raw,
                        encoded,
                        stop,
                        rate,
                        eye,
                        dmabuf_failed,
                        prepack,
                    ) {
                        tracing::warn!(eye, %err, "Native VR oneVPL eye failed");
                    }
                    drop(slot);
                    let _ = finished.send(());
                })
            {
                tracing::warn!(eye, %err, "Could not start VR oneVPL thread");
            }
        }
    } else if backend == Backend::NativeSvtHevc {
        #[cfg(native_svt_hevc)]
        if let Ok(slot) = NATIVE_SLOTS.try_acquire() {
            let (encoded, output) = mpsc::channel::<NativePacket>(8);
            output_rx = Some(OutputRx::Native(output));
            prepackaged = prepack.is_some();
            let (finished, wait) = tokio::sync::oneshot::channel();
            done = Some(wait);
            if let Err(err) = std::thread::Builder::new()
                .name(format!("vr-svt-hevc-{eye}"))
                .spawn(move || {
                    crate::thread_sched::configure_realtime_media_thread("vr-svt-hevc");
                    if let Err(err) =
                        super::native::encode_native_svt_hevc(cfg, raw, encoded, stop, eye, prepack)
                    {
                        tracing::warn!(eye, %err, "Native VR SVT-HEVC eye failed");
                    }
                    drop(slot);
                    let _ = finished.send(());
                })
            {
                tracing::warn!(eye, %err, "Could not start VR SVT-HEVC thread");
            }
        }
    } else {
        if backend == Backend::Software {
            cfg.backend = EncoderBackend::Software;
            cfg.device = None;
        }
        let (encoded, output) = mpsc::channel::<FfmpegPacket>(8);
        output_rx = Some(OutputRx::Ffmpeg(output));
        let (ff_tx, ff_rx) = mpsc::channel::<(ShmEyeBuffer, (FramePoseMeta, bool))>(1);
        tokio::spawn(async move {
            let mut raw = raw;
            while let Some((frame, meta)) = raw.recv().await {
                let RawEyeFrame::Shm(rgb) = frame else {
                    // Drop stale DMA-BUF frames while falling back to SHM FFmpeg/SW.
                    continue;
                };
                if ff_tx.send((rgb, meta)).await.is_err() {
                    break;
                }
            }
        });
        // Keyframe requests and bitrate changes are handled by the pair owner.
        let (_, rate) = watch::channel(cfg.bitrate_kbps);
        let (_, keyframes) = mpsc::channel(1);
        spawn_ffmpeg_worker(cfg, "rgb0", ff_rx, encoded, keyframes, stop, rate, false);
    }
    Worker {
        input,
        output: output_rx.unwrap_or_else(|| OutputRx::Native(mpsc::channel(1).1)),
        done,
        prepackaged,
    }
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) fn spawn(
    cfg: VideoEncoderConfig,
    raw: [mpsc::Receiver<Raw>; 2],
    requests: [mpsc::Receiver<()>; 2],
    stop: watch::Receiver<bool>,
    rate: watch::Receiver<u32>,
    channels: [Arc<AtomicU8>; 2],
    sender: PeerSender,
    format: VideoPacketFormat,
    hub: Arc<VrTrackingHub>,
    native: bool,
    dmabuf_failed: Arc<AtomicBool>,
    dmabuf_stop: watch::Sender<bool>,
    wire: Arc<std::sync::Mutex<StereoWire>>,
    session_stop: watch::Receiver<bool>,
) {
    let fps = cfg.fps;
    let retire = sender.clone();
    let retire_wire = wire.clone();
    let retire_stop = session_stop.clone();
    let current_channels = channels.clone();
    let initial = if native && cfg.backend == EncoderBackend::Vpl {
        Backend::NativeVpl
    } else if native && cfg.backend == EncoderBackend::Svt && cfg.codec == VideoCodecType::KH265 {
        Backend::NativeSvtHevc
    } else if native {
        Backend::Native
    } else if cfg.backend == EncoderBackend::Software {
        Backend::Software
    } else {
        Backend::Ffmpeg
    };
    let prepack_hub = Arc::clone(&hub);
    tokio::spawn(run(
        initial,
        cfg,
        raw,
        requests,
        stop,
        rate,
        channels,
        dmabuf_failed,
        dmabuf_stop,
        move |backend, cfg, stop, rate, eye, dmabuf_failed| {
            start(
                backend,
                cfg,
                stop,
                rate,
                eye,
                dmabuf_failed,
                Some((format, Arc::clone(&prepack_hub))),
            )
        },
        move |bound| {
            let guard = retire_wire.lock().unwrap();
            if !guard.direct && !*retire_stop.borrow() && retire_stop.has_changed().is_ok() {
                retire.retire_stereo(bound);
            }
        },
        move |channels, pair, joint, already_packaged| {
            let [left, right] = if already_packaged {
                pair.map(|(pkt, _)| pkt)
            } else {
                let now = now_ms();
                pair.map(|(pkt, meta)| package_shm_eye_parts(format, &hub, meta, pkt.payload, now))
            };
            let mut output = wire.lock().unwrap();
            if *session_stop.borrow()
                || session_stop.has_changed().is_err()
                || channels
                    != current_channels
                        .each_ref()
                        .map(|c| c.load(Ordering::Acquire))
            {
                return false;
            }
            output.submit(false, joint, format.kind, [left, right], |[l, r]| {
                sender.try_send_stereo_pair_prefixed(
                    (channels[0], l.prefix, l.payload),
                    (channels[1], r.prefix, r.payload),
                    joint,
                    fps,
                )
            })
        },
    ));
}

/// Drop already-buffered stale unencoded raw pairs so the worker always encodes
/// the newest capture. Never drops anything after encoding started.
pub(super) async fn drain_to_newest_pair(
    first: (Raw, Raw),
    left: &mut mpsc::Receiver<Raw>,
    right: &mut mpsc::Receiver<Raw>,
) -> Option<((Raw, Raw), usize)> {
    let mut cur = first;
    let mut dropped = 0usize;
    loop {
        match left.try_recv() {
            Ok(nl) => {
                // The sole producer always sends matched pairs via `reserve_raw_pair`.
                let nr = right.recv().await?;
                cur = (nl, nr);
                dropped += 1;
            }
            Err(mpsc::error::TryRecvError::Empty)
            | Err(mpsc::error::TryRecvError::Disconnected) => break,
        }
    }
    Some((cur, dropped))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    mut backend: Backend,
    mut cfg: VideoEncoderConfig,
    [mut left, mut right]: [mpsc::Receiver<Raw>; 2],
    mut requests: [mpsc::Receiver<()>; 2],
    mut stop: watch::Receiver<bool>,
    mut rate: watch::Receiver<u32>,
    channels: [Arc<AtomicU8>; 2],
    dmabuf_failed: Arc<AtomicBool>,
    dmabuf_stop: watch::Sender<bool>,
    mut launch: impl FnMut(Backend, &VideoEncoderConfig, watch::Receiver<bool>, watch::Receiver<u32>, usize, Arc<AtomicBool>) -> Worker,
    mut retire: impl FnMut([u8; 2]),
    mut queue: impl FnMut([u8; 2], [(EyePacket, FramePoseMeta); 2], bool, bool) -> bool,
) {
    let read_channels = || channels.each_ref().map(|c| c.load(Ordering::Acquire));
    let mut native_shm_retried = false;
    let mut native_std_qsv_retried = false;
    'generations: while !*stop.borrow() {
        cfg.bitrate_kbps = *rate.borrow_and_update();
        let (cancel, cancelled) = watch::channel(false);
        let [mut l, mut r] = [0, 1].map(|i| {
            launch(
                backend,
                &cfg,
                cancelled.clone(),
                rate.clone(),
                i,
                Arc::clone(&dmabuf_failed),
            )
        });
        let mut gate = EncodedStereoGate::default();
        let mut pending = [None, None];
        let mut latest_raw: Option<(Raw, Raw)> = None;
        let mut force = false;
        let mut first = true;
        let mut has_output = false;
        let mut progress = Progress::default();
        let mut raw_queue_samples = crate::media::timing::Samples::default();
        let mut shm_total_samples = crate::media::timing::Samples::default();
        let mut admitted = None;
        let started = Instant::now();
        let reason = loop {
            tokio::select! {
                _ = stop.changed() => break Exit::Stop,
                Ok(()) = rate.changed() => {
                    let next = *rate.borrow();
                    if backend == Backend::NativeVpl {
                        // oneVPL workers apply bitrate changes live without restarting.
                        cfg.bitrate_kbps = next;
                    } else if has_output && next != cfg.bitrate_kbps {
                        break Exit::Reload;
                    }
                }
                item = left.recv() => {
                    let Some((lrgb, lm)) = item else { break Exit::Stop };
                    // The sole capture producer enqueues left and right together.
                    let Some((rrgb, rm)) = right.recv().await else { break Exit::Stop };
                    let Some((((lrgb, lm), (rrgb, rm)), skipped_raw)) =
                        drain_to_newest_pair(((lrgb, lm), (rrgb, rm)), &mut left, &mut right).await
                    else {
                        break Exit::Stop;
                    };
                    if skipped_raw > 0 {
                        tracing::trace!(
                            skipped_raw,
                            frame_index = lm.frame_index,
                            "dropped stale unencoded VR raw pair(s) in favor of newest capture"
                        );
                    }
                    let now = Instant::now();
                    if progress.stalled(now) { break Exit::Stall; }
                    if l.input.is_closed() || r.input.is_closed() { break Exit::Fault; }
                    for rx in &mut requests {
                        for _ in 0..rx.len() { force |= rx.try_recv().is_ok(); }
                    }
                    if !matches!(
                        backend,
                        Backend::Native | Backend::NativeVpl | Backend::NativeSvtHevc
                    ) && force {
                        // An FFmpeg process starts with an IDR. Never interrupt
                        // startup, and never restart only one side.
                        if has_output && started.elapsed() >= Duration::from_millis(250) { break Exit::Reload; }
                        if has_output && !gate.ready { continue; }
                        force = false;
                    }
                    // Either submit both or keep the newest pair for when both inputs free up.
                    if lm.frame_index == rm.frame_index {
                        if let (Ok(lp), Ok(rp)) = (l.input.try_reserve(), r.input.try_reserve()) {
                            latest_raw = None;
                            if crate::media::timing::enabled()
                                && let Some(at) = lm.captured_at
                            {
                                raw_queue_samples.record(
                                    "vr_raw_queue",
                                    "vr",
                                    read_channels()[0],
                                    now.saturating_duration_since(at).as_micros() as u64,
                                );
                            }
                            progress.submitted(now);
                            lp.send((lrgb, (lm, force)));
                            rp.send((rrgb, (rm, force)));
                            force = false;
                        } else {
                            if latest_raw.is_some() {
                                tracing::trace!(
                                    frame_index = lm.frame_index,
                                    "replaced pending unsubmitted VR raw pair with newest capture"
                                );
                            }
                            latest_raw = Some(((lrgb, lm), (rrgb, rm)));
                        }
                    }
                }
                reserved = async { tokio::join!(l.input.reserve(), r.input.reserve()) }, if latest_raw.is_some() => {
                    let (Ok(lp), Ok(rp)) = reserved else { break Exit::Fault };
                    if let Some(((lrgb, lm), (rrgb, rm))) = latest_raw.take() {
                        let now = Instant::now();
                        if progress.stalled(now) { break Exit::Stall; }
                        for rx in &mut requests {
                            for _ in 0..rx.len() { force |= rx.try_recv().is_ok(); }
                        }
                        if !matches!(
                            backend,
                            Backend::Native | Backend::NativeVpl | Backend::NativeSvtHevc
                        ) && force {
                            if has_output && started.elapsed() >= Duration::from_millis(250) { break Exit::Reload; }
                            if has_output && !gate.ready { continue; }
                            force = false;
                        }
                        if crate::media::timing::enabled()
                            && let Some(at) = lm.captured_at
                        {
                            raw_queue_samples.record(
                                "vr_raw_queue",
                                "vr",
                                read_channels()[0],
                                now.saturating_duration_since(at).as_micros() as u64,
                            );
                        }
                        progress.submitted(now);
                        lp.send((lrgb, (lm, force)));
                        rp.send((rrgb, (rm, force)));
                        force = false;
                    }
                }
                item = l.output.recv(), if pending[0].is_none() => {
                    let Some((au, Some((meta, flag)))) = item else { break Exit::Fault };
                    pending[0] = Some((au, meta, read_channels(), l.prepackaged.then_some(flag)));
                }
                item = r.output.recv(), if pending[1].is_none() => {
                    let Some((au, Some((meta, flag)))) = item else { break Exit::Fault };
                    pending[1] = Some((au, meta, read_channels(), r.prepackaged.then_some(flag)));
                }
            }
            if l.output.is_closed() || r.output.is_closed() {
                break Exit::Fault;
            }
            if pending.iter().any(Option::is_none) {
                continue;
            }
            let [(la, lm, lc, l_kf), (ra, rm, rc, r_kf)] = pending.each_mut().map(|p| p.take().unwrap());
            if lm.frame_index != rm.frame_index {
                break Exit::Fault;
            }
            progress.completed(Instant::now());
            has_output = true;
            if backend != Backend::NativeVpl && *rate.borrow() != cfg.bitrate_kbps {
                break Exit::Reload;
            }
            let already_packaged = l_kf.is_some() && r_kf.is_some();
            let joint = match (l_kf, r_kf) {
                (Some(lk), Some(rk)) => lk && rk,
                _ => {
                    is_vr_encoded_keyframe(cfg.codec, &la.payload)
                        && is_vr_encoded_keyframe(cfg.codec, &ra.payload)
                }
            };
            if gate.admit(lc, rc, joint)
                && rc == read_channels()
                && queue(rc, [(la, lm), (ra, rm)], joint, already_packaged)
            {
                if crate::media::timing::enabled()
                    && let Some(at) = lm.captured_at
                {
                    shm_total_samples.record(
                        "vr_shm_total",
                        "vr",
                        rc[0],
                        Instant::now().saturating_duration_since(at).as_micros() as u64,
                    );
                }
                admitted = Some(rc);
                if first {
                    tracing::info!(
                        ?backend,
                        frame_index = lm.frame_index,
                        "First SHM stereo IDR pair admitted"
                    );
                    first = false;
                }
            } else if gate.request_due(Instant::now()) {
                force = true;
            }
        };
        cancel.send_replace(true);
        if let Some(bound) = admitted {
            retire(bound);
        }
        // Drop both queues before the next generation. Only wait for native
        // teardown, and never wait indefinitely for a driver call.
        if reason == Exit::Stop {
            return;
        }
        let done = [l, r].map(|w| w.done);
        let stuck = tokio::time::timeout(Duration::from_millis(250), async move {
            for wait in done.into_iter().flatten() {
                let _ = wait.await;
            }
        })
        .await
        .is_err();
        if reason == Exit::Reload && !stuck {
            continue 'generations;
        }
        if matches!(backend, Backend::Native | Backend::NativeVpl)
            && reason == Exit::Fault
            && !stuck
            && dmabuf_failed.load(Ordering::Acquire)
            && !native_shm_retried
        {
            native_shm_retried = true;
            dmabuf_stop.send_replace(true);
            tracing::warn!(
                ?backend,
                "Zero-copy DMA-BUF failed; disabling vr-dmabuf.sock and retrying over SHM v2"
            );
            continue 'generations;
        }
        if matches!(backend, Backend::Native | Backend::NativeVpl)
            && reason == Exit::Fault
            && !stuck
            && cfg.qsv_low_power
            && !native_std_qsv_retried
        {
            native_std_qsv_retried = true;
            cfg.qsv_low_power = false;
            tracing::warn!(
                ?backend,
                "Native VR QSV/VPL high-efficiency bypass (VDENC) failed; retrying standard pipeline"
            );
            continue 'generations;
        }
        let previous = backend;
        backend = match backend {
            Backend::Native | Backend::NativeVpl
                if reason == Exit::Stall || stuck || NATIVE_SLOTS.available_permits() < 2 =>
            {
                dmabuf_stop.send_replace(true);
                Backend::Software
            }
            Backend::Native | Backend::NativeVpl => {
                dmabuf_stop.send_replace(true);
                Backend::Ffmpeg
            }
            Backend::NativeSvtHevc | Backend::Ffmpeg => Backend::Software,
            Backend::Software => {
                tracing::warn!("Both VR software encoders stopped");
                return;
            }
        };
        tracing::warn!(
            ?previous,
            ?backend,
            ?reason,
            stuck,
            "Switching both VR eyes; waiting for a fresh stereo IDR"
        );
    }
}
