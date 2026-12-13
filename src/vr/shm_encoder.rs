//! Paired SHM pipeline for FFmpeg and opt-in TCP native QSV. Each generation owns two encoders,
//! their raw/encoded queues and a fresh reference gate. No worker can switch
//! the backend of a single eye.
use super::{EncodedStereoGate, FramePoseMeta, VrTrackingHub, now_ms, package_shm_eye};
use crate::{
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{
            EncoderBackend, VideoEncoderConfig, annexb_is_keyframe, find_start_code,
            is_vr_keyframe_au, spawn_ffmpeg_worker,
        },
    },
    proto::ps_rpc::video_codec_config::VideoCodecType,
    transport::tcp::PeerSender,
};
use anyhow::{Result, ensure};
use bytes::Bytes;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

pub(super) fn eligible(cfg: &VideoEncoderConfig, enabled: bool, usb: bool) -> bool {
    enabled
        && !usb
        && cfg.backend == EncoderBackend::Qsv
        && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
        && !cfg.bit_depth_10
        && cfg
            .device
            .as_deref()
            .and_then(|n| n.strip_prefix("/dev/dri/renderD"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Native,
    Ffmpeg,
    Software,
}

type Raw = (Vec<u8>, FramePoseMeta);
type Job = (Vec<u8>, (FramePoseMeta, bool));
type Packet = (Bytes, Option<(FramePoseMeta, bool)>);

// An unreturning VA call cannot safely be cancelled. Do not turn repeated
// reconnects into an unbounded number of driver threads or block Tokio shutdown.
static NATIVE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const STALL: Duration = Duration::from_millis(1500);

struct Worker {
    input: mpsc::Sender<Job>,
    output: mpsc::Receiver<Packet>,
    done: Option<tokio::sync::oneshot::Receiver<()>>,
}

#[derive(Debug, PartialEq)]
enum Exit {
    Stop,
    Reload,
    Fault,
    Stall,
}

#[derive(Default)]
struct Progress {
    pending: usize,
    since: Option<Instant>,
    last_capture: Option<Instant>,
}

impl Progress {
    fn submitted(&mut self, now: Instant) {
        self.pending += 1;
        self.since.get_or_insert(now);
    }

    fn completed(&mut self, now: Instant) {
        self.pending = self.pending.saturating_sub(1);
        self.since = (self.pending != 0).then_some(now);
    }

    // Called only for live capture pairs, even if worker inputs are full.
    // Never charge time asleep, or time before any paired submission.
    fn stalled(&mut self, now: Instant) -> bool {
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

fn start(
    backend: Backend,
    cfg: &VideoEncoderConfig,
    stop: watch::Receiver<bool>,
    eye: usize,
) -> Worker {
    let (input, raw) = mpsc::channel(1);
    let (encoded, output) = mpsc::channel(8);
    let mut cfg = cfg.clone();
    #[allow(unused_mut)]
    let mut done = None;
    if backend == Backend::Native {
        #[cfg(native_qsv)]
        if let Ok(slot) = NATIVE_SLOTS.try_acquire() {
            let (finished, wait) = tokio::sync::oneshot::channel();
            done = Some(wait);
            if let Err(err) = std::thread::Builder::new()
                .name(format!("vr-qsv-{eye}"))
                .spawn(move || {
                    if let Err(err) = encode_native(cfg, raw, encoded, stop) {
                        tracing::warn!(eye, %err, "Native VR QSV eye failed");
                    }
                    drop(slot);
                    let _ = finished.send(());
                })
            {
                tracing::warn!(eye, %err, "Could not start VR QSV thread");
            }
        }
    } else {
        if backend == Backend::Software {
            cfg.backend = EncoderBackend::Software;
            cfg.device = None;
        }
        // Keyframe requests and bitrate changes are handled by the pair owner.
        let (_, rate) = watch::channel(cfg.bitrate_kbps);
        let (_, keyframes) = mpsc::channel(1);
        spawn_ffmpeg_worker(cfg, "rgb0", raw, encoded, keyframes, stop, rate, false);
    }
    Worker {
        input,
        output,
        done,
    }
}

#[cfg(native_qsv)]
fn encode_native(
    cfg: VideoEncoderConfig,
    mut raw: mpsc::Receiver<Job>,
    encoded: mpsc::Sender<Packet>,
    stop: watch::Receiver<bool>,
) -> Result<()> {
    let mut encoder = crate::desktop::VrQsv::open(&cfg)?;
    let mut poses = PoseQueue::default();
    // This is a blocking worker. Dropping the generation closes both channels,
    // including a blocked output send. The codec never crosses threads.
    while let Some((rgb, (pose, force))) = raw.blocking_recv() {
        if *stop.borrow() {
            break;
        }
        let idr = force || poses.next % i64::from(cfg.gop.max(1)) == 0;
        poses.push(pose, idr)?;
        let Some((pts, au)) = encoder.encode(&rgb, idr)? else {
            continue;
        };
        let (pose, requested) = poses.take(pts)?;
        ensure!(
            matches!(find_start_code(au, 0), Some((0, _))),
            "non-Annex-B packet"
        );
        if requested {
            ensure!(
                annexb_is_keyframe(cfg.codec, au) == Some(true),
                "missing forced IDR"
            );
        }
        if encoded
            .blocking_send((Bytes::copy_from_slice(au), Some((pose, requested))))
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn(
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
    wire: Arc<std::sync::Mutex<super::StereoWire>>,
    session_stop: watch::Receiver<bool>,
) {
    let fps = cfg.fps;
    let retire = sender.clone();
    let retire_wire = wire.clone();
    let retire_stop = session_stop.clone();
    let current_channels = channels.clone();
    let initial = if native {
        Backend::Native
    } else if cfg.backend == EncoderBackend::Software {
        Backend::Software
    } else {
        Backend::Ffmpeg
    };
    tokio::spawn(run(
        initial,
        cfg,
        raw,
        requests,
        stop,
        rate,
        channels,
        start,
        move |bound| {
            let guard = retire_wire.lock().unwrap();
            if !guard.direct && !*retire_stop.borrow() && retire_stop.has_changed().is_ok() {
                retire.retire_stereo(bound);
            }
        },
        move |channels, pair, joint| {
            let now = now_ms();
            let [left, right] = pair.map(|(au, meta)| package_shm_eye(format, &hub, meta, au, now));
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
                sender.try_send_stereo_pair((channels[0], l), (channels[1], r), joint, fps)
            })
        },
    ));
}

#[allow(clippy::too_many_arguments)]
async fn run(
    mut backend: Backend,
    mut cfg: VideoEncoderConfig,
    [mut left, mut right]: [mpsc::Receiver<Raw>; 2],
    mut requests: [mpsc::Receiver<()>; 2],
    mut stop: watch::Receiver<bool>,
    mut rate: watch::Receiver<u32>,
    channels: [Arc<AtomicU8>; 2],
    mut launch: impl FnMut(Backend, &VideoEncoderConfig, watch::Receiver<bool>, usize) -> Worker,
    mut retire: impl FnMut([u8; 2]),
    mut queue: impl FnMut([u8; 2], [(Bytes, FramePoseMeta); 2], bool) -> bool,
) {
    let read_channels = || channels.each_ref().map(|c| c.load(Ordering::Acquire));
    'generations: while !*stop.borrow() {
        cfg.bitrate_kbps = *rate.borrow_and_update();
        let (cancel, cancelled) = watch::channel(false);
        let [mut l, mut r] = [0, 1].map(|i| launch(backend, &cfg, cancelled.clone(), i));
        let mut gate = EncodedStereoGate::default();
        let mut pending = [None, None];
        let mut force = false;
        let mut first = true;
        let mut has_output = false;
        let mut progress = Progress::default();
        let mut admitted = None;
        let started = Instant::now();
        let reason = loop {
            tokio::select! {
                _ = stop.changed() => break Exit::Stop,
                Ok(()) = rate.changed() => {
                    if has_output && *rate.borrow() != cfg.bitrate_kbps { break Exit::Reload; }
                }
                item = left.recv() => {
                    let Some((lrgb, lm)) = item else { break Exit::Stop };
                    // The sole capture producer enqueues left and right together.
                    let Some((rrgb, rm)) = right.recv().await else { break Exit::Stop };
                    let now = Instant::now();
                    if progress.stalled(now) { break Exit::Stall; }
                    if l.input.is_closed() || r.input.is_closed() { break Exit::Fault; }
                    for rx in &mut requests {
                        for _ in 0..rx.len() { force |= rx.try_recv().is_ok(); }
                    }
                    if backend != Backend::Native && force {
                        // An FFmpeg process starts with an IDR. Never interrupt
                        // startup, and never restart only one side.
                        if has_output && started.elapsed() >= Duration::from_millis(250) { break Exit::Reload; }
                        if has_output && !gate.ready { continue; }
                        force = false;
                    }
                    // Either submit both or drop both before encoding.
                    if lm.frame_index == rm.frame_index
                        && let (Ok(lp), Ok(rp)) = (l.input.try_reserve(), r.input.try_reserve()) {
                        progress.submitted(now);
                        lp.send((lrgb, (lm, force)));
                        rp.send((rrgb, (rm, force)));
                        force = false;
                    }
                }
                item = l.output.recv(), if pending[0].is_none() => {
                    let Some((au, Some((meta, _)))) = item else { break Exit::Fault };
                    pending[0] = Some((au, meta, read_channels()));
                }
                item = r.output.recv(), if pending[1].is_none() => {
                    let Some((au, Some((meta, _)))) = item else { break Exit::Fault };
                    pending[1] = Some((au, meta, read_channels()));
                }
            }
            if l.output.is_closed() || r.output.is_closed() {
                break Exit::Fault;
            }
            if pending.iter().any(Option::is_none) {
                continue;
            }
            let [(la, lm, lc), (ra, rm, rc)] = pending.each_mut().map(|p| p.take().unwrap());
            if lm.frame_index != rm.frame_index {
                break Exit::Fault;
            }
            progress.completed(Instant::now());
            has_output = true;
            if *rate.borrow() != cfg.bitrate_kbps {
                break Exit::Reload;
            }
            let joint = [&la, &ra].iter().all(|au| {
                if cfg.codec == VideoCodecType::KAv1 {
                    crate::media::encoder::is_desktop_keyframe_au(cfg.codec, au)
                } else {
                    is_vr_keyframe_au(cfg.codec, au)
                        && annexb_is_keyframe(cfg.codec, au) == Some(true)
                }
            });
            if gate.admit(lc, rc, joint)
                && rc == read_channels()
                && queue(rc, [(la, lm), (ra, rm)], joint)
            {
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
        let previous = backend;
        backend = match backend {
            Backend::Native
                if reason == Exit::Stall || stuck || NATIVE_SLOTS.available_permits() < 2 =>
            {
                Backend::Software
            }
            Backend::Native => Backend::Ffmpeg,
            Backend::Ffmpeg => Backend::Software,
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

// No B-frames: one ordered AVPacket per submitted picture. Reject missing
// PTS, reordering and excess delay rather than inventing a pose for a packet.
struct PoseQueue<M> {
    next: i64,
    pending: std::collections::VecDeque<(i64, M, bool)>,
}

impl<M> Default for PoseQueue<M> {
    fn default() -> Self {
        Self {
            next: 0,
            pending: Default::default(),
        }
    }
}

impl<M> PoseQueue<M> {
    fn push(&mut self, pose: M, idr: bool) -> anyhow::Result<()> {
        anyhow::ensure!(self.pending.len() < 8, "QSV encoder stalled");
        self.pending.push_back((self.next, pose, idr));
        self.next += 1;
        Ok(())
    }

    fn take(&mut self, pts: i64) -> anyhow::Result<(M, bool)> {
        let Some((expected, pose, idr)) = self.pending.pop_front() else {
            anyhow::bail!("unexpected QSV packet");
        };
        anyhow::ensure!(pts == expected, "QSV packet PTS {pts}, expected {expected}");
        Ok((pose, idr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        media::encoder::EncoderBackend, proto::ps_rpc::video_codec_config::VideoCodecType,
    };

    fn config() -> VideoEncoderConfig {
        VideoEncoderConfig {
            backend: EncoderBackend::Qsv,
            device: Some("/dev/dri/renderD999999".into()),
            codec: VideoCodecType::KH265,
            width: 256,
            height: 256,
            bitrate_kbps: 8_000,
            ..Default::default()
        }
    }

    #[test]
    fn native_requires_opt_in_and_resolved_sdr_qsv() {
        let mut cfg = config();
        assert!(!eligible(&cfg, true, true));
        assert!(!eligible(&cfg, false, false));
        assert!(eligible(&cfg, true, false));
        cfg.bit_depth_10 = true;
        assert!(!eligible(&cfg, true, false));
        cfg.bit_depth_10 = false;
        cfg.codec = VideoCodecType::KAv1;
        assert!(!eligible(&cfg, true, false));
        cfg.codec = VideoCodecType::KH264;
        assert!(eligible(&cfg, true, false));
        cfg.backend = EncoderBackend::Nvenc;
        assert!(!eligible(&cfg, true, false));
        cfg.backend = EncoderBackend::Qsv;
        cfg.device = None;
        assert!(!eligible(&cfg, true, false));
    }

    #[test]
    fn delayed_packets_keep_pose_and_idr_and_reject_bad_pts() {
        let mut q = PoseQueue::default();
        q.push(21, true).unwrap();
        q.push(22, false).unwrap();
        assert_eq!(q.take(0).unwrap(), (21, true));
        assert_eq!(q.take(1).unwrap(), (22, false));
        assert!(q.take(2).is_err());
        for i in 0..8 {
            q.push(i, false).unwrap();
        }
        assert!(q.push(8, false).is_err());
        assert!(q.take(3).is_err());
    }

    #[test]
    fn watchdog_ignores_idle_capture_and_only_counts_submitted_pairs() {
        let mut p = Progress::default();
        let mut now = Instant::now();
        for _ in 0..24 {
            assert!(!p.stalled(now));
            now += Duration::from_millis(100);
        }
        p.submitted(now);
        now += Duration::from_secs(30);
        assert!(!p.stalled(now));
        for _ in 0..14 {
            now += Duration::from_millis(100);
            assert!(!p.stalled(now));
        }
        p.completed(now);
        now += Duration::from_millis(100);
        assert!(!p.stalled(now));
        p.submitted(now);
        for _ in 0..14 {
            now += Duration::from_millis(100);
            assert!(!p.stalled(now));
        }
        assert!(p.stalled(now + Duration::from_millis(100)));
    }

    #[tokio::test]
    async fn full_inputs_without_native_output_skip_hung_driver_and_recover_in_software() {
        let (stop, stop_rx) = watch::channel(false);
        let (_rate, rate_rx) = watch::channel(config().bitrate_kbps);
        let (l, lr) = mpsc::channel(2);
        let (r, rr) = mpsc::channel(2);
        let (workers, mut launched) = mpsc::unbounded_channel();
        let (output, mut received) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(
            Backend::Native,
            config(),
            [lr, rr],
            [0, 1].map(|_| mpsc::channel(1).1),
            stop_rx,
            rate_rx,
            [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
            move |backend, _, _, _| {
                let (input, raw) = mpsc::channel(1);
                let (tx, output) = mpsc::channel(8);
                let (hang, done) = tokio::sync::oneshot::channel();
                workers.send((backend, tx, raw, hang)).unwrap();
                Worker {
                    input,
                    output,
                    done: Some(done),
                }
            },
            |_| {},
            move |_, [(_, lm), (_, rm)], joint| {
                output
                    .send((lm.frame_index, rm.frame_index, joint))
                    .unwrap();
                true
            },
        ));
        let feeder = tokio::spawn(async move {
            for i in 1.. {
                if l.send((vec![0; 4], meta(i))).await.is_err()
                    || r.send((vec![0; 4], meta(i))).await.is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            // Keep both endpoints and completion handles open without reading.
            let (a, old_l, _lr, _lh) = launched.recv().await.unwrap();
            let (b, old_r, _rr, _rh) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Native; 2]);
            let (a, sl, mut li, _ls) = launched.recv().await.unwrap();
            let (b, sr, mut ri, _rs) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Software; 2]);
            assert!(old_l.is_closed() && old_r.is_closed());
            let (_, (lm, _)) = li.recv().await.unwrap();
            let (_, (rm, _)) = ri.recv().await.unwrap();
            assert_eq!(lm.frame_index, rm.frame_index);
            sl.send(packet(lm.frame_index, true)).await.unwrap();
            sr.send(packet(rm.frame_index, true)).await.unwrap();
            assert_eq!(
                received.recv().await,
                Some((lm.frame_index, rm.frame_index, true))
            );
            stop.send_replace(true);
            feeder.await.unwrap();
            task.await.unwrap();
        })
        .await
        .expect("native watchdog failed to switch");
    }

    fn meta(frame_index: u32) -> FramePoseMeta {
        FramePoseMeta {
            frame_index,
            pose: Default::default(),
            pose_ts: 1,
            capture_ns: 1,
            gaze: [0.5, 0.5],
        }
    }

    fn packet(index: u32, idr: bool) -> Packet {
        let header = if idr { 0x26 } else { 0x02 };
        (
            Bytes::from(vec![0, 0, 1, header, 1, 0x80, 42]),
            Some((meta(index), idr)),
        )
    }

    #[tokio::test]
    async fn single_eye_failure_retires_both_queues_until_matching_idrs() {
        let (stop, stop_rx) = watch::channel(false);
        let (_rate, rate_rx) = watch::channel(config().bitrate_kbps);
        let (_raw, raw_rx) = mpsc::channel(1);
        let (_raw2, raw_rx2) = mpsc::channel(1);
        let (workers, mut launched) = mpsc::unbounded_channel();
        let (admitted, mut logged) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(
            Backend::Native,
            config(),
            [raw_rx, raw_rx2],
            [0, 1].map(|_| mpsc::channel(1).1),
            stop_rx,
            rate_rx,
            [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
            move |backend, _, cancelled, eye| {
                let (input, raw) = mpsc::channel(1);
                let (tx, output) = mpsc::channel(8);
                workers.send((backend, eye, tx, cancelled, raw)).unwrap();
                Worker {
                    input,
                    output,
                    done: None,
                }
            },
            |channels| assert_eq!(channels, [5, 7]),
            move |channels, [(_, l), (_, r)], joint| {
                assert_eq!(channels, [5, 7]);
                assert_eq!(l.frame_index, r.frame_index);
                admitted.send((l.frame_index, joint)).unwrap();
                true
            },
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            let (a, _, left, retired, _in_l) = launched.recv().await.unwrap();
            let (b, _, right, _, _in_r) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Native; 2]);
            right.send(packet(1, true)).await.unwrap();
            tokio::task::yield_now().await;
            assert!(logged.try_recv().is_err());
            left.send(packet(1, true)).await.unwrap();
            assert_eq!(logged.recv().await, Some((1, true)));
            left.send(packet(2, false)).await.unwrap();
            right.send(packet(2, false)).await.unwrap();
            assert_eq!(logged.recv().await, Some((2, false)));
            // Eye 1 dies after eye 0 already queued another complete picture.
            left.send(packet(3, true)).await.unwrap();
            drop(right);
            let (a, _, l, _, _l) = launched.recv().await.unwrap();
            let (b, _, r, _, _r) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Ffmpeg; 2]);
            assert!(*retired.borrow() && left.is_closed());
            l.send(packet(3, false)).await.unwrap();
            r.send(packet(3, true)).await.unwrap();
            l.send(packet(4, false)).await.unwrap();
            r.send(packet(4, false)).await.unwrap();
            l.send(packet(5, true)).await.unwrap();
            r.send(packet(5, true)).await.unwrap();
            assert_eq!(logged.recv().await, Some((5, true)));
            // Even two IDRs cannot form a pair across distinct captures.
            l.send(packet(6, true)).await.unwrap();
            r.send(packet(7, true)).await.unwrap();
            let (a, _, sl, _, _sl) = launched.recv().await.unwrap();
            let (b, _, sr, _, _sr) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Software; 2]);
            sl.send(packet(8, true)).await.unwrap();
            sr.send(packet(8, true)).await.unwrap();
            assert_eq!(logged.recv().await, Some((8, true)));
            stop.send_replace(true);
            task.await.unwrap();
        })
        .await
        .expect("paired handoff stalled");
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg with libx265"]
    async fn invalid_qsv_node_falls_back_to_ffmpeg_with_a_fresh_idr() {
        let cfg = config();
        let (stop, stop_rx) = watch::channel(false);
        let (_rate, rate_rx) = watch::channel(cfg.bitrate_kbps);
        let (l, lr) = mpsc::channel(2);
        let (r, rr) = mpsc::channel(2);
        let (output, mut received) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(
            Backend::Native,
            cfg,
            [lr, rr],
            [0, 1].map(|_| mpsc::channel(1).1),
            stop_rx,
            rate_rx,
            [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
            start,
            |_| {},
            move |_, [(_, lm), (_, rm)], joint| {
                output
                    .send((lm.frame_index, rm.frame_index, joint))
                    .unwrap();
                true
            },
        ));
        let input = tokio::spawn(async move {
            for i in 1.. {
                if l.send((vec![80; 256 * 256 * 4], meta(i))).await.is_err()
                    || r.send((vec![140; 256 * 256 * 4], meta(i))).await.is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            let (a, b, joint) = received.recv().await.unwrap();
            assert!(joint && a == b);
            let (c, d, _) = received.recv().await.unwrap();
            assert!(c > a && c == d);
            stop.send_replace(true);
            input.await.unwrap();
            task.await.unwrap();
        })
        .await
        .expect("software fallback stalled");
    }

    #[test]
    #[ignore = "requires an Intel GPU with two HEVC Main QSV sessions"]
    #[cfg(native_qsv)]
    fn live_native_vr_qsv_stereo() {
        let mut cfg = config();
        (_, cfg.device) = crate::media::gpu::resolve_gpu(EncoderBackend::Qsv, None).unwrap();
        cfg.width = 1472;
        cfg.height = 1472;
        cfg.fps = 90;
        cfg.bitrate_kbps = 67_500;
        let mut eyes = [0, 1].map(|_| crate::desktop::VrQsv::open(&cfg).unwrap());
        let mut next = [0; 2];
        for i in 0..16 {
            let rgb = vec![i * 15; 1472 * 1472 * 4];
            for (eye, encoder) in eyes.iter_mut().enumerate() {
                if let Some((pts, au)) = encoder.encode(&rgb, i == 0 || i == 4).unwrap() {
                    assert_eq!(pts, next[eye]);
                    if pts == 0 || pts == 4 {
                        assert!(crate::media::encoder::is_vr_keyframe_au(cfg.codec, au));
                    }
                    next[eye] += 1;
                }
            }
        }
        assert!(
            next.iter().all(|n| *n >= 9),
            "excessive buffering: {next:?}"
        );
    }
}
