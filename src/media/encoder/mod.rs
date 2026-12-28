//! Low-latency H.264 / H.265 / AV1 video encoder & frame splitter (Annex-B + IVF).
//!
//! Supports:
//! - NVIDIA NVENC (`h264_nvenc`, `hevc_nvenc`, `av1_nvenc`) — ultra-low latency (`ll`/`ull`)
//! - Intel Quick Sync Video (QSV) via FFmpeg and a DRM render node
//! - VA-API (`h264_vaapi`, `hevc_vaapi`, `av1_vaapi`) with proper `-vaapi_device` + `hwupload`
//! - Software fallback (`libx264`, `libx265`, `libsvtav1`) with automatic fallback if HW fails
//! - Exact Annex-B Access Unit splitter (H.264 + multi-slice H.265 `first_slice_segment_in_pic_flag`)
//! - Exact IVF OBU frame splitter for AV1 (`DKIF` 32B header + 12B frame headers)
//! - HMD keyframe request (`0xBD 0x01`) recovery & drained FFmpeg `stderr` (never deadlocks)

use std::collections::VecDeque;
use std::process::Stdio;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::proto::ps_rpc::video_codec_config::VideoCodecType;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderBackend {
    Auto,
    Nvenc,
    Vaapi,
    Vulkan,
    Qsv,
    Vpl,
    #[serde(alias = "svt_hevc")]
    Svt,
    Software,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureSource {
    Auto,
    X11,
    PipeWire,
    Screencopy,
    TestPattern,
}

/// Preferences for the native Intel desktop path, independent of VR and HDR.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct QsvColor {
    pub bt601: bool,
    pub full_range: bool,
    pub p010: bool,
}

impl QsvColor {
    pub fn ten_bit(self, backend: EncoderBackend, codec: VideoCodecType, modern: bool) -> bool {
        self.p010
            && modern
            && matches!(backend, EncoderBackend::Qsv | EncoderBackend::Vpl)
            && codec == VideoCodecType::KH265
    }
}

#[derive(Debug, Clone)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: VideoCodecType,
    pub backend: EncoderBackend,
    /// Resolved DRM render node or CUDA UUID; never used for capture.
    pub device: Option<String>,
    pub gop: u32,
    pub bit_depth_10: bool,
    pub nvenc_vulkan_fallback: bool,
    pub qsv_low_power: bool,
    pub qsv_color: QsvColor,
}

/// Whether an Annex-B access unit holds a random-access picture (H.264 IDR, H.265 IRAP).
/// `None` for codecs this does not parse (AV1): the caller should not gate on it.
pub fn annexb_is_keyframe(codec: VideoCodecType, au: &[u8]) -> Option<bool> {
    let is_key = |header: u8| match codec {
        VideoCodecType::KH264 => header & 0x1f == 5,
        VideoCodecType::KH265 => (16..=21).contains(&((header >> 1) & 0x3f)),
        _ => false,
    };
    if !matches!(codec, VideoCodecType::KH264 | VideoCodecType::KH265) {
        return None;
    }
    Some(
        au.windows(4)
            .any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && is_key(w[3])),
    )
}

impl Default for VideoEncoderConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 25_000,
            codec: VideoCodecType::KH264,
            backend: EncoderBackend::Auto,
            device: None,
            gop: 60,
            bit_depth_10: false,
            nvenc_vulkan_fallback: true,
            qsv_low_power: true,
            qsv_color: QsvColor::default(),
        }
    }
}

fn merge_anv_debug(existing: Option<&str>) -> String {
    match existing.map(str::trim) {
        None | Some("") => "video-encode".to_owned(),
        Some(s) if s.split(',').any(|tok| tok.trim() == "video-encode") => s.to_owned(),
        Some(s) => format!("{s},video-encode"),
    }
}

pub(crate) fn anv_debug_with_video_encode() -> Option<String> {
    if std::env::var_os("PICO_ANV_VIDEO_ENCODE").is_some_and(|v| v == "0") {
        return None;
    }
    let existing = std::env::var("ANV_DEBUG").ok();
    Some(merge_anv_debug(existing.as_deref()))
}

impl VideoEncoderConfig {
    pub fn ffmpeg_command(&self) -> Command {
        let mut cmd = Command::new("ffmpeg");
        if self.backend == EncoderBackend::Nvenc && let Some(uuid) = &self.device {
            cmd.env("CUDA_VISIBLE_DEVICES", uuid);
        }
        if self.backend == EncoderBackend::Vulkan
            && let Some(anv) = anv_debug_with_video_encode()
        {
            cmd.env("ANV_DEBUG", anv);
        }
        cmd
    }

    pub fn direct_nvenc(&self) -> bool {
        self.device.is_none() && matches!(self.backend, EncoderBackend::Auto | EncoderBackend::Nvenc)
    }
}

/// Resolve effective backend when `EncoderBackend::Auto` is requested.
pub fn effective_backend(backend: EncoderBackend) -> EncoderBackend {
    match backend {
        EncoderBackend::Auto => {
            if std::path::Path::new("/dev/nvidia0").exists()
                || std::path::Path::new("/dev/nvidiactl").exists()
            {
                EncoderBackend::Nvenc
            } else if std::path::Path::new("/dev/dri/renderD128").exists() {
                EncoderBackend::Vaapi
            } else {
                EncoderBackend::Software
            }
        }
        other => other,
    }
}

fn svt_av1_supports_rtc() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        #[cfg(target_os = "linux")]
        unsafe {
            let handle = libc::dlopen(
                c"libSvtAv1Enc.so.4".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            );
            if !handle.is_null() {
                libc::dlclose(handle);
                return true;
            }
        }
        false
    })
}

/// Choose the concrete FFmpeg encoder name & extra flags based on codec and backend.
pub fn resolve_ffmpeg_encoder(
    codec: VideoCodecType,
    backend: EncoderBackend,
) -> (&'static str, Vec<&'static str>) {
    let eff = effective_backend(backend);

    match (codec, eff) {
        (VideoCodecType::KH264, EncoderBackend::Nvenc) => (
            "h264_nvenc",
            vec![
                "-preset",
                "p1",
                "-tune",
                "ull",
                "-zerolatency",
                "1",
                "-rc",
                "cbr",
                "-forced-idr",
                "1",
                "-bf",
                "0",
            ],
        ),
        (VideoCodecType::KH265, EncoderBackend::Nvenc) => (
            "hevc_nvenc",
            vec![
                "-preset",
                "p1",
                "-tune",
                "ull",
                "-zerolatency",
                "1",
                "-rc",
                "cbr",
                "-forced-idr",
                "1",
                "-bf",
                "0",
            ],
        ),
        (VideoCodecType::KAv1, EncoderBackend::Nvenc) => (
            "av1_nvenc",
            vec![
                "-preset",
                "p1",
                "-tune",
                "ull",
                "-zerolatency",
                "1",
                "-delay",
                "0",
                "-rc",
                "cbr",
                "-bf",
                "0",
            ],
        ),
        (VideoCodecType::KH265, EncoderBackend::Qsv | EncoderBackend::Vpl) => (
            "hevc_qsv",
            vec![
                "-preset",
                "veryfast",
                "-async_depth",
                "1",
                "-bf",
                "0",
                "-refs",
                "1",
                "-gpb",
                "0",
            ],
        ),
        (codec, EncoderBackend::Qsv | EncoderBackend::Vpl) => (
            match codec {
                VideoCodecType::KAv1 => "av1_qsv",
                _ => "h264_qsv",
            },
            vec!["-preset", "veryfast", "-async_depth", "1", "-bf", "0", "-refs", "1"],
        ),
        (VideoCodecType::KH264, EncoderBackend::Vaapi) => (
            "h264_vaapi",
            vec!["-rc_mode", "CBR", "-bf", "0", "-async_depth", "1"],
        ),
        (VideoCodecType::KH265, EncoderBackend::Vaapi) => (
            "hevc_vaapi",
            vec!["-rc_mode", "CBR", "-bf", "0", "-async_depth", "1"],
        ),
        (VideoCodecType::KAv1, EncoderBackend::Vaapi) => (
            "av1_vaapi",
            vec!["-rc_mode", "CBR", "-bf", "0", "-async_depth", "1"],
        ),
        (VideoCodecType::KH264, EncoderBackend::Vulkan) => (
            "h264_vulkan",
            vec![
                "-rc_mode",
                "cbr",
                "-tune",
                "ull",
                "-usage",
                "stream",
                "-async_depth",
                "1",
                "-bf",
                "0",
            ],
        ),
        (VideoCodecType::KH265, EncoderBackend::Vulkan) => (
            "hevc_vulkan",
            vec![
                "-rc_mode",
                "cbr",
                "-tune",
                "ull",
                "-usage",
                "stream",
                "-async_depth",
                "1",
                "-bf",
                "0",
            ],
        ),
        (VideoCodecType::KAv1, EncoderBackend::Vulkan) => (
            "av1_vulkan",
            vec![
                "-rc_mode",
                "cbr",
                "-tune",
                "ull",
                "-usage",
                "stream",
                "-async_depth",
                "1",
                "-bf",
                "0",
            ],
        ),
        (VideoCodecType::KAv1, EncoderBackend::Svt) => {
            if svt_av1_supports_rtc() {
                (
                    "libsvtav1",
                    vec![
                        "-preset",
                        "12",
                        "-svtav1-params",
                        "rtc=1:pred-struct=1:rc=2:lookahead=0:fast-decode=2",
                    ],
                )
            } else {
                (
                    "libsvtav1",
                    vec![
                        "-preset",
                        "12",
                        "-svtav1-params",
                        "pred-struct=1:rc=2:lookahead=0:fast-decode=1",
                    ],
                )
            }
        }
        (VideoCodecType::KAv1, _) => (
            "libaom-av1",
            vec![
                "-usage",
                "realtime",
                "-cpu-used",
                "8",
                "-lag-in-frames",
                "0",
                "-row-mt",
                "1",
                "-tiles",
                "2x2",
            ],
        ),
        (VideoCodecType::KH265, _) => (
            "libx265",
            vec![
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-x265-params",
                "repeat-headers=1:bframes=0",
            ],
        ),
        _ => (
            "libx264",
            vec![
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-profile:v",
                "baseline",
                "-x264-params",
                "repeat-headers=1:bframes=0:scenecut=0",
            ],
        ),
    }
}

/// Output container format for raw elementary stream over stdout.
pub fn ffmpeg_output_format(codec: VideoCodecType) -> &'static str {
    match codec {
        VideoCodecType::KH265 => "hevc",
        VideoCodecType::KAv1 => "ivf",
        _ => "h264",
    }
}

/// Append proper FFmpeg video filter + pixel format + device args for NVENC / VA-API / Software.
pub fn build_ffmpeg_encoder_args(
    cfg: &VideoEncoderConfig,
    backend_override: EncoderBackend,
    pre_filter: Option<&str>,
) -> (&'static str, Vec<String>, Vec<String>) {
    let (enc_name, extra_args) = resolve_ffmpeg_encoder(cfg.codec, backend_override);
    let is_qsv = enc_name.ends_with("_qsv");
    let is_vaapi = enc_name.ends_with("_vaapi");
    let is_vulkan = enc_name.ends_with("_vulkan");
    let is_hevc_10 = cfg.bit_depth_10 && cfg.codec == VideoCodecType::KH265;
    let br_arg = format!("{}k", cfg.bitrate_kbps.max(500));
    // About two frames of VBV (was half a second). A large buffer lets single pictures exceed
    // the average budget by hundreds of KB, which the headset receives as a burst of late
    // frames; two frames keeps the encoder honest without starving an IDR.
    // HEVC QSV needs headroom for dense IDRs so oneVPL CBR does not reject frames.
    let base_buf_k = (cfg.bitrate_kbps.saturating_mul(2) / cfg.fps.max(1)).max(1_000);
    let buf_k = if is_qsv && cfg.codec == VideoCodecType::KH265 {
        let px_buf_k = ((u64::from(cfg.width) * u64::from(cfg.height) * 2) / 1000).max(4_000) as u32;
        base_buf_k.max(px_buf_k)
    } else {
        base_buf_k
    };
    let buf_arg = format!("{buf_k}k");
    let gop_arg = cfg.gop.max(1).to_string();
    let out_fmt = ffmpeg_output_format(cfg.codec);

    let qsv_node = cfg.device.as_deref().unwrap_or("/dev/dri/renderD128");
    let mut pre_input_args = Vec::new();
    if is_vaapi {
        pre_input_args.extend(["-vaapi_device".into(), qsv_node.to_owned()]);
    } else if is_vulkan {
        let vk_init = match cfg.device.as_deref() {
            Some(dev) if !dev.is_empty() => format!("vulkan=vk:{dev}"),
            _ => "vulkan=vk".to_owned(),
        };
        pre_input_args.extend([
            "-init_hw_device".into(),
            vk_init,
            "-filter_hw_device".into(),
            "vk".into(),
        ]);
    } else if is_qsv {
        pre_input_args.extend([
            "-init_hw_device".into(),
            format!("vaapi=va:{qsv_node}"),
            "-init_hw_device".into(),
            "qsv=qs@va".into(),
            "-filter_hw_device".into(),
            "qs".into(),
        ]);
    }

    let mut post_input_args: Vec<String> = Vec::new();
    let hw_upload = if is_vaapi || is_vulkan {
        Some(if is_hevc_10 {
            "format=p010,hwupload"
        } else {
            "format=nv12,hwupload"
        })
    } else if is_qsv {
        Some(if is_hevc_10 {
            "format=p010le,hwupload=extra_hw_frames=16"
        } else {
            "format=nv12,hwupload=extra_hw_frames=16"
        })
    } else {
        None
    };
    if let Some(upload) = hw_upload {
        let vf = match pre_filter {
            Some(pf) if !pf.is_empty() => format!("{pf},{upload}"),
            _ => upload.to_string(),
        };
        post_input_args.extend(["-vf".into(), vf]);
    } else {
        if let Some(pf) = pre_filter
            && !pf.is_empty()
        {
            post_input_args.extend(["-vf".into(), pf.to_string()]);
        }
        let pix_fmt = if is_hevc_10 {
            if enc_name.contains("nvenc") {
                "p010le"
            } else {
                "yuv420p10le"
            }
        } else if enc_name.contains("nvenc") {
            "nv12"
        } else {
            "yuv420p"
        };
        post_input_args.extend(["-pix_fmt".into(), pix_fmt.into()]);
    }

    post_input_args.extend([
        "-c:v".into(),
        enc_name.into(),
        "-b:v".into(),
        br_arg.clone(),
        "-maxrate".into(),
        br_arg,
        "-bufsize".into(),
        buf_arg,
        "-g".into(),
        gop_arg,
    ]);
    if is_hevc_10 && !is_vaapi {
        post_input_args.extend(["-profile:v".into(), "main10".into()]);
    }
    for a in extra_args {
        post_input_args.push(a.into());
    }
    let qsv_low_power = std::env::var_os("PICO_QSV_LOW_POWER").is_none_or(|v| v != "0");
    let qsv_tile_cols =
        std::env::var_os("PICO_QSV_TILE_COLS").is_none_or(|v| v != "0" && v != "1");
    let qsv_async_depth = std::env::var("PICO_QSV_ASYNC_DEPTH")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map(|d| d.clamp(1, 4));
    apply_qsv_tuning_args(
        enc_name,
        cfg.width,
        if is_qsv {
            crate::media::gpu::intel_vcs_engines(qsv_node)
        } else {
            0
        },
        qsv_low_power,
        qsv_tile_cols,
        qsv_async_depth,
        &mut post_input_args,
    );
    // Flush each access unit to the pipe immediately so muxer buffering never stalls a completed frame.
    post_input_args.extend([
        "-flush_packets".into(),
        "1".into(),
        "-f".into(),
        out_fmt.into(),
        "pipe:1".into(),
    ]);

    (enc_name, pre_input_args, post_input_args)
}

fn apply_qsv_tuning_args(
    enc_name: &str,
    width: u32,
    vcs_engines: usize,
    low_power: bool,
    tile_cols: bool,
    async_depth: Option<u32>,
    post_input_args: &mut Vec<String>,
) {
    if let Some(depth) = async_depth
        && enc_name.ends_with("_qsv")
        && let Some(pos) = post_input_args.windows(2).position(|w| w[0] == "-async_depth")
    {
        post_input_args[pos + 1] = depth.to_string();
    }
    if matches!(enc_name, "hevc_qsv" | "h264_qsv") && vcs_engines >= 1 && low_power {
        post_input_args.extend(["-low_power".into(), "1".into()]);
        if enc_name == "h264_qsv" {
            post_input_args.extend(["-low_delay_brc".into(), "1".into()]);
        } else if vcs_engines >= 2 && width >= 512 && tile_cols {
            post_input_args.extend(["-tile_cols".into(), "2".into()]);
        }
    }
}

/// Spawn a lightweight background task draining FFmpeg's stderr pipe so it can never deadlock.
pub fn spawn_stderr_drain(stderr: tokio::process::ChildStderr, label: &'static str) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            let is_err = (lower.contains("error")
                || lower.contains("failed")
                || lower.contains("fatal")
                || lower.contains("cannot ")
                || lower.contains("unable to")
                || lower.contains("invalid "))
                && !lower.contains("changing video frame properties on the fly");
            if is_err {
                warn!(source = label, stderr = %trimmed, "{}", crate::i18n::tr("subprocess stderr", "子进程标准错误输出"));
            } else {
                tracing::debug!(source = label, "{}", crate::tr_fmt!("subprocess stderr: {trimmed}", "子进程标准错误输出：{trimmed}"));
            }
        }
    });
}

/// Desktop stream size the headset can show without cropping: H.264 coded in 16x16 macroblocks,
/// H.265 in 32x32 blocks (NVENC's CTB). A size that is not a multiple is padded by the encoder
/// (NVENC repeats the last row) and only cropped by the SPS conformance window, which the
/// headset ignores: 3840x2160 H.265 showed a 16-row smeared strip at the bottom. Rounded up, so
/// the picture is scaled by under 1.5%.
pub fn align_stream_size(codec: VideoCodecType, width: u32, height: u32) -> (u32, u32) {
    let block = match codec {
        VideoCodecType::KH264 => 16,
        VideoCodecType::KH265 => 32,
        _ => 2,
    };
    let up = |v: u32| v.div_ceil(block) * block;
    (up(width), up(height))
}


mod splitters;
#[cfg(test)]
mod tests;
pub use splitters::{AnnexBAuSplitter, IvfFrameSplitter, VideoFrameSplitter, is_keyframe_au};
pub(crate) use splitters::{EncoderPipe, find_start_code, is_desktop_keyframe_au, is_vr_keyframe_au};
use splitters::*;

/// - non-blocking concurrent stdin/stdout multiplexing (prevents two-pipe deadlock on large RGB frames)
/// - lockstep per-frame metadata tracking (automatically synced on AU drops & keyframe restarts)
/// - automatic HW -> Software fallback if the hardware encoder exits before producing frames
/// - HMD keyframe request recovery (restarts encoder with debounce to emit immediate SPS/PPS+IDR)
/// - drained stderr pipe so FFmpeg never deadlocks.
pub fn spawn_raw_rgb_encoder<M: Send + Sync + 'static>(
    cfg: VideoEncoderConfig,
    raw_rx: mpsc::Receiver<(Vec<u8>, M)>,
    encoded_tx: mpsc::Sender<(Bytes, Option<M>)>,
    keyframe_rx: mpsc::Receiver<()>,
    stop_rx: watch::Receiver<bool>,
) {
    spawn_raw_frame_encoder(cfg, "rgb24", raw_rx, encoded_tx, keyframe_rx, stop_rx);
}

/// Spawn an FFmpeg raw-frame stdin (`rgb24` or `rgba`) -> encoded Access Unit stdout pipeline.
pub fn spawn_raw_frame_encoder<M: Send + Sync + 'static>(
    cfg: VideoEncoderConfig,
    input_pix_fmt: &'static str,
    raw_rx: mpsc::Receiver<(Vec<u8>, M)>,
    encoded_tx: mpsc::Sender<(Bytes, Option<M>)>,
    keyframe_rx: mpsc::Receiver<()>,
    stop_rx: watch::Receiver<bool>,
) {
    let (_, rate) = watch::channel(cfg.bitrate_kbps);
    spawn_rate_controlled_encoder(cfg, input_pix_fmt, raw_rx, encoded_tx, keyframe_rx, stop_rx, rate);
}

pub(crate) fn spawn_rate_controlled_encoder<M: Send + Sync + 'static>(
    cfg: VideoEncoderConfig,
    input_pix_fmt: &'static str,
    raw_rx: mpsc::Receiver<(Vec<u8>, M)>,
    encoded_tx: mpsc::Sender<(Bytes, Option<M>)>,
    keyframe_rx: mpsc::Receiver<()>,
    stop_rx: watch::Receiver<bool>,
    rate: watch::Receiver<u32>,
) {
    spawn_ffmpeg_worker(cfg, input_pix_fmt, raw_rx, encoded_tx, keyframe_rx, stop_rx, rate, true);
}

// A stereo supervisor must observe hardware failure before either eye changes
// backend, while standalone workers keep the existing automatic fallback.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_ffmpeg_worker<M: Send + Sync + 'static, R: AsRef<[u8]> + Send + Sync + 'static>(
    mut cfg: VideoEncoderConfig,
    input_pix_fmt: &'static str,
    mut raw_rx: mpsc::Receiver<(R, M)>,
    encoded_tx: mpsc::Sender<(Bytes, Option<M>)>,
    mut keyframe_rx: mpsc::Receiver<()>,
    mut stop_rx: watch::Receiver<bool>,
    mut rate: watch::Receiver<u32>,
    standalone: bool,
) {
    tokio::spawn(async move {
        let mut active_backend = cfg.backend;
        let mut last_kf_restart = Instant::now() - Duration::from_secs(10);

        loop {
            if *stop_rx.borrow() {
                break;
            }

            cfg.bitrate_kbps = *rate.borrow_and_update();
            let size_arg = format!("{}x{}", cfg.width, cfg.height);
            let fps_arg = cfg.fps.max(1).to_string();
            let (enc_name, pre_args, mut post_args) =
                build_ffmpeg_encoder_args(&cfg, active_backend, None);
            // When feeding 4-byte `rgb0`/`rgba` frames into 8-bit NVENC, keep `-pix_fmt rgb0`
            // so NVIDIA NVENC performs RGB->YUV420p conversion directly on GPU (zero CPU swscale!).
            if enc_name.contains("nvenc")
                && !(cfg.bit_depth_10 && cfg.codec == VideoCodecType::KH265)
                && (input_pix_fmt == "rgb0" || input_pix_fmt == "rgba")
            {
                for i in 0..post_args.len().saturating_sub(1) {
                    if post_args[i] == "-pix_fmt"
                        && (post_args[i + 1] == "yuv420p" || post_args[i + 1] == "nv12")
                    {
                        post_args[i + 1] = "rgb0".into();
                        break;
                    }
                }
            }

            let mut args: Vec<String> =
                vec!["-hide_banner".into(), "-loglevel".into(), "warning".into()];
            args.extend(pre_args);
            args.extend([
                "-f".into(),
                "rawvideo".into(),
                "-pix_fmt".into(),
                input_pix_fmt.into(),
                "-video_size".into(),
                size_arg,
                "-framerate".into(),
                fps_arg,
                "-i".into(),
                "pipe:0".into(),
            ]);
            // One input pose per packet; never synthesize or drop pictures
            // to repair the raw producer's cadence.
            args.extend(["-fps_mode".into(), "passthrough".into()]);
            let mut splitter = EncoderPipe::new(cfg.codec, Some(&mut post_args));
            args.extend(post_args);

            info!(
                encoder = enc_name,
                width = cfg.width,
                height = cfg.height,
                fps = cfg.fps,
                bitrate_kbps = cfg.bitrate_kbps,
                bit_depth = if cfg.bit_depth_10 && cfg.codec == VideoCodecType::KH265 {
                    10
                } else {
                    8
                },
                "{}",
                crate::i18n::tr("spawning raw-frame FFmpeg encoder", "正在启动原始帧 FFmpeg 编码器")
            );

            let mut child = match cfg.ffmpeg_command()
                .args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    warn!(
                        err = %e,
                        "{}",
                        crate::i18n::tr(
                            "failed to spawn ffmpeg; run inside `nix develop` or install ffmpeg",
                            "启动 ffmpeg 失败；请在 `nix develop` 中运行或安装 ffmpeg",
                        )
                    );
                    return;
                }
            };

            let stdin = child.stdin.take().unwrap();
            let mut stdout = child.stdout.take().unwrap();
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                unsafe {
                    libc::fcntl(stdin.as_raw_fd(), libc::F_SETPIPE_SZ, 1024 * 1024);
                    libc::fcntl(stdout.as_raw_fd(), libc::F_SETPIPE_SZ, 512 * 1024);
                }
            }
            if let Some(stderr) = child.stderr.take() {
                spawn_stderr_drain(stderr, enc_name);
            }

            let mut stdin = Some(stdin);
            let mut buf = vec![0u8; 256 * 1024];
            let mut aus = Vec::with_capacity(8);
            let mut frames_emitted: u64 = 0;
            let mut restart_encoder = false;
            let mut input_closed = false;
            let mut pending_write: Option<(R, usize, Option<M>)> = None;
            let mut inflight_meta: VecDeque<M> = VecDeque::with_capacity(16);

            loop {
                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            return;
                        }
                    }
                    // The FFmpeg CLI cannot reconfigure in place. The stereo
                    // producer coalesces changes for both eyes. A new process
                    // starts with a fresh IDR and a fresh metadata queue.
                    Ok(()) = rate.changed() => {
                        if *rate.borrow() != cfg.bitrate_kbps {
                            last_kf_restart = Instant::now();
                            restart_encoder = true;
                            break;
                        }
                    }
                    Some(()) = keyframe_rx.recv() => {
                        // A fresh HEVC process is already producing an IDR. Repeated HMD
                        // requests must not kill it before the first complete picture.
                        if cfg.codec == VideoCodecType::KH265 && frames_emitted == 0 {
                            continue;
                        }
                        if last_kf_restart.elapsed() >= Duration::from_millis(250) {
                            debug!(encoder = enc_name, "{}", crate::i18n::tr("HMD keyframe requested -> restarting encoder for immediate IDR", "头显请求关键帧，正在重启编码器以立即生成 IDR"));
                            last_kf_restart = Instant::now();
                            restart_encoder = true;
                            break;
                        }
                    }
                    frame = raw_rx.recv(), if !input_closed && pending_write.is_none() => {
                        match frame {
                            Some((rgb, meta)) => {
                                if !rgb.as_ref().is_empty() {
                                    pending_write = Some((rgb, 0, Some(meta)));
                                }
                            }
                            None => {
                                input_closed = true;
                                drop(stdin.take()); // drain the final encoded packets through stdout EOF
                            }
                        }
                    }
                    res = async {
                        let (data, off, _) = pending_write.as_ref().unwrap();
                        stdin.as_mut().unwrap().write(&data.as_ref()[*off..]).await
                    }, if pending_write.is_some() => {
                        match res {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let finished = if let Some((data, off, _)) = pending_write.as_mut() {
                                    *off += n;
                                    *off >= data.as_ref().len()
                                } else {
                                    false
                                };
                                if finished
                                    && let Some((_, _, Some(meta))) = pending_write.take() {
                                        if inflight_meta.len() >= 16 {
                                            // Losing one pose shifts every subsequent AU.
                                            // Retire the entire pair rather than inventing metadata.
                                            if !standalone { break; }
                                            inflight_meta.pop_front();
                                        }
                                        inflight_meta.push_back(meta);
                                    }
                            }
                        }
                    }
                    res = stdout.read(&mut buf) => {
                        match res {
                            Ok(0) => break,
                            Ok(n) => {
                                if let Err(e) = splitter.push(&buf[..n], &mut aus) {
                                    warn!(encoder = enc_name, "FFmpeg frame reader: {e}");
                                    break;
                                }
                                for au in aus.drain(..) {
                                    frames_emitted += 1;
                                    let meta = inflight_meta.pop_front();
                                    if !standalone {
                                        // The stereo owner already bounds raw admission. Preserve
                                        // reference pictures until its generation is retired.
                                        if encoded_tx.send((au, meta)).await.is_err() {
                                            return;
                                        }
                                    } else if encoded_tx.try_send((au, meta)).is_err() {
                                        debug!("{}", crate::i18n::tr("dropped encoded AU due to consumer backpressure", "下游处理不及，已丢弃编码后的访问单元"));
                                    }
                                }
                            }
                            Err(e) => {
                                debug!("{}", crate::tr_fmt!("ffmpeg stdout read ended: {e}", "ffmpeg 标准输出读取结束：{e}"));
                                break;
                            }
                        }
                    }
                }
            }

            let _ = child.kill().await;
            let _ = child.wait().await;

            if input_closed || *stop_rx.borrow() || encoded_tx.is_closed() {
                break;
            }
            if restart_encoder {
                continue;
            }
            // Automatic fallback from hardware (NVENC/VA-API) to Software if HW failed with 0 frames
            if standalone && frames_emitted == 0 && effective_backend(active_backend) != EncoderBackend::Software
            {
                warn!(
                    failed_encoder = enc_name,
                    "{}",
                    crate::i18n::tr(
                        "hardware encoder exited with 0 frames; falling back to Software encoder",
                        "硬件编码器未输出任何帧即退出；回退到软件编码器",
                    )
                );
                active_backend = EncoderBackend::Software;
                continue;
            }
            break;
        }
    });
}

