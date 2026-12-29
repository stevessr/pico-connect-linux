use std::time::Duration;

use bytes::BytesMut;

use super::tuning::{
    USB_BULK_CHUNK, USB_BULK_CHUNK_SS, USB_IN_MAX_PACKET_LEN, USB_OUT_INFLIGHT,
    USB_OUT_INFLIGHT_SS, append_usb_chunk, classify_usb_speed, fill_usb_chunk, input_packet_limit,
    usb_in_concurrent, usb_out_timeout_remaining, usb_out_tuning,
};
use crate::transport::framing::{PacketDecoder, packet_header};
use crate::transport::tcp::UsbLinkSpeed;

#[test]
fn clipboard_usb_limit_is_restricted_to_control_channels() {
    for clipboard in [false, true] {
        for channel in [0u8, 1, 2, 3, 255] {
            let mut decoder = PacketDecoder::new();
            decoder.push(&[channel]);
            assert_eq!(
                input_packet_limit(&decoder, clipboard),
                USB_IN_MAX_PACKET_LEN
            );
            decoder.push(&1_000_000u32.to_be_bytes());
            assert_eq!(
                decoder
                    .decode_next_with_limit(input_packet_limit(&decoder, clipboard))
                    .is_ok(),
                clipboard && channel <= 2
            );
        }
    }
}

#[test]
fn fill_usb_chunk_matches_encode_packet_with_prefix() {
    let prefix: Vec<u8> = (0..57).map(|i| (i * 17 % 251) as u8).collect();
    for chunk_size in [1usize, 3, 5, 6, 7, 13, 30, 57, 61, 62, 63, USB_BULK_CHUNK, USB_BULK_CHUNK_SS] {
        for len in [0usize, 1, 7, 123, chunk_size.saturating_sub(5), 2048] {
            let payload: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let mut full = Vec::with_capacity(prefix.len() + payload.len());
            full.extend_from_slice(&prefix);
            full.extend_from_slice(&payload);
            let mut expected = BytesMut::new();
            super::super::framing::encode_packet(7, &full, &mut expected).unwrap();

            let header = packet_header(7, full.len()).unwrap();
            let mut got = Vec::new();
            let mut buf = Vec::with_capacity(chunk_size);
            let mut off = 0;
            while off < expected.len() {
                off = fill_usb_chunk(&header, &prefix, &payload, off, chunk_size, &mut buf);
                assert!(!buf.is_empty() && buf.len() <= chunk_size);
                got.extend_from_slice(&buf);
            }
            assert_eq!(got, expected.as_ref(), "mismatch for chunk={chunk_size} len={len}");
        }
    }
}

#[test]
fn fill_usb_chunk_matches_encode_packet() {
    for chunk_size in [USB_BULK_CHUNK, USB_BULK_CHUNK_SS] {
        for len in [
            0usize,
            1,
            123,
            chunk_size - 5,
            chunk_size,
            200 * 1024 + 17,
        ] {
            let payload: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let mut expected = BytesMut::new();
            super::super::framing::encode_packet(7, &payload, &mut expected).unwrap();

            let header = packet_header(7, payload.len()).unwrap();
            let mut got = Vec::new();
            let mut buf = Vec::with_capacity(chunk_size);
            let mut off = 0;
            while off < expected.len() {
                off = fill_usb_chunk(&header, &[], &payload, off, chunk_size, &mut buf);
                assert!(!buf.is_empty() && buf.len() <= chunk_size);
                got.extend_from_slice(&buf);
            }
            assert_eq!(got, expected.as_ref(), "mismatch for chunk={chunk_size} len={len}");
        }
    }
}

#[test]
fn append_usb_chunk_coalesces_small_packets_across_boundaries() {
    let chunk_size = 32usize;
    let packets: [&[u8]; 3] = [b"hello", b"0123456789abcdef", b"tail!"];
    let mut expected = BytesMut::new();
    for (i, payload) in packets.iter().enumerate() {
        super::super::framing::encode_packet(i as u8 + 1, payload, &mut expected).unwrap();
    }

    let mut got = Vec::new();
    let mut buf = Vec::with_capacity(chunk_size);
    for (i, payload) in packets.iter().enumerate() {
        let header = packet_header(i as u8 + 1, payload.len()).unwrap();
        let total = header.len() + payload.len();
        let mut off = 0;
        while off < total {
            off = append_usb_chunk(&header, &[], payload, off, chunk_size, &mut buf);
            assert!(buf.len() <= chunk_size);
            if buf.len() == chunk_size {
                got.extend_from_slice(&buf);
                buf.clear();
            }
        }
    }
    if !buf.is_empty() {
        got.extend_from_slice(&buf);
    }
    assert_eq!(got, expected.as_ref());
}

#[test]
fn usb_out_tuning_scales_for_superspeed() {
    assert_eq!(usb_out_tuning(UsbLinkSpeed::HighSpeed), (USB_BULK_CHUNK, USB_OUT_INFLIGHT));
    assert_eq!(usb_out_tuning(UsbLinkSpeed::Unknown), (USB_BULK_CHUNK, USB_OUT_INFLIGHT));
    assert_eq!(usb_out_tuning(UsbLinkSpeed::SuperSpeed), (USB_BULK_CHUNK_SS, USB_OUT_INFLIGHT_SS));
    assert_eq!(usb_in_concurrent(UsbLinkSpeed::SuperSpeed), 16);
    assert_eq!(usb_in_concurrent(UsbLinkSpeed::HighSpeed), 8);
    assert_eq!(usb_in_concurrent(UsbLinkSpeed::Unknown), 8);
}

#[test]
fn classify_usb_speed_maps_known_and_fallback_values() {
    assert_eq!(classify_usb_speed(Some(nusb::Speed::Low), 64), UsbLinkSpeed::HighSpeed);
    assert_eq!(classify_usb_speed(Some(nusb::Speed::Full), 64), UsbLinkSpeed::HighSpeed);
    assert_eq!(classify_usb_speed(Some(nusb::Speed::High), 512), UsbLinkSpeed::HighSpeed);
    assert_eq!(classify_usb_speed(Some(nusb::Speed::Super), 1024), UsbLinkSpeed::SuperSpeed);
    assert_eq!(classify_usb_speed(Some(nusb::Speed::SuperPlus), 1024), UsbLinkSpeed::SuperSpeed);
    assert_eq!(classify_usb_speed(None, 1024), UsbLinkSpeed::SuperSpeed);
    assert_eq!(classify_usb_speed(None, 512), UsbLinkSpeed::HighSpeed);
    assert_eq!(classify_usb_speed(None, 0), UsbLinkSpeed::Unknown);
}

#[test]
fn usb_out_timeout_remaining_rearms_while_progressing_and_expires_on_stall() {
    let limit = Duration::from_secs(10);
    assert_eq!(
        usb_out_timeout_remaining(Duration::from_secs(0), limit),
        Some(limit)
    );
    assert_eq!(
        usb_out_timeout_remaining(Duration::from_secs(3), limit),
        Some(Duration::from_secs(7))
    );
    assert_eq!(usb_out_timeout_remaining(limit, limit), None);
    assert_eq!(
        usb_out_timeout_remaining(Duration::from_secs(11), limit),
        None
    );
}

#[cfg(target_os = "linux")]
#[test]
fn uevent_mentions_usb_matches_exact_subsystem_token() {
    assert!(super::uevent_mentions_usb(b"add@/devices/pci/usb1\0SUBSYSTEM=usb\0DEVTYPE=usb_device\0"));
    assert!(super::uevent_mentions_usb(b"ACTION=remove\nSUBSYSTEM=usb\n"));
    assert!(!super::uevent_mentions_usb(b"add@/devices/pci\0SUBSYSTEM=usb_gadget\0"));
    assert!(!super::uevent_mentions_usb(b"change@/devices/power\0SUBSYSTEM=power_supply\0"));
}
