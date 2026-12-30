//! Capability-gated `DynamicCommandEvent` bridge for modded PICO Connect 10.6.6 headsets.
//!
//! Stock 10.6.6 (`libstreaming_server.so` + `libps_pico_connect_hmd_sdk.so`) already forwards
//! `DynamicCommandEvent { string command = 1 }` in both directions directly to/from Java.
//! Modded headsets advertise `{"mod":"caps",...}`; stock headsets ignore unknown commands
//! and stay under legacy restrictions.

use serde_json::json;

use crate::proto::ps_rpc::pico_connect::{
    ClipboardUpdateEvent, DynamicCommandEvent, PchRequestEvent,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModCapabilities {
    pub clipboard: bool,
    pub pch: bool,
    pub kbd: bool,
    pub max_displays: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModCommand {
    Caps(ModCapabilities),
    Clip(ClipboardUpdateEvent),
    PchAck { active: bool },
}

#[cfg(test)]
pub fn encode_hello() -> DynamicCommandEvent {
    DynamicCommandEvent {
        command: json!({ "mod": "hello", "v": 1 }).to_string(),
    }
}

pub fn encode_clip(ev: &ClipboardUpdateEvent) -> DynamicCommandEvent {
    let mut obj = json!({
        "mod": "clip",
        "idx": ev.index,
        "mime": ev.mime_type,
    });
    if let Some(map) = obj.as_object_mut() {
        if !ev.text.is_empty() || ev.data.is_empty() {
            map.insert("text".to_string(), json!(ev.text));
        }
        if !ev.data.is_empty() {
            map.insert("data".to_string(), json!(base64_encode(&ev.data)));
        }
    }
    DynamicCommandEvent {
        command: obj.to_string(),
    }
}

pub fn encode_pch_enable(enable: bool) -> DynamicCommandEvent {
    DynamicCommandEvent {
        command: json!({
            "mod": "pch_enable",
            "enable": enable,
        })
        .to_string(),
    }
}

pub fn encode_pch_request(req: &PchRequestEvent) -> DynamicCommandEvent {
    DynamicCommandEvent {
        command: json!({
            "mod": "pch_req",
            "active": req.active,
            "display": req.cursor_screen_object_id,
            "x": req.mouse_position_x,
            "y": req.mouse_position_y,
        })
        .to_string(),
    }
}

pub fn parse_command(raw: &str) -> Option<ModCommand> {
    // Reject absurdly oversized envelopes before JSON parsing.
    // Base64 inflates binary payloads by ~4/3 plus JSON overhead.
    let max_raw = (crate::clipboard::MAX_EVENT / 3).saturating_mul(4) + 65_536;
    if raw.len() > max_raw {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    match obj.get("mod")?.as_str()? {
        "caps" => Some(ModCommand::Caps(ModCapabilities {
            clipboard: obj.get("clipboard").and_then(|v| v.as_bool()).unwrap_or(false),
            pch: obj.get("pch").and_then(|v| v.as_bool()).unwrap_or(false),
            kbd: obj.get("kbd").and_then(|v| v.as_bool()).unwrap_or(false),
            max_displays: obj
                .get("maxDisplays")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0),
        })),
        "clip" => {
            let index = obj
                .get("idx")
                .and_then(|v| v.as_i64())
                .and_then(|n| i32::try_from(n).ok())
                .unwrap_or(0);
            let mime_type = obj
                .get("mime")
                .and_then(|v| v.as_str())
                .unwrap_or("text/plain")
                .to_string();
            let text = obj
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let data = match obj.get("data").and_then(|v| v.as_str()) {
                Some(b64) if !b64.is_empty() => base64_decode(b64)?,
                Some(_) | None => Vec::new(),
            };
            let approx_size = mime_type.len() + text.len() + data.len();
            if approx_size > crate::clipboard::MAX_EVENT {
                return None;
            }
            Some(ModCommand::Clip(ClipboardUpdateEvent {
                index,
                mime_type,
                text,
                data,
            }))
        }
        "pch_ack" => Some(ModCommand::PchAck {
            active: obj.get("active").and_then(|v| v.as_bool())?,
        }),
        _ => None,
    }
}

const B64_TABLE: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b'\r' | b'\n' | b' ' | b'\t'))
        .collect();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (i, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = i + 1 == bytes.len() / 4;
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        let pad_c = chunk[2] == b'=';
        let pad_d = chunk[3] == b'=';
        if (pad_c || pad_d) && !is_last {
            return None;
        }
        if pad_c && !pad_d {
            return None;
        }
        let c = if pad_c { 0 } else { b64_val(chunk[2])? };
        let d = if pad_d { 0 } else { b64_val(chunk[3])? };
        out.push((a << 2) | (b >> 4));
        if !pad_c {
            out.push((b << 4) | (c >> 2));
        }
        if !pad_d {
            out.push((c << 6) | d);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_and_caps_round_trip() {
        let hello = encode_hello();
        let v: serde_json::Value = serde_json::from_str(&hello.command).unwrap();
        assert_eq!(v["mod"], "hello");
        assert_eq!(v["v"], 1);

        let caps = parse_command(
            r#"{"mod":"caps","v":1,"clipboard":true,"pch":true,"kbd":true,"maxDisplays":9}"#,
        );
        assert_eq!(
            caps,
            Some(ModCommand::Caps(ModCapabilities {
                clipboard: true,
                pch: true,
                kbd: true,
                max_displays: 9,
            }))
        );
    }

    #[test]
    fn clip_text_and_binary_round_trip() {
        let text_ev = ClipboardUpdateEvent {
            index: 42,
            mime_type: "text/plain".into(),
            text: "你好 PICO!".into(),
            data: Vec::new(),
        };
        let encoded = encode_clip(&text_ev);
        assert_eq!(parse_command(&encoded.command), Some(ModCommand::Clip(text_ev)));

        let bin_ev = ClipboardUpdateEvent {
            index: 7,
            mime_type: "image/png".into(),
            text: String::new(),
            data: vec![0x89, b'P', b'N', b'G', 0, 1, 2, 255],
        };
        let encoded_bin = encode_clip(&bin_ev);
        assert_eq!(parse_command(&encoded_bin.command), Some(ModCommand::Clip(bin_ev)));
    }

    #[test]
    fn pch_messages_round_trip() {
        let en = encode_pch_enable(true);
        let v: serde_json::Value = serde_json::from_str(&en.command).unwrap();
        assert_eq!(v["mod"], "pch_enable");
        assert_eq!(v["enable"], true);

        let req = encode_pch_request(&PchRequestEvent {
            cursor_screen_object_id: 2,
            mouse_position_x: 0.99,
            mouse_position_y: 0.5,
            active: true,
        });
        let rv: serde_json::Value = serde_json::from_str(&req.command).unwrap();
        assert_eq!(rv["mod"], "pch_req");
        assert_eq!(rv["active"], true);
        assert_eq!(rv["display"], 2);

        assert_eq!(
            parse_command(r#"{"mod":"pch_ack","active":true}"#),
            Some(ModCommand::PchAck { active: true })
        );
        assert_eq!(
            parse_command(r#"{"mod":"pch_ack","active":false}"#),
            Some(ModCommand::PchAck { active: false })
        );
    }

    #[test]
    fn rejects_non_mod_malformed_and_oversized() {
        assert_eq!(parse_command("plain text"), None);
        assert_eq!(parse_command(r#"{"other":"value"}"#), None);
        assert_eq!(parse_command(r#"{"mod":"unknown"}"#), None);
        assert_eq!(parse_command(r#"{"mod":"pch_ack"}"#), None);
        assert_eq!(
            parse_command(r#"{"mod":"clip","mime":"image/png","data":"!!!"}"#),
            None
        );
        assert_eq!(
            parse_command(r#"{"mod":"clip","mime":"image/png","data":"AA==AA=="}"#),
            None
        );
        let big = "a".repeat(crate::clipboard::MAX_EVENT + 1);
        let big_json = json!({ "mod": "clip", "idx": 1, "mime": "text/plain", "text": big }).to_string();
        assert_eq!(parse_command(&big_json), None);
    }

    #[test]
    fn base64_vectors() {
        for (raw, expected) in [
            (&b""[..], ""),
            (&b"f"[..], "Zg=="),
            (&b"fo"[..], "Zm8="),
            (&b"foo"[..], "Zm9v"),
            (&b"foob"[..], "Zm9vYg=="),
            (&b"foobar"[..], "Zm9vYmFy"),
        ] {
            let enc = base64_encode(raw);
            assert_eq!(enc, expected);
            assert_eq!(base64_decode(&enc).as_deref(), Some(raw));
        }
    }
}
