use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use super::transport::{
    AdmissionWait, BusyPoll, TcpTickGate, diagnostic_dynamic_index,
    diagnostic_dynamic_index_packet, dial_tcp, run_writer_half, video_can_start,
};
use super::*;
use crate::transport::{
    OutboundPacket, TransportPacket, framing::PacketDecoder, framing::encode_reconnect_hello,
    speaker::{PriorityReceiver, SpeakerQueue},
};
use crate::transport::framing::encode_packet;
use bytes::BytesMut;

mod desktop_lifecycle;
mod reconnect_and_dial;
mod transport_policy;
mod video_queue;

fn stereo_pair(left: u8, right: u8) -> [OutboundPacket; 2] {
    [
        OutboundPacket::new(left, Bytes::from_static(b"left")),
        OutboundPacket::new(right, Bytes::from_static(b"right")),
    ]
}
