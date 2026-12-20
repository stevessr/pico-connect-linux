//! Binary video media packet formats extracted from `ps_server` disassembly:
//!
//! 1. **`PicoDynamicPacket`** (`PackageType::KDynamic = 3`): 60-byte fixed header + encoded bitstream:
//!    - `0x00..0x04`: `frame_index` (be32)
//!    - `0x04..0x14`: `orientation` quaternion `[x, y, z, w]` (4x f32 LE)
//!    - `0x14..0x20`: `position` vector `[x, y, z]` (3x f32 LE)
//!    - `0x20..0x24`: `gaze_x` (f32 LE)
//!    - `0x24..0x28`: `gaze_y` (f32 LE)
//!    - `0x28..0x30`: `pose_generated_timestamp_ns` (be64)
//!    - `0x30..0x34`: `encode_start_delta_or_stat1` (be32)
//!    - `0x34..0x38`: `encode_cost_or_stat2` (be32)
//!    - `0x38..0x3C`: `present_cost_or_stat3` (be32)
//!    - `0x3C..`: raw H.264 / H.265 / AV1 encoded frame bytes
//!
//! 2. **`PICODynamicExtensionPacket`** (`PackageType::KDynamicExtension = 4`):
//!    - `0x00..0x04`: `frame_index` (be32)
//!    - `0x04`: `extension_count` (u8)
//!    - Repeated `extension_count` times:
//!      - `ext_type` (be16) — `VideoFrameExtensionType`
//!      - `ext_len` (be32)
//!      - `ext_data` (`ext_len` bytes)
//!    - Followed immediately by raw H.264 / H.265 / AV1 encoded frame bytes
//!
//! 3. **`PicoDynamicControlPacket`** (reverse feedback HMD -> PC on video channel):
//!    - 2 bytes: `[0xBD, control_type]`
//!    - `control_type == 1`: Request Keyframe (IDR)

use bytes::{BufMut, Bytes, BytesMut};
use thiserror::Error;

use crate::proto::ps_rpc::package_config::PackageType;

/// Connect 10.6.x and 20.6.x use different layouts for the same kDynamic ID.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VideoPacketFormat {
    Pico4Dynamic,
    Standard(PackageType),
}

impl From<PackageType> for VideoPacketFormat {
    fn from(package: PackageType) -> Self {
        Self::Standard(package)
    }
}

impl VideoPacketFormat {
    pub fn wire_type(self) -> PackageType {
        match self {
            Self::Pico4Dynamic => PackageType::KDynamic,
            Self::Standard(package) => package,
        }
    }

    pub fn serialize_dynamic(self, hdr: &PicoDynamicHeader, au: &[u8]) -> Bytes {
        if self != Self::Pico4Dynamic {
            return hdr.serialize(au);
        }
        // 10.6.6 VideoReceiverDynamic skips exactly 0x30 bytes. No gaze or present cost.
        // `[0x20..0x28]` is the pose time on the headset's monotonic clock: it computes
        // `(uptime - timestamp) / 1e6`, so a PC Unix-epoch time makes every frame look expired.
        // The two stats (render and encode time, ms) must be at least 1 (stevessr fork,
        // `PicoDynamicPacket::Parse` in the 10.6.6 `libstreaming_server.so`).
        let timestamp_ns = if (1..1_000_000_000_000_000_000).contains(&hdr.timestamp_ns) {
            hdr.timestamp_ns
        } else {
            0
        };
        let mut buf = BytesMut::with_capacity(48 + au.len());
        hdr.write_frame_pose(&mut buf);
        buf.put_i64(timestamp_ns);
        buf.put_u32(hdr.stat_encode_start.max(1));
        buf.put_u32(hdr.stat_encode_finish.max(1));
        debug_assert_eq!(buf.len(), 48);
        buf.put_slice(au);
        buf.freeze()
    }
}

pub const DYNAMIC_HEADER_SIZE: usize = 60;
pub const CONTROL_PACKET_MAGIC: u8 = 0xBD;
pub const CONTROL_REQUEST_KEYFRAME: u8 = 1;

/// Exact `ps_common::VideoFrameExtensionType` enum from `ps_common.pdb`.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFrameExtensionType {
    Undef = 0,
    LayerInfo = 1,
    TimeStatics = 2,
    CodecInfo = 3,
    View = 4,
    DisplayInfo = 5,
    AlphaBlend = 6,
    PassthroughLayers = 7,
    Depth = 8,
    GazePoint2D = 9,
    ExternalOffscreenFrameMetadata = 10,
}

#[derive(Debug, Error)]
pub enum MediaPacketError {
    #[error("packet too short: {0} bytes")]
    TooShort(usize),
    #[error("invalid control packet magic: {0:#04x}")]
    InvalidControlMagic(u8),
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PoseHeader {
    pub orientation: [f32; 4], // x, y, z, w
    pub position: [f32; 3],    // x, y, z
}

impl PoseHeader {
    pub fn identity() -> Self {
        Self {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.0, 0.0, 0.0],
        }
    }
}

/// 60-byte `PicoDynamicPacket::PacketInfo` header.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PicoDynamicHeader {
    pub frame_index: u32,
    pub pose: PoseHeader,
    pub gaze_x: f32,
    pub gaze_y: f32,
    pub timestamp_ns: i64,
    pub stat_encode_start: u32,
    pub stat_encode_finish: u32,
    pub stat_present_cost: u32,
}

impl PicoDynamicHeader {
    fn write_frame_pose(&self, buf: &mut BytesMut) {
        buf.put_u32(self.frame_index);
        for &v in &self.pose.orientation {
            buf.put_f32_le(v);
        }
        for &v in &self.pose.position {
            buf.put_f32_le(v);
        }
    }

    pub fn serialize(&self, encoded_frame: &[u8]) -> Bytes {
        let mut buf = BytesMut::with_capacity(DYNAMIC_HEADER_SIZE + encoded_frame.len());
        self.write_frame_pose(&mut buf);
        buf.put_f32_le(self.gaze_x);
        buf.put_f32_le(self.gaze_y);
        buf.put_i64(self.timestamp_ns);
        buf.put_u32(self.stat_encode_start);
        buf.put_u32(self.stat_encode_finish);
        buf.put_u32(self.stat_present_cost);
        debug_assert_eq!(buf.len(), DYNAMIC_HEADER_SIZE);
        buf.put_slice(encoded_frame);
        buf.freeze()
    }

    pub fn parse(data: &[u8]) -> Result<(Self, &[u8]), MediaPacketError> {
        if data.len() < DYNAMIC_HEADER_SIZE {
            return Err(MediaPacketError::TooShort(data.len()));
        }
        let frame_index = u32::from_be_bytes(data[0..4].try_into().unwrap());
        let orientation = [
            f32::from_le_bytes(data[4..8].try_into().unwrap()),
            f32::from_le_bytes(data[8..12].try_into().unwrap()),
            f32::from_le_bytes(data[12..16].try_into().unwrap()),
            f32::from_le_bytes(data[16..20].try_into().unwrap()),
        ];
        let position = [
            f32::from_le_bytes(data[20..24].try_into().unwrap()),
            f32::from_le_bytes(data[24..28].try_into().unwrap()),
            f32::from_le_bytes(data[28..32].try_into().unwrap()),
        ];
        let gaze_x = f32::from_le_bytes(data[32..36].try_into().unwrap());
        let gaze_y = f32::from_le_bytes(data[36..40].try_into().unwrap());
        let timestamp_ns = i64::from_be_bytes(data[40..48].try_into().unwrap());
        let stat_encode_start = u32::from_be_bytes(data[48..52].try_into().unwrap());
        let stat_encode_finish = u32::from_be_bytes(data[52..56].try_into().unwrap());
        let stat_present_cost = u32::from_be_bytes(data[56..60].try_into().unwrap());
        Ok((
            Self {
                frame_index,
                pose: PoseHeader {
                    orientation,
                    position,
                },
                gaze_x,
                gaze_y,
                timestamp_ns,
                stat_encode_start,
                stat_encode_finish,
                stat_present_cost,
            },
            &data[DYNAMIC_HEADER_SIZE..],
        ))
    }
}

/// Extension TLV entries for `PICODynamicExtensionPacket`.
#[derive(Debug, Clone, PartialEq)]
pub enum DynamicExtension {
    /// Type 1 (`kLayerInfo`): 28 bytes (orientation 4xf32 LE + position 3xf32 LE).
    LayerInfo(PoseHeader),
    /// Type 2 (`kTimeStatics`): 24 bytes (3x be64 ns timestamps).
    TimeStatics {
        pose_generated_timestamp_ns: i64,
        capture_start_timestamp_ns: i64,
        present_time_cost_ns: i64,
    },
    /// Type 3 (`kCodecInfo`): 16 bytes (2x be64 ms timestamps).
    CodecInfo {
        start_timestamp_ms: i64,
        finish_timestamp_ms: i64,
    },
    /// Type 9 (`kGazePoint2D`): 8 bytes (x, y f32 LE).
    GazePoint2D { x: f32, y: f32 },
    /// Raw custom TLV extension.
    Raw { ext_type: u16, data: Vec<u8> },
}

impl DynamicExtension {
    fn write_tlv(&self, out: &mut BytesMut) {
        match self {
            DynamicExtension::LayerInfo(pose) => {
                out.put_u16(VideoFrameExtensionType::LayerInfo as u16);
                out.put_u32(28);
                for &v in &pose.orientation {
                    out.put_f32_le(v);
                }
                for &v in &pose.position {
                    out.put_f32_le(v);
                }
            }
            DynamicExtension::TimeStatics {
                pose_generated_timestamp_ns,
                capture_start_timestamp_ns,
                present_time_cost_ns,
            } => {
                out.put_u16(VideoFrameExtensionType::TimeStatics as u16);
                out.put_u32(24);
                out.put_i64(*pose_generated_timestamp_ns);
                out.put_i64(*capture_start_timestamp_ns);
                out.put_i64(*present_time_cost_ns);
            }
            DynamicExtension::CodecInfo {
                start_timestamp_ms,
                finish_timestamp_ms,
            } => {
                out.put_u16(VideoFrameExtensionType::CodecInfo as u16);
                out.put_u32(16);
                out.put_i64(*start_timestamp_ms);
                out.put_i64(*finish_timestamp_ms);
            }
            DynamicExtension::GazePoint2D { x, y } => {
                out.put_u16(VideoFrameExtensionType::GazePoint2D as u16);
                out.put_u32(8);
                out.put_f32_le(*x);
                out.put_f32_le(*y);
            }
            DynamicExtension::Raw { ext_type, data } => {
                out.put_u16(*ext_type);
                out.put_u32(data.len() as u32);
                out.put_slice(data);
            }
        }
    }
}

/// Serialize a `PICODynamicExtensionPacket` (`PackageType::KDynamicExtension = 4`).
pub fn serialize_dynamic_extension_packet(
    frame_index: u32,
    extensions: &[DynamicExtension],
    encoded_frame: &[u8],
) -> Bytes {
    let mut out = BytesMut::with_capacity(5 + extensions.len() * 34 + encoded_frame.len());
    out.put_u32(frame_index);
    out.put_u8(extensions.len().min(255) as u8);
    for ext in extensions.iter().take(255) {
        ext.write_tlv(&mut out);
    }
    out.put_slice(encoded_frame);
    out.freeze()
}

/// Parse a `PICODynamicExtensionPacket` into `(frame_index, extensions, encoded_frame)`.
pub fn parse_dynamic_extension_packet(
    data: &[u8],
) -> Result<(u32, Vec<DynamicExtension>, &[u8]), MediaPacketError> {
    if data.len() < 5 {
        return Err(MediaPacketError::TooShort(data.len()));
    }
    let frame_index = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let count = data[4] as usize;
    let mut pos = 5;
    let mut exts = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 6 > data.len() {
            return Err(MediaPacketError::TooShort(data.len()));
        }
        let ext_type = u16::from_be_bytes(data[pos..pos + 2].try_into().unwrap());
        let ext_len = u32::from_be_bytes(data[pos + 2..pos + 6].try_into().unwrap()) as usize;
        pos += 6;
        if data.len().saturating_sub(pos) < ext_len {
            return Err(MediaPacketError::TooShort(data.len()));
        }
        let body = &data[pos..pos + ext_len];
        pos += ext_len;
        let parsed = match (ext_type, ext_len) {
            (1, 28) => DynamicExtension::LayerInfo(PoseHeader {
                orientation: [
                    f32::from_le_bytes(body[0..4].try_into().unwrap()),
                    f32::from_le_bytes(body[4..8].try_into().unwrap()),
                    f32::from_le_bytes(body[8..12].try_into().unwrap()),
                    f32::from_le_bytes(body[12..16].try_into().unwrap()),
                ],
                position: [
                    f32::from_le_bytes(body[16..20].try_into().unwrap()),
                    f32::from_le_bytes(body[20..24].try_into().unwrap()),
                    f32::from_le_bytes(body[24..28].try_into().unwrap()),
                ],
            }),
            (2, 24) => DynamicExtension::TimeStatics {
                pose_generated_timestamp_ns: i64::from_be_bytes(body[0..8].try_into().unwrap()),
                capture_start_timestamp_ns: i64::from_be_bytes(body[8..16].try_into().unwrap()),
                present_time_cost_ns: i64::from_be_bytes(body[16..24].try_into().unwrap()),
            },
            (3, 16) => DynamicExtension::CodecInfo {
                start_timestamp_ms: i64::from_be_bytes(body[0..8].try_into().unwrap()),
                finish_timestamp_ms: i64::from_be_bytes(body[8..16].try_into().unwrap()),
            },
            (9, 8) => DynamicExtension::GazePoint2D {
                x: f32::from_le_bytes(body[0..4].try_into().unwrap()),
                y: f32::from_le_bytes(body[4..8].try_into().unwrap()),
            },
            _ => DynamicExtension::Raw {
                ext_type,
                data: body.to_vec(),
            },
        };
        exts.push(parsed);
    }
    Ok((frame_index, exts, &data[pos..]))
}

/// Parse a 2-byte `PicoDynamicControlPacket` received from HMD on a video channel.
pub fn parse_control_packet(data: &[u8]) -> Result<u8, MediaPacketError> {
    if data.len() < 2 {
        return Err(MediaPacketError::TooShort(data.len()));
    }
    if data[0] != CONTROL_PACKET_MAGIC {
        return Err(MediaPacketError::InvalidControlMagic(data[0]));
    }
    Ok(data[1])
}

/// Serialize a 2-byte `PicoDynamicControlPacket` (e.g. `CONTROL_REQUEST_KEYFRAME`).
pub fn serialize_control_packet(control_type: u8) -> Bytes {
    Bytes::copy_from_slice(&[CONTROL_PACKET_MAGIC, control_type])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_dynamic_60byte_header() {
        let hdr = PicoDynamicHeader {
            frame_index: 12345,
            pose: PoseHeader {
                orientation: [0.1, 0.2, 0.3, 0.9],
                position: [1.5, 1.7, -0.5],
            },
            gaze_x: 0.5,
            gaze_y: 0.5,
            timestamp_ns: 1_700_000_000_000_000,
            stat_encode_start: 100,
            stat_encode_finish: 105,
            stat_present_cost: 2,
        };
        let nal = b"\x00\x00\x00\x01\x65fake_idr";
        let legacy = VideoPacketFormat::Pico4Dynamic;
        assert_eq!(legacy.wire_type(), PackageType::KDynamic);
        let p4 = legacy.serialize_dynamic(&hdr, nal);
        assert_eq!(&p4[..4], &hdr.frame_index.to_be_bytes());
        assert_eq!(&p4[4..8], &0.1_f32.to_le_bytes());
        assert_eq!(&p4[20..24], &1.5_f32.to_le_bytes());
        assert_eq!(&p4[32..40], &hdr.timestamp_ns.to_be_bytes());
        assert_eq!(&p4[40..48], &[0, 0, 0, 100, 0, 0, 0, 105]);
        assert_eq!(&p4[48..], nal);
        // A PC Unix-epoch time is dropped and zero stats are raised to 1.
        let desktop = PicoDynamicHeader {
            timestamp_ns: 1_797_000_000_000_000_000,
            stat_encode_start: 0,
            stat_encode_finish: 0,
            ..hdr
        };
        let p4 = legacy.serialize_dynamic(&desktop, nal);
        assert_eq!(&p4[32..40], &0i64.to_be_bytes());
        assert_eq!(&p4[40..48], &[0, 0, 0, 1, 0, 0, 0, 1]);
        let pkt = hdr.serialize(nal);
        assert_eq!(pkt.len(), 60 + nal.len());
        let (parsed, payload) = PicoDynamicHeader::parse(&pkt).unwrap();
        assert_eq!(parsed, hdr);
        assert_eq!(payload, nal);
    }

    #[test]
    fn roundtrip_dynamic_extension_packet() {
        let exts = vec![
            DynamicExtension::LayerInfo(PoseHeader {
                orientation: [0.0, 0.707, 0.0, 0.707],
                position: [0.1, 1.6, 0.2],
            }),
            DynamicExtension::TimeStatics {
                pose_generated_timestamp_ns: 1000,
                capture_start_timestamp_ns: 2000,
                present_time_cost_ns: 3000,
            },
            DynamicExtension::CodecInfo {
                start_timestamp_ms: 42,
                finish_timestamp_ms: 46,
            },
        ];
        let nal = b"\x00\x00\x00\x01\x40hevc";
        let pkt = serialize_dynamic_extension_packet(77, &exts, nal);
        let (idx, parsed_exts, payload) = parse_dynamic_extension_packet(&pkt).unwrap();
        assert_eq!(idx, 77);
        assert_eq!(parsed_exts, exts);
        assert_eq!(payload, nal);
    }

    #[test]
    fn roundtrip_control_keyframe() {
        let pkt = serialize_control_packet(CONTROL_REQUEST_KEYFRAME);
        assert_eq!(&pkt[..], &[0xBD, 0x01]);
        assert_eq!(parse_control_packet(&pkt).unwrap(), CONTROL_REQUEST_KEYFRAME);
    }
}
