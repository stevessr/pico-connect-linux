use super::{EncoderBackend, VideoEncoderConfig, effective_backend};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;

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

pub(in crate::media::encoder) fn apply_qsv_tuning_args(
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
