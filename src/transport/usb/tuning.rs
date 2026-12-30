use std::time::Duration;

use crate::transport::framing::PacketDecoder;
use crate::transport::tcp::UsbLinkSpeed;

pub(super) fn classify_usb_speed(speed: Option<nusb::Speed>, ep_out_mps: usize) -> UsbLinkSpeed {
    match speed {
        Some(nusb::Speed::Low | nusb::Speed::Full | nusb::Speed::High) => UsbLinkSpeed::HighSpeed,
        Some(nusb::Speed::Super | nusb::Speed::SuperPlus) => UsbLinkSpeed::SuperSpeed,
        Some(_) => UsbLinkSpeed::SuperSpeed,
        None if ep_out_mps >= 1024 => UsbLinkSpeed::SuperSpeed,
        None if ep_out_mps > 0 => UsbLinkSpeed::HighSpeed,
        None => UsbLinkSpeed::Unknown,
    }
}

// Chunk large frames (e.g. 200-400 KB IDR video frames) into pipelined USB bulk URBs
// so Android `/dev/usb_csp` gadget buffers stay fed without stop-and-wait latency.
// USB 3.0 SuperSpeed uses 128 KiB x 6 in-flight URBs (4-8x fewer usbfs submits/IRQs).
pub(super) const USB_BULK_CHUNK: usize = 16 * 1024;
pub(super) const USB_OUT_INFLIGHT: usize = 4;
pub(super) const USB_BULK_CHUNK_SS: usize = 128 * 1024;
pub(super) const USB_OUT_INFLIGHT_SS: usize = 6;

pub(super) fn usb_in_concurrent(speed: UsbLinkSpeed) -> usize {
    match speed {
        UsbLinkSpeed::SuperSpeed => 16,
        _ => 8,
    }
}

pub(super) fn usb_out_tuning(speed: UsbLinkSpeed) -> (usize, usize) {
    let (mut chunk, mut inflight) = match speed {
        UsbLinkSpeed::SuperSpeed => (USB_BULK_CHUNK_SS, USB_OUT_INFLIGHT_SS),
        _ => (USB_BULK_CHUNK, USB_OUT_INFLIGHT),
    };
    if let Some(kb) = std::env::var("PICO_USB_BULK_CHUNK_KB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        chunk = kb.clamp(16, 256) * 1024;
    }
    if let Some(n) = std::env::var("PICO_USB_OUT_INFLIGHT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        inflight = n.clamp(2, 8);
    }
    (chunk, inflight)
}

pub(super) const USB_OUT_CHUNK_TIMEOUT: Duration = Duration::from_secs(10);

/// Opt-in small-packet coalescing for Bulk OUT (`PICO_USB_OUT_COALESCE=1`).
/// Kept off by default until verified on a real headset that `/dev/usb_csp` parses
/// back-to-back packets inside a single URB as a pure byte stream.
pub(super) fn usb_out_coalesce_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("PICO_USB_OUT_COALESCE")
            .ok()
            .map_or(crate::defaults::USB_OUT_COALESCE, |v| {
                v == "1" || v.eq_ignore_ascii_case("true")
            })
    })
}

pub(super) fn usb_out_timeout_remaining(oldest_elapsed: Duration, limit: Duration) -> Option<Duration> {
    limit.checked_sub(oldest_elapsed).filter(|d| !d.is_zero())
}

pub(super) fn append_usb_chunk(
    header: &[u8; 5],
    prefix: &[u8],
    payload: &[u8],
    offset: usize,
    chunk_size: usize,
    out: &mut Vec<u8>,
) -> usize {
    let prefix_end = header.len() + prefix.len();
    let total = prefix_end + payload.len();
    if offset >= total || out.len() >= chunk_size {
        return offset.min(total);
    }
    let mut rem = (chunk_size - out.len()).min(total - offset);
    let mut pos = offset;
    if pos < header.len() {
        let take = rem.min(header.len() - pos);
        out.extend_from_slice(&header[pos..pos + take]);
        pos += take;
        rem -= take;
    }
    if rem > 0 && pos < prefix_end {
        let pref_off = pos - header.len();
        let take = rem.min(prefix.len() - pref_off);
        out.extend_from_slice(&prefix[pref_off..pref_off + take]);
        pos += take;
        rem -= take;
    }
    if rem > 0 {
        let pay_off = pos - prefix_end;
        out.extend_from_slice(&payload[pay_off..pay_off + rem]);
        pos += rem;
    }
    pos
}

#[cfg(test)]
pub(super) fn fill_usb_chunk(
    header: &[u8; 5],
    prefix: &[u8],
    payload: &[u8],
    offset: usize,
    chunk_size: usize,
    out: &mut Vec<u8>,
) -> usize {
    out.clear();
    append_usb_chunk(header, prefix, payload, offset, chunk_size, out)
}

/// HMD -> PC carries RPC/Switch/Audio/Tracking only (never > 64 KiB in practice);
/// cap it so any framing desync fails fast instead of silently swallowing 32 MiB.
pub(super) const USB_IN_MAX_PACKET_LEN: usize = 256 * 1024;

pub(super) fn input_packet_limit(decoder: &PacketDecoder, clipboard: bool) -> usize {
    match decoder.peek_header() {
        // Only control channels carry clipboard events plus their RPC envelope, and
        // only while sharing is on; otherwise keep the fail-fast desync limit.
        Some((0..=2, _)) if clipboard => crate::clipboard::MAX_EVENT + 4096,
        _ => USB_IN_MAX_PACKET_LEN,
    }
}
