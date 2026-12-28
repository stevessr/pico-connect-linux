pub mod framing;
mod speaker;
pub mod tcp;
pub(crate) mod lan;
pub mod usb;

use std::fmt;

use bytes::Bytes;

/// Maximum length of an inline stack-allocated packet prefix.
/// Covers `KDynamic` (60 B), legacy 10.6.6 `KDynamic` (48 B), and desktop
/// `KDynamicExtension` headers (`TimeStatics` + `CodecInfo` = 57 B, or with
/// `LayerInfo` + `GazePoint2D` = 105 B) without heap allocation.
pub const MAX_PACKET_PREFIX: usize = 128;

/// Optional small stack-allocated header prepended before [`TransportPacket::payload`]
/// on the wire so callers that already own a `Bytes` access unit can avoid copying it.
#[derive(Clone, Copy)]
pub struct PacketPrefix {
    bytes: [u8; MAX_PACKET_PREFIX],
    len: u8,
}

impl PacketPrefix {
    #[inline]
    pub const fn empty() -> Self {
        Self {
            bytes: [0; MAX_PACKET_PREFIX],
            len: 0,
        }
    }

    #[inline]
    pub fn from_slice(src: &[u8]) -> Option<Self> {
        if src.len() > MAX_PACKET_PREFIX {
            return None;
        }
        let mut out = Self::empty();
        out.bytes[..src.len()].copy_from_slice(src);
        out.len = src.len() as u8;
        Some(out)
    }

    #[inline]
    pub fn build(write: impl FnOnce(&mut [u8]) -> Option<usize>) -> Option<Self> {
        let mut out = Self::empty();
        let len = write(&mut out.bytes)?;
        debug_assert!(len <= MAX_PACKET_PREFIX);
        if len > MAX_PACKET_PREFIX {
            return None;
        }
        out.len = len as u8;
        Some(out)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

impl PartialEq for PacketPrefix {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for PacketPrefix {}

impl fmt::Debug for PacketPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_slice().fmt(f)
    }
}

/// A single multiplexed packet over TCP or USB transport.
#[derive(Debug, Clone)]
pub struct TransportPacket {
    pub channel: u8,
    pub prefix: Option<PacketPrefix>,
    pub payload: Bytes,
}

impl TransportPacket {
    #[inline]
    pub const fn new(channel: u8, payload: Bytes) -> Self {
        Self {
            channel,
            prefix: None,
            payload,
        }
    }

    #[inline]
    pub fn with_prefix(channel: u8, prefix: Option<PacketPrefix>, payload: Bytes) -> Self {
        Self {
            channel,
            prefix: prefix.filter(|p| !p.is_empty()),
            payload,
        }
    }

    #[inline]
    pub fn prefix_slice(&self) -> &[u8] {
        self.prefix.as_ref().map_or(&[], PacketPrefix::as_slice)
    }

    /// Total wire payload length (`prefix.len() + payload.len()`).
    #[inline]
    pub fn total_len(&self) -> usize {
        self.prefix_slice().len() + self.payload.len()
    }

    /// Copy the first 4 wire bytes, spanning `prefix` and `payload` if needed.
    #[inline]
    pub(crate) fn first_4_bytes(&self) -> Option<[u8; 4]> {
        let mut out = [0u8; 4];
        let mut filled = 0;
        for part in [self.prefix_slice(), self.payload.as_ref()] {
            let take = (4 - filled).min(part.len());
            out[filled..filled + take].copy_from_slice(&part[..take]);
            filled += take;
            if filled == 4 {
                return Some(out);
            }
        }
        None
    }
}

/// Primary RPC control channel (StreamingServer).
pub const CHANNEL_RPC_MAIN: u8 = 0;

/// Special TCP reconnect hello channel (`0xFE` = -2 as i8).
pub const CHANNEL_RECONNECT_HELLO: u8 = 0xFE;
