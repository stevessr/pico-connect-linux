//! Per-eye RGB0 worker. Native QSV remains opt-in and shares a session-wide
//! fallback latch so a broken device cannot leave one eye retrying forever.
use crate::media::encoder::{VideoEncoderConfig, spawn_rate_controlled_encoder};
use bytes::Bytes;
use std::sync::{Arc, atomic::AtomicBool};
use tokio::sync::{mpsc, watch};

pub(super) struct ShmEye<M> {
    pub eye: &'static str,
    pub cfg: VideoEncoderConfig,
    pub raw: mpsc::Receiver<(Vec<u8>, M)>,
    pub encoded: mpsc::Sender<(Bytes, Option<M>)>,
    pub keyframes: mpsc::Receiver<()>,
    pub stop: watch::Receiver<bool>,
    pub rate: watch::Receiver<u32>,
    pub failed: Arc<AtomicBool>,
}

#[cfg(any(native_qsv, test))]
fn eligible(cfg: &VideoEncoderConfig, enabled: bool) -> bool {
    use crate::{
        media::encoder::EncoderBackend, proto::ps_rpc::video_codec_config::VideoCodecType,
    };
    enabled
        && cfg.backend == EncoderBackend::Qsv
        && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
        && !cfg.bit_depth_10
        && cfg
            .device
            .as_deref()
            .and_then(|node| node.strip_prefix("/dev/dri/renderD"))
            .is_some_and(|node| !node.is_empty() && node.bytes().all(|b| b.is_ascii_digit()))
}

impl<M: Send + Sync + 'static> ShmEye<M> {
    pub fn spawn(self) {
        let requested = std::env::var_os("PICO_VR_NATIVE_QSV").is_some_and(|v| v == "1");
        #[cfg(native_qsv)]
        if eligible(&self.cfg, requested) {
            self.spawn_native();
            return;
        }
        if requested && !self.failed.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(
                eye = self.eye,
                built = cfg!(native_qsv),
                "Native VR QSV unavailable; using FFmpeg (requires 8-bit QSV and a render node)"
            );
        }
        self.ffmpeg();
    }

    fn ffmpeg(self) {
        spawn_rate_controlled_encoder(
            self.cfg,
            "rgb0",
            self.raw,
            self.encoded,
            self.keyframes,
            self.stop,
            self.rate,
        );
    }

    #[cfg(native_qsv)]
    fn spawn_native(mut self) {
        tokio::task::spawn_blocking(move || {
            // The codec and its VA objects remain on this worker, not async I/O threads.
            if let Err(err) = tokio::runtime::Handle::current().block_on(self.run_native()) {
                self.failed
                    .store(true, std::sync::atomic::Ordering::Release);
                tracing::warn!(eye = self.eye, %err, "VR QSV falling back to FFmpeg");
                self.ffmpeg();
            }
        });
    }

    #[cfg(native_qsv)]
    async fn run_native(&mut self) -> anyhow::Result<()> {
        use crate::{
            desktop::VrQsv,
            media::encoder::{annexb_is_keyframe, find_start_code},
        };
        use anyhow::ensure;
        use std::sync::atomic::Ordering;

        ensure!(!self.failed.load(Ordering::Acquire), "other eye failed");
        let mut encoder = VrQsv::open(&self.cfg)?;
        let mut poses = PoseQueue::default();
        let mut need_idr = true;
        let mut first = true;
        while !*self.stop.borrow() && !self.encoded.is_closed() {
            let (rgb, pose) = tokio::select! {
                _ = self.stop.changed() => break,
                _ = self.encoded.closed() => break,
                item = self.raw.recv() => match item { Some(item) => item, None => break },
            };
            ensure!(!self.failed.load(Ordering::Acquire), "other eye failed");
            let rate = *self.rate.borrow_and_update();
            if self.cfg.bitrate_kbps != rate {
                // Same coalesced stereo ABR clock as FFmpeg. Reopen on rate
                // changes only; HMD requests set forced_idr without restarting.
                self.cfg.bitrate_kbps = rate;
                drop(encoder);
                encoder = VrQsv::open(&self.cfg)?;
                poses = PoseQueue::default();
                need_idr = true;
            }
            for _ in 0..self.keyframes.len() {
                need_idr |= self.keyframes.try_recv().is_ok();
            }
            let idr = need_idr || poses.next % i64::from(self.cfg.gop.max(1)) == 0;
            poses.push(pose, idr)?;
            need_idr = false;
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
                    annexb_is_keyframe(self.cfg.codec, au) == Some(true),
                    "missing forced IDR"
                );
            }
            // Copy only the compressed packet before libavcodec reuses its buffer.
            // Backpressure must not orphan references on the way to the packetizer.
            tokio::select! {
                _ = self.stop.changed() => break,
                sent = self.encoded.send((Bytes::copy_from_slice(au), Some(pose))) => {
                    if sent.is_err() { break; }
                }
            }
            if first {
                first = false;
                tracing::info!(eye = self.eye, node = ?self.cfg.device, pts, bytes = au.len(),
                    "Native VR QSV: first complete AVPacket from SHM RGB0 via VA VPP");
            }
        }
        Ok(())
    }
}

// No B-frames: one ordered AVPacket per submitted picture. Reject missing
// PTS, reordering and excess delay rather than inventing a pose for a packet.
#[cfg(any(native_qsv, test))]
struct PoseQueue<M> {
    next: i64,
    pending: std::collections::VecDeque<(i64, M, bool)>,
}

#[cfg(any(native_qsv, test))]
impl<M> Default for PoseQueue<M> {
    fn default() -> Self {
        Self {
            next: 0,
            pending: Default::default(),
        }
    }
}

#[cfg(any(native_qsv, test))]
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
        assert!(!eligible(&cfg, false));
        assert!(eligible(&cfg, true));
        cfg.bit_depth_10 = true;
        assert!(!eligible(&cfg, true));
        cfg.bit_depth_10 = false;
        cfg.codec = VideoCodecType::KAv1;
        assert!(!eligible(&cfg, true));
        cfg.codec = VideoCodecType::KH264;
        assert!(eligible(&cfg, true));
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

    #[cfg(native_qsv)]
    #[tokio::test]
    #[ignore = "requires FFmpeg with libx265"]
    async fn invalid_qsv_node_falls_back_to_ffmpeg_with_a_fresh_idr() {
        let cfg = config();
        let failed = Arc::new(AtomicBool::new(false));
        let (raw, rx) = mpsc::channel(2);
        let (encoded, mut output) = mpsc::channel(2);
        let (_kf, keyframes) = mpsc::channel(1);
        let (stop_tx, stop) = watch::channel(false);
        let (_rate, rate) = watch::channel(cfg.bitrate_kbps);
        ShmEye {
            eye: "test",
            cfg,
            failed: failed.clone(),
            raw: rx,
            encoded,
            keyframes,
            stop,
            rate,
        }
        .spawn_native();
        // Stay live through both failed hardware opens, as the SHM producer does.
        // Dropping raw ends the FFmpeg worker before its pipelined output drains.
        let input = tokio::spawn(async move {
            for i in 0.. {
                if raw.send((vec![80; 256 * 256 * 4], i)).await.is_err() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let (au, pose) = tokio::time::timeout(std::time::Duration::from_secs(8), output.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(failed.load(std::sync::atomic::Ordering::Acquire));
        assert!(pose.is_some());
        assert!(crate::media::encoder::is_vr_keyframe_au(
            VideoCodecType::KH265,
            &au
        ));
        stop_tx.send_replace(true);
        tokio::time::timeout(std::time::Duration::from_secs(2), input)
            .await
            .unwrap()
            .unwrap();
    }

    #[cfg(native_qsv)]
    #[test]
    #[ignore = "requires an Intel GPU with two HEVC Main QSV sessions"]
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
