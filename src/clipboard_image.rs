//! Validate clipboard images before publishing them to the desktop or the peer.
use std::io::Cursor;

const WIRE_LIMIT: usize = 1_000_000; // exclusive
const MAX_JPEG_INPUT: usize = 4 * 1024 * 1024;
const MAX_PIXELS: u32 = 4096 * 2160;
const MAX_BYTES: usize = MAX_PIXELS as usize * 4;

fn dimensions_ok(width: u32, height: u32) -> bool {
    (1..=8192).contains(&width) && (1..=8192).contains(&height) && width * height <= MAX_PIXELS
}

fn validate_png(data: &[u8]) -> Option<()> {
    let mut options = png::DecodeOptions::default();
    options.set_ignore_checksums(false);
    options.set_skip_ancillary_crc_failures(false);
    options.set_ignore_iccp_chunk(true);
    options.set_ignore_text_chunk(true);
    let mut input = Cursor::new(data);
    let mut decoder = png::Decoder::new_with_options(&mut input, options);
    decoder.set_limits(png::Limits { bytes: MAX_BYTES });
    let header = decoder.read_header_info().ok()?;
    if !dimensions_ok(header.width, header.height) {
        return None;
    }
    let mut reader = decoder.read_info().ok()?;
    // Validate a single static image, never just the first frame of an animation.
    if reader.info().animation_control.is_some() || reader.output_buffer_size()? > MAX_BYTES {
        return None;
    }
    while reader.next_row().ok()?.is_some() {}
    reader.finish().ok()?;
    drop(reader);
    (input.position() == data.len() as u64).then_some(())
}

fn encode_png(width: u32, height: u32, color: png::ColorType, pixels: &[u8]) -> Option<Vec<u8>> {
    // A fixed slice fails writes at the wire limit, including the final IEND chunk.
    let mut data = vec![0; WIRE_LIMIT - 1];
    let mut output = Cursor::new(data.as_mut_slice());
    let mut encoder = png::Encoder::new(&mut output, width, height);
    encoder.set_color(color);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(pixels).ok()?;
    writer.finish().ok()?;
    let len = output.position() as usize;
    data.truncate(len);
    Some(data)
}

pub(crate) fn normalize(mime: &str, data: Vec<u8>, outbound: bool) -> Option<(String, Vec<u8>)> {
    if mime.eq_ignore_ascii_case("image/png") && data.len() < WIRE_LIMIT {
        validate_png(&data)?;
        return Some(("image/png".into(), data));
    }
    if !mime.eq_ignore_ascii_case("image/jpeg")
        || data.len() > MAX_JPEG_INPUT
        || (!outbound && data.len() >= WIRE_LIMIT)
        || !data.ends_with(&[0xff, 0xd9])
    {
        return None;
    }
    let mut input = data.as_slice();
    let mut decoder = jpeg_decoder::Decoder::new(&mut input);
    decoder.set_max_decoding_buffer_size(MAX_BYTES);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    if !dimensions_ok(width, height) {
        return None;
    }
    let pixels = decoder.decode().ok()?;
    if !input.is_empty()
        || pixels.len() != (width * height) as usize * info.pixel_format.pixel_bytes()
    {
        return None;
    }
    if !outbound {
        return Some(("image/jpeg".into(), data));
    }
    let color = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => png::ColorType::Grayscale,
        jpeg_decoder::PixelFormat::RGB24 => png::ColorType::Rgb,
        _ => return None,
    };
    Some((
        "image/png".into(),
        encode_png(width, height, color, &pixels)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg() -> Vec<u8> {
        // One grey pixel, unit quantization and single-symbol DC/AC Huffman tables.
        let mut data = vec![255, 216, 255, 219, 0, 67, 0];
        data.extend([1; 64]);
        data.extend([255, 192, 0, 11, 8, 0, 1, 0, 1, 1, 1, 17, 0]);
        for table in [0, 16] {
            data.extend([255, 196, 0, 20, table, 1]);
            data.extend([0; 16]);
        }
        data.extend([255, 218, 0, 8, 1, 1, 0, 0, 63, 0, 63, 255, 217]);
        data
    }

    #[test]
    fn jpeg_is_converted_only_on_send() {
        let raw = jpeg();
        let received = normalize("image/jpeg", raw.clone(), false).unwrap();
        assert_eq!(received, ("image/jpeg".into(), raw.clone()));
        let (mime, png) = normalize("image/jpeg", raw, true).unwrap();
        assert_eq!(mime, "image/png");
        for outbound in [false, true] {
            assert_eq!(normalize(&mime, png.clone(), outbound).unwrap().1, png);
        }
    }

    #[test]
    fn reject_mismatch_damage_and_trailing_data() {
        let png = encode_png(1, 1, png::ColorType::Rgb, &[1, 2, 3]).unwrap();
        assert!(normalize("image/jpeg", png.clone(), false).is_none());
        assert!(normalize("image/png", jpeg(), false).is_none());
        assert!(normalize("image/gif", jpeg(), true).is_none());
        for (mime, mut raw) in [("image/png", png), ("image/jpeg", jpeg())] {
            let mut corrupt = raw.clone();
            corrupt[0] ^= 1;
            assert!(normalize(mime, corrupt, false).is_none());
            raw.push(0);
            assert!(normalize(mime, raw.clone(), false).is_none());
            raw.truncate(raw.len() - 2);
            assert!(normalize(mime, raw, false).is_none());
        }
    }

    #[test]
    fn reject_bad_png_crc_and_oversized_encoding() {
        let mut png = encode_png(1, 1, png::ColorType::Grayscale, &[0]).unwrap();
        *png.last_mut().unwrap() ^= 1;
        assert!(normalize("image/png", png, false).is_none());
        // Incompressible pixels force the encoder to hit the output limit.
        let mut state = 1u32;
        let mut pixels = vec![0; 1024 * 1024];
        for p in &mut pixels {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *p = state as u8;
        }
        assert!(encode_png(1024, 1024, png::ColorType::Grayscale, &pixels).is_none());
    }

    #[test]
    fn reject_oversized_dimensions_and_payloads() {
        assert!(!dimensions_ok(u32::MAX, u32::MAX));
        assert!(!dimensions_ok(4096, 4096));
        let mut huge = jpeg();
        huge[76..80].copy_from_slice(&[16, 0, 16, 0]);
        assert!(normalize("image/jpeg", huge, false).is_none());
        let wide = encode_png(8193, 1, png::ColorType::Grayscale, &[0; 8193]).unwrap();
        assert!(normalize("image/png", wide, true).is_none());
        let mut padded = jpeg();
        // APP1 segments carry padding, leaving the JPEG image itself intact.
        for _ in 0..16 {
            let mut segment = vec![255, 225, 255, 255];
            segment.resize(65537, 0);
            padded.splice(2..2, segment);
        }
        assert!(normalize("image/jpeg", padded.clone(), false).is_none());
        assert!(normalize("image/jpeg", padded, true).is_some());
    }
}
