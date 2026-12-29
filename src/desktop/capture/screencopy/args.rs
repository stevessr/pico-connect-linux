use tokio::process::Command;
use tracing::warn;

use super::super::pipewire::{keyframe_interval, vbv_kbps};
use crate::media::encoder::{EncoderBackend, VideoEncoderConfig};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;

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

pub(in crate::desktop::capture) fn recorder_in_memory() -> bool {
    recorder_tmp().1
}

pub(in crate::desktop::capture) fn screencopy_command() -> Command {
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
pub(in crate::desktop::capture) fn direct_nvenc_args(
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
pub(in crate::desktop::capture) enum PadPlacement {
    Left,
    Right,
    Top,
    Bottom,
}

// Rotation is applied after scaling, matching wf-recorder's SHM path. Specifying
// transpose_vaapi explicitly also prevents wf-recorder appending a CPU transpose.
#[derive(Clone, Copy, Debug)]
pub(in crate::desktop::capture) struct OutputTransform {
    swap: bool,
    filters: &'static str,
    pad: PadPlacement,
}

impl OutputTransform {
    pub(in crate::desktop::capture) fn parse(name: &str) -> Option<Self> {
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
    pub(in crate::desktop::capture) fn gl_video_direction(self) -> Option<u32> {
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
pub(in crate::desktop::capture) fn rotation_of(output: &Option<String>) -> Option<OutputTransform> {
    let name = output.as_deref()?;
    OutputTransform::parse(&crate::desktop::backend::primary().output_transform(name)?)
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

pub(in crate::desktop::capture) fn should_skip_dmabuf_for_intel_hevc(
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

pub(in crate::desktop::capture) fn vaapi_prefer_low_power(
    tuning: crate::media::encoder::PerformanceTuning,
) -> bool {
    if let Ok(v) = std::env::var("PICO_VAAPI_LOW_POWER") {
        return v != "0";
    }
    tuning.vaapi_low_power && is_intel_vaapi_render_node()
}

pub(in crate::desktop::capture) fn vaapi_dmabuf_device_eligible(device: Option<&str>) -> bool {
    match device {
        None => true,
        Some(d) => d.starts_with("/dev/dri/renderD") && std::path::Path::new(d).exists(),
    }
}

pub(in crate::desktop::capture) fn dmabuf_args(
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
