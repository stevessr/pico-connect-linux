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

use std::os::fd::AsRawFd;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::desktop::virtual_display::{PipeWireCrop, PipeWireSource, VirtualDisplayManager};
use crate::media::dynamic_packet::{
    DynamicExtension, PicoDynamicHeader, PoseHeader, VideoPacketFormat,
};
use crate::media::encoder::{
    CaptureSource, EncoderBackend, EncoderPipe, VideoEncoderConfig,
    build_ffmpeg_encoder_args, effective_backend, is_desktop_keyframe_au, spawn_stderr_drain,
};
use crate::proto::ps_rpc::package_config::PackageType;
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;

const STREAM_STALL_TIMEOUT: Duration = Duration::from_secs(5);

// Allow one complete configured GOP plus a short scheduling margin. Requests
// are coalesced against the first deadline, never extended by repeated loss.
fn desktop_idr_recovery_timeout(gop: u32, fps: u32) -> Duration {
    Duration::from_millis((u64::from(gop.max(1)) * 1000 / u64::from(fps.max(1)) + 250).clamp(250, 2000))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn now_ns() -> i64 {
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

pub(super) fn package_desktop_au(package_type: VideoPacketFormat, frame_index: u32, au: Bytes) -> Bytes {
    // Preserve existing zero-copy ownership transfer for Raw fallback encoders.
    if package_type.kind == PackageType::KRaw { return au; }
    package_desktop_au_slice(package_type, frame_index, &au)
}

/// Native NVENC lends its access unit until the next encode. Copy it directly
/// into the final packet instead of allocating a second intermediate Bytes.
pub(super) fn package_desktop_au_slice(package_type: VideoPacketFormat, frame_index: u32, au: &[u8]) -> Bytes {
    package_desktop_au_slice_timed(package_type, frame_index, au, 0)
}

/// Same as [`package_desktop_au_slice`], stamping measured encode duration (`encode_us`)
/// into the packet header timing stats when non-zero.
pub(super) fn package_desktop_au_slice_timed(
    package_type: VideoPacketFormat,
    frame_index: u32,
    au: &[u8],
    encode_us: u64,
) -> Bytes {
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
            package_type.serialize_extensions(frame_index, &exts, au)
        }
        PackageType::KRaw => Bytes::copy_from_slice(au),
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
            hdr.serialize_versioned(au, package_type.legacy_dynamic)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_desktop_au(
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
    let pkt = package_desktop_au(package_type, *frame_index, au);
    if sender.benchmark_origin.is_none() && *frames_sent == 0
        && let Some(msg) = first_tx_msg
    {
        debug!(display = %display_id, channel = ch, bytes = pkt.len(), "{msg}");
    }
    let accepted = sender.try_send_desktop_frame(ch, pkt, is_kf, fps);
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
fn prefer_screencopy() -> bool {
    super::backend::primary().prefers_screencopy()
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
    device.is_none_or(|id| super::nvidia_budget::parse_nvml_uuid(id).is_some())
}

// On hybrid NVIDIA laptops niri's PipeWire DMA-BUF path avoids wf-recorder's
// SHM/NVENC path. Keep explicit capture choices and a compatibility opt-out.
fn native_desktop_requested() -> bool {
    cfg!(native_desktop) && std::env::var_os("PICO_NATIVE_DESKTOP").is_some_and(|v| v == "1")
}

pub(crate) fn prefer_niri_screencopy() -> bool { super::niri::active() }

fn prefer_niri_pipewire(backend: EncoderBackend) -> bool {
    super::niri::active()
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
            && super::niri::active()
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
            && super::niri::active()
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
            && super::niri::active()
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

fn prefer_native_screencopy(backend: EncoderBackend) -> bool {
    cfg!(native_desktop) && super::niri::active()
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

fn niri_gpu_candidate(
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

// wf-recorder hardcodes /tmp/wf-recorder-shared-* for its mmap buffers.
// With a disk-backed /tmp, compositor writes to those mappings can block even
// the physical pointer on writeback. Isolate only the recorder's /tmp.
fn recorder_tmp() -> (bool, bool) {
    use std::sync::OnceLock;
    static PRIVATE_TMP: OnceLock<(bool, bool)> = OnceLock::new();
    *PRIVATE_TMP.get_or_init(|| {
        let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: statfs initializes fs on success; the pathname is NUL terminated.
        if unsafe { libc::statfs(c"/tmp".as_ptr(), fs.as_mut_ptr()) } == 0
            && unsafe { fs.assume_init() }.f_type == libc::TMPFS_MAGIC
        {
            return (false, true);
        }
        let ok = std::process::Command::new("bwrap")
            .args([
                "--bind", "/", "/", "--dev-bind", "/dev", "/dev", "--tmpfs", "/tmp", "--", "true",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            warn!("{}", crate::i18n::tr("disk-backed /tmp: install bubblewrap or mount /tmp on tmpfs to avoid screencopy writeback stalls; continuing without private /tmp", "磁盘后端的 /tmp：建议安装 bubblewrap 或将 /tmp 挂载为 tmpfs 以避免录屏回写卡顿；继续以无私有 /tmp 模式运行"));
        }
        (ok, ok)
    })
}

fn recorder_in_memory() -> bool {
    recorder_tmp().1
}

fn screencopy_command() -> Command {
    if recorder_tmp().0 {
        let mut cmd = Command::new("bwrap");
        cmd.args([
            "--die-with-parent",
            "--bind",
            "/",
            "/",
            "--dev-bind",
            "/dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--",
            "wf-recorder",
        ]);
        cmd
    } else {
        Command::new("wf-recorder")
    }
}

// wf-recorder applies the output transform *after* our filters. Downsample before
// rotating and feed NVENC here instead of piping full-size raw frames to ffmpeg.
fn direct_nvenc_args(
    cfg: &VideoEncoderConfig,
    output: &str,
    transform: OutputTransform,
    pad_right: u32,
) -> Vec<String> {
    let (w, h) = if transform.swap {
        (cfg.height, cfg.width)
    } else {
        (cfg.width, cfg.height)
    };
    let pad = if pad_right > 0 {
        transform.pad_filter(w, h, pad_right)
    } else {
        String::new()
    };
    let (codec, mux) = if cfg.codec == VideoCodecType::KH265 {
        ("hevc_nvenc", "hevc")
    } else {
        ("h264_nvenc", "h264")
    };
    let rate = cfg.bitrate_kbps.max(500);
    // wf-recorder derives the encoder rate control from the input frame size it sees *at
    // start* (a 1 fps testsrc). A real 90 Hz panel changes those properties right away, so the
    // CBR/bitrate/rc options must be re-applied after the change or the stream runs with
    // whatever VBV the stale size produced: catch-up bursts, then long stalls.
    // Pass -B instead of -r so wf-recorder sets codec/buffer framerate without
    // appending a second trailing `,fps=<fps>` after our leading `fps=` filter.
    let mut args: Vec<String> = [
        "-o",
        output,
        "--no-dmabuf",
        "-D",
        "-B",
        &cfg.fps.to_string(),
        "-F",
        &format!("fps={},scale={w}:{h}:flags=fast_bilinear{pad}", cfg.fps),
        "-x",
        "nv12",
        "-c",
        codec,
        "-b",
        "0",
        "-m",
        mux,
        "-f",
        "pipe:1",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    for opt in [
        "preset=p1".into(),
        "tune=ull".into(),
        "zerolatency=1".into(),
        "delay=0".into(),
        "rc-lookahead=0".into(),
        "rc=cbr".into(),
        "forced-idr=1".into(),
        format!("b={rate}k"),
        format!("maxrate={rate}k"),
        // VBV sized to a couple of frames, not a quarter second. A large buffer lets the
        // encoder spend several frames' worth of bits on one picture, and those bursts
        // arrive in the headset as a stall followed by catch-up. Measured on a 1200x1920
        // desktop at 30 Mbps: rate/4 peaked at 565 KB per frame, rate/120 at 114 KB.
        format!("bufsize={}k", vbv_kbps(rate, cfg.fps)),
        format!("g={}", keyframe_interval(cfg.fps)),
    ] {
        args.extend(["-p".into(), opt]);
    }
    // Re-assert the rate-control and shape options at the end of an AVOption output string, so
    // they are the last ones applied if wf-recorder rebuilds its encoder output string (e.g.
    // after an input frame-property change) and the CBR budget is sized from the real
    // resolution rather than whatever wf-recorder derived at start.
    args.extend([
        "-o".into(),
        format!(
            "rc=cbr|b={rate}k|maxrate={rate}k|bufsize={}k|g={}|delay=0|rc-lookahead=0",
            vbv_kbps(rate, cfg.fps),
            keyframe_interval(cfg.fps)
        ),
    ]);
    args
}

// Where pre-rotation black padding must sit so it lands on the right edge after
// wf-recorder applies the output transform.
#[derive(Clone, Copy, Debug)]
enum PadPlacement {
    Left,
    Right,
    Top,
    Bottom,
}

// Rotation is applied after scaling, matching wf-recorder's SHM path. Specifying
// transpose_vaapi explicitly also prevents wf-recorder appending a CPU transpose.
#[derive(Clone, Copy, Debug)]
struct OutputTransform {
    swap: bool,
    filters: &'static str,
    pad: PadPlacement,
}

impl OutputTransform {
    fn parse(name: &str) -> Option<Self> {
        let (swap, filters, pad) = match name {
            "Normal" => (false, "", PadPlacement::Right),
            "90" => (true, ",transpose_vaapi=dir=clock", PadPlacement::Top),
            "180" => (false, ",transpose_vaapi=dir=reversal", PadPlacement::Left),
            "270" => (true, ",transpose_vaapi=dir=cclock", PadPlacement::Bottom),
            "Flipped" => (false, ",transpose_vaapi=dir=hflip", PadPlacement::Left),
            "Flipped90" => (
                true,
                ",transpose_vaapi=dir=clock,transpose_vaapi=dir=hflip",
                PadPlacement::Bottom,
            ),
            "Flipped180" => (false, ",transpose_vaapi=dir=vflip", PadPlacement::Right),
            "Flipped270" => (
                true,
                ",transpose_vaapi=dir=cclock,transpose_vaapi=dir=hflip",
                PadPlacement::Top,
            ),
            _ => return None,
        };
        Some(Self { swap, filters, pad })
    }

    fn pad_filter(self, w: u32, h: u32, pad: u32) -> String {
        match self.pad {
            PadPlacement::Right => format!(",pad={}:{h}:0:0:black", w + pad),
            PadPlacement::Left => format!(",pad={}:{h}:{pad}:0:black", w + pad),
            PadPlacement::Bottom => format!(",pad={w}:{}:0:0:black", h + pad),
            PadPlacement::Top => format!(",pad={w}:{}:0:{pad}:black", h + pad),
        }
    }

    /// `glvideoflip` `video-direction` enum for this transform, `None` when upright. Only the
    /// pure rotations are expressible; flipped modes keep falling back to the CPU chain.
    fn gl_video_direction(self) -> Option<u32> {
        match self.filters {
            ",transpose_vaapi=dir=clock" => Some(1),
            ",transpose_vaapi=dir=reversal" => Some(2),
            ",transpose_vaapi=dir=cclock" => Some(3),
            _ => None,
        }
    }
}

/// The output transform of a physical monitor, for capture paths that must rotate frames
/// themselves (the ScreenCast portal streams an output in its physical orientation).
fn rotation_of(output: &Option<String>) -> Option<OutputTransform> {
    let name = output.as_deref()?;
    OutputTransform::parse(&super::backend::primary().output_transform(name)?)
}

/// Returns true when the primary DRM render node is an Intel GPU.
pub(crate) fn is_intel_vaapi_render_node() -> bool {
    std::fs::read_to_string("/sys/class/drm/renderD128/device/vendor")
        .map(|s| s.trim().eq_ignore_ascii_case("0x8086"))
        .unwrap_or(false)
}

/// Intel iHD `hevc_vaapi` emits HEVC B-slices (`slice_type = 0`, `has_b_frames = 1`) for every
/// inter-frame even with `-bf 0`, which stalls low-latency mobile decoders. Set `PICO_VAAPI_HEVC=1`
/// to opt back in on Intel hardware.
pub(crate) fn vaapi_hevc_lacks_pframes() -> bool {
    if std::env::var("PICO_VAAPI_HEVC").is_ok_and(|v| v == "1") {
        return false;
    }
    is_intel_vaapi_render_node()
}

fn should_skip_dmabuf_for_intel_hevc(
    backend_pref: EncoderBackend,
    resolved_backend: EncoderBackend,
    codec: VideoCodecType,
    intel_hevc_no_pframes: bool,
) -> bool {
    backend_pref == EncoderBackend::Auto
        && codec == VideoCodecType::KH265
        && resolved_backend == EncoderBackend::Nvenc
        && intel_hevc_no_pframes
}

fn vaapi_prefer_low_power() -> bool {
    if let Ok(v) = std::env::var("PICO_VAAPI_LOW_POWER") {
        return v != "0";
    }
    is_intel_vaapi_render_node()
}

fn vaapi_dmabuf_device_eligible(device: Option<&str>) -> bool {
    match device {
        None => true,
        Some(d) => d.starts_with("/dev/dri/renderD") && std::path::Path::new(d).exists(),
    }
}

fn dmabuf_args(
    cfg: &VideoEncoderConfig,
    output: &str,
    transform: OutputTransform,
    low_power: bool,
) -> Vec<String> {
    // No hwupload/hwdownload: the VAAPI-only filter must accept a hardware frame
    // or fail. When an explicit DRM render node is selected, pass `-d <node>`.
    // Place scale_vaapi before wf-recorder's implicit trailing fps=<fps> filter
    // so downscaling happens before rate pacing without stalling 3-display VDENC.
    let (w, h) = if transform.swap {
        (cfg.height, cfg.width)
    } else {
        (cfg.width, cfg.height)
    };
    let (enc, mux) = match cfg.codec {
        VideoCodecType::KAv1 => ("av1_vaapi", "ivf"),
        VideoCodecType::KH265 => ("hevc_vaapi", "hevc"),
        _ => ("h264_vaapi", "h264"),
    };
    let pix_fmt = if cfg.bit_depth_10 && cfg.codec == VideoCodecType::KH265 {
        "p010"
    } else {
        "nv12"
    };
    let rate = cfg.bitrate_kbps.max(500);
    let gop = (cfg.fps / 2).max(15);
    let filter = format!(
        "scale_vaapi=w={w}:h={h}:format={pix_fmt}:mode=fast{}",
        transform.filters
    );
    let mut args: Vec<String> = [
        "-o",
        output,
        "-D",
        "-r",
        &cfg.fps.to_string(),
        "-F",
        &filter,
        "-c",
        enc,
        "-b",
        "0",
        "-p",
        "async_depth=1",
        "-p",
        "rc_mode=CBR",
        "-p",
        &format!("g={gop}"),
        "-p",
        &format!("b={rate}k"),
        "-p",
        &format!("maxrate={rate}k"),
        "-p",
        &format!("bufsize={}k", vbv_kbps(rate, cfg.fps)),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if let Some(dev) = cfg.device.as_deref() {
        args.extend(["-d".into(), dev.into()]);
    }
    if cfg.bit_depth_10 && cfg.codec == VideoCodecType::KH265 {
        args.extend(["-p".into(), "profile=main10".into()]);
    }
    if low_power && cfg.codec != VideoCodecType::KAv1 {
        args.extend(["-p".into(), "low_power=1".into()]);
    }
    args.extend(["-m".into(), mux.into(), "-f".into(), "pipe:1".into()]);
    args
}

// Return the feedback receiver and cursor only for an actual encoder fallback.
// While a connector is missing, release GPU/worker resources between probes.
#[cfg(any(native_qsv, native_vpl, all(native_svt_hevc, native_desktop)))]
async fn run_qsv_until_fallback(
    output: &str,
    sender: &PeerSender,
    channel: &AtomicU8,
    stop: &mut watch::Receiver<bool>,
    mut keyframes: mpsc::Receiver<()>,
    mut index: u32,
    attempt: impl FnOnce(&mut mpsc::Receiver<()>, &mut u32) -> anyhow::Result<()>
        + Clone + Send + 'static,
) -> Option<(mpsc::Receiver<()>, u32)> {
    let initial_delay = Duration::from_millis(250);
    let mut delay = initial_delay;
    loop {
        if *stop.borrow() || stop.has_changed().is_err() { return None; }
        let run = attempt.clone();
        let start = index;
        let worker = tokio::task::spawn_blocking(move || {
            let result = run(&mut keyframes, &mut index);
            (result, keyframes, index)
        }).await;
        let err;
        (err, keyframes, index) = match worker {
            Ok((Ok(()), _, _)) => return None,
            Ok((Err(err), rx, next)) => (err, rx, next),
            Err(err) => {
                warn!(%output, %err, "QSV/VPL desktop worker failed");
                return None;
            }
        };
        if *stop.borrow() || stop.has_changed().is_err() { return None; }
        let waiting = {
            #[cfg(native_qsv)]
            let q = super::native_qsv::waiting_for_output(&err);
            #[cfg(not(native_qsv))]
            let q = false;
            #[cfg(native_vpl)]
            let v = super::native_vpl::waiting_for_output(&err);
            #[cfg(not(native_vpl))]
            let v = false;
            #[cfg(all(native_svt_hevc, native_desktop))]
            let svt = super::native_svt_hevc::waiting_for_output(&err);
            #[cfg(not(all(native_svt_hevc, native_desktop)))]
            let svt = false;
            q || v || svt
        };
        if !waiting {
            warn!(%output, %err, "QSV/VPL DMA-BUF unavailable; falling back to external encoder");
            return Some((keyframes, index));
        }
        // A completed pipeline joins before we invalidate its admission tag.
        if start != index { delay = initial_delay; }
        if delay == initial_delay {
            if !sender.pause_desktop_encoder(channel.load(Ordering::Acquire)) {
                return None;
            }
            info!(%output, %err, "waiting for same desktop connector");
        }
        tokio::select! {
            biased;
            _ = stop.wait_for(|quit| *quit) => return None,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(4));
    }
}

static ACTIVE_DESKTOP_STREAMS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

struct DesktopStreamGuard;
impl Drop for DesktopStreamGuard {
    fn drop(&mut self) {
        ACTIVE_DESKTOP_STREAMS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(super) fn active_desktop_streams() -> usize {
    ACTIVE_DESKTOP_STREAMS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Spawn a desktop video streaming task sending frames on `video_channel` (updated dynamically
/// when the HMD returns its remote RX channel in `SetStreamingSessionParamResponse`).
#[allow(clippy::too_many_arguments)]
pub fn spawn_desktop_video_streamer(
    display_id: String,
    physical_output: Option<String>,
    video_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    capture_source: CaptureSource,
    vdisp_mgr: VirtualDisplayManager,
    mut cfg: VideoEncoderConfig,
    pad_right: u32,
    sender: PeerSender,
    mut keyframe_rx: mpsc::Receiver<()>,
    mut stop_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    // Normalize dimensions to valid even values
    cfg.width = (cfg.width.max(320)) & !1;
    cfg.height = (cfg.height.max(240)) & !1;
    cfg.fps = cfg.fps.clamp(15, crate::refresh_rate::MAX_DESKTOP_FPS);

    ACTIVE_DESKTOP_STREAMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _stream_guard = DesktopStreamGuard;

    tokio::spawn(async move {
        let _stream_guard = _stream_guard;
        let measuring = sender.benchmark_origin.is_some();
        let managed_target = vdisp_mgr.screencopy_target(&display_id);
        let niri_gpu = capture_source == CaptureSource::Auto
            && prefer_niri_pipewire(cfg.backend)
            && niri_gpu_candidate(
                physical_output.is_some(),
                managed_target.is_some(),
                pad_right,
                &cfg,
            );
        // Rotated outputs and HEVC widths requiring padding retain the proven
        // screencopy path until the GL pipeline supports their exact geometry.
        let niri_gpu = if niri_gpu {
            let output = physical_output.clone().unwrap_or_default();
            let codec = cfg.codec;
            tokio::task::spawn_blocking(move || {
                super::backend::primary().output_transform(&output).as_deref() == Some("Normal")
                    && (native_desktop_requested() || nvenc_encoder(codec).is_some())
            })
            .await
            .unwrap_or(false)
        } else {
            false
        };
        let screencopy_output = managed_target.or(physical_output);
        let mut frame_index = sender.desktop_start_index();
        #[cfg(native_qsv)]
        if native_qsv_quality_enabled(capture_source, cfg.backend, cfg.device.as_deref())
            && (cfg.codec == VideoCodecType::KH265 || (!cfg.bit_depth_10 && cfg.codec == VideoCodecType::KH264))
            && let Some(output) = screencopy_output.clone()
            && !std::env::var("PICO_NATIVE_SHM_OUTPUTS").is_ok_and(|names|
                names.split(',').any(|name| name.trim() == output))
        {
            let sender_qsv = sender.clone();
            let config = cfg.clone();
            let ch = video_channel.clone();
            let stop = stop_rx.clone();
            let name = output.clone();
            let Some((rx, next)) = run_qsv_until_fallback(
                &output, &sender, &video_channel, &mut stop_rx, keyframe_rx, frame_index,
                move |rx, index| super::native_qsv::run(
                    &name, &config, pad_right,
                    sender_qsv.for_desktop_encoder(EncoderBackend::Qsv, config.device.as_deref()),
                    ch.clone(), package_type, stop.clone(), rx, index,
                ),
            ).await else { return; };
            keyframe_rx = rx;
            frame_index = next;
        }
        #[cfg(native_vpl)]
        if native_vpl_quality_enabled(capture_source, cfg.backend, cfg.device.as_deref())
            && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1)
            && let Some(output) = screencopy_output.clone()
            && !std::env::var("PICO_NATIVE_SHM_OUTPUTS").is_ok_and(|names|
                names.split(',').any(|name| name.trim() == output))
        {
            let sender_vpl = sender.clone();
            let config = cfg.clone();
            let ch = video_channel.clone();
            let stop = stop_rx.clone();
            let name = output.clone();
            let Some((rx, next)) = run_qsv_until_fallback(
                &output, &sender, &video_channel, &mut stop_rx, keyframe_rx, frame_index,
                move |rx, index| super::native_vpl::run(
                    &name, &config, pad_right,
                    sender_vpl.for_desktop_encoder(EncoderBackend::Vpl, config.device.as_deref()),
                    ch.clone(), package_type, stop.clone(), rx, index,
                ),
            ).await else { return; };
            keyframe_rx = rx;
            frame_index = next;
        }
        #[cfg(all(native_svt_hevc, native_desktop))]
        if native_svt_hevc_enabled(capture_source, cfg.backend, cfg.codec)
            && let Some(output) = screencopy_output.clone()
        {
            let sender_svt = sender.clone();
            let config = cfg.clone();
            let ch = video_channel.clone();
            let stop = stop_rx.clone();
            let name = output.clone();
            let Some((rx, next)) = run_qsv_until_fallback(
                &output, &sender, &video_channel, &mut stop_rx, keyframe_rx, frame_index,
                move |rx, index| super::native_svt_hevc::run(
                    &name, &config,
                    sender_svt.for_desktop_encoder(EncoderBackend::Svt, None),
                    ch.clone(), package_type, stop.clone(), rx, index,
                ),
            ).await else { return; };
            keyframe_rx = rx;
            frame_index = next;
        }
        #[cfg(native_vaapi)]
        if matches!(capture_source, CaptureSource::Auto | CaptureSource::Screencopy)
            && cfg.backend == EncoderBackend::Vaapi
            && vaapi_dmabuf_device_eligible(cfg.device.as_deref())
            && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1)
            && std::env::var_os("PICO_NATIVE_VAAPI").is_none_or(|v| v != "0")
            && let Some(output) = screencopy_output.clone()
        {
            let name = output.clone();
            let rotation = tokio::task::spawn_blocking(move || {
                native_transform(&super::backend::primary().output_transform(&name)?)
            }).await.ok().flatten().unwrap_or(0);
            if rotation < 4 {
                let sender_va = sender.for_desktop_encoder(EncoderBackend::Vaapi, cfg.device.as_deref());
                let config = cfg.clone();
                let ch = video_channel.clone();
                let stop = stop_rx.clone();
                let mut rx = keyframe_rx;
                let mut next = frame_index;
                let res = tokio::task::spawn_blocking(move || {
                    let r = super::native_vaapi::run(&output, &config, pad_right, rotation, sender_va, ch, package_type, stop, &mut rx, &mut next);
                    (r, rx, next)
                }).await;
                if let Ok((r, rx_back, next_idx)) = res {
                    keyframe_rx = rx_back;
                    frame_index = next_idx;
                    if r.is_ok() || *stop_rx.borrow() || stop_rx.has_changed().is_err() {
                        return;
                    }
                    warn!(%display_id, err = %r.unwrap_err(), "native VA-API failed; falling back to wf-recorder");
                } else {
                    return;
                }
            }
        }
        #[cfg(native_vulkan_video)]
        if matches!(capture_source, CaptureSource::Auto | CaptureSource::Screencopy)
            && cfg.backend == EncoderBackend::Vulkan
            && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1)
            && std::env::var_os("PICO_NATIVE_VULKAN_VIDEO").is_none_or(|v| v != "0")
            && let Some(output) = screencopy_output.clone()
        {
            let name = output.clone();
            let rotation = tokio::task::spawn_blocking(move || {
                native_transform(&super::backend::primary().output_transform(&name)?)
            }).await.ok().flatten().unwrap_or(0);
            if rotation < 4 {
                let sender_vk = sender.for_desktop_encoder(EncoderBackend::Vulkan, cfg.device.as_deref());
                let config = cfg.clone();
                let ch = video_channel.clone();
                let stop = stop_rx.clone();
                let mut rx = keyframe_rx;
                let mut next = frame_index;
                let res = tokio::task::spawn_blocking(move || {
                    let r = super::native_vulkan_video::run(&output, &config, pad_right, rotation, sender_vk, ch, package_type, stop, &mut rx, &mut next);
                    (r, rx, next)
                }).await;
                if let Ok((r, rx_back, next_idx)) = res {
                    keyframe_rx = rx_back;
                    frame_index = next_idx;
                    if r.is_ok() || *stop_rx.borrow() || stop_rx.has_changed().is_err() {
                        return;
                    }
                    warn!(%display_id, err = %r.unwrap_err(), "native Vulkan Video failed; falling back to FFmpeg");
                } else {
                    return;
                }
            }
        }
        #[cfg(native_desktop)]
        if matches!(capture_source, CaptureSource::Auto | CaptureSource::Screencopy)
            && native_nvenc_device(cfg.device.as_deref()) && prefer_native_screencopy(cfg.backend)
            && (!cfg.bit_depth_10 || (cfg!(desktop_color_shader) && cfg.codec == VideoCodecType::KH265))
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1)
            && let Some(output) = screencopy_output.as_ref() {
            let name = output.clone();
            let transform = tokio::task::spawn_blocking(move || {
                native_transform(&super::backend::primary().output_transform(&name)?)
            }).await.ok().flatten();
            if let Some(transform) = transform {
                let dma = cfg.nvenc_vulkan_fallback && std::env::var_os("PICO_NATIVE_DMABUF").is_none_or(|v| v != "0")
                    && !std::env::var("PICO_NATIVE_SHM_OUTPUTS").is_ok_and(|names|
                        names.split(',').any(|name| name.trim() == output.as_str()));
                for use_dma in [true, false] {
                    if use_dma && !dma { continue; }
                    info!(%display_id, %output, use_dma, transform, pad_right, width = cfg.width, height = cfg.height, fps = cfg.fps, bitrate_kbps = cfg.bitrate_kbps, "{}", crate::i18n::tr("trying portal-free native niri screencopy / NVENC", "正在尝试免门户的原生 niri 屏幕采集 / NVENC"));
                    frame_index = super::native_desktop::run_source(
                        super::native_desktop::Source::Wayland(output.clone()), cfg.clone(), sender.clone(),
                        video_channel.clone(), package_type, &mut stop_rx, &mut keyframe_rx,
                        frame_index, use_dma, pad_right, transform).await;
                    if *stop_rx.borrow() || stop_rx.has_changed().is_err() { return; }
                }
                warn!(%display_id, "{}", crate::i18n::tr("native niri capture failed; falling back to existing screencopy", "原生 niri 采集失败；正在回退至原有屏幕采集路径"));
            }
        }
        let wayfire_monitor = vdisp_mgr.uses_wayfire_monitor(&display_id).await;
        let resolved_capture = if wayfire_monitor {
            CaptureSource::PipeWire
        } else {
            match capture_source {
                CaptureSource::Auto if niri_gpu => CaptureSource::PipeWire,
                CaptureSource::Auto if screencopy_output.is_some() && (prefer_screencopy() || prefer_native_screencopy(cfg.backend)) => {
                    CaptureSource::Screencopy
                }
                CaptureSource::Screencopy if screencopy_output.is_none() => CaptureSource::PipeWire,
                CaptureSource::Auto => {
                    // On Wayland (e.g. KDE Plasma 6), WAYLAND_DISPLAY is set even when XWayland
                    // also sets DISPLAY=:0; always prefer PipeWire ScreenCast over X11 on Wayland!
                    if vdisp_mgr.pipewire_node_id(&display_id).await.is_some()
                        || std::env::var("WAYLAND_DISPLAY").is_ok()
                    {
                        CaptureSource::PipeWire
                    } else if std::env::var("DISPLAY").is_ok() {
                        CaptureSource::X11
                    } else {
                        CaptureSource::TestPattern
                    }
                }
                other => other,
            }
        };

        if resolved_capture == CaptureSource::PipeWire {
            // If the Wayland ScreenCast portal prompt is still waiting for user approval in the
            // background, wait here without blocking PeerSession KeepAlive!
            if vdisp_mgr.pipewire_node_id(&display_id).await.is_none()
                && vdisp_mgr.is_physical_in_flight()
            {
                info!(
                    display = %display_id,
                    "{}",
                    crate::i18n::tr("waiting for Wayland ScreenCast portal approval in background...", "正在后台等待 Wayland ScreenCast 门户授权...")
                );
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return;
                        }
                    }
                    _ = vdisp_mgr.wait_physical_attempt() => {}
                }
            }

            let has_pw = wayfire_monitor
                || vdisp_mgr.pipewire_node_id(&display_id).await.is_some()
                || std::env::var("PICO_PW_NODE")
                    .ok()
                    .and_then(|s| s.parse::<u32>().ok())
                    .is_some();

            if has_pw {
                let retry_screencopy = run_gstreamer_pipewire_capture(
                    display_id.clone(),
                    vdisp_mgr.clone(),
                    screencopy_output.clone(),
                    video_channel.clone(),
                    package_type,
                    cfg.clone(),
                    pad_right,
                    sender.clone(),
                    frame_index,
                    &mut keyframe_rx,
                    &mut stop_rx,
                    !measuring && niri_gpu && prefer_screencopy(),
                )
                .await;
                if !retry_screencopy || *stop_rx.borrow() {
                    return;
                }
                warn!(display = %display_id, "{}", crate::i18n::tr("GPU PipeWire initialization failed; falling back to niri screencopy", "GPU PipeWire 初始化失败；正在回退至 niri 屏幕采集"));
            } else {
                warn!(
                    display = %display_id,
                    "{}",
                    crate::i18n::tr("no PipeWire node available; trying capture fallback", "没有可用的 PipeWire 节点；尝试备用采集路径")
                );
            }
        }

        let effective_capture = if resolved_capture == CaptureSource::PipeWire {
            if !measuring && niri_gpu && screencopy_output.is_some() && prefer_screencopy() {
                CaptureSource::Screencopy
            } else {
                CaptureSource::TestPattern
            }
        } else {
            resolved_capture
        };

        if measuring && effective_capture == CaptureSource::TestPattern {
            return;
        }
        if measuring && effective_capture == CaptureSource::Screencopy && !recorder_in_memory() {
            return;
        }
        let mut backend = effective_backend(cfg.backend);
        let scale_filter = if pad_right > 0 {
            format!(
                "scale={}:{}:flags=fast_bilinear,pad={}:{}:0:0:black",
                cfg.width,
                cfg.height,
                cfg.width + pad_right,
                cfg.height
            )
        } else {
            format!("scale={}:{}", cfg.width, cfg.height)
        };

        let vaapi_candidate = matches!(cfg.backend, EncoderBackend::Auto | EncoderBackend::Vaapi)
            && vaapi_dmabuf_device_eligible(cfg.device.as_deref())
            && (!cfg.bit_depth_10 || cfg.codec == VideoCodecType::KH265)
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1);
        let nvenc_candidate = backend == EncoderBackend::Nvenc
            && cfg.device.is_none()
            && !cfg.bit_depth_10
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265);
        let mut transform = None;
        if effective_capture == CaptureSource::Screencopy
            && (vaapi_candidate || nvenc_candidate)
            && let Some(output) = screencopy_output.clone()
        {
            transform = tokio::task::spawn_blocking(move || {
                OutputTransform::parse(&super::backend::primary().output_transform(&output)?)
            })
            .await
            .ok()
            .flatten();
        }

        let skip_vaapi_hevc = should_skip_dmabuf_for_intel_hevc(
            cfg.backend,
            backend,
            cfg.codec,
            vaapi_hevc_lacks_pframes(),
        );
        let mut dma = transform.filter(|_| vaapi_candidate && !skip_vaapi_hevc);
        let mut nvenc = transform.filter(|_| nvenc_candidate);
        let mut vaapi_low_power = vaapi_prefer_low_power();

        'encoder_loop: while !*stop_rx.borrow() {
            let direct = dma.is_some() || nvenc.is_some();
            let actual_backend = if dma.is_some() { EncoderBackend::Vaapi } else if nvenc.is_some() {
                EncoderBackend::Nvenc
            } else { backend };
            let active_sender = sender.for_desktop_encoder(actual_backend, cfg.device.as_deref());
            let (mut enc_name, pre_input, mut post_input) =
                build_ffmpeg_encoder_args(&cfg, backend, Some(&scale_filter));
            let size_arg = format!("{}x{}", cfg.width, cfg.height);
            let fps_arg = cfg.fps.to_string();

            let mut args: Vec<String> =
                vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
            args.extend(pre_input);
            // Keep the producer in this iteration's scope: stream stop, IDR
            // restarts and encoder fallback must also close the Wayland client.
            let mut producer = None;
            let mut stdin = Stdio::null();
            let mut program = "ffmpeg";
            match effective_capture {
                CaptureSource::Screencopy if dma.is_some() => {
                    program = "wf-recorder";
                    args = dmabuf_args(
                        &cfg,
                        screencopy_output.as_deref().unwrap(),
                        dma.unwrap(),
                        vaapi_low_power,
                    );
                    enc_name = match cfg.codec {
                        VideoCodecType::KAv1 => "av1_vaapi",
                        VideoCodecType::KH265 => "hevc_vaapi",
                        _ => "h264_vaapi",
                    };
                }
                CaptureSource::Screencopy if nvenc.is_some() => {
                    program = "wf-recorder";
                    args = direct_nvenc_args(
                        &cfg,
                        screencopy_output.as_deref().unwrap(),
                        nvenc.unwrap(),
                        pad_right,
                    );
                }
                CaptureSource::Screencopy => {
                    let output = screencopy_output
                        .as_deref()
                        .expect("physical screencopy output");
                    // wf-recorder handles wl_output transforms and shm stride. NUT
                    // preserves frame dimensions/pixel format without a lossy encode.
                    let mut cmd = screencopy_command();
                    die_with_parent(&mut cmd);
                    let proc = cmd
                        .args([
                            "-o",
                            output,
                            "--no-dmabuf",
                            "-D",
                            "-r",
                            &fps_arg,
                            "-c",
                            "rawvideo",
                            "-x",
                            "yuv420p",
                            "-m",
                            "nut",
                            "-f",
                            "pipe:1",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .kill_on_drop(true)
                        .spawn();
                    let mut proc = match proc {
                        Ok(proc) => proc,
                        Err(e) => {
                            warn!(%output, %e, "{}", crate::i18n::tr("could not start wf-recorder", "无法启动 wf-recorder"));
                            return;
                        }
                    };
                    if let Some(stderr) = proc.stderr.take() {
                        spawn_stderr_drain(stderr, "screencopy");
                    }
                    let Some(fd) = proc.stdout.take().and_then(|s| s.into_owned_fd().ok()) else {
                        warn!(%output, "{}", crate::i18n::tr("could not open screencopy frame pipe", "无法打开录屏帧管道"));
                        return;
                    };
                    stdin = Stdio::from(fd);
                    producer = Some(proc);
                    args.extend([
                        "-fflags".into(),
                        "+nobuffer".into(),
                        "-flags".into(),
                        "low_delay".into(),
                        "-f".into(),
                        "nut".into(),
                        "-analyzeduration".into(),
                        "0".into(),
                        "-probesize".into(),
                        "32".into(),
                        "-i".into(),
                        "pipe:0".into(),
                    ]);
                }
                CaptureSource::X11 => {
                    let mut display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
                    if let Some((x, y)) = sender.benchmark_origin {
                        display.push_str(&format!("+{x},{y}"));
                    }
                    args.extend([
                        "-f".into(),
                        "x11grab".into(),
                        "-framerate".into(),
                        fps_arg,
                        "-video_size".into(),
                        size_arg,
                        "-i".into(),
                        display,
                    ]);
                }
                _ => {
                    args.extend([
                        "-re".into(),
                        "-f".into(),
                        "lavfi".into(),
                        "-i".into(),
                        format!("testsrc2=size={size_arg}:rate={fps_arg}"),
                    ]);
                }
            }
            if !direct && effective_capture == CaptureSource::Screencopy {
                // NUT timestamps may have a much finer timebase than the
                // requested rate. Do not let FFmpeg duplicate frames at 1 kHz.
                args.extend(["-r".into(), cfg.fps.to_string()]);
            }
            let mut splitter = EncoderPipe::new(cfg.codec, (!direct).then_some(&mut post_input));
            if !direct {
                args.extend(post_input);
            }

            info!(
                display = %display_id,
                channel = video_channel.load(Ordering::Relaxed),
                capture = ?effective_capture,
                program,
                dmabuf_requested = dma.is_some(),
                encoder = enc_name,
                width = cfg.width,
                height = cfg.height,
                fps = cfg.fps,
                bitrate_kbps = cfg.bitrate_kbps,
                "{}",
                crate::i18n::tr("starting desktop video stream", "正在启动桌面视频流")
            );

            let mut command = if direct {
                screencopy_command()
            } else {
                cfg.ffmpeg_command()
            };
            die_with_parent(&mut command);
            let mut child = match command
                .args(&args)
                .stdin(stdin)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    if dma.take().is_some() || nvenc.take().is_some() {
                        warn!(%e, "{}", crate::i18n::tr("direct screencopy unavailable; trying next capture path", "直通录屏不可用；尝试下一个采集路径"));
                        continue;
                    }
                    if !measuring && backend != EncoderBackend::Software {
                        warn!(
                            display = %display_id,
                            encoder = enc_name,
                            err = %e,
                            "{}",
                            crate::i18n::tr("ffmpeg spawn failed; falling back to software encoder", "ffmpeg 启动失败；回退到软件编码器")
                        );
                        backend = EncoderBackend::Software;
                        continue;
                    }
                    warn!(
                        display = %display_id,
                        err = %e,
                        "{}",
                        crate::i18n::tr("ffmpeg failed to spawn", "ffmpeg 启动失败")
                    );
                    return;
                }
            };

            let mut stdout = child.stdout.take().unwrap();
            if let Some(stderr) = child.stderr.take() {
                spawn_stderr_drain(
                    stderr,
                    if dma.is_some() {
                        "screencopy-dmabuf"
                    } else if direct {
                        "screencopy-nvenc"
                    } else {
                        "desktop-ffmpeg"
                    },
                );
            }

            let mut aus = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            let mut frames_this_run: u64 = 0;
            let mut frames_sent: u64 = 0;
            let mut last_sent_ch: u8 = 0;
            let mut awaiting_initial_idr = true;
            let mut restart_for_keyframe = false;
            let mut stalled = false;
            let mut recovery_deadline: Option<tokio::time::Instant> = None;

            let stall_sleep = tokio::time::sleep(STREAM_STALL_TIMEOUT);
            tokio::pin!(stall_sleep);
            loop {
                tokio::select! {
                    _ = &mut stall_sleep => {
                        if frames_this_run == 0 && dma.is_some() {
                            warn!(%display_id, "{}", crate::i18n::tr("DMA-BUF capture timed out before first access unit", "DMA-BUF 采集在首个编码单元前超时"));
                            break;
                        } else if frames_this_run > 0 {
                            warn!(%display_id, aus = frames_this_run, "{}", crate::i18n::tr("desktop video capture stalled; restarting stream", "桌面视频采集卡顿；正在重启流"));
                            stalled = true;
                            break;
                        } else {
                            stall_sleep.as_mut().reset(tokio::time::Instant::now() + STREAM_STALL_TIMEOUT);
                        }
                    }
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            info!(
                                display = %display_id,
                                channel = video_channel.load(Ordering::Relaxed),
                                "{}",
                                crate::i18n::tr("stopping desktop video stream", "正在停止桌面视频流")
                            );
                            let _ = child.kill().await;
                            if let Some(mut producer) = producer.take() {
                                let _ = producer.kill().await;
                            }
                            break 'encoder_loop;
                        }
                    }
                    Some(()) = keyframe_rx.recv() => {
                        // The first AU of a fresh encoder is already an IDR.
                        // A running FFmpeg encoder emits one every configured
                        // GOP. Do not tear down capture on a transient queue
                        // overflow: wait for an admitted independent AU first.
                        if !direct && frames_this_run != 0 && recovery_deadline.is_none() {
                            awaiting_initial_idr = true;
                            recovery_deadline = Some(tokio::time::Instant::now()
                                + desktop_idr_recovery_timeout(cfg.gop, cfg.fps));
                            debug!(%display_id, "desktop recovery requested; waiting for periodic IDR");
                        }
                    }
                    _ = tokio::time::sleep_until(recovery_deadline.unwrap_or_else(tokio::time::Instant::now)),
                        if recovery_deadline.is_some() => {
                        warn!(%display_id, "desktop IDR recovery timed out; restarting encoder");
                        restart_for_keyframe = true;
                        break;
                    }
                    res = stdout.read(&mut buf) => {
                        match res {
                            Ok(0) => {
                                debug!(display = %display_id, encoder = enc_name, frames = frames_this_run, "{}", crate::i18n::tr("ffmpeg desktop stream EOF", "FFmpeg 桌面视频流已结束"));
                                break;
                            }
                            Ok(n) => {
                                stall_sleep.as_mut().reset(tokio::time::Instant::now() + STREAM_STALL_TIMEOUT);
                                if let Err(e) = splitter.push(&buf[..n], &mut aus) {
                                    warn!(%display_id, "desktop frame reader: {e}");
                                    break;
                                }
                                for au in aus.drain(..) {
                                    emit_desktop_au(
                                        au,
                                        cfg.codec,
                                        cfg.fps,
                                        package_type,
                                        &mut frame_index,
                                        &mut frames_this_run,
                                        &mut frames_sent,
                                        &video_channel,
                                        &active_sender,
                                        &mut last_sent_ch,
                                        &mut awaiting_initial_idr,
                                        &display_id,
                                        None,
                                    );
                                    if recovery_deadline.is_some() && !awaiting_initial_idr {
                                        recovery_deadline = None;
                                        debug!(%display_id, "desktop recovery IDR admitted without encoder restart");
                                    }
                                }
                            }
                            Err(e) => {
                                debug!(display = %display_id, "{}", crate::tr_fmt!("ffmpeg read error: {e}", "FFmpeg 读取错误：{e}"));
                                break;
                            }
                        }
                    }
                }
            }

            let _ = child.kill().await;

            if let Some(mut producer) = producer {
                let _ = producer.kill().await;
            }
            if restart_for_keyframe {
                continue;
            }
            if stalled && dma.is_some() && vaapi_low_power {
                warn!(%display_id, "{}", crate::i18n::tr("low-power VA-API stalled mid-stream; trying standard VA-API", "低功耗 VA-API 流中途卡顿；尝试标准 VA-API"));
                vaapi_low_power = false;
                continue;
            }
            if !measuring && stalled && !direct && backend != EncoderBackend::Software {
                warn!(%display_id, "{}", crate::i18n::tr("hardware desktop encoder stalled mid-stream; trying software", "硬件桌面编码器中途卡顿；尝试软件编码"));
                backend = EncoderBackend::Software;
                continue;
            }
            if frames_this_run == 0 && dma.is_some() && vaapi_low_power {
                warn!(%display_id, "{}", crate::i18n::tr("DMA-BUF low_power=1 produced 0 frames; retrying standard VA-API", "DMA-BUF low_power=1 未输出帧；重试标准 VA-API"));
                vaapi_low_power = false;
                continue;
            }
            if dma.take().is_some() || nvenc.take().is_some() {
                warn!(%display_id, frames_this_run, "{}", crate::i18n::tr("direct screencopy stopped; trying next capture path", "直通录屏已停止；尝试下一个采集路径"));
                continue;
            }
            if !measuring && frames_this_run == 0 && backend != EncoderBackend::Software {
                warn!(
                    display = %display_id,
                    encoder = enc_name,
                    "{}",
                    crate::i18n::tr("hardware desktop encoder produced 0 frames; falling back to software encoder", "硬件桌面编码器未输出任何帧；回退到软件编码器")
                );
                backend = EncoderBackend::Software;
                continue;
            }
            break;
        }
    })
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

/// Insert an H.265 content light level SEI (payload 144: MaxCLL, MaxFALL) in front of the first
/// slice of an Annex-B access unit. NVENC writes the mastering display SEI but not this one.
pub fn insert_hevc_cll_sei(au: Bytes, max_cll: u16, max_fall: u16) -> Bytes {
    // First VCL NAL (type < 32) after a start code.
    let mut i = 0;
    let mut slice = None;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            if (au[i + 3] >> 1) & 0x3f < 32 {
                slice = Some(if i > 0 && au[i - 1] == 0 { i - 1 } else { i });
                break;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    let Some(at) = slice else {
        return au;
    };
    let [c0, c1] = max_cll.to_be_bytes();
    let [f0, f1] = max_fall.to_be_bytes();
    let payload = [144u8, 4, c0, c1, f0, f1, 0x80];
    let mut sei = vec![0, 0, 0, 1, 39 << 1, 1];
    let mut zeros = 0;
    for b in payload {
        if zeros >= 2 && b <= 3 {
            sei.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        sei.push(b);
    }
    let mut out = Vec::with_capacity(au.len() + sei.len());
    out.extend_from_slice(&au[..at]);
    out.extend_from_slice(&sei);
    out.extend_from_slice(&au[at..]);
    Bytes::from(out)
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

/// Make a capture child die with the server: a leftover `gst-launch-1.0` keeps the ScreenCast
/// stream busy (the next one fails with "target not found").
pub(crate) fn die_with_parent(cmd: &mut Command) {
    // SAFETY: only an async-signal-safe syscall runs between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Called only after fork. dup2(fd, fd) is a no-op, including FD_CLOEXEC.
unsafe fn inherit_portal_fd(fd: i32) -> std::io::Result<()> {
    let rc = if fd == 3 {
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }
    } else {
        unsafe { libc::dup2(fd, 3) }
    };
    if rc < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

/// Whether GStreamer can actually create `name`. `gst-inspect-1.0 --exists` only reads the
/// registry: nvcodec registers `cudaconvertscale` without NVRTC, and the element then fails to
/// load in the pipeline ("link has no sink"). A full inspect loads the plugin. Cached per name.
pub(crate) fn gst_element_available(name: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(&known) = cache.lock().unwrap().get(name) {
        return known;
    }
    let ok = std::process::Command::new("gst-inspect-1.0")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        debug!(element = name, "GStreamer element unavailable");
    }
    cache.lock().unwrap().insert(name.to_string(), ok);
    ok
}

/// Some GStreamer releases call these `zero-reorder-delay` / `b-frames` (Ubuntu 24.04), others
/// keep the older names (1.28 on NixOS). An unknown property makes the whole pipeline fail.
pub(crate) fn nvenc_low_latency_props(element: &str) -> [&'static str; 2] {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, [&'static str; 2]>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(&known) = cache.lock().unwrap().get(element) {
        return known;
    }
    let inspect = std::process::Command::new("gst-inspect-1.0")
        .arg(element)
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let has = |prop: &str| {
        inspect.lines().any(|l| {
            l.trim_start()
                .strip_prefix(prop)
                .is_some_and(|rest| rest.trim_start().starts_with(':'))
        })
    };
    let props = [
        if has("zero-reorder-delay") && !has("zerolatency") {
            "zero-reorder-delay=true"
        } else {
            "zerolatency=true"
        },
        if has("b-frames") && !has("bframes") {
            "b-frames=0"
        } else {
            "bframes=0"
        },
    ];
    cache.lock().unwrap().insert(element.to_string(), props);
    props
}

pub(super) fn missing_pipewire_target(line: &str) -> bool {
    line.contains("GstPipeWireSrc") && line.contains("defined target not found")
}

/// The NVENC element for desktop streams and how its output is finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvencEncoder {
    pub element: &'static str,
    /// Parser that re-inserts VPS/SPS/PPS before every keyframe (`nvautogpu*enc` has no
    /// `repeat-sequence-header`); `None` for the older elements, which repeat headers themselves.
    pub parser: Option<&'static str>,
    pub out_caps: &'static str,
}

/// Pick the NVENC encoder for `codec`. Prefers `nvautogpuh26xenc`: it takes GL memory without
/// stalling, while `nvh26xenc` held the GL frames long enough to starve the compositor of
/// buffers (a 240 Hz desktop arrived at ~48 uneven fps; see `examples/capture_probe.rs`).
pub fn nvenc_encoder(codec: VideoCodecType) -> Option<NvencEncoder> {
    let (auto, legacy, parser, out_caps) = match codec {
        VideoCodecType::KH265 => (
            "nvautogpuh265enc",
            "nvh265enc",
            "h265parse",
            "video/x-h265,stream-format=byte-stream,alignment=au",
        ),
        VideoCodecType::KH264 => (
            "nvautogpuh264enc",
            "nvh264enc",
            "h264parse",
            "video/x-h264,stream-format=byte-stream,alignment=au",
        ),
        _ => return None,
    };
    if gst_element_available(auto) && gst_element_available(parser) {
        Some(NvencEncoder {
            element: auto,
            parser: Some(parser),
            out_caps,
        })
    } else if gst_element_available(legacy) {
        Some(NvencEncoder {
            element: legacy,
            parser: None,
            out_caps,
        })
    } else {
        None
    }
}

/// How frames reach NVENC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvencInput {
    /// Compositor DMA-BUF imported as GL textures, converted and scaled on the GPU.
    ZeroCopy,
    /// System-memory frames uploaded to CUDA and scaled there (needs NVRTC).
    CudaScale,
    /// System-memory frames scaled on the CPU, then uploaded to CUDA.
    CpuScale,
}

impl NvencInput {
    pub fn describe(self) -> &'static str {
        match self {
            NvencInput::ZeroCopy => "DMA-BUF -> GL -> NVENC (zero-copy)",
            NvencInput::CudaScale => "system memory -> CUDA scale -> NVENC",
            NvencInput::CpuScale => "system memory -> CPU scale -> CUDA -> NVENC",
        }
    }
}

/// Everything that shapes the `gst-launch-1.0` NVENC desktop pipeline.
#[derive(Debug, Clone)]
pub struct NvencPipeline {
    pub node_id: u32,
    /// The ScreenCast portal's PipeWire remote is passed as fd 3.
    pub portal_fd: bool,
    pub input: NvencInput,
    pub crop: Option<PipeWireCrop>,
    /// Encoded size (exactly what the headset was told).
    pub width: u32,
    pub height: u32,
    /// Most frames per second to take from the compositor (the rate the headset asked for).
    pub max_fps: u32,
    pub bitrate_kbps: u32,
    pub encoder: NvencEncoder,
}

/// Desktop rate-control budget: one frame, or two with the compatibility switch.
/// This is a virtual rate-control buffer, not a physical frame queue.
fn vbv_kbps(rate_kbps: u32, fps: u32) -> u32 {
    let frames = if crate::transport::tcp::desktop_low_buffer() { 1 } else { 2 };
    (rate_kbps.saturating_mul(frames) / fps.max(1)).max(100)
}

/// Frames between encoder IDRs in the streaming pipelines.
///
/// An IDR is an order of magnitude larger than a P-frame (measured on a 1200x1920 desktop:
/// ~200 KB vs <1 KB), so on a rate-limited link one keyframe alone occupies ~80 ms of the
/// available bandwidth. Sending them every `fps / 2` therefore produced a visible burst of
/// late frames twice a second — the exact "stutter forwards and backwards" symptom. A full
/// second is the compromise: it still bounds how long a dropped frame can freeze the picture,
/// without turning the stream into a periodic burst.
pub(crate) fn keyframe_interval(fps: u32) -> u32 {
    fps.max(30)
}

// The normal GStreamer fast path negotiates NV12, not P010/Main10.
// Keep 10-bit jobs on the explicit pixel-format/profile encoder path.
fn supports_gst_nvenc(cfg: &VideoEncoderConfig, backend: EncoderBackend, gdp: bool) -> bool {
    gdp && cfg.device.is_none() && backend == EncoderBackend::Nvenc && !cfg.bit_depth_10
}

/// `gst-launch-1.0` arguments for an NVENC desktop stream writing Annex-B access units to stdout.
pub fn nvenc_gst_args(p: &NvencPipeline) -> Vec<String> {
    let mut a: Vec<String> = vec!["-q".into(), "pipewiresrc".into()];
    if p.portal_fd {
        a.push("fd=3".into());
    }
    a.extend([
        format!("path={}", p.node_id),
        // Never let WirePlumber link a different source (e.g. a USB capture card / webcam) when
        // the target node is gone: a stale portal node id must fail, not stream the wrong video.
        "stream-properties=props,node.dont-fallback=(boolean)true,node.dont-reconnect=(boolean)true"
            .into(),
        "do-timestamp=true".into(),
        // `max-buffers` caps the PipeWire buffer range negotiated with the ScreenCast
        // source. KWin advertises SPA_PARAM_BUFFERS_buffers as 3 (range 2..4); PipeWire 1.6
        // rejects a consumer range whose maximum is below that minimum with EINVAL
        // ("error alloc buffers: Invalid argument"), so `max-buffers=1` breaks KDE capture.
        // Ask for the smallest count KWin accepts; the leaky queue below, not the PipeWire
        // buffer pool, is what bounds frame latency.
        "max-buffers=2".into(),
    ]);
    let fps = p.max_fps.clamp(15, crate::refresh_rate::MAX_DESKTOP_FPS);
    let size =
        |feature: &str| format!("video/x-raw{feature},width={},height={}", p.width, p.height);
    let mut tail: Vec<String> = Vec::new();
    match p.input {
        NvencInput::ZeroCopy => {
            // The compositor paces frames at `max-framerate` (as Sunshine negotiates), evenly
            // instead of every vblank of a high-refresh desktop.
            a.extend([
                "!".into(),
                format!("video/x-raw(memory:DMABuf),max-framerate={fps}/1"),
            ]);
            tail.extend([
                "glupload".into(),
                "!".into(),
                "glcolorconvert".into(),
                "!".into(),
                "glcolorscale".into(),
                "!".into(),
                // NV12 (NVENC's native input, 3/8 of BGRA) is rendered into the pipeline's own
                // texture, so the compositor's buffer is released right here.
                "glcolorconvert".into(),
                "!".into(),
                format!("{},format=NV12", size("(memory:GLMemory)")),
            ]);
        }
        NvencInput::CudaScale | NvencInput::CpuScale => {
            // Cap capture before any CPU crop/scale or CUDA upload as well.
            a.extend(["!".into(), format!("video/x-raw,max-framerate={fps}/1")]);
            if let Some(c) = p.crop.filter(|c| !c.is_empty()) {
                tail.extend([
                    "videocrop".into(),
                    format!("left={}", c.left),
                    format!("top={}", c.top),
                    format!("right={}", c.right),
                    format!("bottom={}", c.bottom),
                    "!".into(),
                ]);
            }
            if p.input == NvencInput::CudaScale {
                tail.extend([
                    "cudaupload".into(),
                    "!".into(),
                    "cudaconvertscale".into(),
                    "!".into(),
                    size("(memory:CUDAMemory)"),
                ]);
            } else {
                tail.extend([
                    "videoscale".into(),
                    "!".into(),
                    size(""),
                    "!".into(),
                    "cudaupload".into(),
                ]);
            }
        }
    }
    a.extend([
        "!".into(),
        "queue".into(),
        "max-size-buffers=1".into(),
        // Only the buffer count may bound this queue. GStreamer's defaults additionally cap
        // it by time (1 s) and bytes (10 MB), which a 4K frame hits immediately; a queue
        // bounded by size counts effectively stops being leaky and buffers frames instead.
        "max-size-time=0".into(),
        "max-size-bytes=0".into(),
        "leaky=downstream".into(),
        "!".into(),
    ]);
    a.extend(tail);
    a.extend([
        "!".into(),
        p.encoder.element.into(),
        "preset=p1".into(),
        if crate::transport::tcp::desktop_low_buffer() {
            "tune=ultra-low-latency".into()
        } else {
            "tune=low-latency".into()
        },
        "rc-lookahead=0".into(),
        format!("vbv-buffer-size={}", vbv_kbps(p.bitrate_kbps.clamp(4_000, crate::session::MAX_DESKTOP_BITRATE_KBPS), fps)),
        "zerolatency=true".into(),
        "rc-mode=cbr".into(),
        format!("bitrate={}", p.bitrate_kbps.clamp(4_000, crate::session::MAX_DESKTOP_BITRATE_KBPS)),
        // A finite GOP is the decoder's only recovery point: the transport legitimately drops
        // frames (stale purges, gating, channel switches) and NVENC never recovers from that
        // with `gop-size=-1` (infinite = no further IDR ever), so the picture can freeze for
        // the rest of the stream. Half a second keeps recovery within a couple of frames.
        format!("gop-size={}", keyframe_interval(fps)),
        "bframes=0".into(),
        "aud=false".into(),
        // Adaptive I-frames need lookahead, which queues frames before encoding (latency).
        "i-adapt=false".into(),
    ]);
    match p.encoder.parser {
        Some(parser) => a.extend(["!".into(), parser.into(), "config-interval=-1".into()]),
        None => {
            // gst-launch accepts element properties directly, not wf-recorder's -p flags.
            // GOP, i-adapt and AUD were already set above.
            a.push("repeat-sequence-header=true".into());
        }
    }
    a.extend([
        "!".into(),
        p.encoder.out_caps.into(),
        "!".into(),
        "fdsink".into(),
        "fd=1".into(),
        "sync=false".into(),
        "async=false".into(),
    ]);
    a
}

#[allow(dead_code)]
pub(crate) fn vaapi_gst_args(
    node_id: u32,
    portal_fd: bool,
    width: u32,
    height: u32,
    max_fps: u32,
    bitrate_kbps: u32,
    codec: VideoCodecType,
    low_power: bool,
) -> Option<Vec<String>> {
    let fps = max_fps.max(1);
    let (enc, parser, out_caps) = match codec {
        VideoCodecType::KH264 => (
            if low_power { "vah264lpenc" } else { "vah264enc" },
            "h264parse",
            "video/x-h264,stream-format=byte-stream,alignment=au",
        ),
        VideoCodecType::KH265 => (
            if low_power { "vah265lpenc" } else { "vah265enc" },
            "h265parse",
            "video/x-h265,stream-format=byte-stream,alignment=au",
        ),
        _ => return None,
    };
    let mut a = vec!["-q".into(), "pipewiresrc".into()];
    if portal_fd {
        a.push("fd=3".into());
    }
    a.extend([
        format!("path={node_id}"),
        "stream-properties=props,node.dont-fallback=(boolean)true,node.dont-reconnect=(boolean)true".into(),
        "do-timestamp=true".into(),
        format!("keepalive-time={}", (1000 / fps).max(1)),
        "max-buffers=2".into(),
        "!".into(),
        format!("video/x-raw(memory:DMABuf),max-framerate={fps}/1"),
        "!".into(),
        "queue".into(),
        "max-size-buffers=1".into(),
        "max-size-time=0".into(),
        "max-size-bytes=0".into(),
        "leaky=downstream".into(),
        "!".into(),
        "vapostproc".into(),
        "!".into(),
        format!("video/x-raw(memory:VAMemory),format=NV12,width={width},height={height}"),
        "!".into(),
        enc.into(),
        "rate-control=cbr".into(),
        format!("bitrate={}", bitrate_kbps.clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS)),
        format!("key-int-max={}", keyframe_interval(fps)),
        "b-frames=0".into(),
        "!".into(),
        parser.into(),
        "config-interval=-1".into(),
        "!".into(),
        out_caps.into(),
        "!".into(),
        "gdppay".into(),
        "!".into(),
        "fdsink".into(),
        "fd=1".into(),
        "sync=false".into(),
        "async=false".into(),
    ]);
    Some(a)
}

#[derive(Default)]
pub(crate) struct GdpFrames {
    pending: BytesMut,
}

impl GdpFrames {
    pub(crate) fn push(&mut self, data: &[u8]) -> std::io::Result<Vec<Bytes>> {
        const HEADER_LEN: usize = 62;
        const BUFFER_TYPE: u16 = 1;
        const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

        self.pending.extend_from_slice(data);
        let mut frames = Vec::new();
        while self.pending.len() >= HEADER_LEN {
            let kind = u16::from_be_bytes(self.pending[4..6].try_into().unwrap());
            let size = u32::from_be_bytes(self.pending[6..10].try_into().unwrap()) as usize;
            if self.pending[..2] != [1, 0] || size > MAX_PAYLOAD {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid GStreamer Data Protocol header",
                ));
            }
            if self.pending.len() < HEADER_LEN + size {
                break;
            }
            self.pending.advance(HEADER_LEN);
            if kind == BUFFER_TYPE && size != 0 {
                frames.push(self.pending.split_to(size).freeze());
            } else {
                self.pending.advance(size);
            }
        }
        Ok(frames)
    }
}

/// Low-latency Wayland ScreenCast PipeWire capture & encode pipeline.
/// - On NVIDIA GPUs with GStreamer `nvcodec`, one `gst-launch-1.0` process encodes with NVENC.
///   Preferred: the compositor's DMA-BUF frames are imported as GL textures (`glupload`), converted
///   and scaled on the GPU and handed to NVENC as GL memory, so pixels never leave video memory.
///   If that produces no frames (no DMA-BUF from the compositor, no EGL import), it falls back to
///   system-memory frames uploaded with `cudaupload` (scaled by `cudaconvertscale` when NVRTC is
///   available, else `videoscale`).
///   Either way the encoded size is exactly the size announced to the headset.
/// - On AMD/Intel/Software or AV1, falls back to kernel-piped `gst-launch-1.0 -> ffmpeg`.
///
/// Opens a fresh exclusive `OpenPipeWireRemote` FD per launch so multi-display and IDR restarts
/// never share or corrupt a PipeWire Unix socket.
#[allow(clippy::too_many_arguments)]
async fn run_gstreamer_pipewire_capture(
    display_id: String,
    vdisp_mgr: VirtualDisplayManager,
    // Physical output being captured, if this stream maps one (used for its transform).
    physical_output: Option<String>,
    video_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    cfg: VideoEncoderConfig,
    pad_right: u32,
    sender: PeerSender,
    start_index: u32,
    keyframe_rx: &mut mpsc::Receiver<()>,
    stop_rx: &mut watch::Receiver<bool>,
    fallback_screencopy: bool,
) -> bool {
    let mut backend = effective_backend(cfg.backend);
    let mut frame_index = start_index;
    let mut last_kf_restart = Instant::now() - Duration::from_secs(5);
    let measuring = sender.benchmark_origin.is_some();
    let mut skip_portal_fd = false;
    let mut portal_reopens: u32 = 0;
    let wayfire_monitor = vdisp_mgr.uses_wayfire_monitor(&display_id).await;
    let mut reconnect = Reconnect::new();
    let mut import_dmabuf = false;
    let has_gdp = backend == EncoderBackend::Nvenc && gst_element_available("gdppay");
    let mut direct_gst_nvenc = if supports_gst_nvenc(&cfg, backend, has_gdp) {
        nvenc_encoder(cfg.codec)
    } else {
        None
    };
    // GPU-resident DMA-BUF -> GL -> NVENC; turned off for this stream if it yields no frames.
    let mut nv_zero_copy = direct_gst_nvenc.is_some();
    let cuda_scale = direct_gst_nvenc.is_some() && gst_element_available("cudaconvertscale");
    // The headset was told this size; the encoder always outputs exactly it.
    let (out_w, out_h) = (cfg.width.max(2) & !1, cfg.height.max(2) & !1);
    let mut hdr_test_frame: Option<std::path::PathBuf> = None;
    #[cfg(native_desktop)]
    let pw_transform = physical_output
        .as_ref()
        .and_then(|name| native_transform(&super::backend::primary().output_transform(name)?))
        .unwrap_or(0);
    #[cfg(native_desktop)]
    let try_native = native_nvenc_device(cfg.device.as_deref())
        && std::env::var_os("PICO_NATIVE_DESKTOP").is_none_or(|v| v != "0")
        && backend == EncoderBackend::Nvenc
        && (!cfg.bit_depth_10 || (cfg!(desktop_color_shader) && cfg.codec == VideoCodecType::KH265))
        && (package_type.legacy_dynamic || !hdr_test_mode())
        && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1);
    #[cfg(native_desktop)]
    let mut native_attempts = if try_native {
        if cfg.nvenc_vulkan_fallback && std::env::var_os("PICO_NATIVE_DMABUF").is_none_or(|v| v != "0") { 2 } else { 1 }
    } else { 0 };
    #[cfg(any(native_vpl, native_qsv, native_vaapi, native_vulkan_video))]
    let mut tried_non_nvenc_native = false;
    let mut tried_vaapi_gst = false;

    'pipeline_loop: while !*stop_rx.borrow() && stop_rx.has_changed().is_ok() {
        let pw = match vdisp_mgr.open_pipewire_source(&display_id).await {
            Some(src) => src,
            None if measuring || wayfire_monitor => return false,
            None => match std::env::var("PICO_PW_NODE")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
            {
                Some(node_id) => PipeWireSource {
                    physical_generation: None,
                    portal_fd_required: false,
                    node_id,
                    pw_fd: None,
                    crop: None,
                    capture_size: None,
                },
                None => {
                    warn!(display = %display_id, "{}", crate::i18n::tr("PipeWire source unavailable on pipeline launch", "启动管线时 PipeWire 采集源不可用"));
                    return fallback_screencopy && frame_index == start_index;
                }
            },
        };

        #[cfg(native_desktop)]
        if native_attempts > 0 && pw.crop.is_none_or(|c| c.is_empty()) {
            let dma = native_attempts == 2;
            native_attempts -= 1;
            info!(display = %display_id, dma, pad_right, transform = pw_transform, "{}", crate::i18n::tr("trying native PipeWire / NVENC desktop", "正在尝试原生 PipeWire / NVENC 桌面串流"));
            frame_index = super::native_desktop::run_source(
                super::native_desktop::Source::PipeWire(pw),
                cfg.clone(),
                sender.clone(),
                video_channel.clone(),
                package_type,
                stop_rx,
                keyframe_rx,
                frame_index,
                dma,
                pad_right,
                pw_transform,
            ).await;
            if *stop_rx.borrow() { return false; }
            // Native consumed its exclusive remote; reopen a fresh portal connection.
            continue;
        }
        #[cfg(any(native_vpl, native_qsv, native_vaapi, native_vulkan_video))]
        if !tried_non_nvenc_native
            && pw.crop.is_none_or(|c| c.is_empty())
            && std::env::var_os("PICO_NATIVE_DMABUF").is_none_or(|v| v != "0")
            && matches!(cfg.backend, EncoderBackend::Vpl | EncoderBackend::Qsv | EncoderBackend::Vaapi | EncoderBackend::Vulkan)
        {
            tried_non_nvenc_native = true;
            let rotation = physical_output
                .as_ref()
                .and_then(|name| native_transform(&super::backend::primary().output_transform(name)?))
                .unwrap_or(0);
            if rotation < 4 {
                let b = cfg.backend;
                let config = cfg.clone();
                let ch = video_channel.clone();
                let stop = stop_rx.clone();
                let s = sender.for_desktop_encoder(b, cfg.device.as_deref());
                let (rx_tx, rx_rx) = tokio::sync::oneshot::channel();
                let mut rx_moved = std::mem::replace(keyframe_rx, tokio::sync::mpsc::channel(1).1);
                let mut next = frame_index;
                let joined = tokio::task::spawn_blocking(move || {
                    let res = match b {
                        #[cfg(native_vpl)]
                        EncoderBackend::Vpl => super::native_vpl::run_pipewire(pw, &config, pad_right, rotation, s, ch, package_type, &stop, &mut rx_moved, &mut next),
                        #[cfg(native_qsv)]
                        EncoderBackend::Qsv => super::native_qsv::run_pipewire(pw, &config, pad_right, rotation, s, ch, package_type, &stop, &mut rx_moved, &mut next),
                        #[cfg(native_vaapi)]
                        EncoderBackend::Vaapi => super::native_vaapi::run_pipewire(pw, &config, pad_right, rotation, s, ch, package_type, &stop, &mut rx_moved, &mut next),
                        #[cfg(native_vulkan_video)]
                        EncoderBackend::Vulkan => super::native_vulkan_video::run_pipewire(pw, &config, pad_right, rotation, s, ch, package_type, &stop, &mut rx_moved, &mut next),
                        _ => Err(anyhow::anyhow!("native PipeWire backend unavailable")),
                    };
                    let _ = rx_tx.send(rx_moved);
                    (res, next)
                }).await;
                if let Ok(rx_back) = rx_rx.await {
                    *keyframe_rx = rx_back;
                }
                if let Ok((res, next_idx)) = joined {
                    frame_index = next_idx;
                    if *stop_rx.borrow() { return false; }
                    if res.is_ok() { return false; }
                    warn!(display = %display_id, backend = ?b, err = %res.unwrap_err(), "native PipeWire DMA-BUF encoder failed; falling back");
                }
                continue;
            }
        }
        let use_fd = pw.pw_fd.is_some() && (!skip_portal_fd || pw.portal_fd_required);
        let path_arg = format!("path={}", pw.node_id);
        // Never let WirePlumber link a different source (e.g. a USB capture card / webcam) when
        // the target node is gone: a stale portal node id must fail, not stream the wrong video.
        let no_fallback_arg =
            "stream-properties=props,node.dont-fallback=(boolean)true,node.dont-reconnect=(boolean)true"
                .to_string();

        // ---- FAST PATH: Single-process GStreamer PipeWire -> CUDA -> NVENC (zero CPU convert/scale!) ----
        if let Some(encoder) = direct_gst_nvenc {
            let active_sender = sender.for_desktop_encoder(EncoderBackend::Nvenc, cfg.device.as_deref());
            // videocrop works on system memory only, so cropped streams skip the GL path.
            let crop = pw.crop.filter(|c| !c.is_empty());
            let zero_copy = nv_zero_copy && crop.is_none();
            let input = if zero_copy {
                NvencInput::ZeroCopy
            } else if cuda_scale {
                NvencInput::CudaScale
            } else {
                NvencInput::CpuScale
            };
            // The 10.6.7 descriptor has no 10-bit codec field. Never send the
            // synthetic Main10 test chart to a legacy-profile peer.
            let hdr_test = !package_type.legacy_dynamic && hdr_test_mode() && cfg.codec == VideoCodecType::KH265;
            if hdr_test && hdr_test_frame.is_none() {
                let path =
                    std::env::temp_dir().join(format!("pico-hdr-test-{}.p010", std::process::id()));
                let frame = hdr_test_frame_p010(out_w, out_h);
                match std::fs::write(&path, frame) {
                    Ok(()) => hdr_test_frame = Some(path),
                    Err(e) => warn!("{}", crate::tr_fmt!("HDR test chart not written: {e}", "HDR 测试图写入失败：{e}")),
                }
            }
            let hdr_meta = if hdr_test && hdr_test_frame.is_some() {
                hdr_test_metadata()
            } else {
                None
            };
            let mut gst_args = if let (true, Some(frame)) = (hdr_test, hdr_test_frame.as_ref()) {
                warn!(display = %display_id, metadata = ?hdr_meta, "{}", crate::i18n::tr("HDR test mode: streaming a PQ / BT.2020 test chart instead of the desktop", "HDR 测试模式：正在串流 PQ / BT.2020 测试图而非桌面"));
                hdr_test_gst_args(
                    &frame.to_string_lossy(),
                    out_w,
                    out_h,
                    cfg.fps,
                    cfg.bitrate_kbps,
                    hdr_meta,
                )
            } else {
                nvenc_gst_args(&NvencPipeline {
                    node_id: pw.node_id,
                    portal_fd: use_fd,
                    input,
                    crop,
                    width: out_w,
                    height: out_h,
                    max_fps: cfg.fps,
                    bitrate_kbps: cfg.bitrate_kbps,
                    encoder,
                })
            };
            // Direct capture deliberately has no keepalive: an isolated edit
            // must be delimited by GDP, not by waiting for another picture.
            insert_gdp_framing(&mut gst_args);
            let bitrate_kbps = cfg.bitrate_kbps.clamp(4_000, crate::session::MAX_DESKTOP_BITRATE_KBPS);

            // Our helper instead of gst-launch-1.0: it takes keyframe requests on stdin.
            let mut gst_cmd = crate::desktop::gst_pipeline::command(&gst_args);
            gst_cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            die_with_parent(&mut gst_cmd);
            if use_fd && let Some(ref owned_fd) = pw.pw_fd {
                let raw_fd = owned_fd.as_raw_fd();
                unsafe {
                    gst_cmd.pre_exec(move || inherit_portal_fd(raw_fd));
                }
            }

            info!(
                display = %display_id,
                channel = video_channel.load(Ordering::Relaxed),
                pw_node = pw.node_id,
                use_portal_fd = use_fd,
                encoder = encoder.element,
                capture_size = ?pw.capture_size,
                encoded_size = %format!("{out_w}x{out_h}"),
                path = input.describe(),
                framed_output = true,
                max_fps = cfg.fps,
                bitrate_kbps,
                "{}",
                crate::i18n::tr("starting NVENC desktop stream", "正在启动 NVENC 桌面视频流")
            );

            let mut gst_child = match gst_cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("gst-launch-1.0 spawn failed; falling back to FFmpeg", "gst-launch-1.0 启动失败；回退到 FFmpeg"));
                    if fallback_screencopy && frame_index == start_index {
                        return true;
                    }
                    direct_gst_nvenc = None;
                    continue;
                }
            };
            drop(pw.pw_fd);

            let mut stdout = gst_child.stdout.take().unwrap();
            let mut control = gst_child.stdin.take();
            if let Some(stderr) = gst_child.stderr.take() {
                spawn_stderr_drain(stderr, "pipewire-nvenc-gst");
            }

            let mut framing_failed = false;
            let mut gdp = GdpFrames::default();
            let mut buf = vec![0u8; 64 * 1024];
            let mut frames_this_run: u64 = 0;
            let mut frames_sent: u64 = 0;
            let mut last_sent_ch: u8 = 0;
            let mut awaiting_initial_idr = true;
            let mut restart_for_keyframe = false;
            let mut pacing = FramePacing::default();
            let startup_timeout = tokio::time::sleep(STREAM_STALL_TIMEOUT);
            tokio::pin!(startup_timeout);

            loop {
                tokio::select! {
                    _ = &mut startup_timeout, if frames_this_run == 0 => {
                        framing_failed = true;
                        warn!(display = %display_id, "{}", crate::i18n::tr("GPU PipeWire startup stalled; trying fallback", "GPU PipeWire 启动超时；正在尝试备用路径"));
                        break;
                    }
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            info!(
                                display = %display_id,
                                channel = video_channel.load(Ordering::Relaxed),
                                frames = frames_this_run,
                                "{}",
                                crate::i18n::tr("stopping GPU PipeWire desktop video stream", "正在停止 GPU PipeWire 桌面视频流")
                            );
                            let _ = gst_child.kill().await;
                            break 'pipeline_loop;
                        }
                    }
                    Some(()) = keyframe_rx.recv() => {
                        // A newly started encoder already begins with a keyframe. Initial
                        // channel negotiation can arrive while the portal is still starting.
                        if frames_this_run != 0 && last_kf_restart.elapsed() >= Duration::from_millis(250) {
                            last_kf_restart = Instant::now();
                            let asked = match control.as_mut() {
                                Some(c) => matches!(tokio::time::timeout(Duration::from_millis(100), c.write_all(b"k")).await, Ok(Ok(()))),
                                None => false,
                            };
                            if asked {
                                info!(display = %display_id, "keyframe requested -> forcing an IDR");
                            } else {
                                warn!(display = %display_id, "keyframe requested; encoder control closed -> restarting GPU PipeWire encoder");
                                restart_for_keyframe = true;
                                break;
                            }
                        }
                    }
                    res = stdout.read(&mut buf) => {
                        match res {
                            Ok(0) => {
                                warn!(display = %display_id, encoder = encoder.element, frames = frames_this_run, use_portal_fd = use_fd, "{}", crate::i18n::tr("GPU PipeWire stream EOF", "GPU PipeWire 流已结束 (EOF)"));
                                break;
                            }
                            Ok(n) => {
                                let frames = match gdp.push(&buf[..n]) {
                                    Ok(frames) => frames,
                                    Err(e) => {
                                        warn!(display = %display_id, "GPU PipeWire frame reader: {e}");
                                        framing_failed = true;
                                        break;
                                    }
                                };
                                for au in frames {
                                    let au = strip_leading_aud(cfg.codec, au);
                                    let au = match hdr_meta {
                                        Some(m) => insert_hevc_cll_sei(au, m.max_cll, m.max_fall),
                                        None => au,
                                    };
                                    let bytes = au.len();
                                    emit_desktop_au(
                                        au,
                                        cfg.codec,
                                        cfg.fps,
                                        package_type,
                                        &mut frame_index,
                                        &mut frames_this_run,
                                        &mut frames_sent,
                                        &video_channel,
                                        &active_sender,
                                        &mut last_sent_ch,
                                        &mut awaiting_initial_idr,
                                        &display_id,
                                        Some(crate::i18n::tr("first GPU PipeWire desktop video frame transmitted to HMD", "已向头显发送首帧 GPU PipeWire 桌面视频帧")),
                                    );
                                    pacing.frame(bytes, &display_id);
                                }
                            }
                            Err(e) => {
                                warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("GPU PipeWire read error", "GPU PipeWire 读取错误"));
                                break;
                            }
                        }
                    }
                }
            }

            let _ = gst_child.kill().await;
            if *stop_rx.borrow() || stop_rx.has_changed().is_err() { return false; }
            if restart_for_keyframe {
                continue;
            }
            if frames_this_run == 0
                && wayfire_monitor
                && portal_reopens == 0
                && !measuring
                && !*stop_rx.borrow()
            {
                portal_reopens += 1;
                vdisp_mgr.invalidate_wayfire_capture(&display_id, pw.node_id).await;
                continue;
            }
            if framing_failed || frames_this_run == 0 {
                if zero_copy && !framing_failed {
                    // A DMA import failure can still use GDP with CPU input.
                    nv_zero_copy = false;
                    continue;
                }
                // Re-open the exclusive portal and switch permanently to the
                // paced NV12 + length-framed FFmpeg path for this stream.
                warn!(display = %display_id, "GPU PipeWire framing unavailable; using PipeWire -> FFmpeg");
                direct_gst_nvenc = None;
                skip_portal_fd = false;
                continue;
            }
            if reconnect.should_retry(stop_rx, &display_id).await {
                continue;
            }
            break;
        }

        // ---- FAST PATH 2: Single-process GStreamer PipeWire DMA-BUF -> vapostproc -> va*enc -> gdppay ----
        let vaapi_gst_el = if !tried_vaapi_gst
            && backend == EncoderBackend::Vaapi
            && direct_gst_nvenc.is_none()
            && pw.crop.is_none_or(|c| c.is_empty())
            && !cfg.bit_depth_10
            && gst_element_available("vapostproc")
            && gst_element_available("gdppay")
        {
            match cfg.codec {
                VideoCodecType::KH264 if gst_element_available("vah264lpenc") => Some(true),
                VideoCodecType::KH264 if gst_element_available("vah264enc") => Some(false),
                VideoCodecType::KH265 if gst_element_available("vah265lpenc") => Some(true),
                VideoCodecType::KH265 if gst_element_available("vah265enc") => Some(false),
                _ => None,
            }
        } else {
            None
        };
        if let Some(lp) = vaapi_gst_el
            && let Some(va_args) = vaapi_gst_args(
                pw.node_id, use_fd, out_w, out_h, cfg.fps, cfg.bitrate_kbps, cfg.codec, lp,
            )
        {
            tried_vaapi_gst = true;
            let active_sender = sender.for_desktop_encoder(EncoderBackend::Vaapi, cfg.device.as_deref());
            let mut gst_cmd = crate::desktop::gst_pipeline::command(&va_args);
            gst_cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
            die_with_parent(&mut gst_cmd);
            if use_fd && let Some(ref owned_fd) = pw.pw_fd {
                let raw_fd = owned_fd.as_raw_fd();
                unsafe { gst_cmd.pre_exec(move || inherit_portal_fd(raw_fd)); }
            }
            if let Ok(mut gst_child) = gst_cmd.spawn() {
                drop(pw.pw_fd);
                let mut stdout = gst_child.stdout.take().unwrap();
                let mut control = gst_child.stdin.take();
                if let Some(stderr) = gst_child.stderr.take() {
                    spawn_stderr_drain(stderr, "pipewire-vaapi-gst");
                }
                let mut gdp = GdpFrames::default();
                let mut buf = vec![0u8; 64 * 1024];
                let mut frames_this_run: u64 = 0;
                let mut frames_sent: u64 = 0;
                let mut last_sent_ch: u8 = 0;
                let mut awaiting_initial_idr = true;
                let startup_timeout = tokio::time::sleep(STREAM_STALL_TIMEOUT);
                tokio::pin!(startup_timeout);
                loop {
                    tokio::select! {
                        _ = &mut startup_timeout, if frames_this_run == 0 => break,
                        res = stop_rx.changed() => {
                            if res.is_err() || *stop_rx.borrow() {
                                let _ = gst_child.kill().await;
                                break 'pipeline_loop;
                            }
                        }
                        Some(()) = keyframe_rx.recv() => {
                            if let Some(c) = control.as_mut() {
                                let _ = c.write_all(b"k").await;
                            }
                        }
                        res = stdout.read(&mut buf) => {
                            match res {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let Ok(frames) = gdp.push(&buf[..n]) else { break; };
                                    for au in frames {
                                        let au = strip_leading_aud(cfg.codec, au);
                                        emit_desktop_au(
                                            au, cfg.codec, cfg.fps, package_type,
                                            &mut frame_index, &mut frames_this_run, &mut frames_sent,
                                            &video_channel, &active_sender, &mut last_sent_ch,
                                            &mut awaiting_initial_idr, &display_id,
                                            Some("first GStreamer VA-API DMA-BUF desktop frame sent"),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                let _ = gst_child.kill().await;
                if *stop_rx.borrow() || stop_rx.has_changed().is_err() { return false; }
                if frames_this_run > 0 && reconnect.should_retry(stop_rx, &display_id).await {
                    tried_vaapi_gst = false;
                    continue;
                }
            } else {
                drop(pw.pw_fd);
            }
            continue;
        }

        // ---- FALLBACK PATH: PipeWire (GStreamer) -> FFmpeg (VA-API / Software / AV1) ----
        // Exactly the size the headset was told (see `align_stream_size`).
        let enc_w = cfg.width.max(320) & !1;
        let enc_h = cfg.height.max(240) & !1;
        let (src_w, src_h) = pw.capture_size.unwrap_or((enc_w, enc_h));
        let rotation = rotation_of(&physical_output);
        let gst_caps = format!("video/x-raw,format=NV12,width={enc_w},height={enc_h}");

        let mut gst_args: Vec<String> = vec!["-q".into(), "pipewiresrc".into()];
        if use_fd {
            gst_args.push("fd=3".into());
        }
        gst_args.extend([
            path_arg,
            no_fallback_arg,
            "do-timestamp=true".into(),
            format!("keepalive-time={}", (1000 / cfg.fps.max(1)).max(1)),
            // Keep the same PipeWire buffer floor as the NVENC pipeline above: KWin needs
            // at least two negotiated buffers (max-buffers=1 fails with EINVAL).
            "max-buffers=2".into(),
            "!".into(),
            pipewire_input_caps(import_dmabuf, cfg.fps),
            "!".into(),
            "queue".into(),
            "max-size-buffers=1".into(),
            "max-size-time=0".into(),
            "max-size-bytes=0".into(),
            "leaky=downstream".into(),
        ]);
        let gl_ready = gst_element_available("glupload")
            && gst_element_available("glcolorconvert")
            && gst_element_available("glcolorscale")
            && gst_element_available("gldownload");
        // When GL scaling is available it imports directly; only a CPU crop
        // or the software scaler needs an intermediate readback.
        if import_dmabuf && (!gl_ready || pw.crop.as_ref().is_some_and(|c| !c.is_empty())) {
            // Some compositors advertise only DMA-BUF. Import their native
            // buffers with GL before the system-memory crop/convert pipeline.
            gst_args.extend(
                [
                    "!",
                    "glupload",
                    "!",
                    "glcolorconvert",
                    "!",
                    "video/x-raw(memory:GLMemory),format=RGBA",
                    "!",
                    "gldownload",
                    "!",
                    "video/x-raw,format=RGBA",
                ]
                .map(String::from),
            );
        }
        if let Some(crop) = pw.crop.filter(|c| !c.is_empty()) {
            gst_args.extend([
                "!".into(),
                "videocrop".into(),
                format!("left={}", crop.left),
                format!("top={}", crop.top),
                format!("right={}", crop.right),
                format!("bottom={}", crop.bottom),
            ]);
        }
        // Rotate and scale on the GPU. The compositor delivers the output in its own physical
        // orientation; a portrait output (niri transform 90/270) would otherwise reach the
        // headset unrotated *and* be downscaled on the CPU, which is what made the stream
        // feel both wrong and slower than the physical panel. `glvideoflip` takes the numeric
        // enum (1 = clockwise, 2 = 180, 3 = counter-clockwise) and only accepts RGBA, hence
        // the RGBA caps around it; NV12 is produced at the very end.
        // Only use the GL chain when the elements really exist: otherwise a missing
        // glcolorscale/glvideoflip would break the whole fallback instead of merely being slow.
        let dir = rotation
            .and_then(OutputTransform::gl_video_direction)
            .filter(|_| gst_element_available("glvideoflip"));
        if !gl_ready {
            gst_args.extend([
                "!".into(),
                "videoconvert".into(),
                "n-threads=4".into(),
                "!".into(),
                "videoscale".into(),
                "n-threads=4".into(),
                "add-borders=false".into(),
                "!".into(),
                gst_caps,
            ]);
        } else {
            gst_args.extend([
                "!".into(),
                "glupload".into(),
                "!".into(),
                "glcolorconvert".into(),
            ]);
            if let Some(dir) = dir {
                // Rotate at the panel's own size: the compositor hands over the output in its
                // physical orientation, so a portrait panel must be turned before the final
                // scale or the geometry gets squashed. `glvideoflip` only takes RGBA.
                gst_args.extend([
                    "!".into(),
                    "glcolorscale".into(),
                    "!".into(),
                    format!(
                        "video/x-raw(memory:GLMemory),format=RGBA,width={src_w},height={src_h}"
                    ),
                    "!".into(),
                    "glvideoflip".into(),
                    format!("video-direction={dir}"),
                ]);
            }
            gst_args.extend([
                "!".into(),
                "glcolorscale".into(),
                "!".into(),
                format!("video/x-raw(memory:GLMemory),format=RGBA,width={enc_w},height={enc_h}"),
                "!".into(),
                "glcolorconvert".into(),
                "!".into(),
                "gldownload".into(),
                "!".into(),
                gst_caps,
            ]);
        }
        gst_args.extend(["!".into(), "fdsink".into(), "fd=1".into(), "sync=false".into()]);

        let mut gst_cmd = Command::new("gst-launch-1.0");
        gst_cmd
            .args(&gst_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        die_with_parent(&mut gst_cmd);
        if use_fd && let Some(ref owned_fd) = pw.pw_fd {
            let raw_fd = owned_fd.as_raw_fd();
            // SAFETY: only async-signal-safe dup2/fcntl operations in the child.
            unsafe {
                gst_cmd.pre_exec(move || inherit_portal_fd(raw_fd));
            }
        }

        let mut gst_child = match gst_cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("gst-launch-1.0 unavailable", "gst-launch-1.0 不可用"));
                return false;
            }
        };
        // Drop parent's copy of the exclusive PipeWire remote fd now that the child inherited fd 3.
        drop(pw.pw_fd);

        if let Some(stderr) = gst_child.stderr.take() {
            spawn_stderr_drain(stderr, "pipewire-gst");
        }
        let gst_stdout_std: Stdio =
            match gst_child.stdout.take().and_then(|s| s.into_owned_fd().ok()) {
                Some(fd) => Stdio::from(fd),
                None => {
                    let _ = gst_child.kill().await;
                    warn!(display = %display_id, "{}", crate::i18n::tr("failed to convert gst-launch stdout to raw fd", "将 gst-launch 标准输出转换为原始 fd 失败"));
                    return false;
                }
            };

        let mut ff_cfg = cfg.clone();
        ff_cfg.width = enc_w;
        ff_cfg.height = enc_h;
        let (enc_name, ff_args, mut splitter) = pipewire_encoder(&ff_cfg, backend);

        info!(
            display = %display_id,
            channel = video_channel.load(Ordering::Relaxed),
            pw_node = pw.node_id,
            use_portal_fd = use_fd,
            encoder = enc_name,
            width = enc_w,
            height = enc_h,
            fps = cfg.fps,
            bitrate_kbps = cfg.bitrate_kbps,
            "{}",
            crate::i18n::tr("starting PipeWire -> FFmpeg desktop video stream", "正在启动 PipeWire -> FFmpeg 桌面视频流")
        );

        let active_sender = sender.for_desktop_encoder(backend, ff_cfg.device.as_deref());
        let mut ff_cmd = ff_cfg.ffmpeg_command();
        ff_cmd
            .args(&ff_args)
            .stdin(gst_stdout_std)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        die_with_parent(&mut ff_cmd);
        let mut ff_child = match ff_cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = gst_child.kill().await;
                if !measuring && backend != EncoderBackend::Software {
                    warn!(display = %display_id, encoder = enc_name, err = %e, "{}", crate::i18n::tr("ffmpeg spawn failed; falling back to software", "ffmpeg 启动失败；回退到软件编码"));
                    backend = EncoderBackend::Software;
                    continue;
                }
                warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("ffmpeg unavailable", "ffmpeg 不可用"));
                return false;
            }
        };

        let mut stdout = ff_child.stdout.take().unwrap();
        if let Some(stderr) = ff_child.stderr.take() {
            spawn_stderr_drain(stderr, "desktop-pw-ffmpeg");
        }

        let mut aus = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut frames_this_run: u64 = 0;
        let mut frames_sent: u64 = 0;
        let mut last_sent_ch: u8 = 0;
        let mut awaiting_initial_idr = true;
        let mut restart_for_keyframe = false;
        let startup_timeout = tokio::time::sleep(STREAM_STALL_TIMEOUT);
        tokio::pin!(startup_timeout);

        loop {
            tokio::select! {
                _ = &mut startup_timeout, if frames_this_run == 0 => {
                    warn!(%display_id, "PipeWire -> FFmpeg startup stalled");
                    break;
                }
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        info!(
                            display = %display_id,
                            channel = video_channel.load(Ordering::Relaxed),
                            frames = frames_this_run,
                            "{}",
                            crate::i18n::tr("stopping PipeWire desktop video stream", "正在停止 PipeWire 桌面视频流")
                        );
                        let _ = ff_child.kill().await;
                        let _ = gst_child.kill().await;
                        break 'pipeline_loop;
                    }
                }
                Some(()) = keyframe_rx.recv() => {
                    if frames_this_run != 0 && last_kf_restart.elapsed() >= Duration::from_millis(250) {
                        last_kf_restart = Instant::now();
                        debug!(display = %display_id, "{}", crate::i18n::tr("keyframe requested -> restarting PipeWire encoder for immediate IDR", "收到关键帧请求；正在重启 PipeWire 编码器以立即生成 IDR"));
                        restart_for_keyframe = true;
                        break;
                    }
                }
                res = stdout.read(&mut buf) => {
                    match res {
                        Ok(0) => {
                            warn!(display = %display_id, encoder = enc_name, frames = frames_this_run, use_portal_fd = use_fd, "{}", crate::i18n::tr("PipeWire desktop ffmpeg EOF", "PipeWire 桌面 ffmpeg 流已结束 (EOF)"));
                            break;
                        }
                        Ok(n) => {
                            if let Err(e) = splitter.push(&buf[..n], &mut aus) {
                                warn!(%display_id, "desktop frame reader: {e}");
                                break;
                            }
                            for au in aus.drain(..) {
                                emit_desktop_au(
                                    au,
                                    cfg.codec,
                                    cfg.fps,
                                    package_type,
                                    &mut frame_index,
                                    &mut frames_this_run,
                                    &mut frames_sent,
                                    &video_channel,
                                    &active_sender,
                                    &mut last_sent_ch,
                                    &mut awaiting_initial_idr,
                                    &display_id,
                                    Some(crate::i18n::tr("first PipeWire desktop video frame transmitted to HMD", "已向头显发送首帧 PipeWire 桌面视频帧")),
                                );
                            }
                        }
                        Err(e) => {
                            warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("PipeWire desktop ffmpeg read error", "PipeWire 桌面 ffmpeg 读取错误"));
                            break;
                        }
                    }
                }
            }
        }

        let _ = ff_child.kill().await;
        let _ = gst_child.kill().await;

        if *stop_rx.borrow() || stop_rx.has_changed().is_err() { return false; }
        if restart_for_keyframe {
            continue;
        }
        if frames_this_run == 0
            && !measuring && !import_dmabuf
            && !*stop_rx.borrow()
            && ["glupload", "glcolorconvert", "gldownload"]
                .into_iter()
                .all(gst_element_available)
        {
            warn!(display = %display_id, "PipeWire capture produced 0 frames; retrying with GL DMA-BUF import");
            import_dmabuf = true;
            continue;
        }
        if frames_this_run == 0
            && wayfire_monitor
            && portal_reopens == 0
            && !measuring
            && !*stop_rx.borrow()
        {
            portal_reopens += 1;
            vdisp_mgr.invalidate_wayfire_capture(&display_id, pw.node_id).await;
            continue;
        }
        if frames_this_run == 0
            && use_fd
            && portal_reopens == 0
            && !measuring && let Some(generation) = pw.physical_generation
        {
            portal_reopens += 1;
            warn!(display = %display_id, "PipeWire capture with portal fd=3 produced 0 frames; re-opening ScreenCast session");
            vdisp_mgr.reopen_physical(generation).await;
            continue;
        }
        if frames_this_run == 0 && use_fd && !measuring && !pw.portal_fd_required {
            warn!(
                display = %display_id,
                "{}",
                crate::i18n::tr("PipeWire capture with portal fd=3 produced 0 frames; retrying direct PipeWire socket", "使用门户 fd=3 的 PipeWire 采集未输出帧；重试直连 PipeWire 套接字")
            );
            skip_portal_fd = true;
            continue;
        }
        if !measuring && frames_this_run == 0 && backend != EncoderBackend::Software {
            warn!(
                display = %display_id,
                encoder = enc_name,
                "{}",
                crate::i18n::tr("PipeWire hardware encoder produced 0 frames; falling back to software encoder", "PipeWire 硬件编码器未输出帧；回退到软件编码器")
            );
            backend = EncoderBackend::Software;
            continue;
        }
        if frames_this_run == 0 && fallback_screencopy && frame_index == start_index { return true; }
        if frames_this_run > 0 && reconnect.should_retry(stop_rx, &display_id).await {
            continue;
        }
        break;
    }
    false
}

// Input is raw NV12 with a known size. FFmpeg's "nobuffer" discards
// the first probed picture, which may be the only desktop update.
fn pipewire_encoder(cfg: &VideoEncoderConfig, backend: EncoderBackend) -> (&'static str, Vec<String>, EncoderPipe) {
    let (enc_name, pre_input, mut post_input) = build_ffmpeg_encoder_args(cfg, backend, None);
    let mut ff_args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-flags".into(),
        "low_delay".into(),
        "-probesize".into(),
        "32".into(),
        "-analyzeduration".into(),
        "0".into(),
    ];
    ff_args.extend(pre_input);
    ff_args.extend([
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "nv12".into(),
        "-s".into(),
        format!("{}x{}", cfg.width, cfg.height),
        "-framerate".into(),
        cfg.fps.to_string(),
        "-i".into(),
        "pipe:0".into(),
    ]);
    let splitter = EncoderPipe::new(cfg.codec, Some(&mut post_input));
    ff_args.extend(post_input);
    (enc_name, ff_args, splitter)
}

fn insert_gdp_framing(args: &mut Vec<String>) {
    // HDR and low-latency pipelines have different numbers of sink properties.
    let sink = args.iter().rposition(|arg| arg == "fdsink").expect("encoded stdout sink");
    args.splice(sink..sink, ["gdppay", "crc-header=false", "!"].map(String::from));
}

fn pipewire_input_caps(import_dmabuf: bool, fps: u32) -> String {
    let memory = if import_dmabuf { "(memory:DMABuf)" } else { "" };
    format!("video/x-raw{memory},max-framerate={fps}/1")
}

/// A stream that was delivering frames and then ended (EOF or a read error) without being
/// stopped: its PipeWire node went away, e.g. the physical-monitor ScreenCast session was
/// re-opened for another display or KWin restarted the stream. Open the source again (it
/// resolves the current node) instead of leaving the headset on a frozen picture, at most a
/// few times a minute.
struct Reconnect {
    recent: std::collections::VecDeque<Instant>,
}

impl Reconnect {
    const WINDOW: Duration = Duration::from_secs(60);
    const MAX_PER_WINDOW: usize = 5;

    fn new() -> Self {
        Self {
            recent: std::collections::VecDeque::new(),
        }
    }

    async fn should_retry(&mut self, stop_rx: &mut watch::Receiver<bool>, display_id: &str) -> bool {
        if *stop_rx.borrow() {
            return false;
        }
        let now = Instant::now();
        while self
            .recent
            .front()
            .is_some_and(|t| now.duration_since(*t) > Self::WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= Self::MAX_PER_WINDOW {
            warn!(display = %display_id, "PipeWire desktop stream keeps ending; giving up");
            return false;
        }
        self.recent.push_back(now);
        warn!(display = %display_id, "PipeWire desktop stream ended; reconnecting");
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(300)) => !*stop_rx.borrow() && stop_rx.has_changed().is_ok(),
            _ = stop_rx.changed() => false,
        }
    }
}

#[cfg(test)]
mod direct_screencopy_tests {
    #[test]
    fn portal_fd_survives_exec_even_when_already_three() {
        use std::os::unix::process::CommandExt;
        use std::os::fd::AsRawFd;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, b"portal").unwrap();
        let input = file.reopen().unwrap();
        let fd = input.as_raw_fd();
        let mut cmd = std::process::Command::new("cat");
        cmd.arg("/proc/self/fd/3");
        // Mimic a CLOEXEC portal descriptor already numbered 3 in the child.
        unsafe {
            cmd.pre_exec(move || {
                super::inherit_portal_fd(fd)?;
                if libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                super::inherit_portal_fd(3)
            });
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"portal");
    }

    #[test]
    fn desktop_recovery_timeout_covers_one_gop_and_is_bounded() {
        assert_eq!(super::desktop_idr_recovery_timeout(60, 60), std::time::Duration::from_millis(1250));
        assert_eq!(super::desktop_idr_recovery_timeout(45, 90), std::time::Duration::from_millis(750));
        assert_eq!(super::desktop_idr_recovery_timeout(u32::MAX, 0), std::time::Duration::from_secs(2));
    }

    #[test]
    fn pipewire_retry_negotiates_dmabuf_without_changing_pacing() {
        assert_eq!(super::pipewire_input_caps(false, 165), "video/x-raw,max-framerate=165/1");
        assert_eq!(super::pipewire_input_caps(true, 165), "video/x-raw(memory:DMABuf),max-framerate=165/1");
    }

    #[tokio::test]
    async fn pipewire_reconnect_stops_on_watch_close_or_budget_exhaustion() {
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let mut reconnect = super::Reconnect::new();
        reconnect.recent.extend([std::time::Instant::now(); super::Reconnect::MAX_PER_WINDOW]);
        assert!(!reconnect.should_retry(&mut rx, "test").await);
        reconnect.recent.clear();
        drop(tx);
        assert!(!reconnect.should_retry(&mut rx, "test").await);
    }

    use super::*;
    use crate::media::encoder::VideoFrameSplitter;

    #[cfg(native_qsv)]
    #[tokio::test]
    async fn qsv_output_loss_unknown_then_absent_does_not_start_external_encoder() {
        use crate::desktop::{native_qsv::OutputUnknown, native_screencopy::OutputUnavailable};
        use std::sync::atomic::AtomicUsize;
        let (_quit, mut stop) = watch::channel(false);
        let peer = PeerSender::new(mpsc::channel(1).0, mpsc::channel(1).0, "test".into(), false);
        let probes = Arc::new(AtomicUsize::new(0));
        let count = probes.clone();
        let result = run_qsv_until_fallback(
            "test", &peer, &AtomicU8::new(3), &mut stop, mpsc::channel(1).1, 12, move |_, index| {
                assert_eq!(*index, 12);
                match count.fetch_add(1, Ordering::Relaxed) {
                    0 => Err(anyhow::anyhow!("IPC error").context(OutputUnknown)),
                    1 => Err(OutputUnavailable.into()),
                    _ => anyhow::bail!("output present; genuine encoder error"),
                }
            },
        ).await;
        assert_eq!(probes.load(Ordering::Relaxed), 3);
        assert_eq!(result.unwrap().1, 12);
    }

    #[cfg(native_qsv)]
    #[tokio::test]
    async fn qsv_output_loss_resumes_same_stream_then_allows_encoder_fallback() {
        use crate::desktop::native_screencopy::OutputUnavailable;
        use crate::transport::tcp::DesktopEncoderObservation;
        let format = VideoPacketFormat { kind: PackageType::KDynamic, legacy_dynamic: true };
        let (tx, mut rx) = mpsc::channel(4);
        let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false)
            .observing_desktop_encoder(DesktopEncoderObservation::new(format));
        let worker = peer.clone();
        let (_quit, mut stop) = watch::channel(false);
        let (force, requests) = mpsc::channel(1);
        force.send(()).await.unwrap();
        let (mut requests, next) = run_qsv_until_fallback(
            "test", &peer, &AtomicU8::new(3), &mut stop, requests, 1, move |_, index| {
                let tx = worker.for_desktop_encoder(EncoderBackend::Qsv, None);
                let packet = Bytes::copy_from_slice(&index.to_be_bytes());
                if *index == 1 {
                    assert!(tx.try_send_native_desktop_frame(3, packet, true, 90));
                    *index += 1;
                    return Err(OutputUnavailable.into());
                }
                assert!(!tx.try_send_native_desktop_frame(3, packet.clone(), false, 90));
                assert!(tx.try_send_native_desktop_frame(3, packet, true, 90));
                *index += 1;
                anyhow::bail!("independent encoder error")
            },
        ).await.unwrap();
        assert_eq!(next, 3);
        assert!(requests.try_recv().is_ok());
        for n in 1..=2_u32 {
            let packet = rx.try_recv().unwrap();
            assert_eq!(packet.channel, 3);
            assert_eq!(packet.payload[..], n.to_be_bytes());
        }
    }

    #[cfg(native_qsv)]
    #[tokio::test]
    async fn qsv_output_loss_stop_cancels_backoff_without_fallback() {
        let (quit, mut stop) = watch::channel(false);
        let peer = PeerSender::new(mpsc::channel(1).0, mpsc::channel(1).0, "test".into(), false);
        let (notify, mut started) = mpsc::channel(1);
        let ch = AtomicU8::new(3);
        let retry = run_qsv_until_fallback(
            "test", &peer, &ch, &mut stop, mpsc::channel(1).1, 1, move |_, _| {
                notify.try_send(()).unwrap();
                Err(super::super::native_screencopy::OutputUnavailable.into())
            },
        );
        let (result, ()) = tokio::join!(retry, async {
            started.recv().await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            quit.send(true).unwrap();
        });
        assert!(result.is_none());
        assert!(started.try_recv().is_err());
    }

    #[test]
    fn desktop_restart_raw_requires_a_codec_specific_sync_picture() {
        use crate::transport::tcp::DesktopEncoderObservation;
        let format = VideoPacketFormat { kind: PackageType::KRaw, legacy_dynamic: false };
        let (tx, mut rx) = mpsc::channel(4);
        let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
        let cases: [(VideoCodecType, &[u8], &[u8]); 3] = [
            (VideoCodecType::KAv1, &[0x12, 0, 0x32, 1, 0x30],
                &[0x12, 0, 0x0a, 2, 0, 0, 0x32, 2, 0x14, 0]),
            (VideoCodecType::KH264, &[0, 0, 1, 0x41, 1], &[0, 0, 1, 0x65, 1]),
            (VideoCodecType::KH265, &[0, 0, 1, 0x02, 1], &[0, 0, 1, 0x26, 1]),
        ];
        for (codec, inter, key) in cases {
            let old = DesktopEncoderObservation::new(format);
            let sender = peer.observing_desktop_encoder(peer.restart_desktop_encoder(&old, 7));
            let (mut index, mut aus, mut sent, mut last, mut wait) = (1, 0, 0, 0, true);
            for au in [inter, key, inter] {
                emit_desktop_au(
                    Bytes::copy_from_slice(au), codec, 60, format, &mut index,
                    &mut aus, &mut sent, &AtomicU8::new(7), &sender, &mut last,
                    &mut wait, "test", None,
                );
            }
            assert_eq!(sent, 2, "{codec:?}");
            assert_eq!(rx.try_recv().unwrap().payload.as_ref(), key);
            assert_eq!(rx.try_recv().unwrap().payload.as_ref(), inter);
            assert!(rx.try_recv().is_err());
        }
        for malformed in [&[0x0a, 1, 0][..], &[0x32, 2, 0x10], &[0x32, 1, 0x80],
            &[0x32, 0x80], &[0x32, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80]]
        {
            assert!(!is_desktop_keyframe_au(VideoCodecType::KAv1, malformed));
        }
    }

    #[test]
    fn live_meter_counts_complete_ivf_frames_without_annex_b_start_codes() {
        let mut ivf = vec![0u8; 32];
        ivf[..4].copy_from_slice(b"DKIF");
        let obu = [0x12, 0x00, 0x32, 0x01, 0x10];
        ivf.extend_from_slice(&(obu.len() as u32).to_le_bytes());
        ivf.extend_from_slice(&[0; 8]);
        ivf.extend_from_slice(&obu);
        let mut splitter = VideoFrameSplitter::new(VideoCodecType::KAv1);
        assert!(splitter.push(&ivf[..45]).is_empty());
        let mut frames = splitter.push(&ivf[45..]);
        assert_eq!(frames.len(), 1);
        let sink = PeerSender::benchmark_sink((0, 0));
        let (mut index, mut aus, mut sent, mut last, mut wait) = (1, 0, 0, 0, true);
        emit_desktop_au(
            frames.pop().unwrap(), VideoCodecType::KAv1, 60,
            crate::session::ServerConfig::default().media_package(None),
            &mut index, &mut aus, &mut sent, &AtomicU8::new(1), &sink, &mut last,
            &mut wait, "local", None,
        );
        assert_eq!(sink.video_counts(1), (1, obu.len() as u64));
        assert_eq!((index, aus, sent), (2, 1, 1));
    }

    #[test]
    fn main10_never_benchmarks_the_eight_bit_gstreamer_pipeline() {
        let cfg = VideoEncoderConfig {
            codec: VideoCodecType::KH265,
            backend: EncoderBackend::Nvenc,
            ..Default::default()
        };
        assert!(supports_gst_nvenc(&cfg, cfg.backend, true));
        let cfg = VideoEncoderConfig { bit_depth_10: true, ..cfg };
        assert!(!supports_gst_nvenc(&cfg, cfg.backend, true));
        let (_, _, args) = build_ffmpeg_encoder_args(&cfg, cfg.backend, None);
        assert!(args.windows(2).any(|w| w == ["-pix_fmt", "p010le"]));
        assert!(args.windows(2).any(|w| w == ["-profile:v", "main10"]));
    }

    #[test]
    fn niri_gpu_route_preserves_virtual_and_padded_output_geometry() {
        let cfg = VideoEncoderConfig {
            codec: VideoCodecType::KH265,
            ..Default::default()
        };
        assert!(niri_gpu_candidate(true, false, 0, &cfg));
        assert!(!niri_gpu_candidate(false, false, 0, &cfg));
        assert!(!niri_gpu_candidate(true, true, 0, &cfg));
        assert!(!niri_gpu_candidate(true, false, 16, &cfg));
        let hdr = VideoEncoderConfig { bit_depth_10: true, ..cfg };
        assert!(!niri_gpu_candidate(true, false, 0, &hdr));
    }

    #[test]
    fn dmabuf_pipeline_uses_only_gpu_filters_and_the_compositors_device() {
        let cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            ..Default::default()
        };
        for (name, size, rotate) in [
            ("Normal", "900:h=1440", ""),
            ("90", "1440:h=900", ",transpose_vaapi=dir=clock"),
            ("180", "900:h=1440", ",transpose_vaapi=dir=reversal"),
        ] {
            let args = dmabuf_args(&cfg, "DP-1", OutputTransform::parse(name).unwrap(), true);
            assert!(args.contains(&format!(
                "scale_vaapi=w={size}:format=nv12:mode=fast{rotate}"
            )));
            assert!(args.contains(&"h264_vaapi".into()));
            assert!(args.windows(2).any(|p| p == ["-p", "low_power=1"]));
            assert!(args.windows(2).any(|p| p == ["-p", "rc_mode=CBR"]));
            assert!(args.windows(2).any(|p| p == ["-p", "g=30"]));
            assert!(
                !args
                    .iter()
                    .any(|s| matches!(s.as_str(), "-d" | "--no-dmabuf")
                        || s.contains("hwupload")
                        || s.contains("hwdownload"))
            );
        }
        assert!(OutputTransform::parse("unknown").is_none());
    }

    #[test]
    fn dmabuf_args_support_explicit_device_p010_and_av1() {
        let hevc10 = VideoEncoderConfig {
            width: 1920,
            height: 1080,
            codec: VideoCodecType::KH265,
            bit_depth_10: true,
            device: Some("/dev/dri/renderD128".into()),
            backend: EncoderBackend::Vaapi,
            ..Default::default()
        };
        let args10 = dmabuf_args(&hevc10, "eDP-1", OutputTransform::parse("Normal").unwrap(), true);
        assert!(args10.contains(&"scale_vaapi=w=1920:h=1080:format=p010:mode=fast".into()));
        assert!(args10.windows(2).any(|p| p == ["-d", "/dev/dri/renderD128"]));
        assert!(args10.windows(2).any(|p| p == ["-p", "profile=main10"]));
        assert!(args10.windows(2).any(|p| p == ["-p", "low_power=1"]));
        assert!(args10.contains(&"hevc_vaapi".into()));

        let av1 = VideoEncoderConfig {
            width: 1920,
            height: 1080,
            codec: VideoCodecType::KAv1,
            device: Some("/dev/dri/renderD128".into()),
            backend: EncoderBackend::Vaapi,
            ..Default::default()
        };
        let args_av1 = dmabuf_args(&av1, "eDP-1", OutputTransform::parse("Normal").unwrap(), true);
        assert!(args_av1.contains(&"av1_vaapi".into()));
        assert!(args_av1.windows(2).any(|p| p == ["-m", "ivf"]));
        assert!(args_av1.windows(2).any(|p| p == ["-d", "/dev/dri/renderD128"]));
        assert!(!args_av1.windows(2).any(|p| p == ["-p", "low_power=1"]));
        assert!(!vaapi_dmabuf_device_eligible(Some("GPU-00000000-0000-0000-0000-000000000000")));
        assert!(vaapi_dmabuf_device_eligible(None));
    }

    #[test]
    fn vaapi_gst_args_stay_zero_copy_on_dmabuf() {
        let h265 = vaapi_gst_args(42, true, 1920, 1080, 60, 20_000, VideoCodecType::KH265, true).unwrap();
        assert!(h265.contains(&"video/x-raw(memory:DMABuf),max-framerate=60/1".into()));
        assert!(h265.contains(&"vapostproc".into()));
        assert!(h265.contains(&"vah265lpenc".into()));
        assert!(h265.contains(&"gdppay".into()));
        assert!(!h265.iter().any(|s| s.contains("gldownload") || s.contains("hwupload")));
        assert!(vaapi_gst_args(42, false, 1920, 1080, 60, 20_000, VideoCodecType::KAv1, true).is_none());
    }

    #[test]
    fn nvenc_scales_before_rotation_and_bounds_keyframe_wait() {
        let cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            fps: 30,
            codec: VideoCodecType::KH265,
            ..Default::default()
        };
        for (name, size) in [("90", "1440:900"), ("Normal", "900:1440")] {
            let tf = OutputTransform::parse(name).unwrap();
            let args = direct_nvenc_args(&cfg, "DP-1", tf, 0);
            assert!(args.windows(2).any(|p| p == ["-B", "30"]));
            assert!(!args.iter().any(|s| s == "-r"));
            assert!(args.contains(&format!("fps=30,scale={size}:flags=fast_bilinear")));
            for opt in [
                format!("g={}", keyframe_interval(cfg.fps)),
                format!("bufsize={}k", vbv_kbps(cfg.bitrate_kbps, cfg.fps)),
                "delay=0".into(),
                "rc-lookahead=0".into(),
                "forced-idr=1".into(),
            ] {
                assert!(
                    args.windows(2).any(|p| p[0] == "-p" && p[1] == opt),
                    "missing -p {opt}"
                );
            }
            // Rate control is re-asserted last so a frame-property change cannot leave the
            // encoder pacing with a stale VBV sized from wf-recorder's 1 fps start.
            let tail = args.last().unwrap();
            assert!(tail.starts_with("rc=cbr|"), "unexpected tail {tail}");
            assert!(tail.contains("|delay=0|rc-lookahead=0"));
            assert!(tail.contains(&format!("g={}", keyframe_interval(cfg.fps))));
            assert!(args.windows(2).any(|p| p[0] == "-o" && p[1] == *tail));
        }
        let portrait_cfg = VideoEncoderConfig {
            width: 1200,
            height: 1920,
            fps: 60,
            codec: VideoCodecType::KH265,
            ..Default::default()
        };
        let args = direct_nvenc_args(
            &portrait_cfg,
            "DP-1",
            OutputTransform::parse("90").unwrap(),
            16,
        );
        assert!(args.contains(
            &"fps=60,scale=1920:1200:flags=fast_bilinear,pad=1920:1216:0:16:black".to_string()
        ));
    }

    #[test]
    fn skips_intel_hevc_dmabuf_when_nvenc_available() {
        assert!(should_skip_dmabuf_for_intel_hevc(
            EncoderBackend::Auto,
            EncoderBackend::Nvenc,
            VideoCodecType::KH265,
            true,
        ));
        assert!(!should_skip_dmabuf_for_intel_hevc(
            EncoderBackend::Auto,
            EncoderBackend::Nvenc,
            VideoCodecType::KH264,
            true,
        ));
        assert!(!should_skip_dmabuf_for_intel_hevc(
            EncoderBackend::Vaapi,
            EncoderBackend::Vaapi,
            VideoCodecType::KH265,
            true,
        ));
        assert!(!should_skip_dmabuf_for_intel_hevc(
            EncoderBackend::Auto,
            EncoderBackend::Nvenc,
            VideoCodecType::KH265,
            false,
        ));
    }

    #[test]
    fn borrowed_native_access_unit_matches_owned_packet_for_10x() {
        let au = Bytes::from_static(&[0, 0, 0, 1, 0x40, 1, 0xAB]);
        for kind in [PackageType::KDynamic, PackageType::KDynamicExtension, PackageType::KRaw] {
            let format = VideoPacketFormat { kind, legacy_dynamic: true };
            assert_eq!(package_desktop_au_slice(format, 42, &au), package_desktop_au(format, 42, au.clone()));
        }
        let raw = VideoPacketFormat { kind: PackageType::KRaw, legacy_dynamic: true };
        assert_eq!(package_desktop_au(raw, 42, au.clone()).as_ptr(), au.as_ptr());
    }

    #[test]
    fn package_desktop_au_slice_timed_records_encode_ms() {
        use crate::media::dynamic_packet::{DynamicExtension, PicoDynamicHeader, parse_dynamic_extension_packet};
        let au = [0, 0, 0, 1, 0x40, 1];
        let ext_pkt = package_desktop_au_slice_timed(
            VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: false },
            7,
            &au,
            2_500,
        );
        let (_, exts, _) = parse_dynamic_extension_packet(&ext_pkt).unwrap();
        let codec_info = exts.iter().find_map(|e| match e {
            DynamicExtension::CodecInfo { start_timestamp_ms, finish_timestamp_ms } => {
                Some((start_timestamp_ms, finish_timestamp_ms))
            }
            _ => None,
        }).unwrap();
        assert_eq!(codec_info.1.saturating_sub(*codec_info.0), 3);

        let dyn_pkt = package_desktop_au_slice_timed(
            VideoPacketFormat { kind: PackageType::KDynamic, legacy_dynamic: false },
            8,
            &au,
            1_800,
        );
        let (hdr, _) = PicoDynamicHeader::parse_versioned(&dyn_pkt, false).unwrap();
        assert_eq!(hdr.stat_encode_finish, 2);
    }

    #[test]
    fn desktop_sdk_1067_extension_uses_common_tlvs_and_preserves_access_unit() {
        use crate::media::dynamic_packet::parse_dynamic_extension_packet;
        let au = Bytes::from_static(&[0, 0, 0, 1, 0x40, 1]);
        let packet = package_desktop_au(VideoPacketFormat {
            kind: PackageType::KDynamicExtension, legacy_dynamic: true,
        }, 19, au.clone());
        let (index, exts, payload) = parse_dynamic_extension_packet(&packet).unwrap();
        assert_eq!(index, 19);
        assert_eq!(exts, vec![
            DynamicExtension::TimeStatics { pose_generated_timestamp_ns: 0, capture_start_timestamp_ns: 0, present_time_cost_ns: 0 },
            DynamicExtension::CodecInfo { start_timestamp_ms: 0, finish_timestamp_ms: 0 },
        ]);
        assert_eq!(payload, au.as_ref());
    }

    #[test]
    fn desktop_legacy_dynamic_packet_zeros_timestamp_and_sets_min_stats() {
        let au = [0u8, 0, 0, 1, 0x40, 1];
        let pkt = package_desktop_au(
            VideoPacketFormat {
                kind: PackageType::KDynamic,
                legacy_dynamic: true,
            },
            9,
            Bytes::copy_from_slice(&au),
        );
        assert_eq!(&pkt[0..4], &9u32.to_be_bytes());
        assert_eq!(&pkt[32..40], &0i64.to_be_bytes());
        assert_eq!(&pkt[40..44], &1u32.to_be_bytes());
        assert_eq!(&pkt[44..48], &1u32.to_be_bytes());
        assert_eq!(&pkt[48..], &au);
    }

    fn pipeline(input: NvencInput, encoder: NvencEncoder) -> Vec<String> {
        nvenc_gst_args(&NvencPipeline {
            node_id: 42,
            portal_fd: true,
            input,
            crop: Some(PipeWireCrop {
                left: 8,
                top: 0,
                right: 8,
                bottom: 0,
            }),
            width: 3840,
            height: 2160,
            max_fps: 300,
            bitrate_kbps: 1_010_000,
            encoder,
        })
    }

    const AUTO: NvencEncoder = NvencEncoder {
        element: "nvautogpuh265enc",
        parser: Some("h265parse"),
        out_caps: "video/x-h265,stream-format=byte-stream,alignment=au",
    };
    const LEGACY: NvencEncoder = NvencEncoder {
        element: "nvh265enc",
        parser: None,
        ..AUTO
    };

    #[test]
    fn zero_copy_pipeline_paces_and_stays_on_the_gpu() {
        let a = pipeline(NvencInput::ZeroCopy, AUTO);
        assert_eq!(&a[..4], ["-q", "pipewiresrc", "fd=3", "path=42"]);
        assert!(
            !a.iter().any(|x| x.starts_with("keepalive-time")),
            "keepalive holds a compositor buffer"
        );
        assert!(
            a.contains(&"video/x-raw(memory:DMABuf),max-framerate=240/1".to_string()),
            "fps capped at 240"
        );
        assert!(a.contains(
            &"video/x-raw(memory:GLMemory),width=3840,height=2160,format=NV12".to_string()
        ));
        assert!(!a.iter().any(|x| x == "videocrop" || x == "cudaupload"));
        assert!(a.contains(&"bitrate=1000000".to_string()));
        assert!(a.contains(&"rc-lookahead=0".to_string()));
        assert!(a.contains(&format!("vbv-buffer-size={}", vbv_kbps(crate::session::MAX_DESKTOP_BITRATE_KBPS, 240))));
        // A finite GOP is the decoder's only resync point after any dropped frame.
        assert!(
            a.contains(&format!("gop-size={}", keyframe_interval(240))),
            "periodic IDR"
        );
        assert!(!a.iter().any(|x| x == "gop-size=-1"), "infinite GOP freezes on loss");
        // No lookahead-based adaptive I-frames and no frame buffering in the source.
        assert!(a.contains(&"i-adapt=false".to_string()));
        assert!(a.contains(&"max-buffers=2".to_string()), "minimal source buffering KWin accepts");
        assert!(!a.contains(&"max-buffers=1".to_string()), "KWin ScreenCast rejects a max below 2");
        let q = a.iter().position(|x| x == "queue").unwrap();
        assert_eq!(&a[q..q + 5], ["queue", "max-size-buffers=1", "max-size-time=0", "max-size-bytes=0", "leaky=downstream"]);
        let enc = a.iter().position(|x| x == "nvautogpuh265enc").unwrap();
        assert_eq!(
            a[a.len() - 9..],
            [
                "h265parse",
                "config-interval=-1",
                "!",
                AUTO.out_caps,
                "!",
                "fdsink",
                "fd=1",
                "sync=false",
                "async=false"
            ],
            "every keyframe gets VPS/SPS/PPS from the parser"
        );
        assert!(!a[enc..].iter().any(|x| x == "repeat-sequence-header=true"));
        let mut framed = a;
        super::insert_gdp_framing(&mut framed);
        assert_eq!(framed[framed.len() - 8..], ["!", "gdppay", "crc-header=false", "!", "fdsink", "fd=1", "sync=false", "async=false"]);
    }

    #[test]
    fn rotation_is_expressed_on_the_gpu_chain() {
        // Only the pure rotations map onto glvideoflip; flipped modes stay on the CPU chain.
        assert_eq!(
            OutputTransform::parse("90").unwrap().gl_video_direction(),
            Some(1)
        );
        assert_eq!(
            OutputTransform::parse("180").unwrap().gl_video_direction(),
            Some(2)
        );
        assert_eq!(
            OutputTransform::parse("270").unwrap().gl_video_direction(),
            Some(3)
        );
        assert_eq!(OutputTransform::parse("Normal").unwrap().gl_video_direction(), None);
        assert_eq!(
            OutputTransform::parse("Flipped90").unwrap().gl_video_direction(),
            None
        );
    }

    #[test]
    fn legacy_encoder_repeats_headers_itself() {
        let a = pipeline(NvencInput::ZeroCopy, LEGACY);
        assert!(a.contains(&"repeat-sequence-header=true".to_string()));
        assert!(!a.iter().any(|x| x == "h265parse" || x == "-p"));
    }

    #[test]
    fn system_memory_pipelines_crop_and_scale_to_the_announced_size() {
        let cuda = pipeline(NvencInput::CudaScale, AUTO);
        let crop = cuda.iter().position(|x| x == "videocrop").unwrap();
        let up = cuda.iter().position(|x| x == "cudaupload").unwrap();
        assert!(crop < up && cuda.contains(&"cudaconvertscale".to_string()));
        assert!(
            cuda.contains(&"video/x-raw(memory:CUDAMemory),width=3840,height=2160".to_string())
        );
        assert!(!cuda.iter().any(|x| x.contains("memory:DMABuf")));
        assert!(cuda.contains(&"video/x-raw,max-framerate=240/1".to_string()));
        assert!(cuda.contains(&"sync=false".to_string()));
        let cpu = pipeline(NvencInput::CpuScale, AUTO);
        let scale = cpu.iter().position(|x| x == "videoscale").unwrap();
        assert!(scale < cpu.iter().position(|x| x == "cudaupload").unwrap());
        assert!(cpu.contains(&"video/x-raw,width=3840,height=2160".to_string()));
    }

    #[test]
    fn leading_access_unit_delimiters_are_removed() {
        // H.265: AUD (type 35) + VPS (type 32) + IDR (type 19)
        let au = Bytes::from_static(&[
            0, 0, 0, 1, 0x46, 0x01, 0x50, 0, 0, 0, 1, 0x40, 0x01, 0x0c, 0, 0, 1, 0x26, 0x01,
        ]);
        let out = strip_leading_aud(VideoCodecType::KH265, au);
        assert_eq!(&out[..5], &[0, 0, 0, 1, 0x40], "starts with the VPS");
        // 3-byte start code after the AUD
        let au = Bytes::from_static(&[0, 0, 1, 0x46, 0x01, 0x50, 0, 0, 1, 0x02, 0x01]);
        assert_eq!(
            &strip_leading_aud(VideoCodecType::KH265, au)[..],
            &[0, 0, 1, 0x02, 0x01]
        );
        // No AUD: unchanged
        let au = Bytes::from_static(&[0, 0, 0, 1, 0x40, 0x01, 0, 0, 1, 0x26]);
        assert_eq!(strip_leading_aud(VideoCodecType::KH265, au.clone()), au);
        // H.264 AUD (type 9) before an IDR (type 5)
        let au = Bytes::from_static(&[0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x65, 0x88]);
        assert_eq!(
            &strip_leading_aud(VideoCodecType::KH264, au)[..],
            &[0, 0, 0, 1, 0x65, 0x88]
        );
    }

    #[test]
    fn pq_curve_matches_reference_values() {
        assert!((pq_encode(100.0) - 0.5081).abs() < 1e-3);
        assert!((pq_encode(203.0) - 0.5806).abs() < 1e-3);
        assert!((pq_encode(1000.0) - 0.7518).abs() < 1e-3);
        assert!((pq_encode(10_000.0) - 1.0).abs() < 1e-9);
        assert!(pq_encode(0.0) < 1e-6, "black");
        for nits in [0.5, 50.0, 400.0, 4000.0] {
            assert!(
                (pq_decode(pq_encode(nits)) - nits).abs() / nits < 1e-6,
                "{nits}"
            );
        }
    }

    #[test]
    fn hdr_test_chart_is_p010_with_pq_greys() {
        let (w, h) = (240, 120);
        let f = hdr_test_frame_p010(w, h);
        assert_eq!(
            f.len(),
            240 * 120 * 3 / 2 * 2,
            "P010: 2 bytes per sample, 4:2:0"
        );
        let luma = |x: usize, y: usize| {
            u16::from_le_bytes([f[(y * 240 + x) * 2], f[(y * 240 + x) * 2 + 1]]) >> 6
        };
        // Top row: 12 patches of 20 px (labels at the bottom). Patch 4 = 100 nits, 11 = 10000.
        assert_eq!(
            luma(4 * 20 + 10, 5),
            (64.0 + 876.0 * pq_encode(100.0)).round() as u16
        );
        assert_eq!(
            luma(11 * 20 + 10, 5),
            940,
            "10000 nits = top of the limited range"
        );
        assert_eq!(luma(5, 5), 64, "0 nits = black");
        // Second row (y 30..60): one colour (not grey), brighter with every patch.
        let steps: Vec<u16> = (0..12).map(|i| luma(i * 20 + 10, 35)).collect();
        assert!(steps.windows(2).all(|p| p[0] < p[1]), "{steps:?}");
        let j = 240 * 120 * 2 + (17 * 120 + 5) * 4;
        let cb2 = u16::from_le_bytes([f[j], f[j + 1]]) >> 6;
        let cr2 = u16::from_le_bytes([f[j + 2], f[j + 3]]) >> 6;
        assert!(cb2 < 512 && cr2 > 512, "orange: Cb {cb2} Cr {cr2}");
        // Grey chroma sits at the neutral 512.
        let cb = u16::from_le_bytes([f[240 * 120 * 2], f[240 * 120 * 2 + 1]]) >> 6;
        assert_eq!(cb, 512);
    }

    #[test]
    fn content_light_level_sei_goes_before_the_first_slice() {
        // VPS, SPS, PPS, IDR slice.
        let au = Bytes::from_static(&[
            0, 0, 0, 1, 0x40, 1, 0xaa, 0, 0, 0, 1, 0x42, 1, 0xbb, 0, 0, 0, 1, 0x44, 1, 0xcc, 0, 0,
            0, 1, 0x26, 1, 0xdd,
        ]);
        let out = insert_hevc_cll_sei(au, 1000, 400);
        let sei = [0, 0, 0, 1, 0x4e, 1, 144, 4, 0x03, 0xe8, 0x01, 0x90, 0x80];
        let at = out
            .windows(sei.len())
            .position(|w| w == sei)
            .expect("SEI inserted");
        assert_eq!(at, 21, "after the PPS");
        assert_eq!(
            &out[at + sei.len()..at + sei.len() + 5],
            &[0, 0, 0, 1, 0x26]
        );
        // Emulation prevention: MaxCLL 0 / MaxFALL 1 would form 00 00 01.
        let out = insert_hevc_cll_sei(Bytes::from_static(&[0, 0, 1, 0x26, 1]), 0, 1);
        assert_eq!(&out[..12], &[0, 0, 0, 1, 0x4e, 1, 144, 4, 0, 0, 3, 0]);
    }

    fn gdp_packet(kind: u16, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; 62];
        p[0] = 1;
        p[4..6].copy_from_slice(&kind.to_be_bytes());
        p[6..10].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        p.extend_from_slice(payload);
        p
    }

    #[test]
    fn static_direct_output_requires_gdp_and_releases_each_isolated_edit() {
        let cfg = VideoEncoderConfig::default();
        assert!(!supports_gst_nvenc(&cfg, EncoderBackend::Nvenc, false));
        let mut gdp = GdpFrames::default();
        for frame in [[0, 0, 1, 0x65, 0x80], [0, 0, 1, 0x41, 0x80]] {
            let mut out = gdp.push(&gdp_packet(1, &frame)).unwrap();
            assert_eq!(out.len(), 1);
            assert_eq!(out.pop().unwrap().as_ref(), frame);
            assert!(gdp.push(&[]).unwrap().is_empty());
        }
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg with libx264"]
    async fn desktop_restart_preserves_wire_sequence_with_software_capture_isolated_pipewire_edits() {
        let cfg = VideoEncoderConfig {
            codec: VideoCodecType::KH264, width: 320, height: 240, fps: 60,
            backend: EncoderBackend::Software, ..Default::default()
        };
        let (_, args, mut reader) = pipewire_encoder(&cfg, cfg.backend);
        let mut child = cfg.ffmpeg_command().args(args).stdin(Stdio::piped())
            .stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut buf = [0; 4096];
        let mut frames = Vec::new();
        for value in [80, 128] {
            // Do not send a keepalive, next picture or EOF to release this AU.
            tokio::time::timeout(Duration::from_secs(5), async {
                input.write_all(&vec![value; 320 * 240 * 3 / 2]).await.unwrap();
                loop {
                    let n = stdout.read(&mut buf).await.unwrap();
                    assert_ne!(n, 0);
                    reader.push(&buf[..n], &mut frames).unwrap();
                    if !frames.is_empty() { break; }
                }
                assert_eq!(frames.len(), 1);
                assert_eq!(is_desktop_keyframe_au(cfg.codec, &frames[0]), value == 80);
            }).await.unwrap();
        }
        drop(input);
        assert!(tokio::time::timeout(Duration::from_secs(5), child.wait()).await.unwrap().unwrap().success());
    }

    #[test]
    fn gdp_frames_keep_buffer_boundaries_across_reads() {
        let mut stream = gdp_packet(2, b"video/x-h264"); // caps
        stream.extend(gdp_packet(64, b"stream-start")); // event
        stream.extend(gdp_packet(1, &[0, 0, 0, 1, 0x65, 1, 2, 3]));
        stream.extend(gdp_packet(1, &[0, 0, 0, 1, 0x41, 9]));
        // Split mid-header and mid-payload.
        for chunk in [1, 7, 61, 63, 100] {
            let mut gdp = GdpFrames::default();
            let frames: Vec<Bytes> = stream
                .chunks(chunk)
                .flat_map(|c| gdp.push(c).unwrap())
                .collect();
            assert_eq!(
                frames,
                [
                    Bytes::from_static(&[0, 0, 0, 1, 0x65, 1, 2, 3]),
                    Bytes::from_static(&[0, 0, 0, 1, 0x41, 9]),
                ],
                "chunk {chunk}"
            );
        }
        assert!(GdpFrames::default().push(&[0u8; 62]).is_err());
    }

    /// Needs GStreamer with nvcodec and an NVIDIA GPU:
    /// `cargo test --lib gdp_frames_match_annex_b_from_nvenc -- --ignored`.
    #[test]
    #[ignore]
    fn gdp_frames_match_annex_b_from_nvenc() {
        let run = |gdp: bool| {
            let mut args: Vec<&str> = "-q videotestsrc num-buffers=30 pattern=ball ! \
                video/x-raw,width=1280,height=720,framerate=60/1 ! cudaupload ! \
                nvautogpuh264enc preset=p1 tune=low-latency zerolatency=true gop-size=-1 \
                bframes=0 aud=false ! h264parse config-interval=-1 ! \
                video/x-h264,stream-format=byte-stream,alignment=au ! fdsink fd=1"
                .split_whitespace()
                .collect();
            if gdp {
                let sink = args.len() - 2;
                args.splice(sink..sink, ["gdppay", "crc-header=false", "!"]);
            }
            let out = std::process::Command::new("gst-launch-1.0")
                .args(&args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };
        let raw = run(false);
        let mut gdp = GdpFrames::default();
        let frames: Vec<Bytes> = run(true)
            .chunks(4096)
            .flat_map(|c| gdp.push(c).unwrap())
            .collect();
        assert_eq!(frames.len(), 30);
        assert!(
            frames
                .iter()
                .all(|f| f.starts_with(&[0, 0, 0, 1]) || f.starts_with(&[0, 0, 1]))
        );
        assert_eq!(frames.concat(), raw);
        let mut splitter = VideoFrameSplitter::new(VideoCodecType::KH264);
        let mut annexb = splitter.push(&raw);
        // The Annex-B splitter only ends an access unit when the next one starts.
        assert_eq!(annexb.len(), 29);
        annexb.push(Bytes::copy_from_slice(
            &raw[annexb.iter().map(|f| f.len()).sum::<usize>()..],
        ));
        assert_eq!(annexb, frames);
    }
}
