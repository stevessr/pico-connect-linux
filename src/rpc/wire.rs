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

#[derive(Debug, Clone)]
pub enum RpcMessage {
    Raw(Bytes),
    Notify { cmd_id: u16, body: Bytes },
    Request(ps_rpc::Request),
    Response(ps_rpc::Response),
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

pub fn encode_request_proto<M: Message>(cmd_id: u32, request_id: u32, msg: &M) -> Bytes {
    encode_request(cmd_id, request_id, msg.encode_to_vec())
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

pub fn encode_response_proto<M: Message>(request_id: u32, error_code: i32, msg: &M) -> Bytes {
    encode_response(request_id, error_code, msg.encode_to_vec())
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
}
