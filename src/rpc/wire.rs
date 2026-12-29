//! Exact wire format of `ps_rpc::Rpc` (disassembled from `ps_server`).
//!
//! First byte high nibble (`b0 >> 4`) selects packet kind:
//! - `1` (`0x10`): Raw message -> `[0x10][raw_bytes]`
//! - `2` (`0x20..0x2F`): Notify -> `[0x2000 | (cmd_id & 0x0FFF) : be16][protobuf_bytes]`
//! - `3` (`0x30`): Request -> `[0x30][protobuf ps_rpc::Request]`
//! - `4` (`0x40`): Response -> `[0x40][protobuf ps_rpc::Response]`

use bytes::{BufMut, Bytes, BytesMut};
use prost::Message;
use thiserror::Error;

use crate::proto::ps_rpc;

/// Command IDs for Channel 0 `ps_rpc::StreamingServer`.
pub mod streaming_cmd {
    // Requests (type 3)
    pub const CONNECT_PEER_SERVICE: u32 = 101; // 0x0065
    pub const DISCONNECT_PEER_SERVICE: u32 = 102; // 0x0066
    pub const PROCESS_SERVICE_REQUEST: u32 = 201; // 0x00C9
    pub const COMPATIBLE_CONNECT_PEER_SERVICE: u32 = 1001; // 0x03E9
    pub const COMPATIBLE_CREATE_SESSION: u32 = 2001; // 0x07D1
    pub const COMPATIBLE_UPDATE_SESSION_STATE: u32 = 2002; // 0x07D2
    pub const KEEP_ALIVE: u32 = 3001; // 0x0BB9
    pub const CLOCK_SYNC: u32 = 3002; // 0x0BBA

    // Notifies (type 2)
    pub const PROCESS_SERVICE_NOTIFY: u16 = 202; // 0x00CA
    pub const COMPATIBLE_UPDATE_CLIENT_INFO: u16 = 2003; // 0x07D3
    pub const COMPATIBLE_PROCESS_SERVICE_EVENT: u16 = 2004; // 0x07D4
}

/// Command IDs for `ps_rpc::EventServer` (Switch channel `"PICOConnect"` & Session `EventStream`).
pub mod event_cmd {
    pub const REQUEST_EVENT: u32 = 101; // 0x0065
    pub const NOTIFY_EVENT: u16 = 201; // 0x00C9
}

#[derive(Debug, Error)]
pub enum RpcWireError {
    #[error("empty RPC payload")]
    Empty,
    #[error("truncated RPC notify header")]
    TruncatedNotify,
    #[error("unknown RPC message type nibble: {0}")]
    UnknownType(u8),
    #[error("protobuf decode error: {0}")]
    Decode(#[from] prost::DecodeError),
}

pub const RPC_TX_SLAB_BYTES: usize = 4096;

#[derive(Debug, Clone)]
pub enum RpcMessage {
    Raw(Bytes),
    Notify { cmd_id: u16, body: Bytes },
    Request(ps_rpc::Request),
    Response(ps_rpc::Response),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BorrowedEventMessage<'a> {
    pub event_id: i32,
    pub event_type: &'a [u8],
    pub contents: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorrowedRpcMessage<'a> {
    Raw(&'a [u8]),
    Notify {
        cmd_id: u16,
        body: &'a [u8],
    },
    Request {
        cmd_id: u32,
        request_id: u32,
        body: &'a [u8],
    },
    Response {
        request_id: u32,
        error_code: i32,
        body: &'a [u8],
    },
}

pub fn encode_raw(body: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(1 + body.len());
    out.put_u8(0x10);
    out.put_slice(body);
    out.freeze()
}

pub fn encode_notify(cmd_id: u16, body: &[u8]) -> Bytes {
    let header: u16 = 0x2000 | (cmd_id & 0x0FFF);
    let mut out = BytesMut::with_capacity(2 + body.len());
    out.put_u16(header);
    out.put_slice(body);
    out.freeze()
}

pub fn encode_notify_proto<M: Message>(cmd_id: u16, msg: &M) -> Bytes {
    let header: u16 = 0x2000 | (cmd_id & 0x0FFF);
    let mut out = BytesMut::with_capacity(2 + msg.encoded_len());
    out.put_u16(header);
    msg.encode(&mut out).expect("BytesMut encode infallible");
    out.freeze()
}

pub fn encode_request(cmd_id: u32, request_id: u32, body: Vec<u8>) -> Bytes {
    let req = ps_rpc::Request {
        cmd_id,
        request_id,
        body,
    };
    let mut out = BytesMut::with_capacity(1 + req.encoded_len());
    out.put_u8(0x30);
    req.encode(&mut out).expect("BytesMut encode infallible");
    out.freeze()
}

fn len_delimited_len(tag: u32, payload_len: usize) -> usize {
    if payload_len == 0 {
        0
    } else {
        prost::encoding::key_len(tag)
            + prost::encoding::encoded_len_varint(payload_len as u64)
            + payload_len
    }
}

fn write_bytes_field(tag: u32, data: &[u8], out: &mut BytesMut) {
    if !data.is_empty() {
        prost::encoding::encode_key(tag, prost::encoding::WireType::LengthDelimited, out);
        prost::encoding::encode_varint(data.len() as u64, out);
        out.put_slice(data);
    }
}

fn write_message_field<M: Message>(tag: u32, msg: &M, msg_len: usize, out: &mut BytesMut) {
    if msg_len != 0 {
        prost::encoding::encode_key(tag, prost::encoding::WireType::LengthDelimited, out);
        prost::encoding::encode_varint(msg_len as u64, out);
        msg.encode(out).expect("BytesMut encode infallible");
    }
}

fn event_message_len(event_type: &str, msg_len: usize) -> usize {
    len_delimited_len(2, event_type.len()) + len_delimited_len(3, msg_len)
}

fn write_event_message_fields<M: Message>(
    event_type: &str,
    msg: &M,
    msg_len: usize,
    out: &mut BytesMut,
) {
    write_bytes_field(2, event_type.as_bytes(), out);
    write_message_field(3, msg, msg_len, out);
}

/// Encode a proto3 `ps_rpc::EventMessage` (`event_id = 0`) in a single allocation.
pub fn encode_event_message<M: Message>(event_type: &str, msg: &M) -> Bytes {
    let msg_len = msg.encoded_len();
    let mut out = BytesMut::with_capacity(event_message_len(event_type, msg_len));
    write_event_message_fields(event_type, msg, msg_len, &mut out);
    out.freeze()
}

/// Encode a `0x2000 | cmd_id` notify wrapping a proto3 `ps_rpc::EventMessage` in one allocation.
pub fn encode_notify_event_message<M: Message>(cmd_id: u16, event_type: &str, msg: &M) -> Bytes {
    let msg_len = msg.encoded_len();
    let header: u16 = 0x2000 | (cmd_id & 0x0FFF);
    let mut out = BytesMut::with_capacity(2 + event_message_len(event_type, msg_len));
    out.put_u16(header);
    write_event_message_fields(event_type, msg, msg_len, &mut out);
    out.freeze()
}

/// Encode a proto3 `ps_rpc::EventMessage` (`event_id = 0`) using a reusable TX slab,
/// bypassing the slab when `total > RPC_TX_SLAB_BYTES`.
pub fn encode_event_message_into<M: Message>(
    slab: &mut BytesMut,
    event_type: &str,
    msg: &M,
) -> Bytes {
    let msg_len = msg.encoded_len();
    let total = event_message_len(event_type, msg_len);
    if total > RPC_TX_SLAB_BYTES {
        let mut out = BytesMut::with_capacity(total);
        write_event_message_fields(event_type, msg, msg_len, &mut out);
        return out.freeze();
    }
    slab.clear();
    if slab.capacity() < total {
        slab.reserve(RPC_TX_SLAB_BYTES);
    }
    write_event_message_fields(event_type, msg, msg_len, slab);
    slab.split().freeze()
}

/// Encode a `0x2000 | cmd_id` notify wrapping a proto3 `ps_rpc::EventMessage` using a reusable TX slab,
/// bypassing the slab when `total > RPC_TX_SLAB_BYTES`.
pub fn encode_notify_event_message_into<M: Message>(
    slab: &mut BytesMut,
    cmd_id: u16,
    event_type: &str,
    msg: &M,
) -> Bytes {
    let msg_len = msg.encoded_len();
    let total = 2 + event_message_len(event_type, msg_len);
    let header: u16 = 0x2000 | (cmd_id & 0x0FFF);
    if total > RPC_TX_SLAB_BYTES {
        let mut out = BytesMut::with_capacity(total);
        out.put_u16(header);
        write_event_message_fields(event_type, msg, msg_len, &mut out);
        return out.freeze();
    }
    slab.clear();
    if slab.capacity() < total {
        slab.reserve(RPC_TX_SLAB_BYTES);
    }
    slab.put_u16(header);
    write_event_message_fields(event_type, msg, msg_len, slab);
    slab.split().freeze()
}

pub fn encode_request_proto_into<M: Message>(
    slab: &mut BytesMut,
    cmd_id: u32,
    request_id: u32,
    msg: &M,
) -> Bytes {
    let msg_len = msg.encoded_len();
    let total = 1
        + if cmd_id != 0 {
            prost::encoding::uint32::encoded_len(1, &cmd_id)
        } else {
            0
        }
        + if request_id != 0 {
            prost::encoding::uint32::encoded_len(2, &request_id)
        } else {
            0
        }
        + len_delimited_len(3, msg_len);
    let write_to = |out: &mut BytesMut| {
        out.put_u8(0x30);
        if cmd_id != 0 {
            prost::encoding::uint32::encode(1, &cmd_id, out);
        }
        if request_id != 0 {
            prost::encoding::uint32::encode(2, &request_id, out);
        }
        write_message_field(3, msg, msg_len, out);
    };
    if total > RPC_TX_SLAB_BYTES {
        let mut out = BytesMut::with_capacity(total);
        write_to(&mut out);
        return out.freeze();
    }
    slab.clear();
    if slab.capacity() < total {
        slab.reserve(RPC_TX_SLAB_BYTES);
    }
    write_to(slab);
    slab.split().freeze()
}

pub fn encode_request_proto<M: Message>(cmd_id: u32, request_id: u32, msg: &M) -> Bytes {
    let msg_len = msg.encoded_len();
    let total = 1
        + if cmd_id != 0 {
            prost::encoding::uint32::encoded_len(1, &cmd_id)
        } else {
            0
        }
        + if request_id != 0 {
            prost::encoding::uint32::encoded_len(2, &request_id)
        } else {
            0
        }
        + len_delimited_len(3, msg_len);
    let mut out = BytesMut::with_capacity(total);
    out.put_u8(0x30);
    if cmd_id != 0 {
        prost::encoding::uint32::encode(1, &cmd_id, &mut out);
    }
    if request_id != 0 {
        prost::encoding::uint32::encode(2, &request_id, &mut out);
    }
    write_message_field(3, msg, msg_len, &mut out);
    out.freeze()
}

pub fn encode_response(request_id: u32, error_code: i32, body: Vec<u8>) -> Bytes {
    let resp = ps_rpc::Response {
        request_id,
        error_code,
        body,
    };
    let mut out = BytesMut::with_capacity(1 + resp.encoded_len());
    out.put_u8(0x40);
    resp.encode(&mut out).expect("BytesMut encode infallible");
    out.freeze()
}

pub fn encode_response_proto_into<M: Message>(
    slab: &mut BytesMut,
    request_id: u32,
    error_code: i32,
    msg: &M,
) -> Bytes {
    let msg_len = msg.encoded_len();
    let total = 1
        + if request_id != 0 {
            prost::encoding::uint32::encoded_len(1, &request_id)
        } else {
            0
        }
        + if error_code != 0 {
            prost::encoding::int32::encoded_len(2, &error_code)
        } else {
            0
        }
        + len_delimited_len(3, msg_len);
    let write_to = |out: &mut BytesMut| {
        out.put_u8(0x40);
        if request_id != 0 {
            prost::encoding::uint32::encode(1, &request_id, out);
        }
        if error_code != 0 {
            prost::encoding::int32::encode(2, &error_code, out);
        }
        write_message_field(3, msg, msg_len, out);
    };
    if total > RPC_TX_SLAB_BYTES {
        let mut out = BytesMut::with_capacity(total);
        write_to(&mut out);
        return out.freeze();
    }
    slab.clear();
    if slab.capacity() < total {
        slab.reserve(RPC_TX_SLAB_BYTES);
    }
    write_to(slab);
    slab.split().freeze()
}

pub fn encode_response_proto<M: Message>(request_id: u32, error_code: i32, msg: &M) -> Bytes {
    let msg_len = msg.encoded_len();
    let total = 1
        + if request_id != 0 {
            prost::encoding::uint32::encoded_len(1, &request_id)
        } else {
            0
        }
        + if error_code != 0 {
            prost::encoding::int32::encoded_len(2, &error_code)
        } else {
            0
        }
        + len_delimited_len(3, msg_len);
    let mut out = BytesMut::with_capacity(total);
    out.put_u8(0x40);
    if request_id != 0 {
        prost::encoding::uint32::encode(1, &request_id, &mut out);
    }
    if error_code != 0 {
        prost::encoding::int32::encode(2, &error_code, &mut out);
    }
    write_message_field(3, msg, msg_len, &mut out);
    out.freeze()
}

/// Encode a `0x40` response wrapping a proto3 `ps_rpc::EventMessage` using a reusable TX slab.
pub fn encode_response_event_message_into<M: Message>(
    slab: &mut BytesMut,
    request_id: u32,
    error_code: i32,
    event_type: &str,
    msg: &M,
) -> Bytes {
    let msg_len = msg.encoded_len();
    let em_len = event_message_len(event_type, msg_len);
    let total = 1
        + if request_id != 0 {
            prost::encoding::uint32::encoded_len(1, &request_id)
        } else {
            0
        }
        + if error_code != 0 {
            prost::encoding::int32::encoded_len(2, &error_code)
        } else {
            0
        }
        + len_delimited_len(3, em_len);
    let write_to = |out: &mut BytesMut| {
        out.put_u8(0x40);
        if request_id != 0 {
            prost::encoding::uint32::encode(1, &request_id, out);
        }
        if error_code != 0 {
            prost::encoding::int32::encode(2, &error_code, out);
        }
        if em_len != 0 {
            prost::encoding::encode_key(3, prost::encoding::WireType::LengthDelimited, out);
            prost::encoding::encode_varint(em_len as u64, out);
            write_event_message_fields(event_type, msg, msg_len, out);
        }
    };
    if total > RPC_TX_SLAB_BYTES {
        let mut out = BytesMut::with_capacity(total);
        write_to(&mut out);
        return out.freeze();
    }
    slab.clear();
    if slab.capacity() < total {
        slab.reserve(RPC_TX_SLAB_BYTES);
    }
    write_to(slab);
    slab.split().freeze()
}

/// Encode a `0x40` response wrapping a proto3 `ps_rpc::EventMessage` in one allocation.
pub fn encode_response_event_message<M: Message>(
    request_id: u32,
    error_code: i32,
    event_type: &str,
    msg: &M,
) -> Bytes {
    let msg_len = msg.encoded_len();
    let em_len = event_message_len(event_type, msg_len);
    let total = 1
        + if request_id != 0 {
            prost::encoding::uint32::encoded_len(1, &request_id)
        } else {
            0
        }
        + if error_code != 0 {
            prost::encoding::int32::encoded_len(2, &error_code)
        } else {
            0
        }
        + len_delimited_len(3, em_len);
    let mut out = BytesMut::with_capacity(total);
    out.put_u8(0x40);
    if request_id != 0 {
        prost::encoding::uint32::encode(1, &request_id, &mut out);
    }
    if error_code != 0 {
        prost::encoding::int32::encode(2, &error_code, &mut out);
    }
    if em_len != 0 {
        prost::encoding::encode_key(3, prost::encoding::WireType::LengthDelimited, &mut out);
        prost::encoding::encode_varint(em_len as u64, &mut out);
        write_event_message_fields(event_type, msg, msg_len, &mut out);
    }
    out.freeze()
}

#[inline]
fn decode_bytes_borrowed<'a>(buf: &mut &'a [u8]) -> Result<&'a [u8], prost::DecodeError> {
    let len = prost::encoding::decode_varint(buf)?;
    if len > buf.len() as u64 {
        return Err(prost::DecodeError::new("buffer underflow"));
    }
    let len = len as usize;
    let (head, tail) = buf.split_at(len);
    *buf = tail;
    Ok(head)
}

/// Zero-copy decode of a proto3 `ps_rpc::EventMessage`.
pub fn decode_event_message_borrowed(
    mut buf: &[u8],
) -> Result<BorrowedEventMessage<'_>, prost::DecodeError> {
    use prost::encoding::{DecodeContext, WireType, check_wire_type, decode_key, decode_varint, skip_field};

    let ctx = DecodeContext::default();
    let mut event_id = 0i32;
    let mut event_type: &[u8] = &[];
    let mut contents: &[u8] = &[];

    while !buf.is_empty() {
        let (tag, wire_type) = decode_key(&mut buf)?;
        match tag {
            1 => {
                check_wire_type(WireType::Varint, wire_type)?;
                event_id = decode_varint(&mut buf)? as i32;
            }
            2 => {
                check_wire_type(WireType::LengthDelimited, wire_type)?;
                event_type = decode_bytes_borrowed(&mut buf)?;
            }
            3 => {
                check_wire_type(WireType::LengthDelimited, wire_type)?;
                contents = decode_bytes_borrowed(&mut buf)?;
            }
            _ => skip_field(wire_type, tag, &mut buf, ctx.clone())?,
        }
    }

    Ok(BorrowedEventMessage {
        event_id,
        event_type,
        contents,
    })
}

/// Zero-copy decode of a `ps_rpc::Rpc` frame.
pub fn decode_rpc_borrowed(payload: &[u8]) -> Result<BorrowedRpcMessage<'_>, RpcWireError> {
    use prost::encoding::{DecodeContext, WireType, check_wire_type, decode_key, decode_varint, skip_field};

    if payload.is_empty() {
        return Err(RpcWireError::Empty);
    }
    let kind = payload[0] >> 4;
    match kind {
        1 => Ok(BorrowedRpcMessage::Raw(&payload[1..])),
        2 => {
            if payload.len() < 2 {
                return Err(RpcWireError::TruncatedNotify);
            }
            let hdr = u16::from_be_bytes([payload[0], payload[1]]);
            let cmd_id = hdr & 0x0FFF;
            Ok(BorrowedRpcMessage::Notify {
                cmd_id,
                body: &payload[2..],
            })
        }
        3 => {
            let mut buf = &payload[1..];
            let ctx = DecodeContext::default();
            let mut cmd_id = 0u32;
            let mut request_id = 0u32;
            let mut body: &[u8] = &[];
            while !buf.is_empty() {
                let (tag, wire_type) = decode_key(&mut buf)?;
                match tag {
                    1 => {
                        check_wire_type(WireType::Varint, wire_type)?;
                        cmd_id = decode_varint(&mut buf)? as u32;
                    }
                    2 => {
                        check_wire_type(WireType::Varint, wire_type)?;
                        request_id = decode_varint(&mut buf)? as u32;
                    }
                    3 => {
                        check_wire_type(WireType::LengthDelimited, wire_type)?;
                        body = decode_bytes_borrowed(&mut buf)?;
                    }
                    _ => skip_field(wire_type, tag, &mut buf, ctx.clone())?,
                }
            }
            Ok(BorrowedRpcMessage::Request {
                cmd_id,
                request_id,
                body,
            })
        }
        4 => {
            let mut buf = &payload[1..];
            let ctx = DecodeContext::default();
            let mut request_id = 0u32;
            let mut error_code = 0i32;
            let mut body: &[u8] = &[];
            while !buf.is_empty() {
                let (tag, wire_type) = decode_key(&mut buf)?;
                match tag {
                    1 => {
                        check_wire_type(WireType::Varint, wire_type)?;
                        request_id = decode_varint(&mut buf)? as u32;
                    }
                    2 => {
                        check_wire_type(WireType::Varint, wire_type)?;
                        error_code = decode_varint(&mut buf)? as i32;
                    }
                    3 => {
                        check_wire_type(WireType::LengthDelimited, wire_type)?;
                        body = decode_bytes_borrowed(&mut buf)?;
                    }
                    _ => skip_field(wire_type, tag, &mut buf, ctx.clone())?,
                }
            }
            Ok(BorrowedRpcMessage::Response {
                request_id,
                error_code,
                body,
            })
        }
        other => Err(RpcWireError::UnknownType(other)),
    }
}

pub fn decode_rpc(payload: Bytes) -> Result<RpcMessage, RpcWireError> {
    if payload.is_empty() {
        return Err(RpcWireError::Empty);
    }
    let kind = payload[0] >> 4;
    match kind {
        1 => Ok(RpcMessage::Raw(payload.slice(1..))),
        2 => {
            if payload.len() < 2 {
                return Err(RpcWireError::TruncatedNotify);
            }
            let hdr = u16::from_be_bytes([payload[0], payload[1]]);
            let cmd_id = hdr & 0x0FFF;
            Ok(RpcMessage::Notify {
                cmd_id,
                body: payload.slice(2..),
            })
        }
        3 => {
            let req = ps_rpc::Request::decode(&payload[1..])?;
            Ok(RpcMessage::Request(req))
        }
        4 => {
            let resp = ps_rpc::Response::decode(&payload[1..])?;
            Ok(RpcMessage::Response(resp))
        }
        other => Err(RpcWireError::UnknownType(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_notify_request_response() {
        // Notify cmd_id 0x07D4 (2004)
        let n = encode_notify(streaming_cmd::COMPATIBLE_PROCESS_SERVICE_EVENT, b"abc");
        assert_eq!(&n[0..2], &[0x27, 0xD4]);
        match decode_rpc(n).unwrap() {
            RpcMessage::Notify { cmd_id, body } => {
                assert_eq!(cmd_id, 2004);
                assert_eq!(&body[..], b"abc");
            }
            _ => panic!("expected notify"),
        }

        // Request cmd_id 101
        let r = encode_request(streaming_cmd::CONNECT_PEER_SERVICE, 42, b"req".to_vec());
        assert_eq!(r[0], 0x30);
        match decode_rpc(r).unwrap() {
            RpcMessage::Request(req) => {
                assert_eq!(req.cmd_id, 101);
                assert_eq!(req.request_id, 42);
                assert_eq!(req.body, b"req");
            }
            _ => panic!("expected request"),
        }

        // Response
        let rsp = encode_response(42, 0, b"ok".to_vec());
        assert_eq!(rsp[0], 0x40);
        match decode_rpc(rsp).unwrap() {
            RpcMessage::Response(resp) => {
                assert_eq!(resp.request_id, 42);
                assert_eq!(resp.error_code, 0);
                assert_eq!(resp.body, b"ok");
            }
            _ => panic!("expected response"),
        }
    }

    #[test]
    fn single_alloc_proto_encoders_match_prost() {
        let payload = ps_rpc::Result {
            result_code: -5,
            description: "hello".to_owned(),
        };
        let em = crate::proto::make_event_message("ps_rpc.Result", &payload);

        assert_eq!(
            encode_request_proto(101, 7, &payload),
            encode_request(101, 7, payload.encode_to_vec())
        );
        assert_eq!(
            encode_request_proto(0, 0, &ps_rpc::Result::default()),
            encode_request(0, 0, Vec::new())
        );
        assert_eq!(
            encode_response_proto(42, -13, &payload),
            encode_response(42, -13, payload.encode_to_vec())
        );
        assert_eq!(
            encode_response_proto(0, 0, &ps_rpc::Result::default()),
            encode_response(0, 0, Vec::new())
        );
        assert_eq!(
            encode_event_message("ps_rpc.Result", &payload),
            Bytes::from(em.encode_to_vec())
        );
        assert_eq!(
            encode_notify_event_message(0x00C9, "ps_rpc.Result", &payload),
            encode_notify_proto(0x00C9, &em)
        );
        assert_eq!(
            encode_response_event_message(42, -3, "ps_rpc.Result", &payload),
            encode_response_proto(42, -3, &em)
        );
    }

    #[test]
    fn borrowed_decode_matches_prost_across_edge_cases() {
        use prost::encoding::{WireType, encode_key, encode_varint};

        // Empty / normal EventMessage
        let empty = decode_event_message_borrowed(&[]).unwrap();
        let em_empty = ps_rpc::EventMessage::decode(&[][..]).unwrap();
        assert_eq!(empty.event_id, em_empty.event_id);
        assert_eq!(empty.event_type, em_empty.event_type.as_slice());
        assert_eq!(empty.contents, em_empty.contents.as_slice());

        // Normal roundtrip via borrowed RPC + EventMessage
        let inner = ps_rpc::Result {
            result_code: -42,
            description: "ok".to_owned(),
        };
        let em = crate::proto::make_event_message("pico.TestEvent", &inner);
        let em_bytes = em.encode_to_vec();
        let b_em = decode_event_message_borrowed(&em_bytes).unwrap();
        assert_eq!(b_em.event_id, em.event_id);
        assert_eq!(b_em.event_type, em.event_type.as_slice());
        assert_eq!(b_em.contents, em.contents.as_slice());
        assert_eq!(b_em.event_type.as_ptr(), em_bytes[b_em.event_type.as_ptr() as usize - em_bytes.as_ptr() as usize..].as_ptr());

        // Raw & Notify borrowed
        let raw = encode_raw(b"xyz");
        assert_eq!(decode_rpc_borrowed(&raw).unwrap(), BorrowedRpcMessage::Raw(b"xyz"));
        assert!(matches!(decode_rpc_borrowed(&[]), Err(RpcWireError::Empty)));
        assert!(matches!(decode_rpc_borrowed(&[0x20]), Err(RpcWireError::TruncatedNotify)));
        assert!(matches!(decode_rpc_borrowed(&[0x50]), Err(RpcWireError::UnknownType(5))));

        let notify = encode_notify(0x07D4, b"abc");
        assert_eq!(
            decode_rpc_borrowed(&notify).unwrap(),
            BorrowedRpcMessage::Notify { cmd_id: 2004, body: b"abc" }
        );

        // Out-of-order + repeated singular (last-value-wins) + negative int32 + all unknown wire types (incl. group)
        let mut buf = Vec::new();
        // field 3 first
        encode_key(3, WireType::LengthDelimited, &mut buf);
        encode_varint(3, &mut buf);
        buf.extend_from_slice(b"old");
        // unknown varint (field 10)
        encode_key(10, WireType::Varint, &mut buf);
        encode_varint(u64::MAX, &mut buf);
        // unknown 64-bit (field 11)
        encode_key(11, WireType::SixtyFourBit, &mut buf);
        buf.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        // unknown length-delimited (field 12)
        encode_key(12, WireType::LengthDelimited, &mut buf);
        encode_varint(4, &mut buf);
        buf.extend_from_slice(b"skip");
        // unknown group (field 13) with nested unknown 32-bit (field 14)
        encode_key(13, WireType::StartGroup, &mut buf);
        encode_key(14, WireType::ThirtyTwoBit, &mut buf);
        buf.extend_from_slice(&0x1122_3344u32.to_le_bytes());
        encode_key(13, WireType::EndGroup, &mut buf);
        // field 1 positive then negative (last wins)
        encode_key(1, WireType::Varint, &mut buf);
        encode_varint(99, &mut buf);
        encode_key(1, WireType::Varint, &mut buf);
        encode_varint((-12345i32) as i64 as u64, &mut buf);
        // field 2 twice (last wins)
        encode_key(2, WireType::LengthDelimited, &mut buf);
        encode_varint(1, &mut buf);
        buf.push(b'A');
        encode_key(2, WireType::LengthDelimited, &mut buf);
        encode_varint(5, &mut buf);
        buf.extend_from_slice(b"Final");
        // field 3 overwritten (last wins)
        encode_key(3, WireType::LengthDelimited, &mut buf);
        encode_varint(3, &mut buf);
        buf.extend_from_slice(b"new");

        let prost_em = ps_rpc::EventMessage::decode(buf.as_slice()).unwrap();
        let got_em = decode_event_message_borrowed(&buf).unwrap();
        assert_eq!(got_em.event_id, prost_em.event_id);
        assert_eq!(got_em.event_id, -12345);
        assert_eq!(got_em.event_type, prost_em.event_type.as_slice());
        assert_eq!(got_em.event_type, b"Final");
        assert_eq!(got_em.contents, prost_em.contents.as_slice());
        assert_eq!(got_em.contents, b"new");

        // Request parity with out-of-order, repeated, unknown fields
        let mut req_frame = vec![0x30];
        encode_key(3, WireType::LengthDelimited, &mut req_frame);
        encode_varint(3, &mut req_frame);
        req_frame.extend_from_slice(b"old");
        encode_key(9, WireType::ThirtyTwoBit, &mut req_frame);
        req_frame.extend_from_slice(&[1, 2, 3, 4]);
        encode_key(2, WireType::Varint, &mut req_frame);
        encode_varint(77, &mut req_frame);
        encode_key(1, WireType::Varint, &mut req_frame);
        encode_varint(101, &mut req_frame);
        encode_key(3, WireType::LengthDelimited, &mut req_frame);
        encode_varint(4, &mut req_frame);
        req_frame.extend_from_slice(b"body");
        let prost_req = match decode_rpc(Bytes::copy_from_slice(&req_frame)).unwrap() {
            RpcMessage::Request(r) => r,
            _ => panic!("expected request"),
        };
        assert_eq!(
            decode_rpc_borrowed(&req_frame).unwrap(),
            BorrowedRpcMessage::Request {
                cmd_id: prost_req.cmd_id,
                request_id: prost_req.request_id,
                body: prost_req.body.as_slice(),
            }
        );

        // Response parity with negative error_code, out-of-order, repeated, unknown group
        let mut resp_frame = vec![0x40];
        encode_key(15, WireType::StartGroup, &mut resp_frame);
        encode_key(1, WireType::Varint, &mut resp_frame);
        encode_varint(5, &mut resp_frame);
        encode_key(15, WireType::EndGroup, &mut resp_frame);
        encode_key(2, WireType::Varint, &mut resp_frame);
        encode_varint((-7i32) as i64 as u64, &mut resp_frame);
        encode_key(1, WireType::Varint, &mut resp_frame);
        encode_varint(88, &mut resp_frame);
        encode_key(3, WireType::LengthDelimited, &mut resp_frame);
        encode_varint(2, &mut resp_frame);
        resp_frame.extend_from_slice(b"ok");
        let prost_resp = match decode_rpc(Bytes::copy_from_slice(&resp_frame)).unwrap() {
            RpcMessage::Response(r) => r,
            _ => panic!("expected response"),
        };
        assert_eq!(
            decode_rpc_borrowed(&resp_frame).unwrap(),
            BorrowedRpcMessage::Response {
                request_id: prost_resp.request_id,
                error_code: prost_resp.error_code,
                body: prost_resp.body.as_slice(),
            }
        );

        // Wrong wire type errors match prost
        let mut bad_wt = Vec::new();
        encode_key(1, WireType::LengthDelimited, &mut bad_wt);
        encode_varint(1, &mut bad_wt);
        bad_wt.push(0);
        assert!(ps_rpc::EventMessage::decode(bad_wt.as_slice()).is_err());
        assert!(decode_event_message_borrowed(&bad_wt).is_err());

        let mut bad_bytes_wt = Vec::new();
        encode_key(2, WireType::Varint, &mut bad_bytes_wt);
        encode_varint(1, &mut bad_bytes_wt);
        assert!(ps_rpc::EventMessage::decode(bad_bytes_wt.as_slice()).is_err());
        assert!(decode_event_message_borrowed(&bad_bytes_wt).is_err());

        // Truncated & overflowing length errors
        let mut truncated = Vec::new();
        encode_key(3, WireType::LengthDelimited, &mut truncated);
        encode_varint(10, &mut truncated);
        truncated.extend_from_slice(b"abc");
        assert!(decode_event_message_borrowed(&truncated).is_err());

        let mut overflow_len = Vec::new();
        encode_key(2, WireType::LengthDelimited, &mut overflow_len);
        encode_varint(u64::MAX, &mut overflow_len);
        assert!(decode_event_message_borrowed(&overflow_len).is_err());

        let mut trunc_req = vec![0x30];
        encode_key(3, WireType::LengthDelimited, &mut trunc_req);
        encode_varint(5, &mut trunc_req);
        trunc_req.push(b'x');
        assert!(decode_rpc_borrowed(&trunc_req).is_err());

        let mut trunc_resp = vec![0x40];
        encode_key(3, WireType::LengthDelimited, &mut trunc_resp);
        encode_varint(u64::MAX, &mut trunc_resp);
        assert!(decode_rpc_borrowed(&trunc_resp).is_err());

        // Unmatched EndGroup fails
        let mut bad_group = Vec::new();
        encode_key(13, WireType::EndGroup, &mut bad_group);
        assert!(ps_rpc::EventMessage::decode(bad_group.as_slice()).is_err());
        assert!(decode_event_message_borrowed(&bad_group).is_err());
    }

    #[test]
    fn tx_slab_encoders_match_parity_and_bypass_oversized() {
        let mut slab = BytesMut::with_capacity(RPC_TX_SLAB_BYTES);
        let slab_start = slab.as_ptr() as usize;
        let slab_end = slab_start + slab.capacity();

        let small = ps_rpc::Result {
            result_code: -9,
            description: "slab-check".to_owned(),
        };
        let b1 = encode_event_message_into(&mut slab, "ps_rpc.Result", &small);
        assert_eq!(b1, encode_event_message("ps_rpc.Result", &small));
        assert!(b1.as_ptr() as usize >= slab_start && b1.as_ptr() as usize + b1.len() <= slab_end);

        let b2 = encode_notify_event_message_into(&mut slab, 0x00C9, "ps_rpc.Result", &small);
        assert_eq!(b2, encode_notify_event_message(0x00C9, "ps_rpc.Result", &small));
        assert_eq!(b2.as_ptr() as usize, b1.as_ptr() as usize + b1.len());
        assert!(b2.as_ptr() as usize + b2.len() <= slab_end);

        // Oversized payload bypasses slab without growing slab capacity
        let cap_before = slab.capacity();
        let big = ps_rpc::Result {
            result_code: 1,
            description: "x".repeat(RPC_TX_SLAB_BYTES + 128),
        };
        let b_big = encode_event_message_into(&mut slab, "ps_rpc.Result", &big);
        assert_eq!(b_big, encode_event_message("ps_rpc.Result", &big));
        assert_eq!(slab.capacity(), cap_before);
        let b_big_n = encode_notify_event_message_into(&mut slab, 0x00C9, "ps_rpc.Result", &big);
        assert_eq!(b_big_n, encode_notify_event_message(0x00C9, "ps_rpc.Result", &big));
        assert_eq!(slab.capacity(), cap_before);

        let r1 = encode_request_proto_into(&mut slab, 0x12, 7, &small);
        assert_eq!(r1, encode_request_proto(0x12, 7, &small));
        let p1 = encode_response_proto_into(&mut slab, 7, -3, &small);
        assert_eq!(p1, encode_response_proto(7, -3, &small));
        let e1 = encode_response_event_message_into(&mut slab, 7, 0, "ps_rpc.Result", &small);
        assert_eq!(e1, encode_response_event_message(7, 0, "ps_rpc.Result", &small));
    }
}
