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
            buf: BytesMut::new(),
            remaining: None,
        }
    }

    pub(crate) fn push(&mut self, data: &[u8], out: &mut Vec<Bytes>) -> Result<(), &'static str> {
        use bytes::Buf;
        if let Some(plain) = &mut self.plain {
            plain.push_into(data, out);
            return Ok(());
        }
        out.clear();
        self.buf.extend_from_slice(data);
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

    pub fn push_into(&mut self, data: &[u8], out: &mut Vec<Bytes>) {
        use bytes::Buf as _;
        self.buf.extend_from_slice(data);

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
                out.push(Bytes::copy_from_slice(&self.buf[..frame_size]));
                self.buf.advance(frame_size);
            }
        }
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
    pending_au: BytesMut,
    has_vcl_in_pending: bool,
    /// Offset in `buf` where the next start-code search should resume, avoiding O(N^2) rescans.
    scan_offset: usize,
}

impl AnnexBAuSplitter {
    pub fn new(codec: VideoCodecType) -> Self {
        Self {
            codec,
            buf: BytesMut::with_capacity(512 * 1024),
            pending_au: BytesMut::with_capacity(256 * 1024),
            has_vcl_in_pending: false,
            scan_offset: 0,
        }
    }

    #[inline]
    fn take_pending_au(&mut self) -> Bytes {
        let out = Bytes::copy_from_slice(&self.pending_au);
        self.pending_au.clear();
        out
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.push_into(data, &mut out);
        out
    }

    pub fn push_into(&mut self, data: &[u8], out: &mut Vec<Bytes>) {
        use bytes::Buf as _;
        self.buf.extend_from_slice(data);
        let min_peek = if self.codec == VideoCodecType::KH265 {
            3
        } else {
            2
        };

        while let Some((first_pos, first_len)) = find_start_code(&self.buf, 0) {
            if first_pos > 0 {
                self.buf.advance(first_pos);
                self.scan_offset = 0;
            }
            let search_from = self.scan_offset.max(first_len);
            let Some((next_pos, next_sc_len)) = find_start_code(&self.buf, search_from) else {
                if self.has_vcl_in_pending && self.buf.len() >= first_len + min_peek {
                    let b0 = self.buf[first_len];
                    let b1 = self.buf[first_len + 1];
                    let b2 = self.buf.get(first_len + 2).copied();
                    let (starts_new_au, _) = self.classify_nal(b0, b1, b2);
                    if starts_new_au && !self.pending_au.is_empty() {
                        out.push(self.take_pending_au());
                        self.has_vcl_in_pending = false;
                    }
                }
                self.scan_offset = self.buf.len().saturating_sub(3).max(first_len);
                break;
            };

            if next_pos <= first_len + 1 {
                self.buf.advance(next_pos);
                self.scan_offset = 0;
                continue;
            }
            let b2 = if first_len + 2 < next_pos {
                Some(self.buf[first_len + 2])
            } else {
                None
            };
            let (starts_new_au, is_vcl) =
                self.classify_nal(self.buf[first_len], self.buf[first_len + 1], b2);

            if self.has_vcl_in_pending && starts_new_au && !self.pending_au.is_empty() {
                out.push(self.take_pending_au());
                self.has_vcl_in_pending = false;
            }

            // Fast path for single-NAL access units (typical P-frame): skip copying into pending_au.
            if self.pending_au.is_empty()
                && is_vcl
                && self.buf.len() >= next_pos + next_sc_len + min_peek
            {
                let (next_starts, _) = self.classify_nal(
                    self.buf[next_pos + next_sc_len],
                    self.buf[next_pos + next_sc_len + 1],
                    self.buf.get(next_pos + next_sc_len + 2).copied(),
                );
                if next_starts {
                    out.push(Bytes::copy_from_slice(&self.buf[..next_pos]));
                    self.buf.advance(next_pos);
                    self.scan_offset = 0;
                    continue;
                }
            }

            self.pending_au.extend_from_slice(&self.buf[..next_pos]);
            if is_vcl {
                self.has_vcl_in_pending = true;
            }
            self.buf.advance(next_pos);
            self.scan_offset = 0;

            if self.has_vcl_in_pending && self.buf.len() >= next_sc_len + min_peek {
                let (next_starts, _) = self.classify_nal(
                    self.buf[next_sc_len],
                    self.buf[next_sc_len + 1],
                    self.buf.get(next_sc_len + 2).copied(),
                );
                if next_starts && !self.pending_au.is_empty() {
                    out.push(self.take_pending_au());
                    self.has_vcl_in_pending = false;
                }
            }
        }
    }

    /// Returns `(starts_new_au, is_vcl)`.
    fn classify_nal(&self, b0: u8, b1: u8, b2: Option<u8>) -> (bool, bool) {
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
        if self.has_vcl_in_pending && !self.pending_au.is_empty() {
            return true;
        }
        let min_peek = if self.codec == VideoCodecType::KH265 {
            3
        } else {
            2
        };
        if let Some((pos, sc_len)) = find_start_code(&self.buf, 0)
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
        if let Some((first_pos, first_len)) = find_start_code(&self.buf, 0) {
            if first_pos > 0 {
                self.buf.advance(first_pos);
                self.scan_offset = 0;
            }
            if self.buf.len() < first_len + min_peek {
                // Idle is not EOF. Release the complete AU but keep the
                // following start code and partial header for the next read.
                if self.has_vcl_in_pending && !self.pending_au.is_empty() {
                    self.has_vcl_in_pending = false;
                    self.scan_offset = 0;
                    return Some(self.take_pending_au());
                }
                return None;
            }
            let (starts_new_au, is_vcl) = self.classify_nal(
                self.buf[first_len],
                self.buf[first_len + 1],
                self.buf.get(first_len + 2).copied(),
            );
            if self.has_vcl_in_pending && starts_new_au && !self.pending_au.is_empty() {
                self.has_vcl_in_pending = false;
                return Some(self.take_pending_au());
            }
            if self.has_vcl_in_pending || is_vcl {
                self.has_vcl_in_pending = false;
                self.scan_offset = 0;
                if self.pending_au.is_empty() {
                    let out = Bytes::copy_from_slice(&self.buf);
                    self.buf.clear();
                    return Some(out);
                }
                self.pending_au.extend_from_slice(&self.buf);
                self.buf.clear();
                return Some(self.take_pending_au());
            }
            None
        } else if self.has_vcl_in_pending && !self.pending_au.is_empty() {
            self.has_vcl_in_pending = false;
            Some(self.take_pending_au())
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

/// The VR decoder needs an actual HEVC IRAP, not just parameter sets.
/// Keep the fast first-slice rejection for P pictures and desktop semantics.
pub(crate) fn is_vr_keyframe_au(codec: VideoCodecType, au: &[u8]) -> bool {
    is_keyframe_au(codec, au)
        && (codec != VideoCodecType::KH265 || annexb_is_keyframe(codec, au) == Some(true))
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
fn av1_sync_picture(mut au: &[u8]) -> Option<bool> {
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

fn classify_annexb_sync(codec: VideoCodecType, au: &[u8], allow_parameter_sets: bool) -> bool {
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

#[cfg(test)]
#[test]
fn desktop_recovery_requires_a_random_access_picture() {
    for (codec, parameter, inter, random_access) in [
        (VideoCodecType::KH264, 0x67, 0x41, 0x65),
        (VideoCodecType::KH265, 0x40, 0x02, 0x26),
    ] {
        let parameter_au = [0, 0, 0, 1, parameter, 1, 0x80];
        let with_picture = |nal| [parameter_au.as_slice(), &[0, 0, 1, nal, 1, 0x80]].concat();
        assert!(!is_desktop_keyframe_au(codec, &parameter_au));
        assert!(!is_desktop_keyframe_au(codec, &with_picture(inter)));
        assert!(is_desktop_keyframe_au(codec, &with_picture(random_access)));
    }
}

/// Spawn an FFmpeg raw-RGB24 stdin -> encoded Access Unit stdout pipeline with:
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qsv_p010_requires_opt_in_modern_hevc() {
        use EncoderBackend::{Qsv, Nvenc};
        use VideoCodecType::{KH264, KH265};
        let color = QsvColor { p010: true, ..Default::default() };
        assert!(color.ten_bit(Qsv, KH265, true));
        assert!(!color.ten_bit(Qsv, KH265, false));
        assert!(!color.ten_bit(Qsv, KH264, true));
        assert!(!color.ten_bit(Nvenc, KH265, true));
        assert!(!QsvColor::default().ten_bit(Qsv, KH265, true));
    }


    #[tokio::test]
    #[ignore = "requires FFmpeg with libx264"]
    async fn ffmpeg_rate_changes_restart_with_fresh_idr_and_matching_metadata() {
        let cfg = VideoEncoderConfig {
            width: 128,
            height: 96,
            bitrate_kbps: 8_000,
            backend: EncoderBackend::Software,
            ..Default::default()
        };
        let (raw, raw_rx) = mpsc::channel(2);
        let (encoded, mut output) = mpsc::channel(2);
        let (_kf, keyframes) = mpsc::channel(1);
        let (stop, stop_rx) = watch::channel(false);
        let (rate, rate_rx) = watch::channel(cfg.bitrate_kbps);
        spawn_rate_controlled_encoder(cfg, "rgb0", raw_rx, encoded, keyframes, stop_rx, rate_rx);
        for (stage, kbps) in [8_000, 5_000, 10_000].into_iter().enumerate() {
            if stage != 0 {
                rate.send_replace(kbps);
                // No old frames outstanding: observe the change before feeding more.
                tokio::task::yield_now().await;
            }
            for n in 0..2 {
                let index = stage * 2 + n;
                raw.send((vec![100; 128 * 96 * 4], index)).await.unwrap();
                let (au, meta) = tokio::time::timeout(Duration::from_secs(4), output.recv())
                    .await.expect("FFmpeg stalled").unwrap();
                assert_eq!(meta, Some(index));
                assert_eq!(annexb_is_keyframe(VideoCodecType::KH264, &au), Some(n == 0));
            }
        }
        stop.send_replace(true);
        assert!(tokio::time::timeout(Duration::from_secs(2), output.recv()).await.unwrap().is_none());
    }

    #[test]
    fn stream_sizes_align_to_the_coding_block() {
        use VideoCodecType::*;
        assert_eq!(align_stream_size(KH265, 3840, 2160), (3840, 2176));
        assert_eq!(align_stream_size(KH264, 3840, 2160), (3840, 2160));
        assert_eq!(align_stream_size(KH264, 1920, 1080), (1920, 1088));
        assert_eq!(align_stream_size(KH265, 2560, 1440), (2560, 1440));
        assert_eq!(align_stream_size(KAv1, 1366, 768), (1366, 768));
    }

    /// The aligned sizes need no cropping, so the headset shows every coded row.
    /// Needs GStreamer nvcodec and ffprobe: `cargo nextest run --locked --lib --run-ignored only aligned_nvenc`.
    #[test]
    #[ignore]
    fn aligned_nvenc_streams_are_not_cropped() {
        for (codec, enc, parse, w, h) in [
            (
                VideoCodecType::KH265,
                "nvautogpuh265enc",
                "h265parse",
                3840,
                2160,
            ),
            (
                VideoCodecType::KH264,
                "nvautogpuh264enc",
                "h264parse",
                1920,
                1080,
            ),
            (
                VideoCodecType::KH265,
                "nvautogpuh265enc",
                "h265parse",
                1920,
                1080,
            ),
        ] {
            let (w, h) = align_stream_size(codec, w, h);
            let scratch = tempfile::tempdir().unwrap();
            let file = scratch.path().join("aligned.es");
            let format = if codec == VideoCodecType::KH265 {
                "hevc"
            } else {
                "h264"
            };
            let stream = format!(
                "video/x-{},stream-format=byte-stream,alignment=au",
                if codec == VideoCodecType::KH265 { "h265" } else { "h264" }
            );
            let caps = format!("video/x-raw,width={w},height={h},framerate=60/1");
            let ok = std::process::Command::new("gst-launch-1.0")
                .args([
                    "-q",
                    "videotestsrc",
                    "num-buffers=3",
                    "!",
                    &caps,
                    "!",
                    "cudaupload",
                ])
                .args(["!", enc, "!", parse, "!", &stream, "!", "filesink"])
                .arg(format!("location={}", file.display()))
                .status()
                .unwrap();
            assert!(ok.success());
            let out = std::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=coded_width,coded_height",
                ])
                .args(["-of", "csv=p=0", "-f", format])
                .arg(&file)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                format!("{w},{h}"),
                "{enc}"
            );
        }
    }

    #[test]
    fn splits_h264_annexb_access_units() {
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH264);
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9B, 0x03, 0x04]);

        let aus = s.push(&stream);
        assert_eq!(aus.len(), 2);
        assert!(aus[0].starts_with(&[0, 0, 0, 1, 0x67]));
        assert!(aus[1].starts_with(&[0, 0, 0, 1, 0x41, 0x9A]));
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg with libx265"]
    async fn ffmpeg_hevc_startup_feedback_preserves_first_pose_and_idr() {
        let cfg = VideoEncoderConfig {
            width: 256,
            height: 256,
            codec: VideoCodecType::KH265,
            backend: EncoderBackend::Software,
            ..Default::default()
        };
        let (raw, raw_rx) = mpsc::channel(1);
        let (encoded, mut output) = mpsc::channel(16);
        let (kf, keyframes) = mpsc::channel(1);
        let (stop, stop_rx) = watch::channel(false);
        let (_rate, rate_rx) = watch::channel(cfg.bitrate_kbps);
        spawn_rate_controlled_encoder(cfg, "rgb0", raw_rx, encoded, keyframes, stop_rx, rate_rx);
        tokio::time::timeout(Duration::from_secs(8), async {
            raw.send((vec![80; 256 * 256 * 4], 1)).await.unwrap();
            // Wait for the process to take frame 1, then request an IDR before
            // feeding frame 2. Restarting here loses the first pose and picture.
            drop(raw.reserve().await.unwrap());
            kf.send(()).await.unwrap();
            drop(kf.reserve().await.unwrap());
            // libx265 can buffer multiple frames for worker threads.
            for n in 2..=16 {
                raw.send((vec![80; 256 * 256 * 4], n)).await.unwrap();
            }
            for n in 1..=3 {
                let (au, pose) = output.recv().await.unwrap();
                assert_eq!(pose, Some(n));
                assert_eq!(is_vr_keyframe_au(VideoCodecType::KH265, &au), n == 1);
            }
            stop.send_replace(true);
            while output.recv().await.is_some() {}
        }).await.expect("HEVC encoder stalled");
    }

    #[test]
    fn hevc_raw_pipe_preserves_fragmented_idr_tiles_and_pose_order() {
        let mut idr = vec![0, 0, 0, 1, 0x40, 1, 12, 0, 0, 1, 0x42, 1, 1, 0, 0, 1, 0x44, 1, 1];
        assert!(!is_vr_keyframe_au(VideoCodecType::KH265, &idr));
        idr.extend_from_slice(&[0, 0, 1, 0x26, 1, 0x80]);
        idr.resize(300_000, 0xAB);
        idr.extend_from_slice(&[0, 0, 1, 0x26, 1, 0x01, 0xCD, 0, 0, 1, 0x50, 1, 0x11]);
        let p = [0, 0, 0, 1, 0x02, 1, 0x80, 0x33];
        for chunk in [4096, 65536, 256 * 1024] {
            let mut splitter = VideoFrameSplitter::new(VideoCodecType::KH265);
            let mut aus = Vec::new();
            for part in idr.chunks(chunk) {
                splitter.push_into(part, &mut aus);
                assert!(aus.is_empty(), "released an incomplete frame");
            }
            // A start code split between reads must not consume a pose early.
            splitter.push_into(&p[..3], &mut aus);
            assert!(aus.is_empty());
            splitter.push_into(&p[3..], &mut aus);
            assert_eq!(aus.len(), 1);
            assert_eq!(&aus[0][..], &idr);
            assert!(is_vr_keyframe_au(VideoCodecType::KH265, &aus[0]));
            splitter.push_into(&p, &mut aus);
            assert_eq!(aus.len(), 1);
            assert_eq!(&aus[0][..], &p);
            assert!(!is_vr_keyframe_au(VideoCodecType::KH265, &aus[0]));
        }
    }

    #[test]
    fn merges_hevc_multislice_frame() {
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH265);
        let mut stream = Vec::new();
        // VPS (nal_type 32 -> b0 = 32<<1 = 0x40)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C]);
        // Slice 1 of IDR (nal_type 19 -> b0 = 19<<1 = 0x26, b2 = 0x80 first_slice=1)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x11]);
        // Slice 2 of same IDR (nal_type 19 -> b2 = 0x00 first_slice=0 -> MUST NOT split!)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x20, 0x22]);
        // Next frame TRAIL_R (nal_type 1 -> b0 = 0x02, b2 = 0x80 first_slice=1 -> splits here!)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x02, 0x01, 0xD0, 0x33]);

        let aus = s.push(&stream);
        assert_eq!(aus.len(), 1);
        // Must contain VPS + both IDR slices together
        assert!(aus[0].starts_with(&[0, 0, 0, 1, 0x40]));
        assert!(aus[0].windows(4).any(|w| w == [0x26, 0x01, 0x20, 0x22]));
    }

    #[test]
    fn splits_av1_ivf_frames() {
        let mut s = IvfFrameSplitter::new();
        let mut ivf = Vec::new();
        // 32-byte DKIF header
        ivf.extend_from_slice(b"DKIF");
        ivf.extend_from_slice(&0u16.to_le_bytes()); // version
        ivf.extend_from_slice(&32u16.to_le_bytes()); // header size
        ivf.extend_from_slice(b"AV01");
        ivf.extend_from_slice(&[0u8; 20]);
        // Frame 1: 5 bytes
        ivf.extend_from_slice(&5u32.to_le_bytes());
        ivf.extend_from_slice(&0u64.to_le_bytes());
        ivf.extend_from_slice(&[0x12, 0x00, 0x00, 0x01, 0xAA]); // intentionally contains 00 00 01!
        // Frame 2: 3 bytes
        ivf.extend_from_slice(&3u32.to_le_bytes());
        ivf.extend_from_slice(&1u64.to_le_bytes());
        ivf.extend_from_slice(&[0x32, 0xBB, 0xCC]);

        let frames = s.push(&ivf);
        assert_eq!(frames.len(), 2);
        assert_eq!(&frames[0][..], &[0x12, 0x00, 0x00, 0x01, 0xAA]);
        assert_eq!(&frames[1][..], &[0x32, 0xBB, 0xCC]);
    }

    #[test]
    fn qsv_selects_device_format_and_low_delay_options() {
        for (codec, ten, name, pixel) in [
            (VideoCodecType::KH264, false, "h264_qsv", "nv12"),
            (VideoCodecType::KH265, false, "hevc_qsv", "nv12"),
            (VideoCodecType::KH265, true, "hevc_qsv", "p010le"),
            (VideoCodecType::KAv1, false, "av1_qsv", "nv12"),
        ] {
            let cfg = VideoEncoderConfig {
                codec,
                bit_depth_10: ten,
                backend: EncoderBackend::Qsv,
                device: Some("/dev/dri/renderD130".into()),
                ..Default::default()
            };
            assert!(!cfg.direct_nvenc());
            let (enc, pre, post) = build_ffmpeg_encoder_args(&cfg, cfg.backend, Some("scale=640:480"));
            assert_eq!(enc, name);
            assert_eq!(
                pre,
                [
                    "-init_hw_device",
                    "vaapi=va:/dev/dri/renderD130",
                    "-init_hw_device",
                    "qsv=qs@va",
                    "-filter_hw_device",
                    "qs",
                ]
            );
            let vf = format!("scale=640:480,format={pixel},hwupload=extra_hw_frames=16");
            for pair in [
                ["-vf", vf.as_str()],
                ["-async_depth", "1"],
                ["-bf", "0"],
                ["-refs", "1"],
            ] {
                assert!(post.windows(2).any(|w| w == pair), "{post:?}");
            }
            if codec == VideoCodecType::KH265 {
                assert!(post.windows(2).any(|w| w == ["-gpb", "0"]), "{post:?}");
                let bufsize = post
                    .windows(2)
                    .find_map(|w| (w[0] == "-bufsize").then_some(w[1].as_str()))
                    .and_then(|s| s.strip_suffix('k'))
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap();
                assert!(bufsize >= 4000, "{post:?}");
            }
            let (_, pre, _) = build_ffmpeg_encoder_args(&cfg, EncoderBackend::Software, None);
            assert!(pre.is_empty());
            let (_, pre, _) = build_ffmpeg_encoder_args(&cfg, EncoderBackend::Vaapi, None);
            assert_eq!(pre, ["-vaapi_device", "/dev/dri/renderD130"]);
        }
    }

    #[test]
    #[ignore = "requires an Intel GPU with H.264 and HEVC Main10 QSV encoding"]
    fn live_qsv_annex_b_frames() {
        let (backend, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Qsv, None).unwrap();
        for (codec, bit_depth_10) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
        ] {
            let cfg = VideoEncoderConfig {
                codec, backend, bit_depth_10, device: device.clone(), ..Default::default()
            };
            let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, backend, None);
            let output = std::process::Command::new("ffmpeg")
                .args(["-v", "error"]).args(pre)
                .args(["-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=60", "-frames:v", "60"])
                .args(post).output().unwrap();
            assert!(output.status.success(), "{name}: {}", String::from_utf8_lossy(&output.stderr));
            let mut splitter = VideoFrameSplitter::new(codec);
            let mut frames = splitter.push(&output.stdout);
            frames.extend(splitter.flush_pending());
            assert_eq!(frames.len(), 60, "{name}, 10-bit={bit_depth_10}");
            assert!(is_keyframe_au(codec, &frames[0]));
        }
    }

    #[test]
    fn svt_av1_uses_svt_low_delay_params() {
        let (name, args) = resolve_ffmpeg_encoder(VideoCodecType::KAv1, EncoderBackend::Svt);
        assert_eq!(name, "libsvtav1");
        let preset = args
            .windows(2)
            .find_map(|w| (w[0] == "-preset").then_some(w[1]))
            .expect("missing -preset");
        assert_eq!(preset, "12");
        let params = args
            .windows(2)
            .find_map(|w| (w[0] == "-svtav1-params").then_some(w[1]))
            .expect("missing -svtav1-params");
        assert!(params.contains("pred-struct=1"), "{params}");
        assert!(params.contains("rc=2"), "{params}");
        assert!(params.contains("lookahead=0"), "{params}");
        assert!(!params.contains("low-delay=1"), "{params}");
        let (sw_name, _) = resolve_ffmpeg_encoder(VideoCodecType::KAv1, EncoderBackend::Software);
        assert_eq!(sw_name, "libaom-av1");
    }

    #[test]
    #[ignore = "requires FFmpeg built with libsvtav1"]
    fn live_svt_av1_ivf_frames() {
        let cfg = VideoEncoderConfig {
            width: 1280,
            height: 720,
            fps: 60,
            gop: 60,
            bitrate_kbps: 15_000,
            codec: VideoCodecType::KAv1,
            backend: EncoderBackend::Svt,
            ..Default::default()
        };
        let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, EncoderBackend::Svt, None);
        let output = std::process::Command::new("ffmpeg")
            .args(["-v", "error"])
            .args(pre)
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1280x720:rate=60",
                "-frames:v",
                "60",
            ])
            .args(post)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut splitter = VideoFrameSplitter::new(VideoCodecType::KAv1);
        let mut frames = splitter.push(&output.stdout);
        frames.extend(splitter.flush_pending());
        assert_eq!(frames.len(), 60, "{name}");
    }

    #[test]
    fn vulkan_video_ffmpeg_args_support_all_four_formats() {
        for (codec, bit_depth_10, expected_name, expected_upload) in [
            (VideoCodecType::KH264, false, "h264_vulkan", "format=nv12,hwupload"),
            (VideoCodecType::KH265, false, "hevc_vulkan", "format=nv12,hwupload"),
            (VideoCodecType::KH265, true, "hevc_vulkan", "format=p010,hwupload"),
            (VideoCodecType::KAv1, false, "av1_vulkan", "format=nv12,hwupload"),
        ] {
            let cfg = VideoEncoderConfig {
                codec,
                bit_depth_10,
                backend: EncoderBackend::Vulkan,
                device: Some("5d1c41e4-618d-d7d1-eb3a-5045544c85f6".into()),
                ..Default::default()
            };
            let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, EncoderBackend::Vulkan, None);
            assert_eq!(name, expected_name);
            assert_eq!(
                pre,
                [
                    "-init_hw_device",
                    "vulkan=vk:5d1c41e4-618d-d7d1-eb3a-5045544c85f6",
                    "-filter_hw_device",
                    "vk",
                ]
            );
            assert!(post.windows(2).any(|w| w == ["-vf", expected_upload]), "{post:?}");
            assert!(post.windows(2).any(|w| w == ["-rc_mode", "cbr"]), "{post:?}");
            assert!(post.windows(2).any(|w| w == ["-tune", "ull"]), "{post:?}");
            if bit_depth_10 {
                assert!(post.windows(2).any(|w| w == ["-profile:v", "main10"]), "{post:?}");
            }
        }
    }

    #[test]
    fn anv_debug_merges_video_encode_token() {
        assert_eq!(merge_anv_debug(None), "video-encode");
        assert_eq!(merge_anv_debug(Some("")), "video-encode");
        assert_eq!(merge_anv_debug(Some("video-encode")), "video-encode");
        assert_eq!(merge_anv_debug(Some("sync,video-encode")), "sync,video-encode");
        assert_eq!(merge_anv_debug(Some("sync")), "sync,video-encode");
    }

    #[test]
    #[ignore = "requires Intel iGPU with Mesa ANV Vulkan Video encode"]
    fn live_vulkan_video_intel_igpu() {
        let intel = crate::media::gpu::encoder_gpus()
            .into_iter()
            .find(|g| g.vendor == 0x8086)
            .expect("expected Intel GPU");
        let (backend, device) =
            crate::media::gpu::resolve_gpu(EncoderBackend::Vulkan, Some(&intel.id)).unwrap();
        assert_eq!(backend, EncoderBackend::Vulkan);
        let anv = anv_debug_with_video_encode();
        for (codec, bit_depth_10) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
        ] {
            let cfg = VideoEncoderConfig {
                codec,
                backend,
                bit_depth_10,
                device: device.clone(),
                ..Default::default()
            };
            let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, backend, None);
            let mut cmd = std::process::Command::new("ffmpeg");
            if let Some(ref v) = anv {
                cmd.env("ANV_DEBUG", v);
            }
            let output = cmd
                .args(["-v", "error"])
                .args(pre)
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=1280x720:rate=60",
                    "-frames:v",
                    "60",
                ])
                .args(post)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "Intel {name} (10-bit={bit_depth_10}): {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut splitter = VideoFrameSplitter::new(codec);
            let mut frames = splitter.push(&output.stdout);
            frames.extend(splitter.flush_pending());
            assert_eq!(frames.len(), 60, "Intel {name}, 10-bit={bit_depth_10}");
            assert!(is_keyframe_au(codec, &frames[0]), "Intel {name} missing keyframe");
        }
    }

    #[test]
    #[ignore = "requires GPU with Vulkan Video encode"]
    fn live_vulkan_video_all_formats() {
        let (backend, device) =
            crate::media::gpu::resolve_gpu(EncoderBackend::Vulkan, None).unwrap();
        assert_eq!(backend, EncoderBackend::Vulkan);
        let anv = anv_debug_with_video_encode();
        for (codec, bit_depth_10) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
            (VideoCodecType::KAv1, false),
        ] {
            let cfg = VideoEncoderConfig {
                codec,
                backend,
                bit_depth_10,
                device: device.clone(),
                ..Default::default()
            };
            let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, backend, None);
            let mut cmd = std::process::Command::new("ffmpeg");
            if let Some(ref v) = anv {
                cmd.env("ANV_DEBUG", v);
            }
            let output = cmd
                .args(["-v", "error"])
                .args(pre)
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=1280x720:rate=60",
                    "-frames:v",
                    "60",
                ])
                .args(post)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{name} (10-bit={bit_depth_10}): {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut splitter = VideoFrameSplitter::new(codec);
            let mut frames = splitter.push(&output.stdout);
            frames.extend(splitter.flush_pending());
            assert_eq!(frames.len(), 60, "{name}, 10-bit={bit_depth_10}");
            if codec != VideoCodecType::KAv1 {
                assert!(is_keyframe_au(codec, &frames[0]), "{name} missing keyframe");
            }
        }
    }

    #[test]
    fn desktop_encoder_flushes_each_access_unit() {
        let cfg = VideoEncoderConfig::default();
        for backend in [
            EncoderBackend::Nvenc,
            EncoderBackend::Vaapi,
            EncoderBackend::Qsv,
            EncoderBackend::Software,
        ] {
            let (_, _, post) = build_ffmpeg_encoder_args(&cfg, backend, Some("scale=640:480"));
            assert!(
                post.windows(2).any(|w| w == ["-flush_packets", "1"]),
                "missing -flush_packets for {backend:?}"
            );
        }
    }

    #[test]
    fn flushes_single_hevc_idr_and_p_frame_without_lookahead() {
        let mut s = VideoFrameSplitter::new(VideoCodecType::KH265);
        // Complete single IDR frame: VPS + SPS + PPS + IDR_W_RADL (first_slice=1 -> 0x80)
        let mut idr = Vec::new();
        idr.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C]);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01]);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC0]);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x80, 0xAA, 0xBB]);

        assert!(s.push(&idr).is_empty());
        assert!(s.has_pending());
        let flushed = s.flush_pending().expect("IDR AU should flush immediately");
        assert_eq!(&flushed[..], &idr[..]);
        assert!(!s.has_pending());
        assert!(is_keyframe_au(VideoCodecType::KH265, &flushed));

        // Single P-frame: TRAIL_R (nal_type=1 -> 0x02, first_slice=1 -> 0x80)
        let p_frame = [0, 0, 0, 1, 0x02, 0x01, 0x80, 0x11, 0x22];
        assert!(s.push(&p_frame).is_empty());
        assert!(s.has_pending());
        let flushed_p = s.flush_pending().expect("P-frame should flush");
        assert_eq!(&flushed_p[..], &p_frame[..]);
        assert!(!is_keyframe_au(VideoCodecType::KH265, &flushed_p));

        // Orphan VPS+SPS without VCL slice yet must NOT flush prematurely
        let orphan_hdr = [0, 0, 0, 1, 0x40, 0x01, 0x0C, 0, 0, 0, 1, 0x42, 0x01, 0x01];
        assert!(s.push(&orphan_hdr).is_empty());
        assert!(!s.has_pending());
        assert!(s.flush_pending().is_none());
    }

    #[test]
    fn splits_hevc_prefix_sei_as_new_au_and_keeps_suffix_sei_attached() {
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH265);
        let mut stream = Vec::new();
        // Frame 1: PREFIX_SEI (nal_type 39 -> b0 = 0x4E) + IDR slice (nal_type 19 -> 0x26, b2 = 0x80)
        //          + SUFFIX_SEI (nal_type 40 -> b0 = 0x50)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x4E, 0x01, 0x01, 0x11]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x80, 0xAA]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x50, 0x01, 0x02, 0x22]);
        // Frame 2: PREFIX_SEI (nal_type 39 -> 0x4E) + P slice (nal_type 1 -> 0x02, b2 = 0x80)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x4E, 0x01, 0x01, 0x33]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x02, 0x01, 0x80, 0xBB]);
        // Frame 3: PREFIX_SEI (nal_type 39) triggers flush of Frame 2 immediately!
        stream.extend_from_slice(&[0, 0, 0, 1, 0x4E, 0x01, 0x01, 0x44]);

        let aus = s.push(&stream);
        assert_eq!(aus.len(), 2);
        // AU 0 starts with Frame 1 PREFIX_SEI, includes IDR + SUFFIX_SEI, and does NOT include Frame 2 PREFIX_SEI
        assert_eq!(
            &aus[0][..],
            &[
                0, 0, 0, 1, 0x4E, 0x01, 0x01, 0x11, // Frame 1 PREFIX_SEI
                0, 0, 0, 1, 0x26, 0x01, 0x80, 0xAA, // Frame 1 IDR
                0, 0, 0, 1, 0x50, 0x01, 0x02, 0x22, // Frame 1 SUFFIX_SEI
            ]
        );
        // AU 1 starts with Frame 2 PREFIX_SEI + Frame 2 P slice
        assert_eq!(
            &aus[1][..],
            &[
                0, 0, 0, 1, 0x4E, 0x01, 0x01, 0x33, // Frame 2 PREFIX_SEI
                0, 0, 0, 1, 0x02, 0x01, 0x80, 0xBB, // Frame 2 P slice
            ]
        );
    }

    #[test]
    fn splits_h264_sei_as_new_au() {
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH264);
        let mut stream = Vec::new();
        // Frame 1: SPS (0x67) + PPS (0x68) + SEI (nal_type 6 -> 0x06) + IDR (0x65)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x06, 0x05, 0x01]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
        // Frame 2: SEI (0x06) + non-IDR (0x41, first_mb=0 -> 0x9A)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x06, 0x05, 0x02]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02]);
        // Frame 3: SEI (0x06) triggers flush of Frame 2
        stream.extend_from_slice(&[0, 0, 0, 1, 0x06, 0x05, 0x03]);

        let aus = s.push(&stream);
        assert_eq!(aus.len(), 2);
        assert!(aus[0].starts_with(&[0, 0, 0, 1, 0x67]));
        assert!(!aus[0].ends_with(&[0x06, 0x05, 0x02]));
        assert_eq!(
            &aus[1][..],
            &[
                0, 0, 0, 1, 0x06, 0x05, 0x02, // Frame 2 SEI
                0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02, // Frame 2 slice
            ]
        );
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264 and libx265"]
    fn ffmpeg_hevc_startup_feedback_preserves_first_pose_and_idr_multislice_tail() {
        for (codec, encoder, params, opts) in [
            (VideoCodecType::KH264, "libx264", "-x264-params", "slices=2:threads=2"),
            (VideoCodecType::KH265, "libx265", "-x265-params", "slices=2:pools=2:log-level=error"),
        ] {
            let mut args = vec!["-f".into(), ffmpeg_output_format(codec).into(), "pipe:1".into()];
            let mut pipe = EncoderPipe::new(codec, Some(&mut args));
            let output = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=2",
                    "-frames:v", "1", "-c:v", encoder, "-preset", "ultrafast", "-tune", "zerolatency",
                    params, opts]).args(&args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let mut out = Vec::new();
            pipe.push(&output.stdout, &mut out).unwrap();
            assert_eq!(out.len(), 1);
            let picture = out.pop().unwrap();
            let mut off = 0;
            let mut slices = Vec::new();
            while let Some((i, n)) = find_start_code(&picture, off) {
                off = i + n;
                let idr = if codec == VideoCodecType::KH264 { picture[off] & 31 == 5 }
                    else { matches!((picture[off] >> 1) & 63, 16..=21) };
                if idr { slices.push((i,n)); }
            }
            assert!(slices.len() >= 2);
            let (start, prefix) = slices[1];
            let second = output.stdout.len() - picture.len() + start;
            for split in [second/2, second, second+prefix, second+prefix+1, second+prefix+2, output.stdout.len()-1] {
                let mut pipe = EncoderPipe::new(codec, Some(&mut vec!["-f".into(), ffmpeg_output_format(codec).into(), "pipe:1".into()]));
                pipe.push(&output.stdout[..split], &mut out).unwrap();
                assert!(out.is_empty());
                pipe.push(&output.stdout[split..], &mut out).unwrap();
                assert_eq!(out.as_slice(), std::slice::from_ref(&picture));
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg with libx264 and libx265"]
    async fn ffmpeg_hevc_startup_feedback_preserves_first_pose_and_idr_on_input_eof() {
        for codec in [VideoCodecType::KH264, VideoCodecType::KH265] {
            let cfg = VideoEncoderConfig {
                width: 320, height: 240, fps: 2, codec,
                backend: EncoderBackend::Software, ..Default::default()
            };
            let (raw, input) = mpsc::channel(2);
            let (encoded, mut output) = mpsc::channel(8);
            let (_kf, keyframes) = mpsc::channel(1);
            let (_stop, stop) = watch::channel(false);
            let (_rate, rate) = watch::channel(cfg.bitrate_kbps);
            spawn_ffmpeg_worker(cfg, "rgb0", input, encoded, keyframes, stop, rate, false);
            tokio::time::timeout(Duration::from_secs(8), async {
                for pose in 1..=3 {
                    raw.send((vec![pose; 320 * 240 * 4], pose)).await.unwrap();
                }
                drop(raw);
                for pose in 1..=3 {
                    let (au, meta) = output.recv().await.unwrap();
                    assert_eq!(meta, Some(pose));
                    if pose == 1 { assert!(is_vr_keyframe_au(codec, &au)); }
                }
                assert!(output.recv().await.is_none());
            }).await.unwrap();
        }
    }

    #[test]
    fn framed_pipe_keeps_both_slices_and_static_tail_across_every_split() {
        for codec in [VideoCodecType::KH264, VideoCodecType::KH265] {
            let slice = if codec == VideoCodecType::KH264 { [0x65, 0x88, 0x21] } else { [0x26, 1, 0x80] };
            let pic = [&[0,0,0,1][..], &slice, &[0,0,1, slice[0], 1, 0x22]].concat();
            let header = format!("0, 1, 1, 1, {}, 0xdeadbeef\n", pic.len());
            let data = [b"#software: test\n".as_slice(), header.as_bytes(), &pic, header.as_bytes(), &pic].concat();
            for split in 0..=data.len() {
                let (_, _, mut args) = build_ffmpeg_encoder_args(&VideoEncoderConfig::default(), EncoderBackend::Software, None);
                let mut reader = EncoderPipe::new(codec, Some(&mut args));
                let mut frames = Vec::new();
                let mut out = Vec::new();
                for chunk in [&data[..split], &[], &data[split..]] {
                    reader.push(chunk, &mut out).unwrap();
                    frames.append(&mut out);
                }
                assert_eq!(frames.len(), 2);
                assert!(frames.iter().all(|f| f.as_ref() == pic));
            }
        }
    }

    #[test]
    fn flush_pending_releases_frame_stuck_behind_a_short_prefix() {
        // A complete access unit followed by a truncated start code: nothing more will ever
        // arrive for it, so the pending frame must not be held back.
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH264);
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]); // IDR slice
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02]); // P slice
        stream.extend_from_slice(&[0, 0]); // trailing prefix that can never become a NAL
        let out = s.push(&stream);
        // The IDR is emitted as soon as the next slice starts a new unit; only the P slice plus
        // the truncated prefix stay behind.
        assert_eq!(out.len(), 1, "IDR must be delivered immediately");
        assert!(s.has_pending());

        let flushed = s.flush_pending().expect("pending frame is released");
        assert!(
            flushed.windows(6).any(|w| w == [0, 0, 0, 1, 0x41, 0x9A]),
            "flushed unit must carry the P slice"
        );
        assert!(
            flushed.ends_with(&[0, 0]),
            "the unterminated prefix stays attached to no frame"
        );
        assert!(!s.has_pending());
        assert!(s.flush_pending().is_none());
    }

    #[test]
    fn fast_start_code_matches_scalar_reference() {
        fn scalar(buf: &[u8], from: usize) -> Option<(usize, usize)> {
            let mut i = from;
            while i + 3 <= buf.len() {
                if buf[i] == 0 && buf[i + 1] == 0 {
                    if buf[i + 2] == 1 {
                        return Some((i, 3));
                    }
                    if i + 4 <= buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                        return Some((i, 4));
                    }
                }
                i += 1;
            }
            None
        }

        let samples: &[&[u8]] = &[
            &[],
            &[0],
            &[0, 0],
            &[0, 0, 1],
            &[0, 0, 0, 1],
            &[0, 0, 0, 0, 1, 0x65],
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 0, 1, 0xAA],
            &[0x11, 0, 0x22, 0, 0, 0x33, 0, 0, 0, 1, 0x44, 0, 0, 1],
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            &[0x80, 0x81, 0x01, 0xFF, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01],
        ];
        for buf in samples {
            for from in 0..=buf.len() {
                assert_eq!(find_start_code(buf, from), scalar(buf, from));
            }
        }
    }
}

#[cfg(test)]
mod keyframe_tests {
    use super::*;

    #[test]
    fn annexb_keyframe_detection() {
        let h264_idr = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x65, 9];
        let h264_p = [0, 0, 0, 1, 0x41, 9, 9];
        assert_eq!(
            annexb_is_keyframe(VideoCodecType::KH264, &h264_idr),
            Some(true)
        );
        assert_eq!(
            annexb_is_keyframe(VideoCodecType::KH264, &h264_p),
            Some(false)
        );
        // H.265: VPS (32) then IDR_W_RADL (19); TRAIL_R (1) is not a keyframe.
        let h265_idr = [0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x26, 1, 7];
        let h265_p = [0, 0, 1, 0x02, 1, 7];
        assert_eq!(
            annexb_is_keyframe(VideoCodecType::KH265, &h265_idr),
            Some(true)
        );
        assert_eq!(
            annexb_is_keyframe(VideoCodecType::KH265, &h265_p),
            Some(false)
        );
        assert_eq!(annexb_is_keyframe(VideoCodecType::KAv1, &h264_idr), None);
    }

    #[test]
    fn qsv_ffmpeg_args_reduce_hw_frames_and_enable_h264_low_power() {
        let cfg = VideoEncoderConfig {
            codec: VideoCodecType::KH264,
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        let (enc, _, post) = build_ffmpeg_encoder_args(&cfg, EncoderBackend::Qsv, None);
        assert_eq!(enc, "h264_qsv");
        assert!(post.iter().any(|a| a.contains("extra_hw_frames=16")));
        assert!(!post.iter().any(|a| a.contains("extra_hw_frames=64")));

        let mut args = vec!["-async_depth".to_string(), "1".to_string()];
        apply_qsv_tuning_args("h264_qsv", 1920, 1, true, true, None, &mut args);
        assert_eq!(
            args,
            ["-async_depth", "1", "-low_power", "1", "-low_delay_brc", "1"]
        );

        let mut disabled = vec!["-async_depth".to_string(), "1".to_string()];
        apply_qsv_tuning_args("h264_qsv", 1920, 2, false, true, Some(2), &mut disabled);
        assert_eq!(disabled, ["-async_depth", "2"]);

        let mut hevc = vec!["-async_depth".to_string(), "1".to_string()];
        apply_qsv_tuning_args("hevc_qsv", 1920, 2, true, true, None, &mut hevc);
        assert_eq!(
            hevc,
            ["-async_depth", "1", "-low_power", "1", "-tile_cols", "2"]
        );
    }
}
