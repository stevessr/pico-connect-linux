//! Paired SHM pipeline for FFmpeg and opt-in TCP native QSV. Each generation owns two encoders,
//! their raw/encoded queues and a fresh reference gate. No worker can switch
//! the backend of a single eye.
use super::{EncodedStereoGate, FramePoseMeta, VrTrackingHub, now_ms, package_shm_eye, package_shm_eye_slice};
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
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

pub(super) fn eligible(cfg: &VideoEncoderConfig, enabled: bool) -> bool {
    if cfg.backend == EncoderBackend::Svt {
        return enabled && cfg!(native_svt_hevc) && cfg.codec == VideoCodecType::KH265;
    }
    let valid_node = cfg
        .device
        .as_deref()
        .and_then(|n| n.strip_prefix("/dev/dri/renderD"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    enabled
        && !cfg.bit_depth_10
        && valid_node
        && match cfg.backend {
            EncoderBackend::Qsv => {
                cfg!(native_qsv)
                    && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
            }
            EncoderBackend::Vpl => {
                cfg!(native_vpl)
                    && matches!(
                        cfg.codec,
                        VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1
                    )
            }
            _ => false,
        }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Native,
    NativeVpl,
    NativeSvtHevc,
    Ffmpeg,
    Software,
}

/// At most one free stereo pair per producer; in-flight ownership remains
/// with its encoder/pipe. Contention never blocks capture or a worker.
#[derive(Default)]
pub(super) struct ShmBufferPool {
    free: Mutex<Vec<Vec<u8>>>,
}

impl ShmBufferPool {
    pub(super) fn acquire(self: &Arc<Self>) -> ShmEyeBuffer {
        let bytes = self.free.try_lock().ok().and_then(|mut free| free.pop()).unwrap_or_default();
        ShmEyeBuffer { bytes, pool: Some(Arc::clone(self)) }
    }
}

pub(super) struct ShmEyeBuffer {
    bytes: Vec<u8>,
    pool: Option<Arc<ShmBufferPool>>,
}

impl ShmEyeBuffer {
    pub(super) fn bytes_mut(&mut self) -> &mut Vec<u8> { &mut self.bytes }
}

impl From<Vec<u8>> for ShmEyeBuffer {
    fn from(bytes: Vec<u8>) -> Self { Self { bytes, pool: None } }
}

impl AsRef<[u8]> for ShmEyeBuffer {
    fn as_ref(&self) -> &[u8] { &self.bytes }
}

impl std::ops::Deref for ShmEyeBuffer {
    type Target = [u8];
    fn deref(&self) -> &Self::Target { self.as_ref() }
}

impl Drop for ShmEyeBuffer {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.as_ref()
            && !self.bytes.is_empty()
            && let Ok(mut free) = pool.free.try_lock()
            && free.len() < 2 {
            free.push(std::mem::take(&mut self.bytes));
        }
    }
}

/// Reserve both raw queues before expensive CPU copies. If either is full,
/// RAII returns the other permit without sending an unmatched eye.
pub(super) fn reserve_raw_pair<'a, T>(
    left: &'a mpsc::Sender<T>, right: &'a mpsc::Sender<T>,
) -> Option<(mpsc::Permit<'a, T>, mpsc::Permit<'a, T>)> {
    let l = left.try_reserve().ok()?;
    let r = right.try_reserve().ok()?;
    Some((l, r))
}

pub(super) enum RawEyeFrame {
    Shm(ShmEyeBuffer),
    #[cfg(any(native_qsv, native_vpl))]
    Dmabuf {
        set: Arc<crate::vr::steamvr_bridge::DmabufSlotSet>,
        slot: usize,
        lease: Arc<crate::vr::steamvr_bridge::DmabufSlotLease>,
    },
}

type Raw = (RawEyeFrame, FramePoseMeta);
type Job = (RawEyeFrame, (FramePoseMeta, bool));
type Packet = (Bytes, Option<(FramePoseMeta, bool)>);

// An unreturning VA call cannot safely be cancelled. Do not turn repeated
// reconnects into an unbounded number of driver threads or block Tokio shutdown.
static NATIVE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const STALL: Duration = Duration::from_millis(1500);

struct Worker {
    input: mpsc::Sender<Job>,
    output: mpsc::Receiver<Packet>,
    done: Option<tokio::sync::oneshot::Receiver<()>>,
    /// True when the worker packaged native AU slices directly into wire `Bytes`
    /// and stored `is_keyframe` in the packet metadata flag.
    prepackaged: bool,
}

#[inline]
fn is_vr_encoded_keyframe(codec: VideoCodecType, au: &[u8]) -> bool {
    if codec == VideoCodecType::KAv1 {
        crate::media::encoder::is_desktop_keyframe_au(codec, au)
    } else if codec == VideoCodecType::KH265 {
        // is_vr_keyframe_au already enforces annexb_is_keyframe == Some(true) for HEVC.
        is_vr_keyframe_au(codec, au)
    } else {
        is_vr_keyframe_au(codec, au) && annexb_is_keyframe(codec, au) == Some(true)
    }
}

#[cfg(any(native_qsv, native_vpl, native_svt_hevc))]
#[inline]
fn pack_native_packet(
    codec: VideoCodecType,
    au: &[u8],
    pose: FramePoseMeta,
    requested: bool,
    prepack: Option<&(VideoPacketFormat, Arc<VrTrackingHub>)>,
) -> Packet {
    match prepack {
        Some((format, hub)) => {
            let is_kf = is_vr_encoded_keyframe(codec, au);
            let wire = package_shm_eye_slice(*format, hub, pose, au, now_ms());
            (wire, Some((pose, is_kf)))
        }
        None => (Bytes::copy_from_slice(au), Some((pose, requested))),
    }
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
    rate: watch::Receiver<u32>,
    eye: usize,
    dmabuf_failed: Arc<AtomicBool>,
    #[cfg_attr(not(any(native_qsv, native_vpl, native_svt_hevc)), allow(unused_variables))]
    prepack: Option<(VideoPacketFormat, Arc<VrTrackingHub>)>,
) -> Worker {
    let (input, raw) = mpsc::channel(1);
    let (encoded, output) = mpsc::channel(8);
    let mut cfg = cfg.clone();
    #[allow(unused_mut)]
    let mut done = None;
    #[allow(unused_mut)]
    let mut prepackaged = false;
    if backend == Backend::Native {
        #[cfg(native_qsv)]
        if let Ok(slot) = NATIVE_SLOTS.try_acquire() {
            prepackaged = prepack.is_some();
            let (finished, wait) = tokio::sync::oneshot::channel();
            done = Some(wait);
            if let Err(err) = std::thread::Builder::new()
                .name(format!("vr-qsv-{eye}"))
                .spawn(move || {
                    crate::thread_sched::configure_realtime_media_thread("vr-qsv");
                    if let Err(err) = encode_native(cfg, raw, encoded, stop, eye, dmabuf_failed, prepack) {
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
            prepackaged = prepack.is_some();
            let (finished, wait) = tokio::sync::oneshot::channel();
            done = Some(wait);
            if let Err(err) = std::thread::Builder::new()
                .name(format!("vr-vpl-{eye}"))
                .spawn(move || {
                    crate::thread_sched::configure_realtime_media_thread("vr-vpl");
                    if let Err(err) =
                        encode_native_vpl(cfg, raw, encoded, stop, rate, eye, dmabuf_failed, prepack)
                    {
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
            prepackaged = prepack.is_some();
            let (finished, wait) = tokio::sync::oneshot::channel();
            done = Some(wait);
            if let Err(err) = std::thread::Builder::new()
                .name(format!("vr-svt-hevc-{eye}"))
                .spawn(move || {
                    crate::thread_sched::configure_realtime_media_thread("vr-svt-hevc");
                    if let Err(err) = encode_native_svt_hevc(cfg, raw, encoded, stop, eye, prepack) {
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
        output,
        done,
        prepackaged,
    }
}

#[cfg(native_svt_hevc)]
fn encode_native_svt_hevc(
    cfg: VideoEncoderConfig,
    mut raw: mpsc::Receiver<Job>,
    encoded: mpsc::Sender<Packet>,
    stop: watch::Receiver<bool>,
    _eye: usize,
    prepack: Option<(VideoPacketFormat, Arc<VrTrackingHub>)>,
) -> Result<()> {
    let mut encoder = crate::desktop::VrSvtHevc::open(&cfg)?;
    let mut poses = PoseQueue::default();
    while let Some((frame, (pose, force))) = raw.blocking_recv() {
        if *stop.borrow() {
            break;
        }
        let RawEyeFrame::Shm(rgb) = frame else {
            continue;
        };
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
        if encoded
            .blocking_send(pack_native_packet(cfg.codec, au, pose, requested, prepack.as_ref()))
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

#[cfg(native_vpl)]
fn encode_native_vpl(
    cfg: VideoEncoderConfig,
    mut raw: mpsc::Receiver<Job>,
    encoded: mpsc::Sender<Packet>,
    stop: watch::Receiver<bool>,
    mut rate: watch::Receiver<u32>,
    eye: usize,
    dmabuf_failed: Arc<AtomicBool>,
    prepack: Option<(VideoPacketFormat, Arc<VrTrackingHub>)>,
) -> Result<()> {
    use std::os::fd::AsRawFd;
    let mut encoder = crate::desktop::VrVpl::open(&cfg)?;
    let mut cur_rate = *rate.borrow_and_update();
    let mut poses = PoseQueue::default();
    let mut bound_gen: Option<u32> = None;
    let mut logged_dmabuf = false;
    while let Some((frame, (pose, force))) = raw.blocking_recv() {
        if *stop.borrow() {
            break;
        }
        let desired_rate = *rate.borrow_and_update();
        if desired_rate != cur_rate {
            if let Err(err) = encoder.set_bitrate(desired_rate) {
                tracing::warn!(eye, desired_rate, %err, "oneVPL live bitrate update failed");
                return Err(err);
            }
            cur_rate = desired_rate;
        }
        let idr = force || poses.next % i64::from(cfg.gop.max(1)) == 0;
        poses.push(pose, idr)?;
        let packet = match frame {
            RawEyeFrame::Dmabuf { set, slot, lease } => {
                if bound_gen != Some(set.generation) {
                    let eye_w = set.width / 2;
                    let is_nv12 = set.drm_fourcc == crate::vr::steamvr_bridge::DRM_FORMAT_NV12;
                    let crop = if eye == 0 {
                        (0, 0, eye_w, set.height)
                    } else {
                        (eye_w, 0, eye_w, set.height)
                    };
                    for s in 0..crate::vr::steamvr_bridge::DMABUF_SLOTS {
                        let res = if is_nv12 {
                            let eye_offset = if eye == 0 {
                                0
                            } else {
                                set.strides[s].saturating_mul(set.height).saturating_mul(3) / 2
                            };
                            encoder.bind_dmabuf_nv12_slot(
                                s,
                                set.fds[s].as_raw_fd(),
                                eye_w,
                                set.height,
                                set.strides[s],
                                eye_offset,
                                set.sizes[s],
                            )
                        } else {
                            encoder.bind_dmabuf_slot(
                                s,
                                set.fds[s].as_raw_fd(),
                                set.width,
                                set.height,
                                set.strides[s],
                                set.drm_fourcc,
                                set.modifier,
                                crop,
                            )
                        };
                        if let Err(err) = res {
                            lease.mark_failed();
                            dmabuf_failed.store(true, Ordering::Release);
                            return Err(err);
                        }
                    }
                    bound_gen = Some(set.generation);
                }
                let mut lease_slot = Some(lease);
                let encoded_res = encoder.encode_dmabuf_slot(slot, idr, || {
                    drop(lease_slot.take());
                });
                match encoded_res {
                    Ok(opt) => {
                        if !logged_dmabuf {
                            logged_dmabuf = true;
                            tracing::info!(
                                eye,
                                width = set.width,
                                height = set.height,
                                fourcc = format_args!("{:#x}", set.drm_fourcc),
                                "Zero-copy DMA-BUF -> VA VPP -> Intel oneVPL VR eye active"
                            );
                        }
                        opt
                    }
                    Err(err) => {
                        if let Some(l) = lease_slot.take() {
                            l.mark_failed();
                            dmabuf_failed.store(true, Ordering::Release);
                        }
                        return Err(err);
                    }
                }
            }
            RawEyeFrame::Shm(rgb) => {
                bound_gen = None;
                encoder.encode(&rgb, idr)?
            }
        };
        let Some((pts, au)) = packet else {
            continue;
        };
        let (pose, requested) = poses.take(pts)?;
        if cfg.codec != VideoCodecType::KAv1 {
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
        }
        if encoded
            .blocking_send(pack_native_packet(cfg.codec, au, pose, requested, prepack.as_ref()))
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

#[cfg(native_qsv)]
fn encode_native(
    cfg: VideoEncoderConfig,
    mut raw: mpsc::Receiver<Job>,
    encoded: mpsc::Sender<Packet>,
    stop: watch::Receiver<bool>,
    eye: usize,
    dmabuf_failed: Arc<AtomicBool>,
    prepack: Option<(VideoPacketFormat, Arc<VrTrackingHub>)>,
) -> Result<()> {
    use std::os::fd::AsRawFd;
    let mut encoder = crate::desktop::VrQsv::open(&cfg)?;
    let mut poses = PoseQueue::default();
    let mut bound_gen: Option<u32> = None;
    let mut logged_dmabuf = false;
    // This is a blocking worker. Dropping the generation closes both channels,
    // including a blocked output send. The codec never crosses threads.
    while let Some((frame, (pose, force))) = raw.blocking_recv() {
        if *stop.borrow() {
            break;
        }
        let idr = force || poses.next % i64::from(cfg.gop.max(1)) == 0;
        poses.push(pose, idr)?;
        let packet = match frame {
            RawEyeFrame::Dmabuf { set, slot, lease } => {
                if bound_gen != Some(set.generation) {
                    let eye_w = set.width / 2;
                    let is_nv12 = set.drm_fourcc == crate::vr::steamvr_bridge::DRM_FORMAT_NV12;
                    let crop = if eye == 0 {
                        (0, 0, eye_w, set.height)
                    } else {
                        (eye_w, 0, eye_w, set.height)
                    };
                    for s in 0..crate::vr::steamvr_bridge::DMABUF_SLOTS {
                        let res = if is_nv12 {
                            let eye_offset = if eye == 0 {
                                0
                            } else {
                                set.strides[s].saturating_mul(set.height).saturating_mul(3) / 2
                            };
                            encoder.bind_dmabuf_nv12_slot(
                                s,
                                set.fds[s].as_raw_fd(),
                                eye_w,
                                set.height,
                                set.strides[s],
                                eye_offset,
                                set.sizes[s],
                            )
                        } else {
                            encoder.bind_dmabuf_slot(
                                s,
                                set.fds[s].as_raw_fd(),
                                set.width,
                                set.height,
                                set.strides[s],
                                set.drm_fourcc,
                                set.modifier,
                                crop,
                            )
                        };
                        if let Err(err) = res {
                            lease.mark_failed();
                            dmabuf_failed.store(true, Ordering::Release);
                            return Err(err);
                        }
                    }
                    bound_gen = Some(set.generation);
                }
                let mut lease_slot = Some(lease);
                let encoded_res = encoder.encode_dmabuf_slot(slot, idr, || {
                    // VA VPP completed and fenced; release the shared DMA-BUF slot
                    // while QSV encodes the private NV12 surface.
                    drop(lease_slot.take());
                });
                match encoded_res {
                    Ok(opt) => {
                        if !logged_dmabuf {
                            logged_dmabuf = true;
                            tracing::info!(
                                eye,
                                width = set.width,
                                height = set.height,
                                fourcc = format_args!("{:#x}", set.drm_fourcc),
                                "Zero-copy DMA-BUF -> VA VPP -> Native QSV VR eye active"
                            );
                        }
                        opt
                    }
                    Err(err) => {
                        if let Some(l) = lease_slot.take() {
                            l.mark_failed();
                            dmabuf_failed.store(true, Ordering::Release);
                        }
                        return Err(err);
                    }
                }
            }
            RawEyeFrame::Shm(rgb) => {
                bound_gen = None;
                encoder.encode(&rgb, idr)?
            }
        };
        let Some((pts, au)) = packet else {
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
            .blocking_send(pack_native_packet(cfg.codec, au, pose, requested, prepack.as_ref()))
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
    dmabuf_failed: Arc<AtomicBool>,
    dmabuf_stop: watch::Sender<bool>,
    wire: Arc<std::sync::Mutex<super::StereoWire>>,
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
                pair.map(|(wire, _)| wire)
            } else {
                let now = now_ms();
                pair.map(|(au, meta)| package_shm_eye(format, &hub, meta, au, now))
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
                sender.try_send_stereo_pair((channels[0], l), (channels[1], r), joint, fps)
            })
        },
    ));
}

/// Drop already-buffered stale unencoded raw pairs so the worker always encodes
/// the newest capture. Never drops anything after encoding started.
async fn drain_to_newest_pair(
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
async fn run(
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
    mut queue: impl FnMut([u8; 2], [(Bytes, FramePoseMeta); 2], bool, bool) -> bool,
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
                    // Either submit both or drop both before encoding.
                    if lm.frame_index == rm.frame_index
                        && let (Ok(lp), Ok(rp)) = (l.input.try_reserve(), r.input.try_reserve()) {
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
                _ => is_vr_encoded_keyframe(cfg.codec, &la) && is_vr_encoded_keyframe(cfg.codec, &ra),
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

    #[test]
    fn shm_pool_preserves_inflight_ownership_and_bounds_free_buffers() {
        let pool = Arc::new(ShmBufferPool::default());
        let mut first = pool.acquire();
        first.bytes_mut().resize(64, 17);
        let ptr = first.as_ptr();
        let mut second = pool.acquire();
        second.bytes_mut().resize(64, 29);
        assert_ne!(first.as_ptr(), second.as_ptr());
        assert!(first.iter().all(|&b| b == 17));
        drop(first);
        let mut reused = pool.acquire();
        assert_eq!(reused.as_ptr(), ptr);
        reused.bytes_mut().fill(3);
        assert!(second.iter().all(|&b| b == 29));
        let mut third = pool.acquire();
        third.bytes_mut().resize(64, 5);
        drop(second);
        drop(reused);
        drop(third);
        assert_eq!(pool.free.lock().unwrap().len(), 2);
        let mut taken = pool.acquire();
        taken.bytes_mut().resize(128, 0);
        assert_eq!(taken.len(), 128);
    }

    #[test]
    fn raw_pair_reservation_is_all_or_nothing() {
        let (lt, mut lr) = mpsc::channel::<u32>(1);
        let (rt, mut rr) = mpsc::channel::<u32>(1);
        rt.try_send(9).unwrap();
        assert!(reserve_raw_pair(&lt, &rt).is_none());
        assert_eq!(lt.capacity(), 1);
        assert!(lr.try_recv().is_err());
        assert_eq!(rr.try_recv().unwrap(), 9);
        let (l, r) = reserve_raw_pair(&lt, &rt).unwrap();
        assert_eq!((lt.capacity(), rt.capacity()), (0, 0));
        l.send(10);
        r.send(10);
        assert_eq!((lr.try_recv().unwrap(), rr.try_recv().unwrap()), (10, 10));
        let permits = reserve_raw_pair(&lt, &rt).unwrap();
        drop(permits);
        assert_eq!((lt.capacity(), rt.capacity()), (1, 1));
    }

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
            qsv_low_power: false,
            ..Default::default()
        }
    }

    #[test]
    fn native_requires_enabled_and_resolved_sdr_qsv() {
        let mut cfg = config();
        assert!(!eligible(&cfg, false));
        assert_eq!(eligible(&cfg, true), cfg!(native_qsv));
        cfg.bit_depth_10 = true;
        assert!(!eligible(&cfg, true));
        cfg.bit_depth_10 = false;
        cfg.codec = VideoCodecType::KAv1;
        assert!(!eligible(&cfg, true));
        cfg.codec = VideoCodecType::KH264;
        assert_eq!(eligible(&cfg, true), cfg!(native_qsv));
        cfg.backend = EncoderBackend::Vpl;
        assert_eq!(eligible(&cfg, true), cfg!(native_vpl));
        cfg.codec = VideoCodecType::KH265;
        assert_eq!(eligible(&cfg, true), cfg!(native_vpl));
        cfg.codec = VideoCodecType::KAv1;
        assert_eq!(eligible(&cfg, true), cfg!(native_vpl));
        cfg.backend = EncoderBackend::Nvenc;
        assert!(!eligible(&cfg, true));
        cfg.backend = EncoderBackend::Qsv;
        cfg.device = None;
        assert!(!eligible(&cfg, true));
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
        let (dmabuf_stop, _dmabuf_stop_rx) = watch::channel(false);
        let task = tokio::spawn(run(
            Backend::Native,
            config(),
            [lr, rr],
            [0, 1].map(|_| mpsc::channel(1).1),
            stop_rx,
            rate_rx,
            [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
            Arc::new(AtomicBool::new(false)),
            dmabuf_stop,
            move |backend, _, _, _, _, _| {
                let (input, raw) = mpsc::channel(1);
                let (tx, output) = mpsc::channel(8);
                let (hang, done) = tokio::sync::oneshot::channel();
                workers.send((backend, tx, raw, hang)).unwrap();
                Worker {
                    input,
                    output,
                    done: Some(done),
                    prepackaged: false,
                }
            },
            |_| {},
            move |_, [(_, lm), (_, rm)], joint, _| {
                output
                    .send((lm.frame_index, rm.frame_index, joint))
                    .unwrap();
                true
            },
        ));
        let feeder = tokio::spawn(async move {
            for i in 1.. {
                if l.send((RawEyeFrame::Shm(vec![0; 4].into()), meta(i))).await.is_err()
                    || r.send((RawEyeFrame::Shm(vec![0; 4].into()), meta(i))).await.is_err()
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
            capture_ms: 1,
            captured_at: None,
            gaze: [0.5, 0.5],
        }
    }

    #[tokio::test]
    async fn drain_to_newest_pair_drops_stale_unencoded_frames_and_returns_buffers_to_pool() {
        let pool = Arc::new(ShmBufferPool::default());
        let (lt, mut lr) = mpsc::channel::<Raw>(3);
        let (rt, mut rr) = mpsc::channel::<Raw>(3);
        for i in 1..=3u32 {
            let mut lbuf = pool.acquire();
            let mut rbuf = pool.acquire();
            lbuf.bytes_mut().resize(16, i as u8);
            rbuf.bytes_mut().resize(16, i as u8);
            let (lp, rp) = reserve_raw_pair(&lt, &rt).unwrap();
            lp.send((RawEyeFrame::Shm(lbuf), meta(i)));
            rp.send((RawEyeFrame::Shm(rbuf), meta(i)));
        }
        let first = (lr.recv().await.unwrap(), rr.recv().await.unwrap());
        let (((l_frame, lm), (r_frame, rm)), dropped) =
            drain_to_newest_pair(first, &mut lr, &mut rr)
                .await
                .unwrap();
        assert_eq!(dropped, 2);
        assert_eq!((lm.frame_index, rm.frame_index), (3, 3));
        assert!(matches!(l_frame, RawEyeFrame::Shm(ref b) if b[0] == 3));
        assert!(matches!(r_frame, RawEyeFrame::Shm(ref b) if b[0] == 3));
        // Dropped stale frames returned their buffers to the bounded pool (cap 2).
        assert_eq!(pool.free.lock().unwrap().len(), 2);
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
        let (dmabuf_stop, _dmabuf_stop_rx) = watch::channel(false);
        let task = tokio::spawn(run(
            Backend::Native,
            config(),
            [raw_rx, raw_rx2],
            [0, 1].map(|_| mpsc::channel(1).1),
            stop_rx,
            rate_rx,
            [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
            Arc::new(AtomicBool::new(false)),
            dmabuf_stop,
            move |backend, _, cancelled, _, eye, _| {
                let (input, raw) = mpsc::channel(1);
                let (tx, output) = mpsc::channel(8);
                workers.send((backend, eye, tx, cancelled, raw)).unwrap();
                Worker {
                    input,
                    output,
                    done: None,
                    prepackaged: false,
                }
            },
            |channels| assert_eq!(channels, [5, 7]),
            move |channels, [(_, l), (_, r)], joint, _| {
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
        let (dmabuf_stop, _dmabuf_stop_rx) = watch::channel(false);
        let task = tokio::spawn(run(
            Backend::Native,
            cfg,
            [lr, rr],
            [0, 1].map(|_| mpsc::channel(1).1),
            stop_rx,
            rate_rx,
            [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
            Arc::new(AtomicBool::new(false)),
            dmabuf_stop,
            move |backend, cfg, stop, rate, eye, dmabuf_failed| {
                start(backend, cfg, stop, rate, eye, dmabuf_failed, None)
            },
            |_| {},
            move |_, [(_, lm), (_, rm)], joint, _| {
                output
                    .send((lm.frame_index, rm.frame_index, joint))
                    .unwrap();
                true
            },
        ));
        let pool = Arc::new(ShmBufferPool::default());
        let input = tokio::spawn(async move {
            for i in 1.. {
                let mut left = pool.acquire();
                let mut right = pool.acquire();
                left.bytes_mut().resize(256 * 256 * 4, 80);
                right.bytes_mut().resize(256 * 256 * 4, 140);
                // Reused slots might previously have belonged to the other eye.
                left.bytes_mut().fill(80);
                right.bytes_mut().fill(140);
                if l.send((RawEyeFrame::Shm(left), meta(i))).await.is_err()
                    || r.send((RawEyeFrame::Shm(right), meta(i))).await.is_err()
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

    #[tokio::test]
    async fn dmabuf_failure_retries_native_shm_once_before_escalating() {
        let (stop, stop_rx) = watch::channel(false);
        let (_rate, rate_rx) = watch::channel(config().bitrate_kbps);
        let (_raw_l, lr) = mpsc::channel(1);
        let (_raw_r, rr) = mpsc::channel(1);
        let (workers, mut launched) = mpsc::unbounded_channel();
        let dmabuf_failed = Arc::new(AtomicBool::new(false));
        let (dmabuf_stop, dmabuf_stop_rx) = watch::channel(false);
        let task = tokio::spawn(run(
            Backend::Native,
            config(),
            [lr, rr],
            [0, 1].map(|_| mpsc::channel(1).1),
            stop_rx,
            rate_rx,
            [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
            Arc::clone(&dmabuf_failed),
            dmabuf_stop,
            move |backend, _, _, _, _, failed| {
                let (input, raw) = mpsc::channel(1);
                let (tx, output) = mpsc::channel(8);
                workers.send((backend, tx, raw, failed)).unwrap();
                Worker {
                    input,
                    output,
                    done: None,
                    prepackaged: false,
                }
            },
            |_| {},
            |_, _, _, _| true,
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            // Generation 1: Native DMA-BUF fails -> sets dmabuf_failed -> retries Native (SHM)
            let (a, tx_l, _rl, flag) = launched.recv().await.unwrap();
            let (b, tx_r, _rr, _) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Native; 2]);
            assert!(!*dmabuf_stop_rx.borrow());
            flag.store(true, Ordering::Release);
            drop((tx_l, tx_r));

            // Generation 2: Native SHM is tried with dmabuf_stop == true
            let (a, tx_l, _rl, _) = launched.recv().await.unwrap();
            let (b, tx_r, _rr, _) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Native; 2]);
            assert!(*dmabuf_stop_rx.borrow());
            drop((tx_l, tx_r));

            // Generation 3: escalates to Ffmpeg (does not loop on Native)
            let (a, _, _rl, _) = launched.recv().await.unwrap();
            let (b, _, _rr, _) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Ffmpeg; 2]);
            stop.send_replace(true);
            task.await.unwrap();
        })
        .await
        .expect("DMA-BUF -> native SHM -> FFmpeg fallback failed");
    }

    #[tokio::test]
    async fn low_power_fault_retries_standard_native_qsv_once() {
        let (stop, stop_rx) = watch::channel(false);
        let (_rate, rate_rx) = watch::channel(config().bitrate_kbps);
        let (_raw_l, lr) = mpsc::channel(1);
        let (_raw_r, rr) = mpsc::channel(1);
        let (workers, mut launched) = mpsc::unbounded_channel();
        let (dmabuf_stop, _dmabuf_stop_rx) = watch::channel(false);
        let mut cfg = config();
        cfg.qsv_low_power = true;
        let task = tokio::spawn(run(
            Backend::Native,
            cfg,
            [lr, rr],
            [0, 1].map(|_| mpsc::channel(1).1),
            stop_rx,
            rate_rx,
            [5, 7].map(|c| Arc::new(AtomicU8::new(c))),
            Arc::new(AtomicBool::new(false)),
            dmabuf_stop,
            move |backend, cfg, _, _, _, _| {
                let (input, raw) = mpsc::channel(1);
                let (tx, output) = mpsc::channel(8);
                workers.send((backend, cfg.qsv_low_power, tx, raw)).unwrap();
                Worker {
                    input,
                    output,
                    done: None,
                    prepackaged: false,
                }
            },
            |_| {},
            |_, _, _, _| true,
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            let (a, lp_a, tx_l, _rl) = launched.recv().await.unwrap();
            let (b, lp_b, tx_r, _rr) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Native; 2]);
            assert_eq!([lp_a, lp_b], [true, true]);
            drop((tx_l, tx_r));

            let (a, lp_a, tx_l, _rl) = launched.recv().await.unwrap();
            let (b, lp_b, tx_r, _rr) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Native; 2]);
            assert_eq!([lp_a, lp_b], [false, false]);
            drop((tx_l, tx_r));

            let (a, _, _, _rl) = launched.recv().await.unwrap();
            let (b, _, _, _rr) = launched.recv().await.unwrap();
            assert_eq!([a, b], [Backend::Ffmpeg; 2]);
            stop.send_replace(true);
            task.await.unwrap();
        })
        .await
        .expect("low_power -> standard QSV -> FFmpeg fallback failed");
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
