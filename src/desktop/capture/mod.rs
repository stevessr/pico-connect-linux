//! Linux Desktop Screen Capture & Streaming pipeline.
//!
//! Captures the Linux desktop via:
//! - Wayland screencopy (`wf-recorder` with DMA-BUF/VA-API, SHM/NVENC, or raw NUT → FFmpeg) for named niri outputs.
//! - PipeWire/GStreamer (`gst-launch-1.0 pipewiresrc ! ...`) for Wayland virtual displays
//!   (by PipeWire `node_id`) or when `--capture pipewire` / `PICO_PW_NODE` is selected,
//!   piped through the unified FFmpeg hardware/software encoder (`NVENC` / `VA-API` / Software,
//!   H.264 / H.265 / AV1, 10-bit, keyframe recovery).
//! - X11 (`ffmpeg -f x11grab`) when running under X11 or XWayland (`DISPLAY` set).
//! - Synthetic animated test pattern (`ffmpeg -f lavfi -i testsrc2`) as fallback or `--capture test`.
//!
//! Encoded Access Units are wrapped in `PICODynamicExtensionPacket` (`kDynamicExtension = 4`),
//! `PicoDynamicPacket` (`kDynamic = 3`), or `kRaw = 0` and transmitted over the allocated
//! PICO Connect video channel.

mod hdr_test;
mod pipewire;
mod screencopy;

pub use hdr_test::{
    HDR_TEST_GREYS, HDR_TEST_STEP_COLOUR, HDR_TEST_STEPS, HdrMetadata, hdr_test_frame_p010,
    hdr_test_gst_args, hdr_test_metadata, hdr_test_mode, insert_hevc_cll_sei, pq_decode, pq_encode,
};
pub(crate) use hdr_test::{bt2020_mastering_display_info, prepare_hevc_cll_sei};
pub(crate) use pipewire::{
    GdpFrames, die_with_parent, gst_element_available, keyframe_interval, nvenc_low_latency_props,
};
pub use pipewire::{NvencEncoder, NvencInput, NvencPipeline, nvenc_encoder, nvenc_gst_args};
pub(super) use pipewire::missing_pipewire_target;
pub(crate) use screencopy::vaapi_hevc_lacks_pframes;
pub use screencopy::spawn_desktop_video_streamer;

#[cfg(test)]
#[path = "tests.rs"]
mod direct_screencopy_tests;

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{BufMut, Bytes, BytesMut};
use tracing::debug;

use crate::media::dynamic_packet::{
    DynamicExtension, PicoDynamicHeader, PoseHeader, VideoPacketFormat,
};
use crate::media::encoder::{
    CaptureSource, EncoderBackend, VideoEncoderConfig, effective_backend, is_desktop_keyframe_au,
};
use crate::proto::ps_rpc::package_config::PackageType;
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::PacketPrefix;
use crate::transport::tcp::PeerSender;

pub(super) const STREAM_STALL_TIMEOUT: Duration = Duration::from_secs(5);

// Allow one complete configured GOP plus a short scheduling margin. Requests
// are coalesced against the first deadline, never extended by repeated loss.
pub(super) fn desktop_idr_recovery_timeout(gop: u32, fps: u32) -> Duration {
    Duration::from_millis((u64::from(gop.max(1)) * 1000 / u64::from(fps.max(1)) + 250).clamp(250, 2000))
}

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub(super) fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}

/// Drop a leading access unit delimiter (H.265 NAL type 35, H.264 type 9) from an Annex-B
/// access unit. `h26xparse` inserts one in front of every frame, and the headset looks at the
/// first NAL to find keyframes: with an AUD there, it took no frame for a keyframe, dropped
/// everything as "not continuous" and kept asking for keyframes (a black desktop).
pub fn strip_leading_aud(codec: VideoCodecType, au: Bytes) -> Bytes {
    let start = if au.starts_with(&[0, 0, 0, 1]) {
        4
    } else if au.starts_with(&[0, 0, 1]) {
        3
    } else {
        return au;
    };
    let Some(&header) = au.get(start) else {
        return au;
    };
    let is_aud = match codec {
        VideoCodecType::KH265 => (header >> 1) & 0x3f == 35,
        VideoCodecType::KH264 => header & 0x1f == 9,
        _ => false,
    };
    if !is_aud {
        return au;
    }
    // The next start code begins the first real NAL unit.
    match au[start..].windows(3).position(|w| w == [0, 0, 1]) {
        Some(p) => {
            let mut next = start + p;
            if next > 0 && au[next - 1] == 0 {
                next -= 1;
            }
            au.slice(next..)
        }
        None => au,
    }
}

#[cfg(test)]
pub(super) fn package_desktop_au(package_type: VideoPacketFormat, frame_index: u32, au: Bytes) -> Bytes {
    // Preserve existing zero-copy ownership transfer for Raw fallback encoders.
    if package_type.kind == PackageType::KRaw { return au; }
    package_desktop_au_slice(package_type, frame_index, &au)
}

/// Build the desktop packet header prefix on the stack while keeping ownership of `au`
/// intact (zero copy for the encoded access unit). Returns `None` for `KRaw`.
pub(super) fn package_desktop_au_parts(
    package_type: VideoPacketFormat,
    frame_index: u32,
    au: Bytes,
) -> (Option<PacketPrefix>, Bytes) {
    (desktop_au_header_prefix(package_type, frame_index, 0), au)
}

/// Native NVENC lends its access unit until the next encode. Copy it directly
/// into the final packet instead of allocating a second intermediate Bytes.
#[cfg(test)]
pub(super) fn package_desktop_au_slice(package_type: VideoPacketFormat, frame_index: u32, au: &[u8]) -> Bytes {
    package_desktop_au_slice_timed(package_type, frame_index, au, 0)
}

fn desktop_au_header_prefix(
    package_type: VideoPacketFormat,
    frame_index: u32,
    encode_us: u64,
) -> Option<PacketPrefix> {
    let encode_ms = if encode_us > 0 {
        encode_us.div_ceil(1000).min(u64::from(u32::MAX))
    } else {
        0
    };
    match package_type.kind {
        PackageType::KDynamicExtension => {
            // On 10.6.7 don't substitute a PC epoch for HMD time.
            let (capture_start_ns, start_ms, finish_ms) = if package_type.legacy_dynamic {
                (0, 0, 0)
            } else {
                let finish_ns = now_ns();
                let finish_ms = now_ms();
                let start_ms = finish_ms.saturating_sub(encode_ms as i64);
                let capture_start_ns = finish_ns.saturating_sub(
                    encode_us.saturating_mul(1000).min(i64::MAX as u64) as i64,
                );
                (capture_start_ns, start_ms, finish_ms)
            };
            let exts = [
                DynamicExtension::TimeStatics {
                    pose_generated_timestamp_ns: capture_start_ns,
                    capture_start_timestamp_ns: capture_start_ns,
                    present_time_cost_ns: 0,
                },
                DynamicExtension::CodecInfo {
                    start_timestamp_ms: start_ms,
                    finish_timestamp_ms: finish_ms,
                },
            ];
            package_type.extensions_header_prefix(frame_index, &exts)
        }
        PackageType::KRaw => None,
        _ => {
            // 10.6.6 headsets (PICO 4 Ultra) compute `(hmd_uptime_ns - timestamp_ns) / 1e6` at
            // `0x20..0x28` and check both `0x28..0x30` stats `>= 1`. Never pass PC Unix epoch
            // (~1.79e18 ns) or 0 stats here, or frames look expired / trigger invalid stats.
            let (timestamp_ns, stat_encode_start, stat_encode_finish) =
                if package_type.legacy_dynamic {
                    (0, 1, (encode_ms as u32).max(1))
                } else {
                    (now_ns(), 0, encode_ms as u32)
                };
            let hdr = PicoDynamicHeader {
                frame_index,
                pose: PoseHeader::identity(),
                gaze_x: 0.5,
                gaze_y: 0.5,
                timestamp_ns,
                stat_encode_start,
                stat_encode_finish,
                stat_present_cost: 0,
            };
            Some(hdr.header_prefix_versioned(package_type.legacy_dynamic))
        }
    }
}

pub(super) const DESKTOP_AU_SLAB_BYTES: usize = 256 * 1024;

/// Append small extra wire bytes (such as an HEVC CLL SEI prefix for P-frames)
/// onto `prefix` without copying `au`. Falls back to flattening only if the
/// combined prefix would exceed `MAX_PACKET_PREFIX`.
pub(super) fn append_prefix_bytes(
    prefix: Option<PacketPrefix>,
    extra: &[u8],
    au: Bytes,
) -> (Option<PacketPrefix>, Bytes) {
    if extra.is_empty() {
        return (prefix, au);
    }
    if let Some(mut p) = prefix {
        if p.try_extend_from_slice(extra) {
            return (Some(p), au);
        }
        let mut out = BytesMut::with_capacity(p.len() + extra.len() + au.len());
        out.put_slice(p.as_slice());
        out.put_slice(extra);
        out.put_slice(&au);
        return (None, out.freeze());
    }
    if let Some(p) = PacketPrefix::from_slice(extra) {
        return (Some(p), au);
    }
    let mut out = BytesMut::with_capacity(extra.len() + au.len());
    out.put_slice(extra);
    out.put_slice(&au);
    (None, out.freeze())
}

/// Same as [`package_desktop_au_slice_into`], stamping measured encode duration
/// (`encode_us`) into the packet header timing stats when non-zero.
#[allow(dead_code)]
pub(super) fn package_desktop_au_slice_timed_into(
    slab: &mut BytesMut,
    package_type: VideoPacketFormat,
    frame_index: u32,
    au: &[u8],
    encode_us: u64,
) -> Bytes {
    if package_type.kind == PackageType::KRaw {
        let need = au.len();
        if need > DESKTOP_AU_SLAB_BYTES {
            return Bytes::copy_from_slice(au);
        }
        slab.clear();
        if slab.capacity() < need {
            slab.reserve(DESKTOP_AU_SLAB_BYTES);
        }
        slab.put_slice(au);
        return slab.split().freeze();
    }
    let prefix = desktop_au_header_prefix(package_type, frame_index, encode_us)
        .expect("desktop header prefix always fits within MAX_PACKET_PREFIX");
    let need = prefix.len() + au.len();
    if need > DESKTOP_AU_SLAB_BYTES {
        let mut out = BytesMut::with_capacity(need);
        out.put_slice(prefix.as_slice());
        out.put_slice(au);
        return out.freeze();
    }
    slab.clear();
    if slab.capacity() < need {
        slab.reserve(DESKTOP_AU_SLAB_BYTES);
    }
    slab.put_slice(prefix.as_slice());
    slab.put_slice(au);
    slab.split().freeze()
}

/// Same as [`package_desktop_au_slice`], writing into a reusable `BytesMut` slab
/// for frames that fit within [`DESKTOP_AU_SLAB_BYTES`].
#[allow(dead_code)]
pub(super) fn package_desktop_au_slice_into(
    slab: &mut BytesMut,
    package_type: VideoPacketFormat,
    frame_index: u32,
    au: &[u8],
) -> Bytes {
    package_desktop_au_slice_timed_into(slab, package_type, frame_index, au, 0)
}

/// Same as [`package_desktop_au_slice`], stamping measured encode duration (`encode_us`)
/// into the packet header timing stats when non-zero.
#[allow(dead_code)]
pub(super) fn package_desktop_au_slice_timed(
    package_type: VideoPacketFormat,
    frame_index: u32,
    au: &[u8],
    encode_us: u64,
) -> Bytes {
    if package_type.kind == PackageType::KRaw {
        return Bytes::copy_from_slice(au);
    }
    let prefix = desktop_au_header_prefix(package_type, frame_index, encode_us)
        .expect("desktop header prefix always fits within MAX_PACKET_PREFIX");
    let mut out = BytesMut::with_capacity(prefix.len() + au.len());
    out.put_slice(prefix.as_slice());
    out.put_slice(au);
    out.freeze()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_desktop_au(
    au: Bytes,
    codec: VideoCodecType,
    fps: u32,
    package_type: VideoPacketFormat,
    frame_index: &mut u32,
    aus_this_run: &mut u64,
    frames_sent: &mut u64,
    video_channel: &AtomicU8,
    sender: &PeerSender,
    last_sent_ch: &mut u8,
    awaiting_initial_idr: &mut bool,
    display_id: &str,
    first_tx_msg: Option<&str>,
) {
    emit_desktop_au_with_sei(
        au,
        None,
        codec,
        fps,
        package_type,
        frame_index,
        aus_this_run,
        frames_sent,
        video_channel,
        sender,
        last_sent_ch,
        awaiting_initial_idr,
        display_id,
        first_tx_msg,
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_desktop_au_with_sei(
    au: Bytes,
    sei_prefix: Option<&[u8]>,
    codec: VideoCodecType,
    fps: u32,
    package_type: VideoPacketFormat,
    frame_index: &mut u32,
    aus_this_run: &mut u64,
    frames_sent: &mut u64,
    video_channel: &AtomicU8,
    sender: &PeerSender,
    last_sent_ch: &mut u8,
    awaiting_initial_idr: &mut bool,
    display_id: &str,
    first_tx_msg: Option<&str>,
) {
    *aus_this_run += 1;
    let ch = video_channel.load(Ordering::Relaxed);
    if ch == 0 {
        return;
    }
    // IVF yields complete AV1 OBUs, not Annex-B NALs. A local meter has
    // no decoder to synchronize; never bypass the IDR gate on a real peer.
    if codec == VideoCodecType::KAv1 && sender.benchmark_origin.is_some() {
        if !au.is_empty() && sender.try_send_desktop_frame(ch, au, false, fps) {
            *frames_sent += 1;
            *frame_index = frame_index.wrapping_add(1);
        }
        return;
    }
    if ch != *last_sent_ch {
        *last_sent_ch = ch;
        *awaiting_initial_idr = true;
    }
    let is_kf = is_desktop_keyframe_au(codec, &au);
    if *awaiting_initial_idr && !is_kf {
        return;
    }
    *awaiting_initial_idr = false;
    let (prefix, au) = package_desktop_au_parts(package_type, *frame_index, au);
    let (prefix, au) = match sei_prefix {
        Some(sei) => append_prefix_bytes(prefix, sei, au),
        None => (prefix, au),
    };
    let total_bytes = prefix.as_ref().map_or(0, PacketPrefix::len) + au.len();
    if sender.benchmark_origin.is_none() && *frames_sent == 0
        && let Some(msg) = first_tx_msg
    {
        debug!(display = %display_id, channel = ch, bytes = total_bytes, "{msg}");
    }
    let accepted = sender.try_send_desktop_frame_prefixed(ch, prefix, au, is_kf, fps);
    *frame_index = frame_index.wrapping_add(1);
    if accepted {
        *frames_sent += 1;
    } else {
        // A rejected AU breaks the chain on either transport. Skip framing
        // and copying dependent frames until this encoder produces an IDR.
        *awaiting_initial_idr = true;
    }
}

/// Backends with good wlr-screencopy support (niri) prefer it in Auto when `wf-recorder` is
/// installed. Other Wayland desktops keep their portal default. An explicit PipeWire node also
/// takes precedence in Auto.
pub(super) fn prefer_screencopy() -> bool {
    crate::desktop::backend::primary().prefers_screencopy()
        && std::env::var_os("PICO_PW_NODE").is_none()
        && std::env::var_os("PATH").is_some_and(|paths| {
            use std::os::unix::fs::PermissionsExt;
            std::env::split_paths(&paths).any(|dir| {
                dir.join("wf-recorder")
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        })
}

// Both native NVENC input paths honor UUIDs. GStreamer still requires automatic selection.
pub(crate) fn native_nvenc_device(device: Option<&str>) -> bool {
    device.is_none_or(|id| crate::desktop::nvidia_budget::parse_nvml_uuid(id).is_some())
}

// On hybrid NVIDIA laptops niri's PipeWire DMA-BUF path avoids wf-recorder's
// SHM/NVENC path. Keep explicit capture choices and a compatibility opt-out.
pub(super) fn native_desktop_requested() -> bool {
    cfg!(native_desktop) && std::env::var_os("PICO_NATIVE_DESKTOP").is_some_and(|v| v == "1")
}

pub(crate) fn prefer_niri_screencopy() -> bool { crate::desktop::niri::active() }

pub(super) fn prefer_niri_pipewire(backend: EncoderBackend) -> bool {
    crate::desktop::niri::active()
        && effective_backend(backend) == EncoderBackend::Nvenc
        && std::env::var_os("PICO_NIRI_PIPEWIRE").is_some_and(|v| v == "1")
}

pub(crate) fn native_desktop_quality_enabled(source: CaptureSource, backend: EncoderBackend) -> bool {
    (matches!(source, CaptureSource::Auto | CaptureSource::Screencopy) && prefer_native_screencopy(backend))
        || (source == CaptureSource::PipeWire && native_desktop_requested() && effective_backend(backend) == EncoderBackend::Nvenc)
}

pub(crate) fn native_qsv_quality_enabled(
    source: CaptureSource,
    backend: EncoderBackend,
    device: Option<&str>,
) -> bool {
    #[cfg(native_qsv)]
    {
        matches!(source, CaptureSource::Auto | CaptureSource::Screencopy)
            && backend == EncoderBackend::Qsv
            && device.is_some()
            && crate::desktop::niri::active()
            && std::env::var_os("PICO_PW_NODE").is_none()
            && ["PICO_NATIVE_DESKTOP", "PICO_NATIVE_DMABUF", "PICO_QSV_DMABUF"]
                .iter()
                .all(|key| std::env::var_os(key).is_none_or(|v| v != "0"))
    }
    #[cfg(not(native_qsv))]
    {
        let _ = (source, backend, device);
        false
    }
}

pub(crate) fn native_svt_hevc_enabled(
    source: CaptureSource,
    backend: EncoderBackend,
    codec: VideoCodecType,
) -> bool {
    #[cfg(all(native_svt_hevc, native_desktop))]
    {
        matches!(source, CaptureSource::Auto | CaptureSource::Screencopy)
            && backend == EncoderBackend::Svt
            && codec == VideoCodecType::KH265
            && crate::desktop::niri::active()
            && std::env::var_os("PICO_PW_NODE").is_none()
    }
    #[cfg(not(all(native_svt_hevc, native_desktop)))]
    {
        let _ = (source, backend, codec);
        false
    }
}

pub(crate) fn native_vpl_quality_enabled(
    source: CaptureSource,
    backend: EncoderBackend,
    device: Option<&str>,
) -> bool {
    #[cfg(native_vpl)]
    {
        matches!(source, CaptureSource::Auto | CaptureSource::Screencopy)
            && backend == EncoderBackend::Vpl
            && device.is_some()
            && crate::desktop::niri::active()
            && std::env::var_os("PICO_PW_NODE").is_none()
            && ["PICO_NATIVE_DESKTOP", "PICO_NATIVE_DMABUF", "PICO_VPL_DMABUF"]
                .iter()
                .all(|key| std::env::var_os(key).is_none_or(|v| v != "0"))
    }
    #[cfg(not(native_vpl))]
    {
        let _ = (source, backend, device);
        false
    }
}

/// Keep encoder padding separate from the desktop's advertised render geometry.
/// The legacy setting retains the old padded render size for incompatible peers.
pub(crate) fn native_desktop_separate_geometry(source: CaptureSource, backend: EncoderBackend) -> bool {
    matches!(source, CaptureSource::Auto | CaptureSource::Screencopy)
        && prefer_native_screencopy(backend)
        && !hdr_test_mode()
        && std::env::var_os("PICO_DESKTOP_LEGACY_PADDING").is_none_or(|v| v != "1")
}

pub(super) fn prefer_native_screencopy(backend: EncoderBackend) -> bool {
    cfg!(native_desktop) && crate::desktop::niri::active()
        && std::env::var_os("PICO_NATIVE_DESKTOP").is_none_or(|v| v != "0")
        && effective_backend(backend) == EncoderBackend::Nvenc
        && !prefer_niri_pipewire(backend)
        && std::env::var_os("PICO_PW_NODE").is_none()
}

#[cfg(native_desktop)]
pub(super) fn native_transform(name: &str) -> Option<u32> {
    Some(match name {
        "Normal" => 0, "90" => 1, "180" => 2, "270" => 3,
        "Flipped" => 4, "Flipped90" => 5, "Flipped180" => 6, "Flipped270" => 7,
        _ => return None,
    })
}

pub(super) fn niri_gpu_candidate(
    physical: bool,
    managed_virtual: bool,
    pad_right: u32,
    cfg: &VideoEncoderConfig,
) -> bool {
    physical
        && !managed_virtual
        && pad_right == 0
        && !cfg.bit_depth_10
        && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
}

pub(crate) fn needs_physical_portal(source: CaptureSource, backend: EncoderBackend) -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        && (source == CaptureSource::PipeWire
            || (source == CaptureSource::Auto
                && (prefer_niri_pipewire(backend) || (!prefer_screencopy() && !prefer_native_screencopy(backend)))))
}


pub(super) static ACTIVE_DESKTOP_STREAMS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

pub(super) struct DesktopStreamGuard;
impl Drop for DesktopStreamGuard {
    fn drop(&mut self) {
        ACTIVE_DESKTOP_STREAMS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(super) fn active_desktop_streams() -> usize {
    ACTIVE_DESKTOP_STREAMS.load(std::sync::atomic::Ordering::Relaxed)
}


/// Frame pacing of an encoded desktop stream, logged every 10 s (compare with the headset's
/// `[VIDEO_DECODE] input_interval_ms_*` statistics).
#[derive(Default)]
pub(crate) struct FramePacing {
    window_start: Option<Instant>,
    last: Option<Instant>,
    frames: u32,
    bytes: u64,
    interval_sum_ms: f64,
    interval_max_ms: f64,
}

impl FramePacing {
    const WINDOW: Duration = Duration::from_secs(10);

    pub(crate) fn frame(&mut self, bytes: usize, display_id: &str) {
        let now = Instant::now();
        let start = *self.window_start.get_or_insert(now);
        if let Some(last) = self.last {
            let ms = now.duration_since(last).as_secs_f64() * 1000.0;
            self.interval_sum_ms += ms;
            self.interval_max_ms = self.interval_max_ms.max(ms);
        }
        self.last = Some(now);
        self.frames += 1;
        self.bytes += bytes as u64;
        let elapsed = now.duration_since(start);
        if elapsed >= Self::WINDOW && self.frames > 1 {
            let secs = elapsed.as_secs_f64();
            debug!(
                display = %display_id,
                fps = format!("{:.1}", f64::from(self.frames) / secs),
                interval_avg_ms = format!("{:.1}", self.interval_sum_ms / f64::from(self.frames - 1)),
                interval_max_ms = format!("{:.1}", self.interval_max_ms),
                kbps = (self.bytes as f64 * 8.0 / 1000.0 / secs) as u64,
                "{}",
                crate::i18n::tr("desktop stream pacing", "桌面视频流帧率统计")
            );
            *self = FramePacing {
                last: self.last,
                ..Default::default()
            };
        }
    }
}


/// A frame that did not fit the send queue. Every later frame refers to it, so the picture stays
/// broken until the next IDR; NVENC streams have none of their own and must ask for one.
#[derive(Default)]
pub(crate) struct LostFrame {
    idr_at: Option<Instant>,
}

impl LostFrame {
    /// A frame was lost, or a keyframe request came too soon after the last IDR: ask for one
    /// once the queue had time to drain, at most every 250 ms.
    pub(crate) fn record(&mut self, last_idr: Instant) {
        let earliest = Instant::now() + Duration::from_millis(100);
        self.idr_at
            .get_or_insert(earliest.max(last_idr + Duration::from_millis(250)));
    }

    /// An IDR was requested. If that one is lost too, `record` asks again.
    pub(crate) fn clear(&mut self) {
        self.idr_at = None;
    }

    /// Completes when the IDR is due; never without a lost frame.
    pub(crate) async fn due(&self) {
        match self.idr_at {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod loss_tests {
    use super::*;
    #[tokio::test]
    async fn a_lost_frame_gets_one_idr_after_the_cooldown() {
        let soon = |l: &LostFrame| l.idr_at.map(|t| t.saturating_duration_since(Instant::now()));
        let mut lost = LostFrame::default();
        assert!(soon(&lost).is_none());
        lost.record(Instant::now() - Duration::from_secs(5));
        assert!(soon(&lost).unwrap() <= Duration::from_millis(100));
        tokio::time::timeout(Duration::from_secs(5), lost.due()).await.unwrap();
        lost.clear();
        assert!(soon(&lost).is_none());
        // Right after an IDR the next one waits, and more losses do not postpone it.
        lost.record(Instant::now());
        let first = lost.idr_at;
        assert!(soon(&lost).unwrap() > Duration::from_millis(150));
        lost.record(Instant::now());
        assert_eq!(lost.idr_at, first);
    }
}
