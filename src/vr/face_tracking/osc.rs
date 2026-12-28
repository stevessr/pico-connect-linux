use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::{BufMut, BytesMut};
use tokio::net::UdpSocket;
use tracing::{debug, trace, warn};

use super::oscquery::SharedOscQueryDiscovery;
use super::types::{EyeTrackingSnapshot, FaceTrackingSnapshot, VrcftOutputMode, sanitize_f32};
use crate::vr::vrcft;

/// Pure-Rust VRCFaceTracking (VRCFT v5) Standalone OSC 1.0 + External VRCFT UDP Bridge emitter.
pub struct OscFaceForwarder {
    sock: Option<UdpSocket>,
    target: SocketAddr,
    vrcft_udp_target: SocketAddr,
    mode: VrcftOutputMode,
    enabled: bool,
    discovery: SharedOscQueryDiscovery,
    mapper: vrcft::PicoMapper,
    last_avatar_gen: u64,
    /// Last value sent per address: VRCFT only sends changes.
    last_sent: HashMap<String, vrcft::OscOut>,
    last_full_refresh: Instant,
    /// Reusable scratch buffer for encoding one OSC message before appending to a bundle.
    msg_buf: BytesMut,
    /// Reusable pool of UDP bundle buffers (cleared and refilled each frame).
    bundles: Vec<BytesMut>,
}

impl OscFaceForwarder {
    pub fn new(target: SocketAddr, enabled: bool, discovery: SharedOscQueryDiscovery) -> Self {
        let sock = match std::net::UdpSocket::bind("0.0.0.0:0") {
            Ok(s) => s
                .set_nonblocking(true)
                .ok()
                .and_then(|()| UdpSocket::from_std(s).ok()),
            Err(e) => {
                warn!("{}", crate::tr_fmt!("VRCFT OSC send socket bind failed: {e}", "绑定 VRCFT OSC 发送套接字失败：{e}"));
                None
            }
        };
        Self {
            sock,
            target,
            vrcft_udp_target: "127.0.0.1:29763".parse().unwrap(),
            mode: VrcftOutputMode::VrcftStandalone,
            enabled,
            discovery,
            mapper: vrcft::PicoMapper::default(),
            last_avatar_gen: 0,
            last_sent: HashMap::new(),
            last_full_refresh: Instant::now() - Duration::from_secs(10),
            msg_buf: BytesMut::with_capacity(256),
            bundles: Vec::with_capacity(4),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn set_target(&mut self, target: SocketAddr) {
        self.target = target;
    }

    pub fn set_eye_options(&mut self, options: vrcft::EyeOptions) {
        self.mapper.set_eye_options(options);
    }

    pub fn set_mode(&mut self, mode: VrcftOutputMode) {
        self.mode = mode;
    }

    pub async fn send_face_and_eye(
        &mut self,
        face: &FaceTrackingSnapshot,
        eye: &EyeTrackingSnapshot,
    ) {
        if !self.enabled {
            return;
        }
        let Some(sock) = &self.sock else {
            return;
        };

        if matches!(
            self.mode,
            VrcftOutputMode::VrcftStandalone | VrcftOutputMode::Dual
        ) {
            let (effective_target, avatar_map) = {
                let d = self.discovery.read().unwrap();
                (
                    d.vrchat_osc_target.unwrap_or(self.target),
                    d.avatar_params.clone(),
                )
            };

            let data = self.mapper.update(face, eye);
            let now = Instant::now();
            // Re-send everything now and then, so a restarted VRChat or a missed packet recovers.
            let mut force = now.duration_since(self.last_full_refresh) >= Duration::from_secs(2);
            let mut used_bundles = 0usize;
            if let Some(binding) = &avatar_map
                && binding.generation != self.last_avatar_gen
            {
                self.last_avatar_gen = binding.generation;
                self.last_sent.clear();
                force = true;
            }
            if force {
                self.last_full_refresh = now;
            }
            let last_sent = &mut self.last_sent;
            let msg_buf = &mut self.msg_buf;
            let bundles = &mut self.bundles;
            let mut emit = |addr: &str, value: vrcft::OscOut| {
                let existing = last_sent.get_mut(addr);
                if !force && existing.as_ref().is_some_and(|prev| **prev == value) {
                    return;
                }
                msg_buf.clear();
                match &value {
                    vrcft::OscOut::Float(v) => encode_osc_message_f32_into(msg_buf, addr, *v),
                    vrcft::OscOut::Bool(v) => encode_osc_message_bool_into(msg_buf, addr, *v),
                    vrcft::OscOut::Floats4(v) => encode_osc_message_f32x4_into(msg_buf, addr, *v),
                    vrcft::OscOut::Blob(v) => encode_osc_message_blob_into(msg_buf, addr, v),
                }
                if used_bundles == 0 {
                    if bundles.is_empty() {
                        bundles.push(new_osc_bundle());
                    } else {
                        reset_osc_bundle(&mut bundles[0]);
                    }
                    used_bundles = 1;
                } else {
                    let cur = &bundles[used_bundles - 1];
                    if cur.len() + 4 + msg_buf.len() > 1150 && cur.len() > 16 {
                        if used_bundles == bundles.len() {
                            bundles.push(new_osc_bundle());
                        } else {
                            reset_osc_bundle(&mut bundles[used_bundles]);
                        }
                        used_bundles += 1;
                    }
                }
                let cur = &mut bundles[used_bundles - 1];
                cur.put_u32(msg_buf.len() as u32);
                cur.put_slice(msg_buf);
                if let Some(slot) = existing {
                    *slot = value;
                } else {
                    last_sent.insert(addr.to_owned(), value);
                }
            };
            match &avatar_map {
                Some(binding) => binding.evaluate_each(&data, &mut emit),
                // VRChat's OSCQuery has not answered yet: only its built-in eye tracking.
                None => vrcft::native_eye_each(&data, true, true, &mut emit),
            }

            for b in &self.bundles[..used_bundles] {
                if b.len() <= 16 {
                    continue;
                }
                if let Err(e) = sock.send_to(b, effective_target).await {
                    debug!(target = %effective_target, "{}", crate::tr_fmt!("VRCFT OSC UDP send error: {e}", "VRCFT OSC UDP 发送失败：{e}"));
                } else {
                    trace!(target = %effective_target, bytes = b.len(), "{}", crate::i18n::tr("sent VRCFT Unified Expressions OSC bundle", "已发送 VRCFT 统一表情 OSC 数据包"));
                }
            }
        }

        if matches!(
            self.mode,
            VrcftOutputMode::ExternalVrcftUdp | VrcftOutputMode::Dual
        ) && face.active
        {
            let pkt = encode_pico_vrcft_udp_bytes(face);
            let _ = sock.send_to(&pkt, self.vrcft_udp_target).await;
        }
    }
}

/// Encode raw PICO 72-float packet (52 ARKit face + 20 lip blendshapes, little-endian f32)
/// into a stack buffer with zero heap allocation.
pub fn encode_pico_vrcft_udp_bytes(face: &FaceTrackingSnapshot) -> [u8; 72 * 4] {
    let mut out = [0u8; 72 * 4];
    for i in 0..52 {
        out[i * 4..(i + 1) * 4].copy_from_slice(&face.weight(i).to_le_bytes());
    }
    for i in 0..20 {
        let v = sanitize_f32(face.lip_weights.get(i).copied().unwrap_or(0.0), 0.0, 1.0);
        let off = (52 + i) * 4;
        out[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

/// Encode raw PICO 72-float packet (52 ARKit face + 20 lip blendshapes, little-endian f32)
/// compatible with external VRCFaceTracking PICO UDP modules (default `127.0.0.1:29763`).
pub fn encode_pico_vrcft_udp_packet(face: &FaceTrackingSnapshot) -> Vec<u8> {
    encode_pico_vrcft_udp_bytes(face).to_vec()
}

fn reset_osc_bundle(bundle: &mut BytesMut) {
    bundle.clear();
    bundle.put_slice(b"#bundle\0");
    bundle.put_u64(1); // immediate OSC timetag
}

fn new_osc_bundle() -> BytesMut {
    let mut bundle = BytesMut::with_capacity(1200);
    reset_osc_bundle(&mut bundle);
    bundle
}

fn put_osc_str(buf: &mut BytesMut, s: &str) {
    buf.put_slice(s.as_bytes());
    buf.put_u8(0);
    while !buf.len().is_multiple_of(4) {
        buf.put_u8(0);
    }
}

fn encode_osc_message_f32_into(buf: &mut BytesMut, address: &str, value: f32) {
    put_osc_str(buf, address);
    put_osc_str(buf, ",f");
    buf.put_f32(value);
}

fn encode_osc_message_bool_into(buf: &mut BytesMut, address: &str, value: bool) {
    put_osc_str(buf, address);
    put_osc_str(buf, if value { ",T" } else { ",F" });
}

fn encode_osc_message_blob_into(buf: &mut BytesMut, address: &str, data: &[u8]) {
    put_osc_str(buf, address);
    put_osc_str(buf, ",b");
    buf.put_u32(data.len() as u32);
    buf.put_slice(data);
    while !buf.len().is_multiple_of(4) {
        buf.put_u8(0);
    }
}

fn encode_osc_message_f32x4_into(buf: &mut BytesMut, address: &str, values: [f32; 4]) {
    put_osc_str(buf, address);
    put_osc_str(buf, ",ffff");
    for v in values {
        buf.put_f32(v);
    }
}

pub fn encode_osc_message_f32(address: &str, value: f32) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + 16);
    encode_osc_message_f32_into(&mut buf, address, value);
    buf
}

pub fn encode_osc_message_bool(address: &str, value: bool) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + 12);
    encode_osc_message_bool_into(&mut buf, address, value);
    buf
}

pub fn encode_osc_message_blob(address: &str, data: &[u8]) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + data.len() + 16);
    encode_osc_message_blob_into(&mut buf, address, data);
    buf
}

pub fn encode_osc_message_f32x4(address: &str, values: [f32; 4]) -> BytesMut {
    let mut buf = BytesMut::with_capacity(address.len() + 32);
    encode_osc_message_f32x4_into(&mut buf, address, values);
    buf
}
