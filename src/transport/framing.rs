//! Wire framing matching `ps_base::TransportDataSenderRaw` / `TransportDataReceiverRaw`
//! and `ps_base::TransportClientTcp3::EnqueueReconnectHello`.
//!
//! Frame layout (with `enable_channel = true, enable_packet_len = true`):
//! ```text
//! +------------+--------------------+-------------------------+
//! | channel u8 | payload_len (be32) | payload (payload_len B) |
//! +------------+--------------------+-------------------------+
//! ```
//! Maximum allowed payload length is `0x2000000` (32 MiB).

use bytes::{Buf, BufMut, Bytes, BytesMut};
use thiserror::Error;

use super::{CHANNEL_RECONNECT_HELLO, TransportPacket};

pub const MAX_PACKET_LEN: usize = 0x0200_0000; // 32 MiB
pub const RECONNECT_MAGIC: &[u8; 4] = b"PRC1";

#[derive(Debug, Error)]
pub enum FramingError {
    #[error("packet length {0} exceeds maximum {MAX_PACKET_LEN}")]
    PacketTooLarge(usize),
    #[error("invalid reconnect hello")]
    InvalidReconnectHello,
}

/// Encode a single multiplexed packet into `[channel: u8][len: be32][payload]`.
pub fn encode_packet(channel: u8, payload: &[u8], out: &mut BytesMut) -> Result<(), FramingError> {
    if payload.len() > MAX_PACKET_LEN {
        return Err(FramingError::PacketTooLarge(payload.len()));
    }
    out.reserve(5 + payload.len());
    out.put_u8(channel);
    out.put_u32(payload.len() as u32);
    out.put_slice(payload);
    Ok(())
}

/// Encode the 17-byte TCP reconnect hello packet (`PRC1` + 8-byte big-endian token).
pub fn encode_reconnect_hello(session_token: u64) -> Bytes {
    let mut buf = BytesMut::with_capacity(17);
    buf.put_u8(CHANNEL_RECONNECT_HELLO);
    buf.put_u32(12);
    buf.put_slice(RECONNECT_MAGIC);
    buf.put_u64(session_token);
    buf.freeze()
}

/// Parse a reconnect hello payload (`PRC1` + be64 token).
pub fn parse_reconnect_hello(payload: &[u8]) -> Result<u64, FramingError> {
    if payload.len() != 12 || &payload[0..4] != RECONNECT_MAGIC {
        return Err(FramingError::InvalidReconnectHello);
    }
    Ok(u64::from_be_bytes(payload[4..12].try_into().unwrap()))
}

/// Incremental stream decoder for `TransportPacket` frames.
#[derive(Debug, Default)]
pub struct PacketDecoder {
    buf: BytesMut,
}

impl PacketDecoder {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(64 * 1024),
        }
    }

    pub fn buf_mut(&mut self) -> &mut BytesMut {
        &mut self.buf
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn decode_next(&mut self) -> Result<Option<TransportPacket>, FramingError> {
        if self.buf.len() < 5 {
            return Ok(None);
        }
        let channel = self.buf[0];
        let len = u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if len > MAX_PACKET_LEN {
            return Err(FramingError::PacketTooLarge(len));
        }
        if self.buf.len() < 5 + len {
            return Ok(None);
        }
        self.buf.advance(5);
        let payload = self.buf.split_to(len).freeze();
        Ok(Some(TransportPacket { channel, payload }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_framing_and_partial_reads() {
        let mut wire = BytesMut::new();
        encode_packet(0, b"hello", &mut wire).unwrap();
        encode_packet(3, b"world123", &mut wire).unwrap();

        let mut dec = PacketDecoder::new();
        // Feed 2 bytes at a time
        let mut packets = Vec::new();
        for chunk in wire.chunks(2) {
            dec.push(chunk);
            while let Some(pkt) = dec.decode_next().unwrap() {
                packets.push(pkt);
            }
        }
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].channel, 0);
        assert_eq!(&packets[0].payload[..], b"hello");
        assert_eq!(packets[1].channel, 3);
        assert_eq!(&packets[1].payload[..], b"world123");
    }

    #[test]
    fn reconnect_hello_exact_17_bytes() {
        let token = 0x0123_4567_89AB_CDEF;
        let hello = encode_reconnect_hello(token);
        assert_eq!(hello.len(), 17);
        assert_eq!(hello[0], 0xFE);
        assert_eq!(&hello[1..5], &[0, 0, 0, 12]);
        assert_eq!(&hello[5..9], b"PRC1");
        assert_eq!(parse_reconnect_hello(&hello[5..17]).unwrap(), token);
    }
}
