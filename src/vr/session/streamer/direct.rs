use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use bytes::{Buf, BytesMut};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::super::hub::VrTrackingHub;
use super::super::types::now_ns;
use super::wire::{
    DriverOrder, EncodedStereoGate, EyePacket, StereoWire, encoded_eye_header_prefix,
};
use crate::media::dynamic_packet::{PoseHeader, VideoPacketFormat};
use crate::transport::tcp::PeerSender;
use crate::vr::steamvr_bridge::{ENCODED_MAGIC, EncodedEyePacketHeader, encoded_socket_path};

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_direct_receiver(
    left_channel: Arc<AtomicU8>,
    right_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    fps: u32,
    hub: Arc<VrTrackingHub>,
    sender: PeerSender,
    encoded_path: Option<PathBuf>,
    wire: Arc<std::sync::Mutex<StereoWire>>,
    fb_stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
) {
    let lch = left_channel;
    let rch = right_channel;
    let hub_c = Arc::clone(&hub);
    let sender_c = sender;
    let wire_c = wire;
    let direct_stop = stop_rx.clone();
    let fb_stop_tx_c = fb_stop_tx;
    hub.spawn_encoded_receiver(encoded_path.unwrap_or_else(encoded_socket_path), stop_rx, move |listener| async move {
        let mut logged_first_pair = false;
        let mut stat_admitted = 0_u64;
        let mut logged_unbound = false;
        let mut stat_frames_l: u64 = 0;
        let mut stat_bytes_l: u64 = 0;
        let mut last_stat_at = Instant::now();

        while let Ok((mut stream, _)) = listener.accept().await {
            info!("{}", crate::i18n::tr("driver_pico_linux.so connected to vr-encoded.sock (zero-copy NVENC active!)", "driver_pico_linux.so 已连接到 vr-encoded.sock（零拷贝 NVENC 已激活！）"));
            hub_c.request_vr_keyframe();
            let mut gate = EncodedStereoGate {
                requested_at: Some(Instant::now()), ..Default::default()
            };
            let mut order = DriverOrder::default();
            let mut pending_left = None::<(EncodedEyePacketHeader, [u8; 2], EyePacket)>;
            const RX_SLAB_INIT_BYTES: usize = 1024 * 1024;
            const RX_SLAB_REPLENISH_THRESHOLD: usize = 512 * 1024;
            let mut rx_slab = BytesMut::with_capacity(RX_SLAB_INIT_BYTES);
            const HDR_LEN: usize = std::mem::size_of::<EncodedEyePacketHeader>();

            loop {
                if pending_left.is_none()
                    && rx_slab.is_empty()
                    && rx_slab.capacity() < RX_SLAB_REPLENISH_THRESHOLD
                {
                    rx_slab = BytesMut::with_capacity(RX_SLAB_INIT_BYTES);
                }
                if ensure_bytes_mut(&mut stream, &mut rx_slab, HDR_LEN)
                    .await
                    .is_err()
                {
                    break;
                }
                let hdr: EncodedEyePacketHeader =
                    unsafe { std::ptr::read_unaligned(rx_slab.as_ptr() as *const _) };
                rx_slab.advance(HDR_LEN);
                if hdr.magic != ENCODED_MAGIC
                    || hdr.eye != u32::from(pending_left.is_some())
                    || hdr.payload_len == 0
                    || hdr.payload_len > 16 * 1024 * 1024
                {
                    warn!(magic = format_args!("{:#x}", hdr.magic), len = hdr.payload_len, "{}", crate::i18n::tr("invalid vr-encoded.sock header", "无效的 vr-encoded.sock 帧头"));
                    break;
                }
                let payload_len = hdr.payload_len as usize;
                let channels = [lch.load(Ordering::Acquire), rch.load(Ordering::Acquire)];
                let pose = PoseHeader {
                    orientation: hdr.orientation,
                    position: hdr.position,
                };
                let pose_ts = if hdr.pose_ts_ns > 0 {
                    hdr.pose_ts_ns
                } else {
                    now_ns()
                };
                let cap_ts = if hdr.capture_ts_ns > 0 {
                    hdr.capture_ts_ns
                } else {
                    now_ns()
                };

                let prefix = encoded_eye_header_prefix(
                    package_type,
                    &hub_c,
                    &hdr,
                    pose,
                    pose_ts,
                    cap_ts,
                );
                if ensure_bytes_mut(&mut stream, &mut rx_slab, payload_len)
                    .await
                    .is_err()
                {
                    break;
                }
                let pkt = EyePacket::with_prefix(prefix, rx_slab.split_to(payload_len).freeze());

                if hdr.eye == 0 {
                    pending_left = Some((hdr, channels, pkt));
                    continue;
                }
                // SendEncodedStereoLocked writes L then R for one index.
                // Never publish a partial pair, including at Unix EOF.
                let Some((left, bound, left_pkt)) = pending_left.take() else { break };
                if left.frame_index != hdr.frame_index || left.codec != hdr.codec
                    || left.width != hdr.width || left.height != hdr.height
                {
                    warn!("vr-encoded.sock stereo metadata mismatch");
                    break;
                }
                if channels.contains(&0) && !logged_unbound {
                    logged_unbound = true;
                    debug!("{}", crate::i18n::tr("dropping VR frames until the HMD binds the eye streams (SetStreamingSessionParamResponse)", "头显绑定双眼视频流前暂时丢弃 VR 帧（SetStreamingSessionParamResponse）"));
                }
                let joint_idr = (left.flags & hdr.flags & 1) != 0;
                let queued = order.accept(hdr.frame_index, joint_idr)
                    && gate.admit(bound, channels, joint_idr)
                    && {
                        let mut wire = wire_c.lock().unwrap();
                        let switching = !wire.direct;
                        if *direct_stop.borrow() || direct_stop.has_changed().is_err() { return; }
                        let ok = channels == [lch.load(Ordering::Acquire), rch.load(Ordering::Acquire)]
                            && wire.submit(true, joint_idr, package_type.kind, [left_pkt, pkt],
                            |[l, r]| sender_c.try_send_stereo_pair_prefixed(
                                (channels[0], l.prefix, l.payload),
                                (channels[1], r.prefix, r.payload),
                                joint_idr,
                                fps,
                            ));
                        if switching && ok { let _ = fb_stop_tx_c.send(true); }
                        ok
                    };
                if !queued && gate.request_due(Instant::now()) {
                    hub_c.request_vr_keyframe();
                }
                if queued && !logged_first_pair {
                    logged_first_pair = true;
                    debug!(
                        ?channels, frame_index = hdr.frame_index, width = hdr.width,
                        height = hdr.height, codec = hdr.codec, idr = joint_idr,
                        "{}",
                        crate::i18n::tr("first zero-copy NVENC VR stereo pair admitted to the send queue", "首对零拷贝 NVENC VR 双眼画面已进入发送队列")
                    );
                }
                hub_c.steamvr_frames_captured.fetch_add(1, Ordering::Relaxed);
                stat_frames_l += 1;
                stat_bytes_l += u64::from(left.payload_len);
                stat_admitted += u64::from(queued);
                if last_stat_at.elapsed() >= Duration::from_secs(5) {
                    let avg_kb = stat_bytes_l.checked_div(stat_frames_l).unwrap_or(0) / 1024;
                    debug!(
                        direct_nvenc_frames_5s = stat_frames_l,
                        stereo_pairs_admitted_5s = stat_admitted,
                        stereo_pairs_skipped_5s = stat_frames_l - stat_admitted,
                        avg_eye_kb = avg_kb,
                        res = format_args!("{}x{}", hdr.width, hdr.height),
                        "{}",
                        crate::i18n::tr("zero-copy NVENC VR stats", "零拷贝 NVENC VR 统计")
                    );
                    stat_admitted = 0;
                    stat_frames_l = 0;
                    stat_bytes_l = 0;
                    last_stat_at = Instant::now();
                }
            }
            debug!("{}", crate::i18n::tr("driver_pico_linux.so disconnected from vr-encoded.sock", "driver_pico_linux.so 已断开与 vr-encoded.sock 的连接"));
        }
    });
}

/// Ensure at least `needed` unread bytes are buffered in `buf`, reading larger
/// chunks directly from `reader` so a stereo pair sent via `sendmsg` (`iovec[4]`)
/// arrives in one syscall without separate header/payload reads.
pub(in crate::vr::session) async fn ensure_bytes_mut<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut BytesMut,
    needed: usize,
) -> std::io::Result<()> {
    const SLAB_TARGET_BYTES: usize = 1024 * 1024;
    while buf.len() < needed {
        let deficit = needed - buf.len();
        let min_spare = deficit.max(64 * 1024);
        if buf.capacity() - buf.len() < min_spare {
            if buf.is_empty() {
                *buf = BytesMut::with_capacity(min_spare.max(SLAB_TARGET_BYTES));
            } else {
                let target_cap = (buf.len() + min_spare).max(SLAB_TARGET_BYTES);
                buf.reserve(target_cap - buf.len());
            }
        }
        let n = reader.read_buf(buf).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "early EOF reading encoded eye payload",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::vr::session) async fn read_exact_into_bytes_mut<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut BytesMut,
    len: usize,
) -> std::io::Result<()> {
    buf.reserve(len);
    let mut remaining = len;
    while remaining > 0 {
        let n = tokio::io::AsyncReadExt::take(&mut *reader, remaining as u64)
            .read_buf(buf)
            .await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "early EOF reading encoded eye payload",
            ));
        }
        remaining -= n;
    }
    Ok(())
}
