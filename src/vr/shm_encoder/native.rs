#[cfg(any(native_qsv, native_vpl, native_svt_hevc, test))]
use super::super::{EyePacket, FramePoseMeta, VrTrackingHub, now_ms, package_shm_eye_parts};
#[cfg(any(native_qsv, native_vpl, native_svt_hevc))]
use super::{Job, RawEyeFrame};
#[cfg(any(native_qsv, native_vpl, native_svt_hevc, test))]
use super::{NativePacket, is_vr_encoded_keyframe};
#[cfg(any(native_qsv, native_vpl))]
use crate::media::encoder::annexb_is_keyframe;
#[cfg(any(native_qsv, native_vpl, native_svt_hevc))]
use crate::media::encoder::{VideoEncoderConfig, find_start_code};
#[cfg(any(native_qsv, native_vpl, native_svt_hevc, test))]
use crate::{
    media::dynamic_packet::VideoPacketFormat,
    proto::ps_rpc::video_codec_config::VideoCodecType,
};
#[cfg(any(native_qsv, native_vpl, native_svt_hevc))]
use anyhow::{Result, ensure};
#[cfg(any(native_qsv, native_vpl, native_svt_hevc, test))]
use bytes::{BufMut, Bytes, BytesMut};
#[cfg(any(native_qsv, native_vpl, native_svt_hevc, test))]
use std::sync::Arc;
#[cfg(any(native_qsv, native_vpl))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(native_qsv, native_vpl, native_svt_hevc))]
use tokio::sync::{mpsc, watch};

#[cfg(any(native_qsv, native_vpl, native_svt_hevc, test))]
#[inline]
pub(super) fn copy_au_into_slab(slab: &mut BytesMut, au: &[u8]) -> Bytes {
    if au.len() > super::VR_AU_SLAB_BYTES {
        return Bytes::copy_from_slice(au);
    }
    slab.clear();
    if slab.capacity() < au.len() {
        slab.reserve(super::VR_AU_SLAB_BYTES);
    }
    slab.put_slice(au);
    slab.split().freeze()
}

#[cfg(any(native_qsv, native_vpl, native_svt_hevc, test))]
#[inline]
pub(super) fn pack_native_packet(
    slab: &mut BytesMut,
    codec: VideoCodecType,
    au: &[u8],
    pose: FramePoseMeta,
    requested: bool,
    prepack: Option<&(VideoPacketFormat, Arc<VrTrackingHub>)>,
) -> NativePacket {
    let payload = copy_au_into_slab(slab, au);
    match prepack {
        Some((format, hub)) => {
            let is_kf = is_vr_encoded_keyframe(codec, au);
            let eye = package_shm_eye_parts(*format, hub, pose, payload, now_ms());
            (eye, Some((pose, is_kf)))
        }
        None => (EyePacket::unprefixed(payload), Some((pose, requested))),
    }
}

#[cfg(native_svt_hevc)]
pub(super) fn encode_native_svt_hevc(
    cfg: VideoEncoderConfig,
    mut raw: mpsc::Receiver<Job>,
    encoded: mpsc::Sender<NativePacket>,
    stop: watch::Receiver<bool>,
    _eye: usize,
    prepack: Option<(VideoPacketFormat, Arc<VrTrackingHub>)>,
) -> Result<()> {
    let mut encoder = crate::desktop::VrSvtHevc::open(&cfg)?;
    let mut poses = PoseQueue::default();
    let mut pkt_slab = BytesMut::with_capacity(super::VR_AU_SLAB_BYTES);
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
            .blocking_send(pack_native_packet(
                &mut pkt_slab,
                cfg.codec,
                au,
                pose,
                requested,
                prepack.as_ref(),
            ))
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

#[cfg(native_vpl)]
pub(super) fn encode_native_vpl(
    cfg: VideoEncoderConfig,
    mut raw: mpsc::Receiver<Job>,
    encoded: mpsc::Sender<NativePacket>,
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
    let mut pkt_slab = BytesMut::with_capacity(super::VR_AU_SLAB_BYTES);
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
            .blocking_send(pack_native_packet(
                &mut pkt_slab,
                cfg.codec,
                au,
                pose,
                requested,
                prepack.as_ref(),
            ))
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

#[cfg(native_qsv)]
pub(super) fn encode_native(
    cfg: VideoEncoderConfig,
    mut raw: mpsc::Receiver<Job>,
    encoded: mpsc::Sender<NativePacket>,
    stop: watch::Receiver<bool>,
    eye: usize,
    dmabuf_failed: Arc<AtomicBool>,
    prepack: Option<(VideoPacketFormat, Arc<VrTrackingHub>)>,
) -> Result<()> {
    use std::os::fd::AsRawFd;
    let mut encoder = crate::desktop::VrQsv::open(&cfg)?;
    let mut poses = PoseQueue::default();
    let mut pkt_slab = BytesMut::with_capacity(super::VR_AU_SLAB_BYTES);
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
            .blocking_send(pack_native_packet(
                &mut pkt_slab,
                cfg.codec,
                au,
                pose,
                requested,
                prepack.as_ref(),
            ))
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

// No B-frames: one ordered AVPacket per submitted picture. Reject missing
// PTS, reordering and excess delay rather than inventing a pose for a packet.
pub(super) struct PoseQueue<M> {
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
    pub(super) fn push(&mut self, pose: M, idr: bool) -> anyhow::Result<()> {
        anyhow::ensure!(self.pending.len() < 8, "QSV encoder stalled");
        self.pending.push_back((self.next, pose, idr));
        self.next += 1;
        Ok(())
    }

    pub(super) fn take(&mut self, pts: i64) -> anyhow::Result<(M, bool)> {
        let Some((expected, pose, idr)) = self.pending.pop_front() else {
            anyhow::bail!("unexpected QSV packet");
        };
        anyhow::ensure!(pts == expected, "QSV packet PTS {pts}, expected {expected}");
        Ok((pose, idr))
    }
}
