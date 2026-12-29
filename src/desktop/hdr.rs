//! Desktop HDR: what the PC sends so that the headset shows an HDR desktop with correct colours.
//!
//! The headset (PICO Space Pro) tone maps an HDR10 stream on its own (see `docs/HDR.md`): it
//! takes the BT.2020 luminance of each pixel, puts it through a fixed curve, multiplies every
//! channel by output / input and clips each channel to the panel. Bright saturated colours
//! therefore clip one channel and drift towards yellow / white.
//!
//! Instead of changing the headset, the PC decides what the panel should show and sends the
//! signal that makes the headset's curve land exactly there:
//!
//! 1. The desktop signal (PQ, BT.2020) is mapped into the panel with the user's calibration:
//!    `min_nits` becomes black, `max_nits` full panel white, highlights roll off with ITU-R
//!    BT.2446 method A on MaxRGB, so the hue never changes and no channel exceeds the panel.
//!    This is the mapping ImmersiveVR's headset client uses (`blit.frag`); on a Space Pro it
//!    shows every colour correctly at 300 nits and looks brighter, with more clipping, at 210.
//! 2. With `hdr10` (the default) it is sent as HDR10 through the inverse of the headset's curve
//!    (measured with MaxCLL 1000, which the stream then always carries; `map_for_headset`), so
//!    the headset's own scaling gives back step 1 in its HDR mode.
//! 3. Without, it goes out as an ordinary SDR stream (BT.709, sRGB, `sdr_for_headset`), the way
//!    ImmersiveVR renders it into an SDR swapchain.
//!
//! The same maths runs on the GPU (`FRAGMENT_SHADER`, used by the KMS capture element) and here
//! (the HDR test chart and the tests).

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::capture::{pq_decode, pq_encode};

/// Desktop HDR settings (GUI "HDR" section).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopHdr {
    /// Stream physical monitors that run HDR as HDR (needs the `pico-kms-fd` helper).
    pub enabled: bool,
    /// Signal level shown as black, nits.
    pub min_nits: f32,
    /// Signal level shown as full panel white, nits.
    pub max_nits: f32,
    /// Send HDR10 and let the headset switch to its HDR mode. Off: the mapped picture goes out
    /// as an ordinary SDR stream, like ImmersiveVR's SDR swapchain.
    pub hdr10: bool,
}

impl Default for DesktopHdr {
    fn default() -> Self {
        Self {
            enabled: true,
            min_nits: 0.0,
            max_nits: 320.0,
            hdr10: true,
        }
    }
}

/// Slider ranges, as in ImmersiveVR.
pub const MIN_NITS_RANGE: (f32, f32) = (0.0, 990.0);
pub const MAX_NITS_RANGE: (f32, f32) = (10.0, 1000.0);

impl DesktopHdr {
    /// Finite values inside the slider ranges, with the white point above black.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let fix = |v: f32, (lo, hi): (f32, f32), def: f32| {
            if v.is_finite() { v.clamp(lo, hi) } else { def }
        };
        let min_nits = fix(self.min_nits, MIN_NITS_RANGE, d.min_nits);
        let max_nits = fix(self.max_nits, MAX_NITS_RANGE, d.max_nits).max(min_nits + 10.0);
        Self {
            enabled: self.enabled,
            min_nits,
            max_nits,
            hdr10: self.hdr10,
        }
    }
}

/// The settings every desktop stream follows. One server runs per process; the GUI changes
/// them while streams run and the KMS capture passes calibration changes on at once.
fn live() -> &'static watch::Sender<DesktopHdr> {
    static LIVE: OnceLock<watch::Sender<DesktopHdr>> = OnceLock::new();
    LIVE.get_or_init(|| watch::channel(DesktopHdr::default()).0)
}

pub fn set_live(v: DesktopHdr) {
    let v = v.sanitized();
    live().send_if_modified(|cur| {
        let changed = *cur != v;
        *cur = v;
        changed
    });
}

pub fn current() -> DesktopHdr {
    *live().borrow()
}

pub fn subscribe() -> watch::Receiver<DesktopHdr> {
    live().subscribe()
}

// ---- The headset's curve ---------------------------------------------------------------------

/// MaxCLL and mastering peak sent while mapping. The headset's curve spans
/// `max(MaxCLL, 500)` nits; `HEADSET_CURVE` was measured with 1000.
pub const HEADSET_MAX_CLL: u16 = 1000;
/// MaxFALL sent with it.
pub const HEADSET_MAX_FALL: u16 = 400;
/// Up to `HEADSET_KNEE_NITS` the headset is linear: panel level = nits / 400.
pub const HEADSET_WHITE_NITS: f64 = 400.0;
pub const HEADSET_KNEE_NITS: f64 = 203.0;
/// Panel level (linear, 0..=1) at 16 equal PQ steps from `HEADSET_KNEE_NITS` to
/// `HEADSET_MAX_CLL`. A monotone cubic through the measured grey patches (headset screenshots,
/// MaxCLL 1000: 100 nits -> 0.250, 203 -> 0.509, 400 -> 0.823, 1000 -> 1.000; `docs/HDR.md`),
/// continuing the linear part's slope at the knee and flat at MaxCLL.
pub const HEADSET_CURVE: [f64; 17] = [
    0.507500, 0.560554, 0.614541, 0.667503, 0.717483, 0.762523, 0.800664, 0.830379, 0.857763,
    0.884810, 0.910750, 0.934812, 0.956226, 0.974222, 0.988030, 0.996879, 1.000000,
];

fn curve_pq_range() -> (f64, f64) {
    (
        pq_encode(HEADSET_KNEE_NITS),
        pq_encode(f64::from(HEADSET_MAX_CLL)),
    )
}

/// Panel level the headset shows for a grey of `nits` (the model; used by the tests).
pub fn headset_response(nits: f64) -> f64 {
    if nits <= HEADSET_KNEE_NITS {
        return nits.max(0.0) / HEADSET_WHITE_NITS;
    }
    let (pq0, pq1) = curve_pq_range();
    let steps = (HEADSET_CURVE.len() - 1) as f64;
    let x = ((pq_encode(nits) - pq0) / (pq1 - pq0) * steps).clamp(0.0, steps);
    let i = (x as usize).min(HEADSET_CURVE.len() - 2);
    let t = x - i as f64;
    HEADSET_CURVE[i] + t * (HEADSET_CURVE[i + 1] - HEADSET_CURVE[i])
}

/// Signal luminance (nits) for which the headset shows panel level `level` (0..=1).
pub fn headset_input_for(level: f64) -> f64 {
    let level = level.clamp(0.0, 1.0);
    if level <= HEADSET_CURVE[0] {
        return level * HEADSET_WHITE_NITS;
    }
    let (pq0, pq1) = curve_pq_range();
    let steps = (HEADSET_CURVE.len() - 1) as f64;
    for i in 0..HEADSET_CURVE.len() - 1 {
        let (a, b) = (HEADSET_CURVE[i], HEADSET_CURVE[i + 1]);
        if level <= b {
            let t = (level - a) / (b - a).max(1e-9);
            return pq_decode(pq0 + (i as f64 + t) * (pq1 - pq0) / steps);
        }
    }
    f64::from(HEADSET_MAX_CLL)
}

// ---- Mapping ---------------------------------------------------------------------------------

/// BT.2020 luminance weights.
pub const LUMA_2020: [f64; 3] = [0.2627, 0.6780, 0.0593];

/// ITU-R BT.2446 method A on `sig` (MaxRGB, nits) between `min_n` and `max_n`, giving the panel
/// level 0..=1. A plain linear map while `max_n` is at most 100 nits, blending in above.
/// Same as ImmersiveVR's `bt2446a_map`.
pub fn bt2446a_map(sig: f64, min_n: f64, max_n: f64) -> f64 {
    let span = (max_n - min_n).max(10.0);
    if sig <= min_n {
        return 0.0;
    }
    let x_lin = ((sig - min_n) / span).clamp(0.0, 1.0);
    const OUT_MAX: f64 = 100.0;
    if max_n <= OUT_MAX {
        return x_lin;
    }
    let p_hdr = 1.0 + 32.0 * (max_n / 10_000.0).powf(1.0 / 2.4);
    let p_sdr = 1.0 + 32.0 * (OUT_MAX / 10_000.0).powf(1.0 / 2.4);
    let mut x = x_lin.powf(1.0 / 2.4);
    x = (1.0 + (p_hdr - 1.0) * x).ln() / p_hdr.ln();
    x = if x <= 0.7399 {
        1.0770 * x
    } else if x < 0.9909 {
        (-1.1510 * x + 2.7811) * x - 0.6302
    } else {
        0.5 * x + 0.5
    };
    x = (p_sdr.powf(x) - 1.0) / (p_sdr - 1.0);
    let y_hdr = x.max(0.0).powf(2.4).clamp(0.0, 1.0);
    let e = ((max_n - OUT_MAX) / (OUT_MAX * 0.6)).clamp(0.0, 1.0);
    let w = e * e * (3.0 - 2.0 * e);
    x_lin + (y_hdr - x_lin) * w
}

/// What the panel should show (linear BT.2020, 0..=1, MaxRGB at most 1) for a desktop pixel of
/// `nits` (linear BT.2020 RGB).
pub fn panel_target(nits: [f64; 3], cal: DesktopHdr) -> [f64; 3] {
    let cal = cal.sanitized();
    let (lo, hi) = (f64::from(cal.min_nits), f64::from(cal.max_nits));
    let sig = nits[0].max(nits[1]).max(nits[2]);
    if sig <= lo + 1e-5 {
        return [0.0; 3];
    }
    let k = bt2446a_map(sig, lo, hi) / sig;
    nits.map(|c| c.max(0.0) * k)
}

/// The linear BT.2020 RGB (nits) to send for a desktop pixel of `nits`, so the headset's
/// luminance scaling shows `panel_target`.
pub fn map_for_headset(nits: [f64; 3], cal: DesktopHdr) -> [f64; 3] {
    let t = panel_target(nits, cal);
    let y = t[0] * LUMA_2020[0] + t[1] * LUMA_2020[1] + t[2] * LUMA_2020[2];
    if y <= 1e-9 {
        return [0.0; 3];
    }
    let k = headset_input_for(y.min(1.0)) / y;
    t.map(|c| c * k)
}

/// BT.2020 -> BT.709 primaries, linear light (row major).
const BT2020_TO_709: [[f64; 3]; 3] = [
    [1.6604910, -0.5876411, -0.0728499],
    [-0.1245505, 1.1328999, -0.0083494],
    [-0.0181508, -0.1005789, 1.1187297],
];

/// The SDR output for a desktop pixel of `nits` (linear BT.2020 RGB): `panel_target` in BT.709
/// with a luminance-keeping gamut clip, sRGB encoded (0..=1). What ImmersiveVR renders into
/// its SDR swapchain.
pub fn sdr_for_headset(nits: [f64; 3], cal: DesktopHdr) -> [f64; 3] {
    let t = panel_target(nits, cal);
    let luma = t[0] * LUMA_2020[0] + t[1] * LUMA_2020[1] + t[2] * LUMA_2020[2];
    let mut l = BT2020_TO_709.map(|row| row[0] * t[0] + row[1] * t[1] + row[2] * t[2]);
    let mix = |l: [f64; 3], k: f64| l.map(|c| luma + (c - luma) * k.clamp(0.0, 1.0));
    let lo = l[0].min(l[1]).min(l[2]);
    if lo < 0.0 {
        l = mix(l, luma / (luma - lo).max(1e-5));
    }
    let hi = l[0].max(l[1]).max(l[2]);
    if hi > 1.0 {
        l = mix(l, (1.0 - luma) / (hi - luma).max(1e-5));
    }
    l.map(|c| {
        let c = c.clamp(0.0, 1.0);
        if c < 0.0031308 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }
    })
}

// ---- GPU version -----------------------------------------------------------------------------

/// Entries in each 1D `GL_R32F` LUT texture (`u_bt2446a_lut`, `u_headset_lut`).
pub const HDR_LUT_SIZE: usize = 1024;

/// Calibration-dependent constants hoisted out of the per-pixel fragment shader.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HdrCalibrationUniforms {
    pub lo: f32,
    pub hi: f32,
    pub inv_span: f32,
    pub phdr: f32,
    pub psdr: f32,
    pub inv_log_phdr: f32,
    pub w: f32,
}

impl HdrCalibrationUniforms {
    pub fn from_nits(min_nits: f32, max_nits: f32) -> Self {
        let cal = DesktopHdr {
            min_nits,
            max_nits,
            ..Default::default()
        }
        .sanitized();
        let lo = f64::from(cal.min_nits);
        let hi = f64::from(cal.max_nits);
        let span = (hi - lo).max(10.0);
        const OUT_MAX: f64 = 100.0;
        let phdr = 1.0 + 32.0 * (hi / 10_000.0).powf(1.0 / 2.4);
        let psdr = 1.0 + 32.0 * (OUT_MAX / 10_000.0).powf(1.0 / 2.4);
        let e = ((hi - OUT_MAX) / (OUT_MAX * 0.6)).clamp(0.0, 1.0);
        let w = e * e * (3.0 - 2.0 * e);
        Self {
            lo: lo as f32,
            hi: hi as f32,
            inv_span: (1.0 / span) as f32,
            phdr: phdr as f32,
            psdr: psdr as f32,
            inv_log_phdr: (1.0 / phdr.ln()) as f32,
            w: w as f32,
        }
    }
}

/// Populate the 1D `GL_R32F` BT.2446A LUT over normalized `x_lin in [0, 1]` for `(min_nits, max_nits)`.
pub fn fill_bt2446a_lut(min_nits: f32, max_nits: f32, out: &mut [f32; HDR_LUT_SIZE]) {
    let cal = DesktopHdr {
        min_nits,
        max_nits,
        ..Default::default()
    }
    .sanitized();
    let lo = f64::from(cal.min_nits);
    let hi = f64::from(cal.max_nits);
    let span = (hi - lo).max(10.0);
    let last = (HDR_LUT_SIZE - 1) as f64;
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = if i == 0 {
            0.0
        } else {
            let x_lin = i as f64 / last;
            bt2446a_map(lo + x_lin * span, lo, hi) as f32
        };
    }
}

/// Populate the static 1D `GL_R32F` inverse headset-curve LUT over `level in [HEADSET_CURVE[0], 1.0]`.
pub fn fill_headset_input_lut(out: &mut [f32; HDR_LUT_SIZE]) {
    let knee = HEADSET_CURVE[0];
    let span = 1.0 - knee;
    let last = (HDR_LUT_SIZE - 1) as f64;
    for (i, slot) in out.iter_mut().enumerate() {
        let level = knee + span * (i as f64 / last);
        *slot = headset_input_for(level) as f32;
    }
}

/// Fullscreen triangle; `v_uv` runs top to bottom like the source rows.
pub const VERTEX_SHADER: &str = r#"
out vec2 v_uv;
void main() {
    vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    v_uv = p;
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
"#;

/// Fragment shader of the KMS HDR capture: scanout plane (PQ / BT.2020 signal), hardware
/// cursor blended the way the display blends planes, then `sdr_for_headset` when `u_sdr` is set
/// (sRGB, BT.709 out) or `map_for_headset` when `u_map` is (PQ, BT.2020 out). Written to a
/// Fragment shader variant sampling linear DMA-BUFs through `samplerExternalOES`
/// (`GL_OES_EGL_image_external` / `GL_OES_EGL_image_external_essl3`) without a CPU `mmap` upload.
pub fn fragment_shader_external(es3: bool) -> String {
    let ext = if es3 {
        "#extension GL_OES_EGL_image_external_essl3 : require\n"
    } else {
        "#extension GL_OES_EGL_image_external : require\n"
    };
    let base = fragment_shader().replacen("uniform sampler2D u_src;", "uniform samplerExternalOES u_src;", 1);
    format!("{ext}{base}")
}

/// 10-bit RGB target. Without a `#version` line, which the caller puts first for the GL flavour
/// of the context.
pub fn fragment_shader() -> String {
    let (pq0, pq1) = curve_pq_range();
    let inv_knee_span = 1.0 / (1.0 - HEADSET_CURVE[0]);
    let curve = HEADSET_CURVE
        .iter()
        .map(|v| format!("{v:.6}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"
uniform sampler2D u_src;
uniform sampler2D u_cursor;
uniform sampler2D u_bt2446a_lut;
uniform sampler2D u_headset_lut;
uniform int u_src_bgr;
uniform int u_cursor_bgr;
uniform vec4 u_src_rect;
uniform int u_has_cursor;
uniform vec4 u_cursor_rect;
uniform vec4 u_cursor_src;
uniform int u_cursor_premult;
uniform int u_map;
uniform int u_sdr;
uniform int u_use_lut;
uniform float u_lo;
uniform float u_hi;
uniform float u_inv_span;
uniform float u_phdr;
uniform float u_psdr;
uniform float u_inv_log_phdr;
uniform float u_w;
in vec2 v_uv;
out vec4 o_color;

const float M1 = 0.1593017578125;
const float M2 = 78.84375;
const float C1 = 0.8359375;
const float C2 = 18.8515625;
const float C3 = 18.6875;
const int LUT_SIZE = {lut_size};
const float INV_KNEE_SPAN = {inv_knee_span:.9};
const float CURVE[{n}] = float[{n}]({curve});
const float PQ0 = {pq0:.9};
const float PQ1 = {pq1:.9};
const float WHITE = {white:.1};
const float MAX_CLL = {max_cll:.1};
const vec3 LUMA = vec3(0.2627, 0.6780, 0.0593);

vec3 pq_eotf(vec3 e) {{
    vec3 p = pow(clamp(e, 0.0, 1.0), vec3(1.0 / M2));
    return 10000.0 * pow(max(p - C1, vec3(0.0)) / max(C2 - C3 * p, vec3(1e-6)), vec3(1.0 / M1));
}}

float pq_eotf1(float e) {{
    float p = pow(clamp(e, 0.0, 1.0), 1.0 / M2);
    return 10000.0 * pow(max(p - C1, 0.0) / max(C2 - C3 * p, 1e-6), 1.0 / M1);
}}

vec3 pq_oetf(vec3 n) {{
    vec3 y = pow(clamp(n / 10000.0, 0.0, 1.0), vec3(M1));
    return pow((C1 + C2 * y) / (1.0 + C3 * y), vec3(M2));
}}

float sample_lut_1d(sampler2D lut, float u) {{
    float pos = clamp(u, 0.0, 1.0) * float(LUT_SIZE - 1);
    int i0 = clamp(int(pos), 0, LUT_SIZE - 1);
    int i1 = min(i0 + 1, LUT_SIZE - 1);
    float f = pos - float(i0);
    return mix(texelFetch(lut, ivec2(i0, 0), 0).r, texelFetch(lut, ivec2(i1, 0), 0).r, f);
}}

float bt2446a(float sig) {{
    if (sig <= u_lo) return 0.0;
    float x_lin = clamp((sig - u_lo) * u_inv_span, 0.0, 1.0);
    if (u_use_lut != 0) {{
        return sample_lut_1d(u_bt2446a_lut, x_lin);
    }}
    if (u_hi <= 100.0) return x_lin;
    float x = pow(x_lin, 1.0 / 2.4);
    x = log(1.0 + (u_phdr - 1.0) * x) * u_inv_log_phdr;
    if (x <= 0.7399) {{
        x = 1.0770 * x;
    }} else if (x < 0.9909) {{
        x = (-1.1510 * x + 2.7811) * x - 0.6302;
    }} else {{
        x = 0.5 * x + 0.5;
    }}
    x = (pow(u_psdr, x) - 1.0) / (u_psdr - 1.0);
    float y_hdr = clamp(pow(max(x, 0.0), 2.4), 0.0, 1.0);
    return mix(x_lin, y_hdr, u_w);
}}

float headset_input(float level) {{
    if (level <= CURVE[0]) return level * WHITE;
    if (u_use_lut != 0) {{
        return sample_lut_1d(u_headset_lut, (level - CURVE[0]) * INV_KNEE_SPAN);
    }}
    for (int i = 0; i < {segments}; i++) {{
        if (level <= CURVE[i + 1]) {{
            float t = (level - CURVE[i]) / max(CURVE[i + 1] - CURVE[i], 1e-6);
            return pq_eotf1(PQ0 + (float(i) + t) * (PQ1 - PQ0) / {segments}.0);
        }}
    }}
    return MAX_CLL;
}}

// What the panel should show: linear BT.2020, MaxRGB at most 1 (`panel_target`).
vec3 panel_target(vec3 signal) {{
    vec3 nits = pq_eotf(signal);
    float sig = max(max(nits.r, nits.g), nits.b);
    if (sig <= u_lo + 1e-5) return vec3(0.0);
    return nits * (bt2446a(sig) / sig);
}}

// SDR output (`sdr_for_headset`): BT.2020 -> BT.709 with a luminance-keeping gamut clip, then
// sRGB encoded, as ImmersiveVR does for its SDR swapchain.
vec3 sdr_for_headset(vec3 signal) {{
    vec3 t = panel_target(signal);
    float luma = dot(t, LUMA);
    const mat3 TO_709 = mat3(
         1.6604910, -0.1245505, -0.0181508,
        -0.5876411,  1.1328999, -0.1005789,
        -0.0728499, -0.0083494,  1.1187297);
    vec3 l = TO_709 * t;
    float lo = min(min(l.r, l.g), l.b);
    if (lo < 0.0) l = mix(vec3(luma), l, clamp(luma / max(luma - lo, 1e-5), 0.0, 1.0));
    float hi = max(max(l.r, l.g), l.b);
    if (hi > 1.0) l = mix(vec3(luma), l, clamp((1.0 - luma) / max(hi - luma, 1e-5), 0.0, 1.0));
    l = clamp(l, 0.0, 1.0);
    return mix(12.92 * l, 1.055 * pow(l, vec3(1.0 / 2.4)) - 0.055, step(vec3(0.0031308), l));
}}

vec3 map_for_headset(vec3 signal) {{
    vec3 t = panel_target(signal);
    float y = dot(t, LUMA);
    if (y <= 1e-7) return vec3(0.0);
    return pq_oetf(t * (headset_input(min(y, 1.0)) / y));
}}

void main() {{
    vec3 rgb = texture(u_src, u_src_rect.xy + v_uv * u_src_rect.zw).rgb;
    if (u_src_bgr != 0) rgb = rgb.bgr;
    rgb = clamp(rgb, 0.0, 1.0);
    if (u_has_cursor != 0) {{
        vec2 c = (v_uv - u_cursor_rect.xy) / u_cursor_rect.zw;
        if (all(greaterThanEqual(c, vec2(0.0))) && all(lessThan(c, vec2(1.0)))) {{
            vec4 k = texture(u_cursor, u_cursor_src.xy + c * u_cursor_src.zw);
            if (u_cursor_bgr != 0) k = k.bgra;
            vec3 top = u_cursor_premult != 0 ? k.rgb : k.rgb * k.a;
            rgb = top + rgb * (1.0 - k.a);
        }}
    }}
    if (u_sdr != 0) rgb = sdr_for_headset(rgb);
    else if (u_map != 0) rgb = map_for_headset(rgb);
    o_color = vec4(rgb, 1.0);
}}
"#,
        lut_size = HDR_LUT_SIZE,
        n = HEADSET_CURVE.len(),
        segments = HEADSET_CURVE.len() - 1,
        white = HEADSET_WHITE_NITS,
        max_cll = f64::from(HEADSET_MAX_CLL),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn srgb_to_linear(v: u8) -> f64 {
        let v = f64::from(v) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }

    /// The headset as modelled: luminance through the curve, every channel scaled by
    /// output / input, then clipped per channel.
    fn headset(nits: [f64; 3]) -> [f64; 3] {
        let y = nits[0] * LUMA_2020[0] + nits[1] * LUMA_2020[1] + nits[2] * LUMA_2020[2];
        if y <= 0.0 {
            return [0.0; 3];
        }
        let k = headset_response(y) / y;
        nits.map(|c| (c * k).clamp(0.0, 1.0))
    }

    #[test]
    fn curve_matches_the_measured_grey_patches() {
        // docs/HDR.md, MaxCLL 1000: (nits, 8-bit sRGB in the headset screenshot).
        for (nits, shot) in [(100.0, 137), (203.0, 189), (400.0, 234), (1000.0, 255)] {
            let measured = srgb_to_linear(shot);
            let model = headset_response(nits);
            assert!(
                (model - measured).abs() < 0.01,
                "{nits} nits: model {model:.3}, measured {measured:.3}"
            );
        }
        assert!(HEADSET_CURVE.windows(2).all(|w| w[0] < w[1]));
        assert!((HEADSET_CURVE[0] - HEADSET_KNEE_NITS / HEADSET_WHITE_NITS).abs() < 1e-6);
    }

    #[test]
    fn inverse_undoes_the_curve() {
        for nits in [0.0, 1.0, 50.0, 150.0, 203.0, 250.0, 400.0, 700.0, 990.0] {
            let back = headset_input_for(headset_response(nits));
            assert!((back - nits).abs() < 0.5, "{nits} -> {back}");
        }
        assert!((headset_input_for(1.0) - 1000.0).abs() < 1e-6);
    }

    #[test]
    fn headset_shows_the_target_without_clipping_or_hue_shift() {
        let cal = DesktopHdr::default();
        for nits in [
            [1000.0, 600.0, 350.0],
            [203.0, 121.8, 71.05],
            [0.0, 0.0, 1000.0],
            [1000.0, 0.0, 0.0],
            [5.0, 80.0, 2.0],
            [300.0, 300.0, 300.0],
            [10_000.0, 10_000.0, 10_000.0],
        ] {
            let target = panel_target(nits, cal);
            assert!(target.iter().all(|&c| (0.0..=1.0 + 1e-9).contains(&c)));
            let shown = headset(map_for_headset(nits, cal));
            for (s, t) in shown.iter().zip(target) {
                assert!(
                    (s - t).abs() < 1e-3,
                    "{nits:?}: shown {shown:?}, target {target:?}"
                );
            }
        }
    }

    #[test]
    fn calibration_sets_black_and_white() {
        let cal = DesktopHdr {
            min_nits: 5.0,
            max_nits: 300.0,
            ..Default::default()
        };
        assert_eq!(panel_target([4.0, 4.0, 4.0], cal), [0.0; 3]);
        let white = panel_target([300.0, 300.0, 300.0], cal);
        assert!(white.iter().all(|&c| (c - 1.0).abs() < 1e-6), "{white:?}");
        // Above the white point stays at white, hue kept.
        let over = panel_target([2000.0, 1000.0, 0.0], cal);
        assert!((over[0] - 1.0).abs() < 1e-6 && (over[1] - 0.5).abs() < 1e-6);
        // A lower white point is brighter everywhere below it.
        let dim = DesktopHdr {
            max_nits: 210.0,
            ..cal
        };
        assert!(panel_target([100.0; 3], dim)[0] > panel_target([100.0; 3], cal)[0]);
    }

    #[test]
    fn sanitized_keeps_values_in_range() {
        let s = DesktopHdr {
            enabled: true,
            min_nits: f32::NAN,
            max_nits: 5000.0,
            hdr10: false,
        }
        .sanitized();
        assert_eq!((s.min_nits, s.max_nits), (0.0, 1000.0));
        let s = DesktopHdr {
            enabled: false,
            min_nits: 600.0,
            max_nits: 100.0,
            hdr10: true,
        }
        .sanitized();
        assert_eq!((s.min_nits, s.max_nits), (600.0, 610.0));
        assert!(s.hdr10);
    }

    #[test]
    fn sdr_output_is_srgb_of_the_panel_target() {
        let cal = DesktopHdr {
            max_nits: 300.0,
            ..Default::default()
        };
        // Black and the white point.
        assert_eq!(sdr_for_headset([0.0; 3], cal), [0.0; 3]);
        let white = sdr_for_headset([300.0; 3], cal);
        assert!(white.iter().all(|&c| (c - 1.0).abs() < 1e-6), "{white:?}");
        // A grey is the sRGB encoding of its panel level.
        let t = panel_target([100.0; 3], cal)[0];
        let enc = 1.055 * t.powf(1.0 / 2.4) - 0.055;
        assert!(sdr_for_headset([100.0; 3], cal).iter().all(|&c| (c - enc).abs() < 1e-9));
        // A BT.2020 primary outside BT.709 is pulled in, keeping its luminance and hue order.
        let g = sdr_for_headset([0.0, 200.0, 0.0], cal);
        assert!(g.iter().all(|&c| (0.0..=1.0).contains(&c)));
        assert!(g[1] > g[0] && g[1] > g[2], "{g:?}");
    }

    #[test]
    fn shader_carries_the_same_curve() {
        let src = fragment_shader();
        for v in HEADSET_CURVE {
            assert!(src.contains(&format!("{v:.6}")));
        }
        assert!(src.contains("const float CURVE[17]"));
    }

    #[test]
    fn external_shader_uses_sampler_external_oes() {
        let es3 = fragment_shader_external(true);
        assert!(es3.starts_with("#extension GL_OES_EGL_image_external_essl3 : require\n"));
        assert!(es3.contains("uniform samplerExternalOES u_src;"));
        assert!(!es3.contains("uniform sampler2D u_src;"));
        assert!(es3.contains("uniform sampler2D u_bt2446a_lut;"));
        assert!(es3.contains("uniform sampler2D u_headset_lut;"));
        let gl = fragment_shader_external(false);
        assert!(gl.starts_with("#extension GL_OES_EGL_image_external : require\n"));
        assert!(gl.contains("uniform samplerExternalOES u_src;"));
    }

    fn sample_lut_1d(lut: &[f32; HDR_LUT_SIZE], u: f64) -> f64 {
        let pos = u.clamp(0.0, 1.0) * (HDR_LUT_SIZE - 1) as f64;
        let i0 = (pos as usize).min(HDR_LUT_SIZE - 1);
        let i1 = (i0 + 1).min(HDR_LUT_SIZE - 1);
        let f = pos - i0 as f64;
        let a = f64::from(lut[i0]);
        let b = f64::from(lut[i1]);
        a + (b - a) * f
    }

    #[test]
    fn bt2446a_and_headset_luts_match_analytic_within_tolerance() {
        let mut headset_lut = [0.0f32; HDR_LUT_SIZE];
        fill_headset_input_lut(&mut headset_lut);

        let inv_knee_span = 1.0 / (1.0 - HEADSET_CURVE[0]);
        let headset_input_lut = |level: f64| -> f64 {
            let level = level.clamp(0.0, 1.0);
            if level <= HEADSET_CURVE[0] {
                level * HEADSET_WHITE_NITS
            } else {
                sample_lut_1d(&headset_lut, (level - HEADSET_CURVE[0]) * inv_knee_span)
            }
        };

        // Dense check of inverse headset LUT -> headset_response round-trip accuracy.
        for i in 0..=4096 {
            let level = i as f64 / 4096.0;
            let shown = headset_response(headset_input_lut(level));
            assert!(
                (shown - level).abs() < 3e-4,
                "headset LUT error at level={level:.6}: shown={shown:.6}"
            );
        }

        // Dense check of BT.2446A LUT across multiple calibrations, plus full headset mapping.
        let mut bt_lut = [0.0f32; HDR_LUT_SIZE];
        for (min_nits, max_nits) in [
            (0.0f32, 80.0f32),
            (0.0, 100.0),
            (0.0, 130.0),
            (0.0, 210.0),
            (5.0, 300.0),
            (0.0, 320.0),
            (10.0, 500.0),
            (0.0, 1000.0),
        ] {
            let u = HdrCalibrationUniforms::from_nits(min_nits, max_nits);
            fill_bt2446a_lut(min_nits, max_nits, &mut bt_lut);
            let lo = f64::from(u.lo);
            let hi = f64::from(u.hi);
            let span = (hi - lo).max(10.0);
            for i in 0..=4096 {
                let x_lin = i as f64 / 4096.0;
                let sig = lo + x_lin * span;
                let exact = bt2446a_map(sig, lo, hi);
                let approx = sample_lut_1d(&bt_lut, ((sig - lo) * f64::from(u.inv_span)).clamp(0.0, 1.0));
                assert!(
                    (approx - exact).abs() < 1e-3,
                    "bt2446a LUT mismatch for ({min_nits},{max_nits}) at x_lin={x_lin:.5}: approx={approx:.6} exact={exact:.6}"
                );
            }

            let cal = DesktopHdr {
                min_nits,
                max_nits,
                ..Default::default()
            };
            for nits in [
                [1000.0, 600.0, 350.0],
                [203.0, 121.8, 71.05],
                [0.0, 0.0, 1000.0],
                [1000.0, 0.0, 0.0],
                [5.0, 80.0, 2.0],
                [300.0, 300.0, 300.0],
                [10_000.0, 10_000.0, 10_000.0],
            ] {
                let exact_target = panel_target(nits, cal);
                let sig = nits[0].max(nits[1]).max(nits[2]);
                let lut_target = if sig <= lo + 1e-5 {
                    [0.0; 3]
                } else {
                    let x_lin = ((sig - lo) * f64::from(u.inv_span)).clamp(0.0, 1.0);
                    let k = sample_lut_1d(&bt_lut, x_lin) / sig;
                    nits.map(|c| c.max(0.0) * k)
                };
                let y = lut_target[0] * LUMA_2020[0]
                    + lut_target[1] * LUMA_2020[1]
                    + lut_target[2] * LUMA_2020[2];
                let mapped = if y <= 1e-9 {
                    [0.0; 3]
                } else {
                    let k = headset_input_lut(y.min(1.0)) / y;
                    lut_target.map(|c| c * k)
                };
                let shown = headset(mapped);
                for (s, t) in shown.iter().zip(exact_target) {
                    assert!(
                        (s - t).abs() < 1e-3,
                        "cal=({min_nits},{max_nits}) nits={nits:?}: shown={shown:?}, target={exact_target:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn shader_uses_hoisted_uniforms_scalar_pq_and_luts() {
        let src = fragment_shader();
        for needle in [
            "uniform sampler2D u_bt2446a_lut;",
            "uniform sampler2D u_headset_lut;",
            "uniform int u_use_lut;",
            "uniform float u_lo;",
            "uniform float u_hi;",
            "uniform float u_inv_span;",
            "uniform float u_phdr;",
            "uniform float u_psdr;",
            "uniform float u_inv_log_phdr;",
            "uniform float u_w;",
            "texelFetch(lut, ivec2(i0, 0), 0).r",
        ] {
            assert!(src.contains(needle), "missing {needle}");
        }
        assert!(
            !src.contains("pq_eotf(vec3(e)).r"),
            "pq_eotf1 must be scalar"
        );
    }
}
