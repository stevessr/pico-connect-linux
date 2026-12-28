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

pub(super) fn packet_header(channel: u8, len: usize) -> Result<[u8; 5], FramingError> {
    if len > MAX_PACKET_LEN {
        return Err(FramingError::PacketTooLarge(len));
    }
    let [a, b, c, d] = (len as u32).to_be_bytes();
    Ok([channel, a, b, c, d])
}

/// Encode a single multiplexed packet into `[channel: u8][len: be32][payload]`.
pub fn encode_packet(channel: u8, payload: &[u8], out: &mut BytesMut) -> Result<(), FramingError> {
    let header = packet_header(channel, payload.len())?;
    out.reserve(5 + payload.len());
    out.put_slice(&header);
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
    /// Set after bytes were lost mid-frame (USB endpoint reset): the stream must be re-aligned
    /// to a frame boundary before decoding resumes.
    resync: bool,
}

/// Largest payload accepted as a plausible frame while re-aligning a broken stream.
const RESYNC_MAX_LEN: usize = 16 * 1024;
/// Highest channel id accepted as plausible while re-aligning (HMD channels are small).
const RESYNC_MAX_CHANNEL: u8 = 64;
/// Consecutive back-to-back plausible headers required to accept an alignment.
const RESYNC_CHAIN: usize = 3;

impl PacketDecoder {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(128 * 1024),
            resync: false,
        }
    }

    /// Drop everything buffered and re-align on the next frame boundary found in new data
    /// (frames carry no magic/CRC, so alignment is recovered from a chain of plausible headers).
    pub fn begin_resync(&mut self) {
        self.buf.clear();
        self.resync = true;
    }

    pub fn is_resyncing(&self) -> bool {
        self.resync
    }

    fn plausible_header_at(&self, pos: usize) -> Option<usize> {
        let h = self.buf.get(pos..pos + 5)?;
        let len = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
        (h[0] <= RESYNC_MAX_CHANNEL && len > 0 && len <= RESYNC_MAX_LEN).then_some(len)
    }

    /// Returns true once aligned; false if more data is needed.
    fn try_resync(&mut self) -> bool {
        let mut start = 0;
        while start + 5 <= self.buf.len() {
            let mut pos = start;
            let mut ok = 0;
            let mut need_more = false;
            while ok < RESYNC_CHAIN {
                if pos + 5 > self.buf.len() {
                    need_more = true;
                    break;
                }
                match self.plausible_header_at(pos) {
                    Some(len) => {
                        ok += 1;
                        pos += 5 + len;
                    }
                    None => break,
                }
            }
            if ok == RESYNC_CHAIN {
                self.buf.advance(start);
                self.resync = false;
                return true;
            }
            if need_more {
                // Candidate still consistent but unverified: keep it and wait for more bytes.
                self.buf.advance(start);
                if self.buf.len() > 4 * RESYNC_MAX_LEN {
                    // Pathological: drop the candidate byte and keep scanning next time.
                    self.buf.advance(1);
                }
                return false;
            }
            start += 1;
        }
        let keep = self.buf.len().min(4);
        let drop = self.buf.len() - keep;
        self.buf.advance(drop);
        false
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn read_buf_mut(&mut self, min_spare: usize) -> &mut BytesMut {
        if self.buf.capacity() - self.buf.len() < min_spare {
            self.buf.reserve(min_spare);
        }
        &mut self.buf
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    pub fn peek_header(&self) -> Option<(u8, u32)> {
        if self.buf.len() < 5 {
            return None;
        }
        let channel = self.buf[0];
        let len = u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]);
        Some((channel, len))
    }

    pub fn peek_bytes(&self, n: usize) -> &[u8] {
        let take = n.min(self.buf.len());
        &self.buf[..take]
    }

    pub fn decode_next(&mut self) -> Result<Option<TransportPacket>, FramingError> {
        self.decode_next_with_limit(MAX_PACKET_LEN)
    }

    pub fn decode_next_with_limit(
        &mut self,
        max_packet_len: usize,
    ) -> Result<Option<TransportPacket>, FramingError> {
        if self.resync && !self.try_resync() {
            return Ok(None);
        }
        if self.buf.len() < 5 {
            return Ok(None);
        }
        let channel = self.buf[0];
        let len = u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if len > max_packet_len {
            return Err(FramingError::PacketTooLarge(len));
        }
        if self.buf.len() < 5 + len {
            return Ok(None);
        }
        self.buf.advance(5);
        let payload = self.buf.split_to(len).freeze();
        Ok(Some(TransportPacket::new(channel, payload)))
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
    fn resync_after_mid_frame_loss() {
        let mut wire = BytesMut::new();
        for i in 0..6u8 {
            encode_packet(3 + (i % 3), &vec![0xAB ^ i; 200 + i as usize * 17], &mut wire).unwrap();
        }
        let mut dec = PacketDecoder::new();
        dec.begin_resync();
        // Lose the first 37 bytes (mid-frame), then feed the rest in odd-sized chunks.
        for chunk in wire[37..].chunks(61) {
            dec.push(chunk);
        }
        let mut got = Vec::new();
        while let Some(p) = dec.decode_next().unwrap() {
            got.push(p.payload.len());
        }
        // First frame is lost; frames 1..=5 must decode intact.
        assert_eq!(got, (1..6).map(|i| 200 + i * 17).collect::<Vec<_>>());
        assert!(!dec.is_resyncing());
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
