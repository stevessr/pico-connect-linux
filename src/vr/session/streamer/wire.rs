use std::time::{Duration, Instant};

use bytes::Bytes;
#[cfg(test)]
use bytes::{BufMut, BytesMut};

use super::super::hub::VrTrackingHub;
use super::super::types::sdk_1067_pose_timestamp;
use crate::media::dynamic_packet::{
    DynamicExtension, PicoDynamicHeader, PoseHeader, VideoPacketFormat,
};
use crate::proto::ps_rpc::package_config::PackageType;
use crate::transport::PacketPrefix;
use crate::vr::steamvr_bridge::EncodedEyePacketHeader;

/// Exact render/capture-time pose metadata paired 1:1 with each raw frame sent into the encoder,
/// ensuring accurate HMD Asynchronous TimeWarp (ATW) and exact left/right `frame_index` pairing!
#[derive(Clone, Copy)]
pub(in crate::vr::session) struct FramePoseMeta {
    pub(in crate::vr::session) frame_index: u32,
    pub(in crate::vr::session) pose: PoseHeader,
    pub(in crate::vr::session) pose_ts: i64,
    pub(in crate::vr::session) capture_ns: i64,
    /// PC wall-clock epoch ms when the frame was captured/generated, for local latency stats.
    pub(in crate::vr::session) capture_ms: i64,
    /// Monotonic capture/generation timestamp for queue-age diagnostics.
    pub(in crate::vr::session) captured_at: Option<Instant>,
    pub(in crate::vr::session) gaze: [f32; 2],
}

/// Encoded VR eye packet keeping its dynamic/extension header on the stack when
/// possible so `StereoWire` can rewrite `frame_index` without copying a shared slab.
#[derive(Debug, Clone)]
pub(in crate::vr::session) struct EyePacket {
    pub(in crate::vr::session) prefix: Option<PacketPrefix>,
    pub(in crate::vr::session) payload: Bytes,
}

impl EyePacket {
    #[inline]
    pub(in crate::vr::session) fn unprefixed(payload: Bytes) -> Self {
        Self {
            prefix: None,
            payload,
        }
    }

    #[inline]
    pub(super) fn with_prefix(prefix: Option<PacketPrefix>, payload: Bytes) -> Self {
        Self {
            prefix: prefix.filter(|p| !p.is_empty()),
            payload,
        }
    }

    #[cfg(test)]
    pub(in crate::vr::session) fn to_bytes(&self) -> Bytes {
        let Some(prefix) = self.prefix.as_ref() else {
            return self.payload.clone();
        };
        let mut out = BytesMut::with_capacity(prefix.len() + self.payload.len());
        out.put_slice(prefix.as_slice());
        out.put_slice(&self.payload);
        out.freeze()
    }
}

// A driver can recreate NVENC and reset its counter without replacing the
// headset's streams. Number both eyes at the same admission point, not at
// encoder startup. Raw packets have no wire header and stay byte-identical.
#[derive(Default)]
pub(in crate::vr::session) struct StereoWire {
    pub(in crate::vr::session) direct: bool,
    pub(in crate::vr::session) last: u32,
}

impl StereoWire {
    pub(in crate::vr::session) fn submit(
        &mut self,
        direct: bool,
        joint_idr: bool,
        kind: PackageType,
        mut eyes: [EyePacket; 2],
        enqueue: impl FnOnce([EyePacket; 2]) -> bool,
    ) -> bool {
        if (self.direct && !direct) || ((self.direct != direct || self.last == 0) && !joint_idr) {
            return false;
        }
        let index = self.last.wrapping_add(1).max(1);
        if matches!(kind, PackageType::KDynamic | PackageType::KDynamicExtension) {
            for eye in &mut eyes {
                if let Some(prefix) = eye.prefix.as_mut() {
                    if prefix.len() < 4 {
                        return false;
                    }
                    prefix.as_mut_slice()[..4].copy_from_slice(&index.to_be_bytes());
                } else {
                    let Some(old) = eye.payload.first_chunk::<4>() else { return false; };
                    if u32::from_be_bytes(*old) != index {
                        let mut bytes = std::mem::take(&mut eye.payload).try_into_mut()
                            .unwrap_or_else(|b| bytes::BytesMut::from(b.as_ref()));
                        bytes[..4].copy_from_slice(&index.to_be_bytes());
                        eye.payload = bytes.freeze();
                    }
                }
            }
        }
        if !enqueue(eyes) { return false; }
        self.last = index;
        self.direct = direct;
        true
    }
}

#[derive(Default)]
pub(in crate::vr::session) struct DriverOrder(Option<u32>);

impl DriverOrder {
    pub(in crate::vr::session) fn accept(&mut self, index: u32, joint_idr: bool) -> bool {
        // Older drivers restart at 1 when recreating NVENC. A socket
        // reconnect gets its own DriverOrder but keeps the wire sequence.
        if let Some(last) = self.0 {
            let delta = index.wrapping_sub(last);
            if (!joint_idr && index != last.wrapping_add(1).max(1))
                || delta == 0 || (delta >= 1 << 31 && !(joint_idr && index <= 1))
            {
                return false;
            }
        }
        self.0 = Some(index);
        true
    }
}

#[derive(Default)]
pub(in crate::vr::session) struct EncodedStereoGate {
    pub(super) channels: [u8; 2],
    pub(in crate::vr::session) ready: bool,
    pub(super) requested_at: Option<Instant>,
}

impl EncodedStereoGate {
    /// After Unix reconnect, channel change (including between the eyes), or
    /// queue rejection, neither reference chain is usable without a joint IDR.
    pub(in crate::vr::session) fn admit(&mut self, left: [u8; 2], right: [u8; 2], joint_idr: bool) -> bool {
        if self.channels != right || left != right {
            self.channels = right;
            self.ready = false;
        }
        if left != right || right.contains(&0) || right[0] == right[1] {
            return false;
        }
        self.ready |= joint_idr;
        self.ready
    }

    // Retry even when the gate is closed. A second overflow during the old
    // 500 ms cooldown otherwise waited for the next GOP or the global TCP tick.
    pub(in crate::vr::session) fn request_due(&mut self, now: Instant) -> bool {
        self.ready = false;
        if self.channels.contains(&0) || self.channels[0] == self.channels[1]
            || self.requested_at.is_some_and(|t| now.duration_since(t) < Duration::from_millis(150))
        {
            return false;
        }
        self.requested_at = Some(now);
        true
    }
}

pub(super) fn encoded_eye_header_prefix(
    package_type: VideoPacketFormat,
    hub: &VrTrackingHub,
    hdr: &EncodedEyePacketHeader,
    pose: PoseHeader,
    pose_ts: i64,
    cap_ts: i64,
) -> Option<PacketPrefix> {
    match package_type.kind {
        PackageType::KDynamicExtension => {
            let exts = [
                DynamicExtension::LayerInfo(pose),
                DynamicExtension::TimeStatics {
                    pose_generated_timestamp_ns: if package_type.legacy_dynamic {
                        sdk_1067_pose_timestamp(hdr.pose_ts_ns)
                    } else {
                        pose_ts
                    },
                    capture_start_timestamp_ns: if package_type.legacy_dynamic {
                        0
                    } else {
                        cap_ts
                    },
                    present_time_cost_ns: 0,
                },
                DynamicExtension::CodecInfo {
                    start_timestamp_ms: hdr.encode_start_ms,
                    finish_timestamp_ms: hdr.encode_finish_ms,
                },
                DynamicExtension::GazePoint2D {
                    x: hdr.gaze[0],
                    y: hdr.gaze[1],
                },
            ];
            package_type.extensions_header_prefix(hdr.frame_index, &exts)
        }
        PackageType::KRaw => None,
        _ => {
            let (timestamp_ns, stat_encode_start, stat_encode_finish) =
                if package_type.legacy_dynamic {
                    let ts = if hdr.pose_ts_ns > 0 {
                        hdr.pose_ts_ns
                    } else {
                        0
                    };
                    let render_cost = hub.measure_render_time_ms(ts, hdr.encode_start_ms);
                    let enc_cost = hdr
                        .encode_finish_ms
                        .saturating_sub(hdr.encode_start_ms)
                        .clamp(1, 500) as u32;
                    (ts, render_cost, enc_cost)
                } else {
                    (pose_ts, 0, 0)
                };
            let ph = PicoDynamicHeader {
                frame_index: hdr.frame_index,
                pose,
                gaze_x: hdr.gaze[0],
                gaze_y: hdr.gaze[1],
                timestamp_ns,
                stat_encode_start,
                stat_encode_finish,
                stat_present_cost: 0,
            };
            Some(ph.header_prefix_versioned(package_type.legacy_dynamic))
        }
    }
}

fn shm_eye_header_prefix(
    package_type: VideoPacketFormat,
    hub: &VrTrackingHub,
    meta: FramePoseMeta,
    t_ms: i64,
) -> Option<PacketPrefix> {
    let frame_index = meta.frame_index;
    match package_type.kind {
        PackageType::KDynamicExtension => {
            let exts = [
                DynamicExtension::LayerInfo(meta.pose),
                DynamicExtension::TimeStatics {
                    pose_generated_timestamp_ns: if package_type.legacy_dynamic {
                        sdk_1067_pose_timestamp(meta.pose_ts)
                    } else {
                        meta.pose_ts
                    },
                    capture_start_timestamp_ns: if package_type.legacy_dynamic {
                        0
                    } else {
                        meta.capture_ns
                    },
                    present_time_cost_ns: 0,
                },
                DynamicExtension::CodecInfo {
                    start_timestamp_ms: t_ms,
                    finish_timestamp_ms: t_ms,
                },
                DynamicExtension::GazePoint2D {
                    x: meta.gaze[0],
                    y: meta.gaze[1],
                },
            ];
            package_type.extensions_header_prefix(frame_index, &exts)
        }
        PackageType::KRaw => None,
        _ => {
            let (timestamp_ns, stat_encode_start, stat_encode_finish) =
                if package_type.legacy_dynamic {
                    let ts = if meta.pose_ts > 0
                        && meta.pose_ts < 1_000_000_000_000_000_000
                    {
                        meta.pose_ts
                    } else {
                        0
                    };
                    let render_cost = hub.measure_render_time_ms(ts, meta.capture_ms);
                    let enc_cost = t_ms.saturating_sub(meta.capture_ms).clamp(1, 500) as u32;
                    (ts, render_cost, enc_cost)
                } else {
                    (meta.pose_ts, 0, 0)
                };
            let hdr = PicoDynamicHeader {
                frame_index,
                pose: meta.pose,
                gaze_x: meta.gaze[0],
                gaze_y: meta.gaze[1],
                timestamp_ns,
                stat_encode_start,
                stat_encode_finish,
                stat_present_cost: 0,
            };
            Some(hdr.header_prefix_versioned(package_type.legacy_dynamic))
        }
    }
}

pub(in crate::vr::session) fn package_shm_eye_parts(
    package_type: VideoPacketFormat,
    hub: &VrTrackingHub,
    meta: FramePoseMeta,
    au: Bytes,
    t_ms: i64,
) -> EyePacket {
    EyePacket::with_prefix(shm_eye_header_prefix(package_type, hub, meta, t_ms), au)
}

#[cfg(test)]
pub(in crate::vr::session) fn package_shm_eye_slice(
    package_type: VideoPacketFormat,
    hub: &VrTrackingHub,
    meta: FramePoseMeta,
    au: &[u8],
    t_ms: i64,
) -> Bytes {
    if package_type.kind == PackageType::KRaw {
        return Bytes::copy_from_slice(au);
    }
    let prefix = shm_eye_header_prefix(package_type, hub, meta, t_ms)
        .expect("VR header prefix always fits within MAX_PACKET_PREFIX");
    let mut out = BytesMut::with_capacity(prefix.len() + au.len());
    out.put_slice(prefix.as_slice());
    out.put_slice(au);
    out.freeze()
}

#[cfg(test)]
pub(in crate::vr::session) fn package_shm_eye(
    package_type: VideoPacketFormat,
    hub: &VrTrackingHub,
    meta: FramePoseMeta,
    au: Bytes,
    t_ms: i64,
) -> Bytes {
    if package_type.kind == PackageType::KRaw {
        return au;
    }
    package_shm_eye_slice(package_type, hub, meta, &au, t_ms)
}
