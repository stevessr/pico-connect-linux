//! Paired SHM pipeline for FFmpeg and opt-in TCP native QSV. Each generation owns two encoders,
//! their raw/encoded queues and a fresh reference gate. No worker can switch
//! the backend of a single eye.
mod native;
mod pipeline;
#[cfg(test)]
mod tests;

pub(super) use pipeline::spawn;
#[cfg(test)]
use native::{PoseQueue, pack_native_packet};
#[cfg(test)]
use pipeline::{OutputRx, Progress, Worker, drain_to_newest_pair, run, start};

use super::{EyePacket, FramePoseMeta};
use crate::{
    media::encoder::{EncoderBackend, VideoEncoderConfig, is_vr_keyframe_au},
    proto::ps_rpc::video_codec_config::VideoCodecType,
};
use bytes::Bytes;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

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

/// Bounded pool of reusable stereo eye buffers; in-flight ownership remains
/// with its encoder/pipe. Contention never blocks capture or a worker.
/// Oversized buffers are dropped on downscale instead of retaining stale capacity.
const SHM_POOL_FREE_CAP: usize = 8;

#[derive(Default)]
pub(super) struct ShmBufferPool {
    free: Mutex<Vec<Vec<u8>>>,
    max_bytes: std::sync::atomic::AtomicUsize,
}

impl ShmBufferPool {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn acquire(self: &Arc<Self>) -> ShmEyeBuffer {
        let bytes = self.free.try_lock().ok().and_then(|mut free| free.pop()).unwrap_or_default();
        ShmEyeBuffer { bytes, pool: Some(Arc::clone(self)) }
    }

    pub(super) fn acquire_for(self: &Arc<Self>, target_bytes: usize) -> ShmEyeBuffer {
        let max_keep = target_bytes.saturating_add(target_bytes / 4);
        let prev = self
            .max_bytes
            .swap(target_bytes, std::sync::atomic::Ordering::Relaxed);
        let bytes = if let Ok(mut free) = self.free.try_lock() {
            if prev != 0 && target_bytes < prev {
                free.retain(|b| b.capacity() <= max_keep);
            }
            free.pop().filter(|b| target_bytes == 0 || b.capacity() <= max_keep)
        } else {
            None
        }
        .unwrap_or_default();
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
            && self.bytes.capacity() <= self.bytes.len().saturating_mul(2)
        {
            let target = pool.max_bytes.load(std::sync::atomic::Ordering::Relaxed);
            if target != 0 && self.bytes.capacity() > target.saturating_add(target / 4) {
                return;
            }
            if let Ok(mut free) = pool.free.try_lock()
                && free.len() < SHM_POOL_FREE_CAP
            {
                free.push(std::mem::take(&mut self.bytes));
            }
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

pub(super) const VR_AU_SLAB_BYTES: usize = 1024 * 1024;

type Raw = (RawEyeFrame, FramePoseMeta);
type Job = (RawEyeFrame, (FramePoseMeta, bool));
type NativePacket = (EyePacket, Option<(FramePoseMeta, bool)>);
type FfmpegPacket = (Bytes, Option<(FramePoseMeta, bool)>);

// An unreturning VA call cannot safely be cancelled. Do not turn repeated
// reconnects into an unbounded number of driver threads or block Tokio shutdown.
static NATIVE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

#[inline]
fn is_vr_encoded_keyframe(codec: VideoCodecType, au: &[u8]) -> bool {
    if codec == VideoCodecType::KAv1 {
        crate::media::encoder::is_desktop_keyframe_au(codec, au)
    } else {
        is_vr_keyframe_au(codec, au)
    }
}
