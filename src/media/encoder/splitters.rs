use super::*;

// Raw stdout read sizes and idle gaps say nothing about access-unit boundaries.
// The tee muxer writes each AVPacket synchronously to its slaves in order:
// framecrc gives us its exact length, rawvideo forwards the same encoded bytes
// unchanged (no codec framing conversions). Neither slave buffers across AUs.
// This keeps the last static picture and requires no extra frame of lookahead.
pub(crate) struct EncoderPipe {
    plain: Option<VideoFrameSplitter>,
    buf: BytesMut,
    remaining: Option<usize>,
}

impl EncoderPipe {
    pub(crate) fn new(codec: VideoCodecType, ffmpeg_args: Option<&mut Vec<String>>) -> Self {
        let framed = codec != VideoCodecType::KAv1 && ffmpeg_args.is_some();
        if framed && let Some(args) = ffmpeg_args {
            debug_assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
            args.truncate(args.len() - 3);
            args.extend([
                "-map".into(), "0:v:0".into(), "-f".into(), "tee".into(),
                "[f=framecrc:flush_packets=1]pipe:1|[f=rawvideo:flush_packets=1]pipe:1".into(),
            ]);
        }
        Self {
            plain: (!framed).then(|| VideoFrameSplitter::new(codec)),
            buf: if framed {
                BytesMut::with_capacity(512 * 1024)
            } else {
                BytesMut::new()
            },
            remaining: None,
        }
    }

    pub(crate) fn read_buf_mut(&mut self, min_spare: usize) -> &mut BytesMut {
        if let Some(plain) = &mut self.plain {
            return plain.read_buf_mut(min_spare);
        }
        let want = self
            .remaining
            .map_or(min_spare, |rem| rem.saturating_sub(self.buf.len()).max(min_spare));
        if self.buf.capacity() - self.buf.len() < want {
            self.buf.reserve(want);
        }
        &mut self.buf
    }

    pub(crate) fn drain_into(&mut self, out: &mut Vec<Bytes>) -> Result<(), &'static str> {
        use bytes::Buf;
        if let Some(plain) = &mut self.plain {
            plain.drain_into(out);
            return Ok(());
        }
        out.clear();
        loop {
            if let Some(len) = self.remaining {
                if self.buf.len() < len { return Ok(()); }
                out.push(self.buf.split_to(len).freeze());
                self.remaining = None;
            }
            const MAX_LINE: usize = 4096;
            let Some(end) = self.buf.iter().take(MAX_LINE).position(|&b| b == b'\n') else {
                return if self.buf.len() < MAX_LINE { Ok(()) } else { Err("oversized framecrc header") };
            };
            if !self.buf.starts_with(b"#") {
                let line = std::str::from_utf8(&self.buf[..end]).map_err(|_| "invalid framecrc line")?;
                let len = line.split(',').nth(4)
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .filter(|v| (1..=32 * 1024 * 1024).contains(v))
                    .ok_or("invalid framecrc packet size")?;
                self.remaining = Some(len);
            }
            self.buf.advance(end + 1);
        }
    }

    #[cfg(test)]
    pub(crate) fn push(&mut self, data: &[u8], out: &mut Vec<Bytes>) -> Result<(), &'static str> {
        self.read_buf_mut(data.len()).extend_from_slice(data);
        self.drain_into(out)
    }
}

/// Unified frame splitter supporting Annex-B (H.264 / H.265) and IVF (AV1).
pub enum VideoFrameSplitter {
    AnnexB(AnnexBAuSplitter),
    Ivf(IvfFrameSplitter),
}

impl VideoFrameSplitter {
    pub fn new(codec: VideoCodecType) -> Self {
        match codec {
            VideoCodecType::KAv1 => Self::Ivf(IvfFrameSplitter::new()),
            _ => Self::AnnexB(AnnexBAuSplitter::new(codec)),
        }
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.push_into(data, &mut out);
        out
    }

    pub fn read_buf_mut(&mut self, min_spare: usize) -> &mut BytesMut {
        match self {
            Self::AnnexB(s) => s.read_buf_mut(min_spare),
            Self::Ivf(s) => s.read_buf_mut(min_spare),
        }
    }

    pub fn drain_into(&mut self, out: &mut Vec<Bytes>) {
        out.clear();
        match self {
            Self::AnnexB(s) => s.drain_into(out),
            Self::Ivf(s) => s.drain_into(out),
        }
    }

    pub fn push_into(&mut self, data: &[u8], out: &mut Vec<Bytes>) {
        out.clear();
        match self {
            Self::AnnexB(s) => s.push_into(data, out),
            Self::Ivf(s) => s.push_into(data, out),
        }
    }

    pub fn has_pending(&self) -> bool {
        match self {
            Self::AnnexB(s) => s.has_pending(),
            Self::Ivf(_) => false,
        }
    }

    pub fn flush_pending(&mut self) -> Option<Bytes> {
        match self {
            Self::AnnexB(s) => s.flush_pending(),
            Self::Ivf(_) => None,
        }
    }
}

/// IVF container frame extractor for AV1 elementary OBU frames (`DKIF` 32-byte file header
/// followed by repeated 12-byte `[u32_le frame_size][u64_le pts]` + exact OBU bytes).
pub struct IvfFrameSplitter {
    buf: BytesMut,
    header_skipped: bool,
}

impl IvfFrameSplitter {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(256 * 1024),
            header_skipped: false,
        }
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.push_into(data, &mut out);
        out
    }

    pub fn read_buf_mut(&mut self, min_spare: usize) -> &mut BytesMut {
        if self.buf.capacity() - self.buf.len() < min_spare {
            self.buf.reserve(min_spare);
        }
        &mut self.buf
    }

    pub fn drain_into(&mut self, out: &mut Vec<Bytes>) {
        use bytes::Buf as _;
        if !self.header_skipped {
            if self.buf.len() < 32 {
                return;
            }
            if &self.buf[..4] == b"DKIF" {
                let hdr_len = u16::from_le_bytes([self.buf[6], self.buf[7]]) as usize;
                let skip = hdr_len.max(32);
                if self.buf.len() < skip {
                    return;
                }
                self.buf.advance(skip);
            }
            self.header_skipped = true;
        }

        loop {
            if self.buf.len() < 12 {
                break;
            }
            let frame_size =
                u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
            if frame_size > 32 * 1024 * 1024 {
                // Corrupt IVF stream; drop buffer to prevent OOM
                self.buf.clear();
                break;
            }
            if self.buf.len() < 12 + frame_size {
                break;
            }
            self.buf.advance(12);
            if frame_size > 0 {
                out.push(self.buf.split_to(frame_size).freeze());
            }
        }
    }

    pub fn push_into(&mut self, data: &[u8], out: &mut Vec<Bytes>) {
        self.buf.extend_from_slice(data);
        self.drain_into(out);
    }
}

impl Default for IvfFrameSplitter {
    fn default() -> Self {
        Self::new()
    }
}

/// Incremental Annex-B Access Unit splitter for H.264 and H.265 (with multi-slice support).
pub struct AnnexBAuSplitter {
    codec: VideoCodecType,
    buf: BytesMut,
    /// End byte offset of already-classified NALs belonging to the current pending AU (`buf[..au_end]`).
    au_end: usize,
    has_vcl_in_pending: bool,
    /// Offset in `buf` where the next start-code search should resume, avoiding O(N^2) rescans.
    scan_offset: usize,
}

impl AnnexBAuSplitter {
    pub fn new(codec: VideoCodecType) -> Self {
        Self {
            codec,
            buf: BytesMut::with_capacity(512 * 1024),
            au_end: 0,
            has_vcl_in_pending: false,
            scan_offset: 0,
        }
    }

    #[inline]
    pub(super) fn take_pending_au(&mut self) -> Bytes {
        let end = self.au_end;
        self.au_end = 0;
        self.has_vcl_in_pending = false;
        self.scan_offset = self.scan_offset.saturating_sub(end);
        self.buf.split_to(end).freeze()
    }

    pub fn read_buf_mut(&mut self, min_spare: usize) -> &mut BytesMut {
        if self.buf.capacity() - self.buf.len() < min_spare {
            self.buf.reserve(min_spare);
        }
        &mut self.buf
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.push_into(data, &mut out);
        out
    }

    pub fn push_into(&mut self, data: &[u8], out: &mut Vec<Bytes>) {
        self.buf.extend_from_slice(data);
        self.drain_into(out);
    }

    pub fn drain_into(&mut self, out: &mut Vec<Bytes>) {
        use bytes::Buf as _;
        let min_peek = if self.codec == VideoCodecType::KH265 {
            3
        } else {
            2
        };

        while let Some((first_pos, first_len)) = find_start_code(&self.buf, self.au_end) {
            if first_pos > self.au_end {
                if self.au_end == 0 {
                    // Discard leading garbage before the first start code.
                    self.buf.advance(first_pos);
                    self.scan_offset = 0;
                } else {
                    let gap = first_pos - self.au_end;
                    let len = self.buf.len();
                    self.buf.copy_within(first_pos..len, self.au_end);
                    self.buf.truncate(len - gap);
                    self.scan_offset = self.au_end;
                }
                continue;
            }
            let nal_start = first_pos + first_len;
            let search_from = self.scan_offset.max(nal_start);
            let Some((next_pos, next_sc_len)) = find_start_code(&self.buf, search_from) else {
                if self.has_vcl_in_pending && self.buf.len() >= nal_start + min_peek {
                    let b0 = self.buf[nal_start];
                    let b1 = self.buf[nal_start + 1];
                    let b2 = self.buf.get(nal_start + 2).copied();
                    let (starts_new_au, _) = self.classify_nal(b0, b1, b2);
                    if starts_new_au && self.au_end > 0 {
                        out.push(self.take_pending_au());
                        self.scan_offset = self.buf.len().saturating_sub(3).max(first_len);
                        break;
                    }
                }
                self.scan_offset = self.buf.len().saturating_sub(3).max(nal_start);
                break;
            };

            if next_pos <= nal_start + 1 {
                // Degenerate short NAL (0 or 1 byte payload): excise without copying valid AUs.
                if self.au_end == 0 {
                    self.buf.advance(next_pos);
                    self.scan_offset = 0;
                } else {
                    let drop_len = next_pos - self.au_end;
                    let len = self.buf.len();
                    self.buf.copy_within(next_pos..len, self.au_end);
                    self.buf.truncate(len - drop_len);
                    self.scan_offset = self.au_end;
                }
                continue;
            }
            let b2 = if nal_start + 2 < next_pos {
                Some(self.buf[nal_start + 2])
            } else {
                None
            };
            let (starts_new_au, is_vcl) =
                self.classify_nal(self.buf[nal_start], self.buf[nal_start + 1], b2);

            if self.has_vcl_in_pending && starts_new_au && self.au_end > 0 {
                let emitted = self.au_end;
                out.push(self.take_pending_au());
                self.au_end = next_pos - emitted;
                self.has_vcl_in_pending = is_vcl;
                self.scan_offset = self.au_end;
            } else {
                self.au_end = next_pos;
                if is_vcl {
                    self.has_vcl_in_pending = true;
                }
                self.scan_offset = self.au_end;
            }

            let next_nal_start = self.au_end + next_sc_len;
            if self.has_vcl_in_pending && self.buf.len() >= next_nal_start + min_peek {
                let (next_starts, _) = self.classify_nal(
                    self.buf[next_nal_start],
                    self.buf[next_nal_start + 1],
                    self.buf.get(next_nal_start + 2).copied(),
                );
                if next_starts && self.au_end > 0 {
                    out.push(self.take_pending_au());
                    self.scan_offset = 0;
                }
            }
        }
    }

    /// Returns `(starts_new_au, is_vcl)`.
    pub(super) fn classify_nal(&self, b0: u8, b1: u8, b2: Option<u8>) -> (bool, bool) {
        match self.codec {
            VideoCodecType::KH265 => {
                // HEVC NAL header is 2 bytes; byte after header (b2) has `first_slice_segment_in_pic_flag` in MSB (0x80)
                let nal_type = (b0 >> 1) & 0x3F;
                let is_vcl = nal_type <= 31;
                let starts_new_au = if is_vcl {
                    b2.map(|x| (x & 0x80) != 0).unwrap_or(true)
                } else {
                    matches!(nal_type, 32..=35 | 39) // VPS, SPS, PPS, AUD, PREFIX_SEI (keep 40 SUFFIX_SEI attached)
                };
                (starts_new_au, is_vcl)
            }
            _ => {
                // H.264 NAL header is 1 byte; byte b1 MSB (0x80) == 1 indicates first_mb_in_slice == 0
                let nal_type = b0 & 0x1F;
                let is_vcl = matches!(nal_type, 1..=5);
                let first_mb_zero = (b1 & 0x80) != 0;
                let starts_new_au = match nal_type {
                    6..=9 => true, // SEI, SPS, PPS, AUD
                    1..=5 => first_mb_zero,
                    _ => false,
                };
                (starts_new_au, is_vcl)
            }
        }
    }

    pub fn has_pending(&self) -> bool {
        if self.has_vcl_in_pending && self.au_end > 0 {
            return true;
        }
        let min_peek = if self.codec == VideoCodecType::KH265 {
            3
        } else {
            2
        };
        if let Some((pos, sc_len)) = find_start_code(&self.buf, self.au_end)
            && self.buf.len() >= pos + sc_len + min_peek
        {
            let (_, is_vcl) = self.classify_nal(
                self.buf[pos + sc_len],
                self.buf[pos + sc_len + 1],
                self.buf.get(pos + sc_len + 2).copied(),
            );
            return is_vcl;
        }
        false
    }

    /// Finalize a raw Annex-B stream at a known end-of-input, never a short or idle read.
    pub fn flush_pending(&mut self) -> Option<Bytes> {
        use bytes::Buf as _;
        let min_peek = if self.codec == VideoCodecType::KH265 {
            3
        } else {
            2
        };
        if let Some((first_pos, first_len)) = find_start_code(&self.buf, self.au_end) {
            if first_pos > self.au_end {
                if self.au_end == 0 {
                    self.buf.advance(first_pos);
                    self.scan_offset = 0;
                } else {
                    let gap = first_pos - self.au_end;
                    let len = self.buf.len();
                    self.buf.copy_within(first_pos..len, self.au_end);
                    self.buf.truncate(len - gap);
                    self.scan_offset = self.au_end;
                }
            }
            let nal_start = self.au_end + first_len;
            if self.buf.len() < nal_start + min_peek {
                // Idle is not EOF. Release the complete AU but keep the
                // following start code and partial header for the next read.
                if self.has_vcl_in_pending && self.au_end > 0 {
                    let out = self.take_pending_au();
                    self.scan_offset = 0;
                    return Some(out);
                }
                return None;
            }
            let (starts_new_au, is_vcl) = self.classify_nal(
                self.buf[nal_start],
                self.buf[nal_start + 1],
                self.buf.get(nal_start + 2).copied(),
            );
            if self.has_vcl_in_pending && starts_new_au && self.au_end > 0 {
                let out = self.take_pending_au();
                self.scan_offset = 0;
                return Some(out);
            }
            if self.has_vcl_in_pending || is_vcl {
                self.au_end = 0;
                self.has_vcl_in_pending = false;
                self.scan_offset = 0;
                return Some(self.buf.split().freeze());
            }
            None
        } else if self.has_vcl_in_pending && self.au_end > 0 {
            let out = self.take_pending_au();
            self.scan_offset = 0;
            Some(out)
        } else {
            None
        }
    }
}

pub(crate) fn find_start_code(buf: &[u8], from: usize) -> Option<(usize, usize)> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let len = buf.len();
    let mut i = from;
    while i + 10 <= len {
        // Little-endian SWAR zero-byte scan: skips 8 non-zero bytes per iteration.
        let w = u64::from_le_bytes(buf[i..i + 8].try_into().unwrap());
        let has_zero = w.wrapping_sub(LO) & !w & HI;
        if has_zero == 0 {
            i += 8;
            continue;
        }
        i += (has_zero.trailing_zeros() as usize) >> 3;
        if i + 3 <= len && buf[i] == 0 && buf[i + 1] == 0 {
            if buf[i + 2] == 1 {
                return Some((i, 3));
            }
            if i + 4 <= len && buf[i + 2] == 0 && buf[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += if i + 1 < len && buf[i + 1] != 0 { 2 } else { 1 };
    }
    while i + 3 <= len {
        if buf[i] == 0 && buf[i + 1] == 0 {
            if buf[i + 2] == 1 {
                return Some((i, 3));
            }
            if i + 4 <= len && buf[i + 2] == 0 && buf[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}

/// The VR decoder needs an actual H.264 IDR / H.265 IRAP, not just parameter sets.
/// Single-pass SWAR start-code scan with early exit on the first non-sync VCL slice.
pub(crate) fn is_vr_keyframe_au(codec: VideoCodecType, au: &[u8]) -> bool {
    classify_annexb_sync(codec, au, false)
}

/// Return true if an encoded Access Unit starts a keyframe / sync point (IDR / VPS+SPS).
///
/// Used to hold back VR frames until the headset has a decodable picture (stream gating).
pub fn is_keyframe_au(codec: VideoCodecType, au: &[u8]) -> bool {
    classify_annexb_sync(codec, au, true)
}

/// Desktop queue recovery requires an actual random-access picture.
pub(crate) fn is_desktop_keyframe_au(codec: VideoCodecType, au: &[u8]) -> bool {
    if codec == VideoCodecType::KAv1 {
        return av1_sync_picture(au).unwrap_or(false);
    }
    classify_annexb_sync(codec, au, false)
}

/// IVF frame bodies use low-overhead AV1 OBUs, not Annex B. Inspect only the
/// first frame header and skip tile data by length. In particular, neither
/// a sequence header by itself nor show_existing_frame can restart decoding.
pub(super) fn av1_sync_picture(mut au: &[u8]) -> Option<bool> {
    let mut reduced_still = false;
    while !au.is_empty() {
        let header = au.split_off_first().copied()?;
        if header & 0x81 != 0 { return None; }
        if header & 4 != 0 { au = au.get(1..)?; } // OBU extension
        let len = if header & 2 == 0 {
            au.len()
        } else {
            let mut size = 0u64;
            for shift in (0..56).step_by(7) {
                let byte = au.split_off_first().copied()?;
                size |= u64::from(byte & 0x7f) << shift;
                if byte & 0x80 == 0 { break; }
                if shift == 49 { return None; }
            }
            usize::try_from(size).ok()?
        };
        let (body, rest) = au.split_at_checked(len)?;
        match (header >> 3) & 15 {
            1 => {
                let bits = *body.first()?;
                reduced_still = bits & 8 != 0;
                if reduced_still && bits & 16 == 0 { return None; }
            }
            3 | 6 => {
                // reduced_still_picture_header implies a shown KEY_FRAME.
                // Otherwise: show_existing_frame=0, frame_type=00, show_frame=1.
                let first = *body.first()?;
                return Some(reduced_still || first & 0xf0 == 0x10);
            }
            _ => {}
        }
        au = rest;
    }
    None
}

pub(super) fn classify_annexb_sync(codec: VideoCodecType, au: &[u8], allow_parameter_sets: bool) -> bool {
    match codec {
        VideoCodecType::KH265 => {
            let mut pos = 0;
            while let Some((sc_pos, sc_len)) = find_start_code(au, pos) {
                let hdr_idx = sc_pos + sc_len;
                if hdr_idx < au.len() {
                    let nal_type = (au[hdr_idx] >> 1) & 0x3F;
                    if matches!(nal_type, 16..=21) || (allow_parameter_sets && matches!(nal_type, 32 | 33)) {
                        return true;
                    }
                    // Exit at the first non-IRAP VCL slice so P-frames never scan the payload.
                    if nal_type <= 31 {
                        return false;
                    }
                }
                pos = hdr_idx;
            }
            false
        }
        _ => {
            let mut pos = 0;
            while let Some((sc_pos, sc_len)) = find_start_code(au, pos) {
                let hdr_idx = sc_pos + sc_len;
                if hdr_idx < au.len() {
                    let nal_type = au[hdr_idx] & 0x1F;
                    if nal_type == 5 || (allow_parameter_sets && nal_type == 7) {
                        return true;
                    }
                    if matches!(nal_type, 1..=4) {
                        return false;
                    }
                }
                pos = hdr_idx;
            }
            false
        }
    }
}

