use super::*;

/// PICO 4 Ultra per-eye physical panel resolution (its 4320x2160 display split across two eyes).
pub const P4U_PER_EYE_RES: u32 = 2160;
pub const P4U_TCP_DEFAULT_MAX_BITRATE_KBPS: u32 = 120_000;
/// Experimental configurable total VR bitrate ceiling (both eyes).
pub const MAX_VR_BITRATE_KBPS: u32 = 1_200_000;
/// Automatic USB link-speed caps and startup targets for total VR bitrate (both eyes).
pub const USB_HIGH_SPEED_VR_INITIAL_BITRATE_KBPS: u32 = 40_000;
pub const USB_HIGH_SPEED_VR_MAX_BITRATE_KBPS: u32 = 80_000;
pub const USB_UNKNOWN_SPEED_VR_INITIAL_BITRATE_KBPS: u32 = 40_000;
pub const USB_UNKNOWN_SPEED_VR_MAX_BITRATE_KBPS: u32 = 80_000;
pub const USB_SUPERSPEED_FIXED_AADT_VR_INITIAL_BITRATE_KBPS: u32 = 150_000;
pub const USB_SUPERSPEED_FIXED_AADT_VR_MAX_BITRATE_KBPS: u32 = 300_000;
pub const USB_SUPERSPEED_VR_MAX_BITRATE_KBPS: u32 = 600_000;
/// Configurable desktop-over-TCP ceiling, not a network or encoder guarantee.
pub const MAX_DESKTOP_BITRATE_KBPS: u32 = 1_000_000;
pub const DESKTOP_UNLOCKED_MAX_KBPS: u32 = 300_000;
pub(super) const MAX_USB_DESKTOP_BITRATE_KBPS: u32 = 20_000;

pub(crate) fn desktop_target_kbps(host: u32, peer: i32, usb: bool, native_nvenc: bool, native_qsv: bool) -> u32 {
    let requested = u32::try_from(peer).ok().filter(|&v| v > 0).unwrap_or(host);
    if usb {
        return requested.clamp(4_000, MAX_USB_DESKTOP_BITRATE_KBPS);
    }
    let previous_cap = if native_nvenc { 80_000 } else { 60_000 };
    // A higher host value explicitly opts in. A headset request alone cannot
    // raise the old ceiling for existing configs or exceed the host's opt-in value.
    if host > previous_cap {
        return host.min(MAX_DESKTOP_BITRATE_KBPS);
    }
    let target = if native_nvenc || native_qsv { requested.max(host) } else { requested };
    target.clamp(4_000, previous_cap)
}

/// Compute ET-AADT + Fixed-AADT encoded dimension for modern 20.6.7+ headsets.
pub(crate) fn calc_et_aadt_dim(render_dim: u32, large_size: bool) -> u32 {
    let raw = if large_size {
        (render_dim * 5) / 12
    } else {
        render_dim / 2
    };
    ((raw + 31) & !63).max(320)
}

/// Compute Fixed-AADT encoded dimension for 10.6.6 (PICO 4 Ultra) headsets, matching
/// `AADTProcessorHelper::CalculateAADTResolution` + `AlignValue(..., 64)`.
pub(crate) fn calc_fixed_aadt_dim(render_dim: u32, large_size: bool) -> u32 {
    let raw = if large_size {
        (render_dim * 11) / 20
    } else {
        (render_dim * 2) / 3
    };
    ((raw + 63) & !63).max(320)
}

// This runs before every session select (pose/input/audio as well as control).
// Compare the borrowed name first; only allocate when the normalized name changes.
pub(super) fn update_render_size_device_name(cached: &mut Option<String>, device: Option<&str>) -> bool {
    let device = device.map(str::trim);
    let unchanged = match (device, cached.as_deref()) {
        (Some(name), Some(old)) => name.eq_ignore_ascii_case(old),
        (None, None) => true,
        _ => false,
    };
    if unchanged {
        return false;
    }
    *cached = device.map(str::to_ascii_lowercase);
    true
}

pub(super) fn is_p4u_device_name(name: &str) -> bool {
    ["PICO 4 Ultra", "A9210", "P4U"]
        .iter()
        .any(|n| name.trim().eq_ignore_ascii_case(n))
}

pub(super) fn device_supports_face_tracking(peer_name: Option<&str>) -> bool {
    let Some(raw)=peer_name else {return true;};
    let n=raw.trim();
    // Neo 3 Pro Eye has eye tracking, not facial/lip cameras.
    device_supports_eye_tracking(Some(n)) && !n.eq_ignore_ascii_case("PICO Neo 3 Pro Eye")
}

pub(super) fn device_supports_eye_tracking(peer_name: Option<&str>) -> bool {
    let Some(raw) = peer_name else {
        return true;
    };
    let n = raw.trim();
    if is_p4u_device_name(n) {
        return false;
    }
    // PICO 4 (non-Pro/Enterprise) and PICO Neo 3 (non-Pro Eye) lack eye-tracking cameras.
    ![
        "PICO 4",
        "A8110",
        "PICO Neo 3",
        "PICO Neo 3 Link",
        "PICO Neo 3 Pro",
        "A7H10",
    ]
    .iter()
    .any(|m| n.eq_ignore_ascii_case(m))
}

/// Official PICO Connect (`DeviceUtil.c().ordinal() >= PICO4S_SERIES`) restricts AV1 decode to
/// PICO 4 Ultra (`PICO4S_SERIES`) and newer (`PICO Space Pro`); older Neo 3 / PICO 4 / 4 Pro
/// headsets do not support AV1 streaming.
pub fn device_supports_av1(peer_name: Option<&str>) -> bool {
    let Some(raw) = peer_name else {
        return true;
    };
    let n = raw.trim().to_ascii_lowercase();
    if n.starts_with("pico neo 3") || n == "a7h10" || n == "a8110" {
        return false;
    }
    if n == "pico 4" || n == "pico 4 pro" || n == "pico 4 enterprise" {
        return false;
    }
    true
}

/// Whether a headset reporting the given PICO Connect app version uses Fixed-AADT expansion
/// (`PipeConfig[0] = 1` / `3`) without ET-AADT (`10.6.6` / PICO 4 Ultra).
pub(super) fn headset_uses_fixed_aadt_only(reported_app_version: &str) -> bool {
    reported_app_version.starts_with("10.6.")
}


/// Fit the active video to the requested envelope without changing the
/// rotated monitor's aspect ratio. Codec alignment is handled independently.
pub(super) fn fit_desktop_content(req_w: f64, req_h: f64, native_w: u32, native_h: u32) -> (u32, u32) {
    let nw = f64::from(native_w.max(1));
    let nh = f64::from(native_h.max(1));
    let scale = (req_w / nw).min(req_h / nh).min(4096.0 / nw).min(4096.0 / nh).min(1.0);
    let even = |v: f64, min: f64| ((v / 2.0).round() * 2.0).clamp(min, 4096.0) as u32;
    (even(nw * scale, 320.0), even(nh * scale, 240.0))
}

// PICO's APK can normalize input across the entire padded decoder texture.
// Default to correcting this; users of firmware that already normalizes to
// the cropped active content can explicitly disable the extra correction.
pub(super) fn desktop_coded_input(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_none_or(|v| v != "0")
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct DesktopStreamGeometry {
    pub(super) coded_width: u32,
    pub(super) render_width: u32,
    pub(super) pad_right: u32,
    pub(super) input_pad: u32,
}
impl DesktopStreamGeometry {
    pub(super) fn new(width: u32, pad_right: u32, separate: bool, coded_input: bool) -> Self {
        let coded_width = width + pad_right;
        Self {
            coded_width,
            render_width: if separate { width } else { coded_width },
            pad_right,
            // Keep input geometry independent of render geometry: PICO may
            // report coordinates in the padded texture even when rendering the
            // active image. Only apply compensation if actual padding exists.
            input_pad: if !separate || coded_input { pad_right } else { 0 },
        }
    }
}

pub(super) fn normalize_selection(sel: &EncoderSelection) -> (EncoderBackend, Option<String>) {
    if sel.gpu.as_deref().is_some_and(|s| s.starts_with("GPU-")) {
        return (sel.backend, sel.gpu.clone());
    }
    if sel.backend == EncoderBackend::Auto || sel.gpu.is_some() {
        if let Ok(resolved) = crate::media::gpu::resolve_selection(sel) {
            return resolved;
        }
    }
    (sel.backend, sel.gpu.clone())
}

pub(super) fn resolve_display_encoder_with<F>(
    cfg: &ServerConfig,
    physical_output: Option<&str>,
    nearest_lookup: F,
) -> (EncoderBackend, Option<String>)
where
    F: FnOnce(&str) -> Option<EncoderSelection>,
{
    if let Some(name) = physical_output {
        if let Some(sel) = cfg.display_encoders.get(name) {
            return normalize_selection(sel);
        }
        if cfg.encoder_routing == EncoderRouting::Nearest
            && let Some(nearest) = nearest_lookup(name)
        {
            return normalize_selection(&nearest);
        }
    }
    (cfg.encoder_backend, cfg.encoder_gpu.clone())
}

pub(crate) fn desktop_video_codec_for(
    cfg: &ServerConfig,
    peer_name: Option<&str>,
    backend: EncoderBackend,
) -> VideoCodecType {
    let base_codec = cfg.effective_codec_for(peer_name);
    if base_codec == VideoCodecType::KH265
        && backend == EncoderBackend::Auto
        && crate::media::encoder::effective_backend(backend) == EncoderBackend::Vaapi
        && crate::desktop::capture::vaapi_hevc_lacks_pframes()
    {
        VideoCodecType::KH264
    } else {
        base_codec
    }
}

pub(super) fn separate_desktop_geometry_for(
    cfg: &ServerConfig,
    peer_name: Option<&str>,
    backend: EncoderBackend,
    device: Option<&str>,
) -> bool {
    crate::desktop::capture::native_nvenc_device(device)
        && desktop_video_codec_for(cfg, peer_name, backend) == VideoCodecType::KH265
        && crate::desktop::capture::native_desktop_separate_geometry(cfg.capture_source, backend)
}

/// Compute right-side black padding (in pixels) for NVENC HEVC so `coded_width`
/// is 32px-aligned without scaling the desktop content or smearing the right edge.
pub(crate) fn nvenc_hevc_pad_right(width: u32, codec: VideoCodecType, backend: EncoderBackend) -> u32 {
    if codec == VideoCodecType::KH265
        && crate::media::encoder::effective_backend(backend) == EncoderBackend::Nvenc
        && !width.is_multiple_of(32)
    {
        ((width + 31) & !31) - width
    } else {
        0
    }
}

// Diagnostic compatibility mode: keep the saved host targets as upper bounds
// but do not exceed the headset's requested decoding workload. Do not change
// the normal host-driven policy until it is validated on actual headsets.
pub(super) fn desktop_peer_limits_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PICO_DESKTOP_PEER_LIMITS").is_some_and(|v| v == "1"))
}

pub(super) fn desktop_peer_fps(host: u32, requested: i32) -> u32 {
    let Ok(rate) = u32::try_from(requested) else { return host; };
    if rate == 0 { return host; }
    let rate = if rate > 1000 { (rate + 500) / 1000 } else { rate };
    host.min(rate.max(15))
}

pub(super) fn desktop_peer_bitrate(host: u32, requested: i32) -> u32 {
    let Ok(rate) = u32::try_from(requested) else { return host; };
    if rate == 0 { return host; }
    // The desktop budget allocator and GStreamer paths require a 4 Mbps floor.
    host.min(rate.max(budget::FLOOR))
}


// Physical output refresh, not the headset's request, sets the default cadence.
// A host ceiling allows trading smoothness for encoder/network headroom.
pub(super) fn desktop_stream_fps(refresh_mhz: i32, request: i32, limit: u32) -> u32 {
    crate::refresh_rate::desktop_target_fps(refresh_mhz, request, limit)
}

pub(super) fn sort_video_streams_by_display(streams: &mut [VideoStream]) {
    streams.sort_by(|a, b| {
        let a_num = std::str::from_utf8(&a.description)
            .ok()
            .and_then(|s| s.parse::<u32>().ok());
        let b_num = std::str::from_utf8(&b.description)
            .ok()
            .and_then(|s| s.parse::<u32>().ok());
        (a_num, &a.description).cmp(&(b_num, &b.description))
    });
}


/// Membership changes are different from a connected-state transition of an existing output.
/// Stable protocol IDs (not list positions) define identity.
pub(super) fn display_change_sets(old: &[DisplayInfo], new: &[DisplayInfo]) -> (Vec<DisplayInfo>, Vec<DisplayInfo>, Vec<DisplayInfo>) {
    let removed = old.iter().filter(|o| !new.iter().any(|n| n.display_id == o.display_id)).cloned().collect();
    let added = new.iter().filter(|n| !old.iter().any(|o| o.display_id == n.display_id)).cloned().collect();
    let changed = new.iter().filter(|n| old.iter().any(|o| o.display_id == n.display_id && o.connected != n.connected)).cloned().collect();
    (removed, added, changed)
}


pub(super) fn apply_stream_codec_statistics(
    report: &mut crate::proto::ps_rpc::pico_connect::VideoStreamStatisticData,
    codec: Option<&VideoCodecConfig>,
) {
    if let Some(codec) = codec {
        report.width = i64::from(codec.width.max(0));
        report.height = i64::from(codec.height.max(0));
        report.video_codec_type = codec.video_codec_type;
    }
}


pub(super) fn sampled_video_rate(old_frames:u64,old_bytes:u64,frames:u64,bytes:u64,seconds:f64)->(i64,i64) {
    if !seconds.is_finite() || seconds <= 0.0 { return (0,0); }
    ((frames.saturating_sub(old_frames) as f64 / seconds).round() as i64, (bytes.saturating_sub(old_bytes) as f64 * 0.008 / seconds).round() as i64)
}

