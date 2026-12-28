use bytes::Bytes;

use super::keyframe_interval;

/// HDR test mode (`PICO_DESKTOP_HDR_TEST=1`): desktop streams send a synthetic PQ / BT.2020
/// test chart as 10-bit HEVC instead of the screen, to check what the headset does with HDR.
pub fn hdr_test_mode() -> bool {
    std::env::var_os("PICO_DESKTOP_HDR_TEST").is_some_and(|v| v != "0")
}

/// Nits of the grey patches in the HDR test chart (top row, left to right).
pub const HDR_TEST_GREYS: [f64; 12] = [
    0.0, 0.5, 5.0, 50.0, 100.0, 203.0, 400.0, 600.0, 1000.0, 2000.0, 4000.0, 10000.0,
];

/// SMPTE ST 2084 (PQ) inverse EOTF: absolute luminance in nits -> signal in 0..=1.
pub fn pq_encode(nits: f64) -> f64 {
    const M1: f64 = 0.159_301_757_812_5;
    const M2: f64 = 78.843_75;
    const C1: f64 = 0.835_937_5;
    const C2: f64 = 18.851_562_5;
    const C3: f64 = 18.6875;
    let l = (nits / 10_000.0).clamp(0.0, 1.0).powf(M1);
    ((C1 + C2 * l) / (1.0 + C3 * l)).powf(M2)
}

/// BT.2020 non-constant-luminance Y'CbCr, 10-bit limited range, from PQ-encoded R'G'B'.
fn bt2020_ycbcr10(r: f64, g: f64, b: f64) -> (u16, u16, u16) {
    let y = 0.2627 * r + 0.6780 * g + 0.0593 * b;
    let cb = (b - y) / 1.8814;
    let cr = (r - y) / 1.4746;
    let q = |v: f64| v.round().clamp(0.0, 1023.0) as u16;
    (
        q(64.0 + 876.0 * y),
        q(512.0 + 896.0 * cb),
        q(512.0 + 896.0 * cr),
    )
}

/// Luminance (nits) of the patches in the HDR test chart's step row: one muted orange
/// (`HDR_TEST_STEP_COLOUR`), only getting brighter, in small steps from below SDR white
/// (203 nits) to 1000 nits, to find where the panel stops.
pub const HDR_TEST_STEPS: [f64; 12] = [
    80.0, 100.0, 125.0, 160.0, 203.0, 250.0, 300.0, 400.0, 500.0, 600.0, 800.0, 1000.0,
];

/// Linear BT.2020 RGB ratio of the step row's colour (scaled so its luminance is the step).
pub const HDR_TEST_STEP_COLOUR: [f64; 3] = [1.0, 0.6, 0.35];

/// 3x5 bitmap digits for the patch labels (bit 2 = left column).
const DIGITS: [[u8; 5]; 10] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 7, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 1, 1, 1],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
];

/// Whether `(x, y)` (relative to the label's top-left corner) is on the digits of `n`, drawn
/// `scale` pixels per dot with one dot between digits.
fn label_dot(n: f64, scale: usize, x: usize, y: usize) -> bool {
    let text = if n.fract() == 0.0 {
        format!("{n}")
    } else {
        format!("{n:.1}")
    };
    let (cx, cy) = (x / scale, y / scale);
    if cy >= 5 {
        return false;
    }
    let Some(ch) = text.chars().nth(cx / 4) else {
        return false;
    };
    let col = cx % 4;
    if col == 3 {
        return false;
    }
    match ch.to_digit(10) {
        Some(d) => DIGITS[d as usize][cy] >> (2 - col) & 1 == 1,
        None => ch == '.' && cy == 4 && col == 1,
    }
}

/// One P010 (10-bit 4:2:0, little-endian, value in the top bits) frame of the HDR test chart.
/// Rows, top to bottom: grey patches (`HDR_TEST_GREYS`), colour steps (`HDR_TEST_STEPS`), a PQ
/// ramp from 0 to 10000 nits, and BT.2020 pure red / green / blue at 203 then 1000 nits. Every
/// patch of the first two rows is labelled with its nits.
pub fn hdr_test_frame_p010(w: u32, h: u32) -> Vec<u8> {
    let (w, h) = ((w & !1) as usize, (h & !1) as usize);
    let row_h = h / 4;
    let scale = (w / 12 / 24).max(1);
    // Linear BT.2020 RGB in nits for pixel (x, y).
    let rgb = |x: usize, y: usize| -> (f64, f64, f64) {
        let row = (y / row_h.max(1)).min(3);
        match row {
            0 | 1 => {
                let table: &[f64] = if row == 0 {
                    &HDR_TEST_GREYS
                } else {
                    &HDR_TEST_STEPS
                };
                let i = (x * table.len() / w).min(table.len() - 1);
                let n = table[i];
                let (px, py) = (x - i * w / table.len(), y - row * row_h);
                let (lx, ly) = (2 * scale, row_h.saturating_sub(7 * scale));
                if px >= lx && py >= ly && label_dot(n, scale, px - lx, py - ly) {
                    // Dark text on bright patches, 100-nit text on dark ones.
                    let t = if n >= 50.0 { 0.0 } else { 100.0 };
                    return (t, t, t);
                }
                if row == 1 {
                    let [r, g, b] = HDR_TEST_STEP_COLOUR;
                    let k = n / (0.2627 * r + 0.6780 * g + 0.0593 * b);
                    return (k * r, k * g, k * b);
                }
                (n, n, n)
            }
            2 => {
                // Even steps in PQ signal.
                let n = pq_decode(x as f64 / (w - 1).max(1) as f64);
                (n, n, n)
            }
            _ => {
                let i = (x * 6 / w).min(5);
                let n = if i < 3 { 203.0 } else { 1000.0 };
                match i % 3 {
                    0 => (n, 0.0, 0.0),
                    1 => (0.0, n, 0.0),
                    _ => (0.0, 0.0, n),
                }
            }
        }
    };
    let mut out = vec![0u8; w * h * 3];
    let (luma, chroma) = out.split_at_mut(w * h * 2);
    for y in 0..h {
        for x in 0..w {
            let (r, g, b) = rgb(x, y);
            let (yy, cb, cr) = bt2020_ycbcr10(pq_encode(r), pq_encode(g), pq_encode(b));
            let i = (y * w + x) * 2;
            luma[i..i + 2].copy_from_slice(&(yy << 6).to_le_bytes());
            if x % 2 == 0 && y % 2 == 0 {
                let j = ((y / 2) * (w / 2) + x / 2) * 4;
                chroma[j..j + 2].copy_from_slice(&(cb << 6).to_le_bytes());
                chroma[j + 2..j + 4].copy_from_slice(&(cr << 6).to_le_bytes());
            }
        }
    }
    out
}

/// PQ EOTF: signal in 0..=1 -> nits.
pub fn pq_decode(signal: f64) -> f64 {
    const M1: f64 = 0.159_301_757_812_5;
    const M2: f64 = 78.843_75;
    const C1: f64 = 0.835_937_5;
    const C2: f64 = 18.851_562_5;
    const C3: f64 = 18.6875;
    let e = signal.clamp(0.0, 1.0).powf(1.0 / M2);
    let l = ((e - C1).max(0.0) / (C2 - C3 * e)).powf(1.0 / M1);
    l * 10_000.0
}

/// HDR10 static metadata sent with the HDR test chart. The headset's compositor tone maps PQ
/// with a LUT spanning `max(MaxCLL, 500)` nits, so MaxCLL decides which input range is squeezed
/// into the panel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HdrMetadata {
    /// Brightest pixel of the content (CTA-861.3 MaxCLL), nits. Also the mastering display peak.
    pub max_cll: u16,
    /// Brightest frame average (MaxFALL), nits.
    pub max_fall: u16,
}

/// HDR metadata for the test chart: `PICO_DESKTOP_HDR_MAXCLL` (default 1000, 0 = send none)
/// and `PICO_DESKTOP_HDR_MAXFALL` (default min(MaxCLL, 400)).
pub fn hdr_test_metadata() -> Option<HdrMetadata> {
    let env = |k: &str| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.trim().parse::<u16>().ok())
    };
    let max_cll = env("PICO_DESKTOP_HDR_MAXCLL").unwrap_or(1000);
    (max_cll > 0).then(|| HdrMetadata {
        max_cll,
        max_fall: env("PICO_DESKTOP_HDR_MAXFALL")
            .unwrap_or(max_cll.min(400))
            .min(max_cll),
    })
}

/// GStreamer `mastering-display-info` for a BT.2020 mastering display (D65) peaking at
/// `max_nits` (0.005 nits black); NVENC turns it into the mastering display colour volume SEI.
pub(crate) fn bt2020_mastering_display_info(max_nits: u16) -> String {
    // Chromaticity in 0.00002 units (R, G, B, white), luminance in 0.0001 nits.
    format!(
        "35400:14600:8500:39850:6550:2300:15635:16450:{}:50",
        u32::from(max_nits) * 10_000
    )
}

fn build_hevc_cll_sei(max_cll: u16, max_fall: u16) -> ([u8; 16], usize) {
    let [c0, c1] = max_cll.to_be_bytes();
    let [f0, f1] = max_fall.to_be_bytes();
    let payload = [144u8, 4, c0, c1, f0, f1, 0x80];
    let mut sei = [0u8; 16];
    sei[..6].copy_from_slice(&[0, 0, 0, 1, 39 << 1, 1]);
    let mut len = 6;
    let mut zeros = 0;
    for b in payload {
        if zeros >= 2 && b <= 3 {
            sei[len] = 3;
            len += 1;
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        sei[len] = b;
        len += 1;
    }
    (sei, len)
}

fn first_hevc_vcl_offset(au: &[u8]) -> Option<usize> {
    let mut pos = 0;
    while let Some((sc_pos, sc_len)) = crate::media::encoder::find_start_code(au, pos) {
        let hdr_idx = sc_pos + sc_len;
        if hdr_idx < au.len() && (au[hdr_idx] >> 1) & 0x3f < 32 {
            return Some(sc_pos);
        }
        pos = hdr_idx;
    }
    None
}

/// Prepare an H.265 content light level SEI (payload 144: MaxCLL, MaxFALL) for the first
/// slice of an Annex-B access unit. When the first NAL is already a VCL slice (`at == 0`,
/// typical P-frame), the SEI is returned on the stack so callers can append it to their
/// `PacketPrefix` without copying `au`.
pub(crate) fn prepare_hevc_cll_sei(
    au: Bytes,
    max_cll: u16,
    max_fall: u16,
) -> (Option<([u8; 16], usize)>, Bytes) {
    let Some(at) = first_hevc_vcl_offset(&au) else {
        return (None, au);
    };
    let (sei, len) = build_hevc_cll_sei(max_cll, max_fall);
    if at == 0 {
        return (Some((sei, len)), au);
    }
    let mut out = bytes::BytesMut::with_capacity(au.len() + len);
    out.extend_from_slice(&au[..at]);
    out.extend_from_slice(&sei[..len]);
    out.extend_from_slice(&au[at..]);
    (None, out.freeze())
}

/// Insert an H.265 content light level SEI (payload 144: MaxCLL, MaxFALL) in front of the first
/// slice of an Annex-B access unit. NVENC writes the mastering display SEI but not this one.
pub fn insert_hevc_cll_sei(au: Bytes, max_cll: u16, max_fall: u16) -> Bytes {
    let (prefix, au) = prepare_hevc_cll_sei(au, max_cll, max_fall);
    let Some((sei, len)) = prefix else {
        return au;
    };
    let mut out = bytes::BytesMut::with_capacity(len + au.len());
    out.extend_from_slice(&sei[..len]);
    out.extend_from_slice(&au);
    out.freeze()
}

/// `gst-launch-1.0` arguments streaming the HDR test chart in `frame` (a P010 file written by
/// `hdr_test_frame_p010`) as 10-bit HEVC tagged BT.2020 / PQ in the VUI, with the mastering
/// display SEI when `meta` is set (the content light level SEI is added by
/// `insert_hevc_cll_sei`).
pub fn hdr_test_gst_args(
    frame: &str,
    w: u32,
    h: u32,
    fps: u32,
    bitrate_kbps: u32,
    meta: Option<HdrMetadata>,
) -> Vec<String> {
    // `capssetter` adds the HDR fields: the raw parser cannot produce them and a capsfilter
    // only matches what is already there.
    let mut caps = vec![
        format!("video/x-raw,framerate={}/1", fps.clamp(15, crate::refresh_rate::MAX_DESKTOP_FPS)),
        "!".into(),
    ];
    if let Some(m) = meta {
        caps.extend([
            "capssetter".into(),
            format!(
                "caps=video/x-raw,mastering-display-info=(string){},content-light-level=(string){}:{}",
                bt2020_mastering_display_info(m.max_cll),
                m.max_cll,
                m.max_fall
            ),
            "!".into(),
        ]);
    }
    let mut args: Vec<String> = vec![
        "-q".into(),
        "filesrc".into(),
        format!("location={frame}"),
        "!".into(),
        "rawvideoparse".into(),
        "format=p010-10le".into(),
        format!("width={}", w & !1),
        format!("height={}", h & !1),
        format!("framerate={}/1", fps.clamp(15, crate::refresh_rate::MAX_DESKTOP_FPS)),
        "colorimetry=bt2100-pq".into(),
        "!".into(),
        "imagefreeze".into(),
        "is-live=true".into(),
        "!".into(),
        "CAPS".into(),
        "cudaupload".into(),
        "!".into(),
        "nvautogpuh265enc".into(),
        "preset=p1".into(),
        "tune=low-latency".into(),
        "zerolatency=true".into(),
        "rc-mode=cbr".into(),
        format!("bitrate={}", bitrate_kbps.clamp(4_000, crate::session::MAX_DESKTOP_BITRATE_KBPS)),
        format!("gop-size={}", keyframe_interval(fps)),
        "bframes=0".into(),
        "aud=false".into(),
        "!".into(),
        "h265parse".into(),
        "config-interval=-1".into(),
        "!".into(),
        "video/x-h265,stream-format=byte-stream,alignment=au".into(),
        "!".into(),
        "fdsink".into(),
        "fd=1".into(),
    ];
    let at = args.iter().position(|a| a == "CAPS").expect("placeholder");
    args.splice(at..=at, caps);
    args
}

