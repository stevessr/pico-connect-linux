pub mod framing;
mod speaker;
pub mod tcp;
pub(crate) mod lan;
pub mod usb;

use bytes::Bytes;

/// A single multiplexed packet over TCP or USB transport.
#[derive(Debug, Clone)]
pub struct TransportPacket {
    pub channel: u8,
    pub payload: Bytes,
}

/// Primary RPC control channel (StreamingServer).
pub const CHANNEL_RPC_MAIN: u8 = 0;

/// Special TCP reconnect hello channel (`0xFE` = -2 as i8).
pub const CHANNEL_RECONNECT_HELLO: u8 = 0xFE;
