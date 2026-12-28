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
use crate::transport::{MAX_PACKET_PREFIX, PacketPrefix};

/// Both generations advertise kDynamic, but 10.6.6 starts the encoded
/// access unit at byte 48, not 60. Keep negotiation and serialization paired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPacketFormat {
    pub kind: PackageType,
    /// 10.x media constraints (also true for the experimental SDK 10.6.7 extension path).
    pub legacy_dynamic: bool,
}

impl From<PackageType> for VideoPacketFormat {
    fn from(kind: PackageType) -> Self {
        Self {
            kind,
            legacy_dynamic: false,
        }
    }
}

impl VideoPacketFormat {
    pub fn wire_type(self) -> PackageType {
        self.kind
    }

    pub fn dynamic_header_prefix(self, hdr: &PicoDynamicHeader) -> PacketPrefix {
        if !self.legacy_dynamic || self.kind != PackageType::KDynamic {
            return hdr.header_prefix_versioned(false);
        }
        // 10.6.6 VideoReceiverDynamic skips exactly 0x30 bytes. No gaze or present cost.
        // `[0x20..0x28]` is the pose time on the headset's monotonic clock: it computes
        // `(uptime - timestamp) / 1e6`, so a PC Unix-epoch time makes every frame look expired.
        // The two stats (render and encode time, ms) must be at least 1.
        let normalized = PicoDynamicHeader {
            timestamp_ns: if (1..1_000_000_000_000_000_000).contains(&hdr.timestamp_ns) {
                hdr.timestamp_ns
            } else {
                0
            },
            stat_encode_start: hdr.stat_encode_start.max(1),
            stat_encode_finish: hdr.stat_encode_finish.max(1),
            ..*hdr
        };
        normalized.header_prefix_versioned(true)
    }

    pub fn serialize_dynamic(self, hdr: &PicoDynamicHeader, au: &[u8]) -> Bytes {
        let prefix = self.dynamic_header_prefix(hdr);
        let mut buf = BytesMut::with_capacity(prefix.len() + au.len());
        buf.put_slice(prefix.as_slice());
        buf.put_slice(au);
        buf.freeze()
    }

    /// The 10.6.7 SDK profile only emits the common layer/timing/codec extensions.
    /// No unverified gaze, depth or compositing data is sent on that profile.
    pub fn serialize_extensions(self, frame_index: u32, extensions: &[DynamicExtension], encoded_frame: &[u8]) -> Bytes {
        serialize_extensions_filtered(frame_index, extensions, encoded_frame, self.legacy_dynamic)
    }

    /// Build a stack-allocated `PICODynamicExtensionPacket` header + filtered TLVs.
    /// Returns `None` if the encoded header exceeds [`MAX_PACKET_PREFIX`].
    pub fn extensions_header_prefix(
        self,
        frame_index: u32,
        extensions: &[DynamicExtension],
    ) -> Option<PacketPrefix> {
        extensions_header_prefix_filtered(frame_index, extensions, self.legacy_dynamic)
    }

    /// Write the `PICODynamicExtensionPacket` header + filtered TLVs into a new
    /// `BytesMut` pre-reserved for `payload_len` additional access-unit bytes.
    pub fn write_extensions_header(
        self,
        frame_index: u32,
        extensions: &[DynamicExtension],
        payload_len: usize,
    ) -> BytesMut {
        let mut out = BytesMut::new();
        write_extensions_header_filtered_into(
            &mut out,
            frame_index,
            extensions,
            payload_len,
            self.legacy_dynamic,
        );
        out
    }

    /// Append the `PICODynamicExtensionPacket` header + filtered TLVs into a
    /// reusable `BytesMut` slab pre-reserved for `payload_len` additional bytes.
    pub fn write_extensions_header_into(
        self,
        out: &mut BytesMut,
        frame_index: u32,
        extensions: &[DynamicExtension],
        payload_len: usize,
    ) {
        write_extensions_header_filtered_into(
            out,
            frame_index,
            extensions,
            payload_len,
            self.legacy_dynamic,
        );
    }
}

pub const DYNAMIC_HEADER_SIZE: usize = 60;
pub const LEGACY_DYNAMIC_HEADER_SIZE: usize = 48;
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
    pub const fn header_size(legacy: bool) -> usize {
        if legacy {
            LEGACY_DYNAMIC_HEADER_SIZE
        } else {
            DYNAMIC_HEADER_SIZE
        }
    }

    fn write_frame_pose<B: BufMut>(&self, buf: &mut B) {
        buf.put_u32(self.frame_index);
        for &v in &self.pose.orientation {
            buf.put_f32_le(v);
        }
        for &v in &self.pose.position {
            buf.put_f32_le(v);
        }
    }

    fn write_header_versioned_to<B: BufMut>(&self, buf: &mut B, legacy: bool) {
        self.write_frame_pose(buf);
        if !legacy {
            buf.put_f32_le(self.gaze_x);
            buf.put_f32_le(self.gaze_y);
        }
        buf.put_i64(self.timestamp_ns);
        // 10.6.6 `libstreaming_server.so` (`PicoDynamicPacket::Parse` at `0x513a58..0x513b24`)
        // has NO gaze fields: `[0x20..0x28]` is `pose_generated_timestamp_ns` (HMD monotonic ns;
        // desktop callers must pass `0` rather than PC Unix epoch), `[0x28..0x2c]` and
        // `[0x2c..0x30]` are two big-endian `u32` stats (`game_render_time_cost` ms and
        // `encode_time_cost` ms), and the access unit starts at byte 48. Only 60-byte
        // `KDynamic` includes `gaze_x`/`gaze_y` at `0x20..0x28` plus `stat_present_cost` at `0x38..0x3c`.
        buf.put_u32(self.stat_encode_start);
        buf.put_u32(self.stat_encode_finish);
        if !legacy {
            buf.put_u32(self.stat_present_cost);
        }
    }

    pub fn write_header_versioned(&self, buf: &mut BytesMut, legacy: bool) {
        let start = buf.len();
        self.write_header_versioned_to(buf, legacy);
        debug_assert_eq!(buf.len() - start, Self::header_size(legacy));
    }

    pub fn header_prefix_versioned(&self, legacy: bool) -> PacketPrefix {
        let size = Self::header_size(legacy);
        PacketPrefix::build(|buf| {
            let mut cur = &mut buf[..size];
            self.write_header_versioned_to(&mut cur, legacy);
            debug_assert!(cur.is_empty());
            Some(size)
        })
        .expect("dynamic header always fits within MAX_PACKET_PREFIX")
    }

    pub fn serialize(&self, encoded_frame: &[u8]) -> Bytes {
        self.serialize_versioned(encoded_frame, false)
    }

    pub fn serialize_versioned(&self, encoded_frame: &[u8], legacy: bool) -> Bytes {
        let header_size = Self::header_size(legacy);
        let mut buf = BytesMut::with_capacity(header_size + encoded_frame.len());
        self.write_header_versioned(&mut buf, legacy);
        buf.put_slice(encoded_frame);
        buf.freeze()
    }

    pub fn parse(data: &[u8]) -> Result<(Self, &[u8]), MediaPacketError> {
        Self::parse_versioned(data, false)
    }

    /// Use the negotiated profile, never infer the header from the packet length:
    /// an encoded access unit can make a legacy packet longer than 60 bytes.
    pub fn parse_versioned(data: &[u8], legacy: bool) -> Result<(Self, &[u8]), MediaPacketError> {
        let header_size = if legacy { LEGACY_DYNAMIC_HEADER_SIZE } else { DYNAMIC_HEADER_SIZE };
        if data.len() < header_size {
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
        let (gaze_x, gaze_y, tail) = if legacy {
            (0.0, 0.0, 32)
        } else {
            (f32::from_le_bytes(data[32..36].try_into().unwrap()),
             f32::from_le_bytes(data[36..40].try_into().unwrap()), 40)
        };
        let timestamp_ns = i64::from_be_bytes(data[tail..tail+8].try_into().unwrap());
        let stat_encode_start = u32::from_be_bytes(data[tail+8..tail+12].try_into().unwrap());
        let stat_encode_finish = u32::from_be_bytes(data[tail+12..tail+16].try_into().unwrap());
        let stat_present_cost = if legacy { 0 } else {
            u32::from_be_bytes(data[tail+16..tail+20].try_into().unwrap())
        };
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
            &data[header_size..],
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
    fn write_tlv_to<B: BufMut>(&self, out: &mut B) {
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
    serialize_extensions_filtered(frame_index, extensions, encoded_frame, false)
}

fn selected_extensions(
    extensions: &[DynamicExtension],
    sdk_1067: bool,
) -> impl Iterator<Item = &DynamicExtension> + Clone {
    extensions.iter().filter(move |ext| {
        !sdk_1067
            || matches!(
                ext,
                DynamicExtension::LayerInfo(_)
                    | DynamicExtension::TimeStatics { .. }
                    | DynamicExtension::CodecInfo { .. }
            )
    }).take(u8::MAX as usize)
}

fn extensions_header_size(extensions: &[DynamicExtension], sdk_1067: bool) -> (usize, usize) {
    selected_extensions(extensions, sdk_1067).fold((0usize, 5usize), |(count, size), ext| {
        let len = match ext {
            DynamicExtension::LayerInfo(_) => 28,
            DynamicExtension::TimeStatics { .. } => 24,
            DynamicExtension::CodecInfo { .. } => 16,
            DynamicExtension::GazePoint2D { .. } => 8,
            DynamicExtension::Raw { data, .. } => data.len(),
        };
        (count + 1, size.saturating_add(6).saturating_add(len))
    })
}

fn extensions_header_prefix_filtered(
    frame_index: u32,
    extensions: &[DynamicExtension],
    sdk_1067: bool,
) -> Option<PacketPrefix> {
    let (count, size) = extensions_header_size(extensions, sdk_1067);
    if size > MAX_PACKET_PREFIX {
        return None;
    }
    PacketPrefix::build(|buf| {
        let mut cur = &mut buf[..size];
        cur.put_u32(frame_index);
        cur.put_u8(count as u8);
        for ext in selected_extensions(extensions, sdk_1067) {
            ext.write_tlv_to(&mut cur);
        }
        debug_assert!(cur.is_empty());
        Some(size)
    })
}

fn write_extensions_header_filtered_into(
    out: &mut BytesMut,
    frame_index: u32,
    extensions: &[DynamicExtension],
    payload_len: usize,
    sdk_1067: bool,
) {
    // Exact reservation avoids growth when large raw extensions are present.
    let (count, size) = extensions_header_size(extensions, sdk_1067);
    let need = size + payload_len;
    if out.capacity() - out.len() < need {
        out.reserve(need);
    }
    out.put_u32(frame_index);
    out.put_u8(count as u8);
    for ext in selected_extensions(extensions, sdk_1067) {
        ext.write_tlv_to(out);
    }
}

fn serialize_extensions_filtered(
    frame_index: u32,
    extensions: &[DynamicExtension],
    encoded_frame: &[u8],
    sdk_1067: bool,
) -> Bytes {
    let mut out = BytesMut::new();
    write_extensions_header_filtered_into(&mut out, frame_index, extensions, encoded_frame.len(), sdk_1067);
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
    fn legacy_dynamic_starts_annex_b_at_byte_48() {
        let header = PicoDynamicHeader {
            frame_index: 7, pose: PoseHeader::identity(), gaze_x: 0.25, gaze_y: 0.75,
            timestamp_ns: 42, stat_encode_start: 11, stat_encode_finish: 13,
            stat_present_cost: 17,
        };
        let au = [0, 0, 0, 1, 0x40, 1];
        let pkt = header.serialize_versioned(&au, true);
        // 10.6.6 48-byte header: no gaze fields; timestamp sits at 0x20..0x28, followed by two
        // u32 stats at 0x28..0x30, and the access unit starts at byte 48.
        assert_eq!(&pkt[0..4], &7u32.to_be_bytes());
        assert_eq!(&pkt[32..40], &42i64.to_be_bytes());
        assert_eq!(&pkt[40..44], &11u32.to_be_bytes());
        assert_eq!(&pkt[44..48], &13u32.to_be_bytes());
        assert_eq!(&pkt[48..], &au);
        assert_eq!(&header.serialize(&au)[32..36], &0.25f32.to_le_bytes());
        assert_eq!(&header.serialize(&au)[36..40], &0.75f32.to_le_bytes());
        assert_eq!(&header.serialize(&au)[40..48], &42i64.to_be_bytes());
        assert_eq!(&header.serialize(&au)[48..52], &11u32.to_be_bytes());
        assert_eq!(&header.serialize(&au)[60..], &au);
    }

    #[test]
    fn sdk_1067_legacy_dynamic_parse_preserves_long_access_units() {
        let hdr = PicoDynamicHeader {
            frame_index: 0x12345678,
            pose: PoseHeader::identity(),
            timestamp_ns: 0x102030405060708,
            stat_encode_start: 11,
            stat_encode_finish: 13,
            ..Default::default()
        };
        let mut nal = vec![0, 0, 0, 1, 0x40, 1];
        nal.extend_from_slice(&[0xAB; 128]);
        let pkt = hdr.serialize_versioned(&nal, true);
        let (parsed, payload) = PicoDynamicHeader::parse_versioned(&pkt, true).unwrap();
        assert_eq!(parsed, hdr);
        assert_eq!(payload, nal.as_slice());
        for len in 0..LEGACY_DYNAMIC_HEADER_SIZE {
            assert!(PicoDynamicHeader::parse_versioned(&pkt[..len], true).is_err());
        }
        assert!(PicoDynamicHeader::parse_versioned(&pkt[..LEGACY_DYNAMIC_HEADER_SIZE], true).unwrap().1.is_empty());
    }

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
        let legacy = VideoPacketFormat {
            kind: PackageType::KDynamic,
            legacy_dynamic: true,
        };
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
    fn sdk_1067_extension_golden_header_and_filtering() {
        let format = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
        let exts = [
            DynamicExtension::LayerInfo(PoseHeader::identity()),
            DynamicExtension::TimeStatics {
                pose_generated_timestamp_ns: 1,
                capture_start_timestamp_ns: 2,
                present_time_cost_ns: 3,
            },
            DynamicExtension::CodecInfo { start_timestamp_ms: 4, finish_timestamp_ms: 5 },
            DynamicExtension::GazePoint2D { x: 0.5, y: 0.5 },
            DynamicExtension::Raw { ext_type: 8, data: vec![0; 20] },
        ];
        let au = [0, 0, 0, 1, 0x40, 1];
        let pkt = format.serialize_extensions(0x01020304, &exts, &au);
        assert_eq!(&pkt[..11], &[1, 2, 3, 4, 3, 0, 1, 0, 0, 0, 28]);
        assert_eq!(&pkt[23..27], &[0, 0, 128, 63]); // identity quaternion w, LE f32
        assert_eq!(&pkt[39..45], &[0, 2, 0, 0, 0, 24]);
        assert_eq!(&pkt[45..53], &1i64.to_be_bytes());
        assert_eq!(&pkt[69..75], &[0, 3, 0, 0, 0, 16]);
        assert_eq!(&pkt[91..], &au);
        let (index, parsed, payload) = parse_dynamic_extension_packet(&pkt).unwrap();
        assert_eq!(index, 0x01020304);
        assert_eq!(parsed.as_slice(), &exts[..3]);
        assert_eq!(payload, &au);
        for len in 0..91 {
            assert!(parse_dynamic_extension_packet(&pkt[..len]).is_err());
        }
        assert_eq!(serialize_dynamic_extension_packet(1, &exts, &au)[4], 5);
    }

    #[test]
    fn roundtrip_control_keyframe() {
        let pkt = serialize_control_packet(CONTROL_REQUEST_KEYFRAME);
        assert_eq!(&pkt[..], &[0xBD, 0x01]);
        assert_eq!(parse_control_packet(&pkt).unwrap(), CONTROL_REQUEST_KEYFRAME);
    }

    #[test]
    fn header_writers_match_serialize_helpers() {
        let au = [0, 0, 0, 1, 0x40, 0x01, 0xAA, 0xBB];
        let header = PicoDynamicHeader {
            frame_index: 99,
            pose: PoseHeader {
                orientation: [0.1, 0.2, 0.3, 0.9],
                position: [1.0, 2.0, -3.0],
            },
            gaze_x: 0.42,
            gaze_y: 0.67,
            timestamp_ns: 123_456_789,
            stat_encode_start: 4,
            stat_encode_finish: 9,
            stat_present_cost: 2,
        };
        for legacy in [false, true] {
            let mut buf = BytesMut::with_capacity(PicoDynamicHeader::header_size(legacy) + au.len());
            header.write_header_versioned(&mut buf, legacy);
            assert_eq!(buf.len(), PicoDynamicHeader::header_size(legacy));
            buf.put_slice(&au);
            assert_eq!(buf.freeze(), header.serialize_versioned(&au, legacy));
        }
        let exts = [
            DynamicExtension::LayerInfo(header.pose),
            DynamicExtension::TimeStatics {
                pose_generated_timestamp_ns: 10,
                capture_start_timestamp_ns: 20,
                present_time_cost_ns: 30,
            },
            DynamicExtension::CodecInfo {
                start_timestamp_ms: 40,
                finish_timestamp_ms: 50,
            },
            DynamicExtension::GazePoint2D { x: 0.3, y: 0.7 },
            DynamicExtension::Raw { ext_type: 8, data: vec![1, 2, 3] },
        ];
        for legacy_dynamic in [false, true] {
            let fmt = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic };
            let mut buf = fmt.write_extensions_header(0x0A0B_0C0D, &exts, au.len());
            assert!(buf.capacity() >= buf.len() + au.len());
            buf.put_slice(&au);
            assert_eq!(buf.freeze(), fmt.serialize_extensions(0x0A0B_0C0D, &exts, &au));
        }
    }

    #[test]
    fn prefix_builders_match_serialize_helpers() {
        let au = [0, 0, 0, 1, 0x40, 0x01, 0xAA, 0xBB];
        let header = PicoDynamicHeader {
            frame_index: 99,
            pose: PoseHeader {
                orientation: [0.1, 0.2, 0.3, 0.9],
                position: [1.0, 2.0, -3.0],
            },
            gaze_x: 0.42,
            gaze_y: 0.67,
            timestamp_ns: 1_797_000_000_000_000_000,
            stat_encode_start: 0,
            stat_encode_finish: 9,
            stat_present_cost: 2,
        };
        for legacy in [false, true] {
            let prefix = header.header_prefix_versioned(legacy);
            assert_eq!(prefix.len(), PicoDynamicHeader::header_size(legacy));
            let mut combined = BytesMut::with_capacity(prefix.len() + au.len());
            combined.put_slice(prefix.as_slice());
            combined.put_slice(&au);
            assert_eq!(combined.freeze(), header.serialize_versioned(&au, legacy));

            let fmt = VideoPacketFormat { kind: PackageType::KDynamic, legacy_dynamic: legacy };
            let dyn_prefix = fmt.dynamic_header_prefix(&header);
            let mut combined = BytesMut::with_capacity(dyn_prefix.len() + au.len());
            combined.put_slice(dyn_prefix.as_slice());
            combined.put_slice(&au);
            assert_eq!(combined.freeze(), fmt.serialize_dynamic(&header, &au));
        }

        let exts = [
            DynamicExtension::LayerInfo(header.pose),
            DynamicExtension::TimeStatics {
                pose_generated_timestamp_ns: 10,
                capture_start_timestamp_ns: 20,
                present_time_cost_ns: 30,
            },
            DynamicExtension::CodecInfo {
                start_timestamp_ms: 40,
                finish_timestamp_ms: 50,
            },
            DynamicExtension::GazePoint2D { x: 0.3, y: 0.7 },
            DynamicExtension::Raw { ext_type: 8, data: vec![1, 2, 3] },
        ];
        for legacy_dynamic in [false, true] {
            let fmt = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic };
            let prefix = fmt.extensions_header_prefix(0x0A0B_0C0D, &exts).unwrap();
            let mut combined = BytesMut::with_capacity(prefix.len() + au.len());
            combined.put_slice(prefix.as_slice());
            combined.put_slice(&au);
            assert_eq!(combined.freeze(), fmt.serialize_extensions(0x0A0B_0C0D, &exts, &au));
        }

        let fmt = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: false };
        let exact = [DynamicExtension::Raw {
            ext_type: 10,
            data: vec![0x5A; MAX_PACKET_PREFIX - 11],
        }];
        assert_eq!(fmt.extensions_header_prefix(1, &exact).unwrap().len(), MAX_PACKET_PREFIX);
        let oversized = [DynamicExtension::Raw {
            ext_type: 10,
            data: vec![0x5A; MAX_PACKET_PREFIX - 10],
        }];
        assert!(fmt.extensions_header_prefix(1, &oversized).is_none());
    }
}
