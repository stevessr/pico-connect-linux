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

#[cfg(test)]
use std::time::Duration;

mod tuning;
pub use tuning::{
    CrossGpuDmabufMode, CudaSchedMode, NvencQualityMode, PerformanceTuning, TcpBusyPollMode,
    TuningPreset, VplAsyncDepth, VrPerfProfile,
};

use bytes::{Bytes, BytesMut};
use tokio::process::Command;
#[cfg(test)]
use tokio::sync::{mpsc, watch};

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
    pub tuning: PerformanceTuning,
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
            tuning: PerformanceTuning::default(),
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

mod ffmpeg_args;
mod raw_pipe;
mod splitters;
#[cfg(test)]
mod tests;
pub use ffmpeg_args::{
    build_ffmpeg_encoder_args, ffmpeg_output_format, resolve_ffmpeg_encoder,
};
#[cfg(test)]
use ffmpeg_args::apply_qsv_tuning_args;
pub use raw_pipe::{spawn_raw_frame_encoder, spawn_raw_rgb_encoder, spawn_stderr_drain};
pub(crate) use raw_pipe::spawn_ffmpeg_worker;
#[cfg(test)]
pub(crate) use raw_pipe::spawn_rate_controlled_encoder;
pub use splitters::{AnnexBAuSplitter, IvfFrameSplitter, VideoFrameSplitter, is_keyframe_au};
pub(crate) use splitters::{EncoderPipe, find_start_code, is_desktop_keyframe_au, is_vr_keyframe_au};

