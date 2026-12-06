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

use bytes::Bytes;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::desktop::virtual_display::{PipeWireSource, VirtualDisplayManager};
use crate::media::dynamic_packet::{
    DynamicExtension, PicoDynamicHeader, PoseHeader, VideoPacketFormat,
    serialize_dynamic_extension_packet,
};
use crate::media::encoder::{
    CaptureSource, EncoderBackend, VideoEncoderConfig, VideoFrameSplitter,
    build_ffmpeg_encoder_args, effective_backend, is_keyframe_au, spawn_stderr_drain,
};
use crate::proto::ps_rpc::package_config::PackageType;
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;

const AU_IDLE_FLUSH: Duration = Duration::from_millis(2);
const STREAM_STALL_TIMEOUT: Duration = Duration::from_secs(5);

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

fn package_desktop_au(package_type: VideoPacketFormat, frame_index: u32, au: Bytes) -> Bytes {
    let t_ms = now_ms();
    let t_ns = now_ns();
    match package_type.kind {
        PackageType::KDynamicExtension => {
            let exts = [
                DynamicExtension::TimeStatics {
                    pose_generated_timestamp_ns: t_ns,
                    capture_start_timestamp_ns: t_ns,
                    present_time_cost_ns: 0,
                },
                DynamicExtension::CodecInfo {
                    start_timestamp_ms: t_ms,
                    finish_timestamp_ms: t_ms,
                },
            ];
            serialize_dynamic_extension_packet(frame_index, &exts, &au)
        }
        PackageType::KRaw => au,
        _ => {
            // 10.6.6 headsets (PICO 4 Ultra) compute `(hmd_uptime_ns - timestamp_ns) / 1e6` at
            // `0x20..0x28` and check both `0x28..0x30` stats `>= 1`. Never pass PC Unix epoch
            // (~1.79e18 ns) or 0 stats here, or frames look expired / trigger invalid stats.
            let (timestamp_ns, stat_encode_start, stat_encode_finish) =
                if package_type.legacy_dynamic {
                    (0, 1, 1)
                } else {
                    (t_ns, 0, 0)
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
            hdr.serialize_versioned(&au, package_type.legacy_dynamic)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_desktop_au(
    au: Bytes,
    codec: VideoCodecType,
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
    if ch != *last_sent_ch {
        *last_sent_ch = ch;
        *awaiting_initial_idr = true;
    }
    let is_kf = is_keyframe_au(codec, &au);
    if *awaiting_initial_idr && !is_kf {
        return;
    }
    *awaiting_initial_idr = false;
    let pkt = package_desktop_au(package_type, *frame_index, au);
    if *frames_sent == 0
        && let Some(msg) = first_tx_msg
    {
        info!(display = %display_id, channel = ch, bytes = pkt.len(), "{msg}");
    }
    sender.try_send_video_frame(ch, pkt, is_kf);
    *frame_index = frame_index.wrapping_add(1);
    *frames_sent += 1;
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

pub(crate) fn needs_physical_portal(source: CaptureSource) -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        && (source == CaptureSource::PipeWire
            || (source == CaptureSource::Auto && !prefer_screencopy()))
}

// wf-recorder hardcodes /tmp/wf-recorder-shared-* for its mmap buffers.
// With a disk-backed /tmp, compositor writes to those mappings can block even
// the physical pointer on writeback. Isolate only the recorder's /tmp.
fn screencopy_command() -> Command {
    use std::sync::OnceLock;
    static PRIVATE_TMP: OnceLock<bool> = OnceLock::new();
    let private = *PRIVATE_TMP.get_or_init(|| {
        let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: statfs initializes fs on success; the pathname is NUL terminated.
        if unsafe { libc::statfs(c"/tmp".as_ptr(), fs.as_mut_ptr()) } == 0
            && unsafe { fs.assume_init() }.f_type == libc::TMPFS_MAGIC
        {
            return false;
        }
        let ok = std::process::Command::new("bwrap")
            .args([
                "--bind", "/", "/", "--dev-bind", "/dev", "/dev", "--tmpfs", "/tmp", "--", "true",
            ])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            warn!("disk-backed /tmp: install bubblewrap or mount /tmp on tmpfs to avoid screencopy writeback stalls; continuing without private /tmp");
        }
        ok
    });
    if private {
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
fn direct_nvenc_args(cfg: &VideoEncoderConfig, output: &str, swap: bool) -> Vec<String> {
    let (w, h) = if swap {
        (cfg.height, cfg.width)
    } else {
        (cfg.width, cfg.height)
    };
    let (codec, mux) = if cfg.codec == VideoCodecType::KH265 {
        ("hevc_nvenc", "hevc")
    } else {
        ("h264_nvenc", "h264")
    };
    let rate = cfg.bitrate_kbps.max(500);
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
        &format!("fps={},scale={w}:{h}:flags=fast_bilinear", cfg.fps),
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
        format!("bufsize={}k", rate.div_ceil(4)),
        format!("g={}", (cfg.fps / 2).max(15)),
    ] {
        args.extend(["-p".into(), opt]);
    }
    args
}

// Rotation is applied after scaling, matching wf-recorder's SHM path. Specifying
// transpose_vaapi explicitly also prevents wf-recorder appending a CPU transpose.
#[derive(Clone, Copy, Debug)]
struct OutputTransform {
    swap: bool,
    filters: &'static str,
}

impl OutputTransform {
    fn parse(name: &str) -> Option<Self> {
        let (swap, filters) = match name {
            "Normal" => (false, ""),
            "90" => (true, ",transpose_vaapi=dir=clock"),
            "180" => (false, ",transpose_vaapi=dir=reversal"),
            "270" => (true, ",transpose_vaapi=dir=cclock"),
            "Flipped" => (false, ",transpose_vaapi=dir=hflip"),
            "Flipped90" => (true, ",transpose_vaapi=dir=clock,transpose_vaapi=dir=hflip"),
            "Flipped180" => (false, ",transpose_vaapi=dir=vflip"),
            "Flipped270" => (
                true,
                ",transpose_vaapi=dir=cclock,transpose_vaapi=dir=hflip",
            ),
            _ => return None,
        };
        Some(Self { swap, filters })
    }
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

fn dmabuf_args(
    cfg: &VideoEncoderConfig,
    output: &str,
    transform: OutputTransform,
    low_power: bool,
) -> Vec<String> {
    // No hwupload/hwdownload: the VAAPI-only filter must accept a hardware frame
    // or fail. Let wf-recorder select the compositor's DRM device on hybrid GPUs.
    // Place scale_vaapi before wf-recorder's implicit trailing fps=<fps> filter
    // so downscaling happens before rate pacing without stalling 3-display VDENC.
    let (w, h) = if transform.swap {
        (cfg.height, cfg.width)
    } else {
        (cfg.width, cfg.height)
    };
    let (enc, mux) = if cfg.codec == VideoCodecType::KH265 {
        ("hevc_vaapi", "hevc")
    } else {
        ("h264_vaapi", "h264")
    };
    let rate = cfg.bitrate_kbps.max(500);
    let gop = (cfg.fps / 2).max(15);
    let filter = format!(
        "scale_vaapi=w={w}:h={h}:format=nv12:mode=fast{}",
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
        &format!("bufsize={}k", rate.div_ceil(4)),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if low_power {
        args.extend(["-p".into(), "low_power=1".into()]);
    }
    args.extend(["-m".into(), mux.into(), "-f".into(), "pipe:1".into()]);
    args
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
    sender: PeerSender,
    mut keyframe_rx: mpsc::Receiver<()>,
    mut stop_rx: watch::Receiver<bool>,
) {
    // Normalize dimensions to valid even values
    cfg.width = (cfg.width.max(320)) & !1;
    cfg.height = (cfg.height.max(240)) & !1;
    cfg.fps = cfg.fps.clamp(15, 144);

    tokio::spawn(async move {
        let vdisp_sc = vdisp_mgr.screencopy_target(&display_id);
        let (screencopy_wayland_display, screencopy_output) = match vdisp_sc {
            Some((wd, out)) => (wd, Some(out)),
            None => (None, physical_output),
        };
        let resolved_capture = match capture_source {
            CaptureSource::Auto
                if screencopy_output.is_some()
                    && (screencopy_wayland_display.is_some() || prefer_screencopy()) =>
            {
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
        };

        if resolved_capture == CaptureSource::PipeWire {
            // If the Wayland ScreenCast portal prompt is still waiting for user approval in the
            // background, wait here without blocking PeerSession KeepAlive!
            if vdisp_mgr.pipewire_node_id(&display_id).await.is_none()
                && vdisp_mgr.is_physical_in_flight()
            {
                info!(
                    display = %display_id,
                    "waiting for Wayland ScreenCast portal approval in background..."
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

            let has_pw = vdisp_mgr.pipewire_node_id(&display_id).await.is_some()
                || std::env::var("PICO_PW_NODE")
                    .ok()
                    .and_then(|s| s.parse::<u32>().ok())
                    .is_some();

            if has_pw {
                run_gstreamer_pipewire_capture(
                    display_id,
                    vdisp_mgr,
                    video_channel,
                    package_type,
                    cfg,
                    sender,
                    keyframe_rx,
                    stop_rx,
                )
                .await;
                return;
            } else {
                warn!(
                    display = %display_id,
                    "no PipeWire node_id or PICO_PW_NODE available; falling back to testsrc2 pattern"
                );
            }
        }

        let effective_capture = if resolved_capture == CaptureSource::PipeWire {
            CaptureSource::TestPattern
        } else {
            resolved_capture
        };

        let mut backend = effective_backend(cfg.backend);
        let mut frame_index: u32 = 1;
        let mut last_kf_restart = Instant::now() - Duration::from_secs(5);
        let scale_filter = format!("scale={}:{}", cfg.width, cfg.height);

        let mut transform = None;
        if effective_capture == CaptureSource::Screencopy
            && screencopy_wayland_display.is_none()
            && cfg.backend != EncoderBackend::Software
            && !cfg.bit_depth_10
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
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
        let mut dma = transform.filter(|_| {
            matches!(cfg.backend, EncoderBackend::Auto | EncoderBackend::Vaapi) && !skip_vaapi_hevc
        });
        let mut nvenc = transform.filter(|_| backend == EncoderBackend::Nvenc);
        let mut vaapi_low_power = vaapi_prefer_low_power();

        'encoder_loop: while !*stop_rx.borrow() {
            let direct = dma.is_some() || nvenc.is_some();
            let (mut enc_name, pre_input, post_input) =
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
                    enc_name = if cfg.codec == VideoCodecType::KH265 {
                        "hevc_vaapi"
                    } else {
                        "h264_vaapi"
                    };
                }
                CaptureSource::Screencopy if nvenc.is_some() => {
                    program = "wf-recorder";
                    args = direct_nvenc_args(
                        &cfg,
                        screencopy_output.as_deref().unwrap(),
                        nvenc.unwrap().swap,
                    );
                }
                CaptureSource::Screencopy => {
                    let output = screencopy_output
                        .as_deref()
                        .expect("physical screencopy output");
                    // wf-recorder handles wl_output transforms and shm stride. NUT
                    // preserves frame dimensions/pixel format without a lossy encode.
                    let mut cmd = screencopy_command();
                    if let Some(ref wd) = screencopy_wayland_display {
                        cmd.env("WAYLAND_DISPLAY", wd).env_remove("DISPLAY");
                    }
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
                            warn!(%output, %e, "could not start wf-recorder");
                            return;
                        }
                    };
                    if let Some(stderr) = proc.stderr.take() {
                        spawn_stderr_drain(stderr, "screencopy");
                    }
                    let Some(fd) = proc.stdout.take().and_then(|s| s.into_owned_fd().ok()) else {
                        warn!(%output, "could not open screencopy frame pipe");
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
                    let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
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
                "starting desktop video stream"
            );

            let mut command = if direct {
                screencopy_command()
            } else {
                Command::new(program)
            };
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
                        warn!(%e, "direct screencopy unavailable; trying next capture path");
                        continue;
                    }
                    if backend != EncoderBackend::Software {
                        warn!(
                            display = %display_id,
                            encoder = enc_name,
                            "ffmpeg spawn failed ({e}); falling back to software encoder"
                        );
                        backend = EncoderBackend::Software;
                        continue;
                    }
                    warn!(
                        display = %display_id,
                        "ffmpeg failed to spawn ({e}); waiting for stream stop"
                    );
                    while !*stop_rx.borrow() {
                        if stop_rx.changed().await.is_err() {
                            break;
                        }
                    }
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

            let mut splitter = VideoFrameSplitter::new(cfg.codec);
            let mut buf = vec![0u8; 64 * 1024];
            let mut frames_this_run: u64 = 0;
            let mut frames_sent: u64 = 0;
            let mut last_sent_ch: u8 = 0;
            let mut awaiting_initial_idr = true;
            let mut restart_for_keyframe = false;
            let mut stalled = false;
            let mut flush_pending = false;

            let stall_sleep = tokio::time::sleep(STREAM_STALL_TIMEOUT);
            tokio::pin!(stall_sleep);
            let flush_sleep = tokio::time::sleep(AU_IDLE_FLUSH);
            tokio::pin!(flush_sleep);
            loop {
                tokio::select! {
                    _ = &mut flush_sleep, if flush_pending => {
                        flush_pending = false;
                        if let Some(au) = splitter.flush_pending() {
                            emit_desktop_au(
                                au,
                                cfg.codec,
                                package_type,
                                &mut frame_index,
                                &mut frames_this_run,
                                &mut frames_sent,
                                &video_channel,
                                &sender,
                                &mut last_sent_ch,
                                &mut awaiting_initial_idr,
                                &display_id,
                                None,
                            );
                        }
                    }
                    _ = &mut stall_sleep => {
                        if frames_this_run == 0 && dma.is_some() {
                            warn!(%display_id, "DMA-BUF capture timed out before first access unit");
                            break;
                        } else if frames_this_run > 0 {
                            warn!(%display_id, aus = frames_this_run, "desktop video capture stalled; restarting stream");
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
                                "stopping desktop video stream"
                            );
                            let _ = child.kill().await;
                            break 'encoder_loop;
                        }
                    }
                    Some(()) = keyframe_rx.recv() => {
                        // Direct stream emits an IDR every <=0.5s. Restarting the
                        // capture client would take longer and interrupt every pending frame.
                        if !direct && last_kf_restart.elapsed() >= Duration::from_millis(250) {
                            last_kf_restart = Instant::now();
                            debug!(display = %display_id, "keyframe requested by HMD -> restarting desktop encoder for immediate IDR");
                            restart_for_keyframe = true;
                            break;
                        }
                    }
                    res = stdout.read(&mut buf) => {
                        match res {
                            Ok(0) => {
                                debug!(display = %display_id, encoder = enc_name, frames = frames_this_run, "ffmpeg desktop stream EOF");
                                break;
                            }
                            Ok(n) => {
                                stall_sleep.as_mut().reset(tokio::time::Instant::now() + STREAM_STALL_TIMEOUT);
                                for au in splitter.push(&buf[..n]) {
                                    emit_desktop_au(
                                        au,
                                        cfg.codec,
                                        package_type,
                                        &mut frame_index,
                                        &mut frames_this_run,
                                        &mut frames_sent,
                                        &video_channel,
                                        &sender,
                                        &mut last_sent_ch,
                                        &mut awaiting_initial_idr,
                                        &display_id,
                                        None,
                                    );
                                }
                                // Flush when the pipe was drained by this read (short read): `wf-recorder`
                                // flushes each packet individually (multi-chunk IDRs fill `buf.len()`
                                // on intermediate reads and arrive <0.2 ms apart, well below `AU_IDLE_FLUSH`).
                                flush_pending = n < buf.len() && splitter.has_pending();
                                if flush_pending {
                                    flush_sleep.as_mut().reset(tokio::time::Instant::now() + AU_IDLE_FLUSH);
                                }
                            }
                            Err(e) => {
                                debug!(display = %display_id, "ffmpeg read error: {e}");
                                break;
                            }
                        }
                    }
                }
            }

            let _ = child.kill().await;

            drop(producer);
            if restart_for_keyframe {
                continue;
            }
            if stalled && dma.is_some() && vaapi_low_power {
                warn!(%display_id, "low-power VA-API stalled mid-stream; trying standard VA-API");
                vaapi_low_power = false;
                continue;
            }
            if stalled && !direct && backend != EncoderBackend::Software {
                warn!(%display_id, "hardware desktop encoder stalled mid-stream; trying software");
                backend = EncoderBackend::Software;
                continue;
            }
            if frames_this_run == 0 && dma.is_some() && vaapi_low_power {
                warn!(%display_id, "DMA-BUF low_power=1 produced 0 frames; retrying standard VA-API");
                vaapi_low_power = false;
                continue;
            }
            if dma.take().is_some() || nvenc.take().is_some() {
                warn!(%display_id, frames_this_run, "direct screencopy stopped; trying next capture path");
                continue;
            }
            if frames_this_run == 0 && backend != EncoderBackend::Software {
                warn!(
                    display = %display_id,
                    encoder = enc_name,
                    "hardware desktop encoder produced 0 frames; falling back to software encoder"
                );
                backend = EncoderBackend::Software;
                continue;
            }
            break;
        }
    });
}

fn gst_nvenc_element(codec: VideoCodecType) -> Option<(&'static str, &'static str)> {
    let pair = match codec {
        VideoCodecType::KH265 => (
            "nvh265enc",
            "video/x-h265,stream-format=byte-stream,alignment=au",
        ),
        VideoCodecType::KH264 => (
            "nvh264enc",
            "video/x-h264,stream-format=byte-stream,alignment=au",
        ),
        _ => return None,
    };
    let ok = std::process::Command::new("gst-inspect-1.0")
        .arg(pair.0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok { Some(pair) } else { None }
}

/// Low-latency Wayland ScreenCast PipeWire capture & encode pipeline.
/// - On NVIDIA GPUs with GStreamer `nvcodec` (`cudaupload` + `nvh265enc`/`nvh264enc`), runs a
///   SINGLE-PROCESS 100% GPU pipeline directly from PipeWire BGRx/BGRA/NV12 into NVENC with ZERO
///   CPU color conversion, ZERO CPU scaling, and ZERO raw-pixel pipe copy (~2-4ms latency, 60-144fps!).
/// - On AMD/Intel/Software or AV1, falls back to kernel-piped `gst-launch-1.0 -> ffmpeg`.
///
/// Opens a fresh exclusive `OpenPipeWireRemote` FD per launch so multi-display and IDR restarts
/// never share or corrupt a PipeWire Unix socket.
#[allow(clippy::too_many_arguments)]
async fn run_gstreamer_pipewire_capture(
    display_id: String,
    vdisp_mgr: VirtualDisplayManager,
    video_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    cfg: VideoEncoderConfig,
    sender: PeerSender,
    mut keyframe_rx: mpsc::Receiver<()>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut backend = effective_backend(cfg.backend);
    let mut frame_index: u32 = 1;
    let mut last_kf_restart = Instant::now() - Duration::from_secs(5);
    let mut skip_portal_fd = false;
    let mut portal_reopens: u32 = 0;
    let mut direct_gst_nvenc = if backend == EncoderBackend::Nvenc {
        gst_nvenc_element(cfg.codec)
    } else {
        None
    };

    'pipeline_loop: while !*stop_rx.borrow() {
        let pw = match vdisp_mgr.open_pipewire_source(&display_id).await {
            Some(src) => src,
            None => match std::env::var("PICO_PW_NODE")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
            {
                Some(node_id) => PipeWireSource {
                    node_id,
                    pw_fd: None,
                    crop: None,
                    capture_size: None,
                },
                None => {
                    warn!(display = %display_id, "PipeWire source unavailable on pipeline launch");
                    break;
                }
            },
        };

        let use_fd = pw.pw_fd.is_some() && !skip_portal_fd;
        let path_arg = format!("path={}", pw.node_id);
        // Never let WirePlumber link a different source (e.g. a USB capture card / webcam) when
        // the target node is gone: a stale portal node id must fail, not stream the wrong video.
        let no_fallback_arg =
            "stream-properties=props,node.dont-fallback=(boolean)true,node.dont-reconnect=(boolean)true"
                .to_string();

        // ---- FAST PATH: Single-process GStreamer PipeWire -> CUDA -> NVENC (zero CPU convert/scale!) ----
        if let Some((nv_enc, out_caps)) = direct_gst_nvenc {
            let mut gst_args: Vec<String> = vec!["-q".into(), "pipewiresrc".into()];
            if use_fd {
                gst_args.push("fd=3".into());
            }
            gst_args.extend([
                path_arg.clone(),
                no_fallback_arg.clone(),
                "do-timestamp=true".into(),
                "keepalive-time=16".into(),
                "max-buffers=2".into(),
                "!".into(),
                "queue".into(),
                "max-size-buffers=2".into(),
                "leaky=downstream".into(),
            ]);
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
            let bitrate_kbps = cfg.bitrate_kbps.clamp(4_000, 80_000);
            gst_args.extend([
                "!".into(),
                "cudaupload".into(),
                "!".into(),
                nv_enc.into(),
                "preset=p1".into(),
                "tune=low-latency".into(),
                "zerolatency=true".into(),
                "rc-mode=cbr".into(),
                format!("bitrate={bitrate_kbps}"),
                format!("gop-size={}", cfg.gop.max(30)),
                "repeat-sequence-header=true".into(),
                "bframes=0".into(),
                "aud=false".into(),
                "!".into(),
                out_caps.into(),
                "!".into(),
                "fdsink".into(),
                "fd=1".into(),
            ]);

            let mut gst_cmd = Command::new("gst-launch-1.0");
            gst_cmd
                .args(&gst_args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if use_fd && let Some(ref owned_fd) = pw.pw_fd {
                let raw_fd = owned_fd.as_raw_fd();
                unsafe {
                    gst_cmd.pre_exec(move || {
                        if libc::dup2(raw_fd, 3) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }

            info!(
                display = %display_id,
                channel = video_channel.load(Ordering::Relaxed),
                pw_node = pw.node_id,
                use_portal_fd = use_fd,
                encoder = nv_enc,
                capture_size = ?pw.capture_size,
                bitrate_kbps,
                "starting direct GPU PipeWire -> CUDA -> NVENC desktop stream"
            );

            let mut gst_child = match gst_cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    warn!(display = %display_id, "gst-launch-1.0 spawn failed ({e}); falling back to FFmpeg");
                    direct_gst_nvenc = None;
                    continue;
                }
            };
            drop(pw.pw_fd);

            let mut stdout = gst_child.stdout.take().unwrap();
            if let Some(stderr) = gst_child.stderr.take() {
                spawn_stderr_drain(stderr, "pipewire-nvenc-gst");
            }

            let mut splitter = VideoFrameSplitter::new(cfg.codec);
            let mut buf = vec![0u8; 64 * 1024];
            let mut frames_this_run: u64 = 0;
            let mut frames_sent: u64 = 0;
            let mut last_sent_ch: u8 = 0;
            let mut awaiting_initial_idr = true;
            let mut restart_for_keyframe = false;
            let mut flush_pending = false;
            let flush_sleep = tokio::time::sleep(AU_IDLE_FLUSH);
            tokio::pin!(flush_sleep);

            loop {
                tokio::select! {
                    _ = &mut flush_sleep, if flush_pending => {
                        flush_pending = false;
                        if let Some(au) = splitter.flush_pending() {
                            emit_desktop_au(
                                au,
                                cfg.codec,
                                package_type,
                                &mut frame_index,
                                &mut frames_this_run,
                                &mut frames_sent,
                                &video_channel,
                                &sender,
                                &mut last_sent_ch,
                                &mut awaiting_initial_idr,
                                &display_id,
                                Some("first GPU PipeWire desktop video frame transmitted to HMD"),
                            );
                        }
                    }
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            info!(
                                display = %display_id,
                                channel = video_channel.load(Ordering::Relaxed),
                                frames = frames_this_run,
                                "stopping GPU PipeWire desktop video stream"
                            );
                            let _ = gst_child.kill().await;
                            break 'pipeline_loop;
                        }
                    }
                    Some(()) = keyframe_rx.recv() => {
                        if last_kf_restart.elapsed() >= Duration::from_millis(250) {
                            last_kf_restart = Instant::now();
                            debug!(display = %display_id, "keyframe requested -> restarting GPU PipeWire encoder for immediate IDR");
                            restart_for_keyframe = true;
                            break;
                        }
                    }
                    res = stdout.read(&mut buf) => {
                        match res {
                            Ok(0) => {
                                warn!(display = %display_id, encoder = nv_enc, frames = frames_this_run, use_portal_fd = use_fd, "GPU PipeWire stream EOF");
                                break;
                            }
                            Ok(n) => {
                                for au in splitter.push(&buf[..n]) {
                                    emit_desktop_au(
                                        au,
                                        cfg.codec,
                                        package_type,
                                        &mut frame_index,
                                        &mut frames_this_run,
                                        &mut frames_sent,
                                        &video_channel,
                                        &sender,
                                        &mut last_sent_ch,
                                        &mut awaiting_initial_idr,
                                        &display_id,
                                        Some("first GPU PipeWire desktop video frame transmitted to HMD"),
                                    );
                                }
                                flush_pending = n < buf.len() && splitter.has_pending();
                                if flush_pending {
                                    flush_sleep.as_mut().reset(tokio::time::Instant::now() + AU_IDLE_FLUSH);
                                }
                            }
                            Err(e) => {
                                warn!(display = %display_id, "GPU PipeWire read error: {e}");
                                break;
                            }
                        }
                    }
                }
            }

            let _ = gst_child.kill().await;
            if frames_this_run > 0 {
                portal_reopens = 0;
            }
            if restart_for_keyframe {
                continue;
            }
            if frames_this_run == 0 {
                if use_fd && portal_reopens == 0 {
                    portal_reopens += 1;
                    warn!(display = %display_id, "GPU PipeWire with portal fd=3 produced 0 frames; re-opening ScreenCast session");
                    vdisp_mgr.reopen_physical().await;
                    continue;
                }
                if use_fd {
                    warn!(display = %display_id, "GPU PipeWire with portal fd=3 produced 0 frames; retrying direct PipeWire socket");
                    skip_portal_fd = true;
                    continue;
                }
                warn!(display = %display_id, "direct GStreamer NVENC produced 0 frames; falling back to PipeWire -> FFmpeg");
                direct_gst_nvenc = None;
                skip_portal_fd = false;
                continue;
            }
            break;
        }

        // ---- FALLBACK PATH: PipeWire (GStreamer) -> FFmpeg (VA-API / Software / AV1) ----
        let (enc_w, enc_h) = pw.capture_size.unwrap_or((cfg.width, cfg.height));
        let enc_w = enc_w.min(cfg.width).max(320) & !1;
        let enc_h = enc_h.min(cfg.height).max(240) & !1;
        let size_arg = format!("{enc_w}x{enc_h}");
        let fps_arg = cfg.fps.to_string();
        let gst_caps = format!("video/x-raw,format=NV12,width={enc_w},height={enc_h}");

        let mut gst_args: Vec<String> = vec!["-q".into(), "pipewiresrc".into()];
        if use_fd {
            gst_args.push("fd=3".into());
        }
        gst_args.extend([
            path_arg,
            no_fallback_arg,
            "do-timestamp=true".into(),
            "keepalive-time=16".into(),
            "max-buffers=2".into(),
            "!".into(),
            "queue".into(),
            "max-size-buffers=2".into(),
            "leaky=downstream".into(),
        ]);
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
            "!".into(),
            "fdsink".into(),
            "fd=1".into(),
        ]);

        let mut gst_cmd = Command::new("gst-launch-1.0");
        gst_cmd
            .args(&gst_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if use_fd && let Some(ref owned_fd) = pw.pw_fd {
            let raw_fd = owned_fd.as_raw_fd();
            // SAFETY: `dup2` is async-signal-safe and clears `FD_CLOEXEC` on fd 3 for the child.
            unsafe {
                gst_cmd.pre_exec(move || {
                    if libc::dup2(raw_fd, 3) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        let mut gst_child = match gst_cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                warn!(display = %display_id, "gst-launch-1.0 unavailable ({e})");
                while !*stop_rx.borrow() {
                    if stop_rx.changed().await.is_err() {
                        break;
                    }
                }
                return;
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
                    warn!(display = %display_id, "failed to convert gst-launch stdout to raw fd");
                    return;
                }
            };

        let mut ff_cfg = cfg.clone();
        ff_cfg.width = enc_w;
        ff_cfg.height = enc_h;
        let (enc_name, pre_input, post_input) = build_ffmpeg_encoder_args(&ff_cfg, backend, None);
        let mut ff_args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-fflags".into(),
            "nobuffer".into(),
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
            size_arg,
            "-framerate".into(),
            fps_arg,
            "-i".into(),
            "pipe:0".into(),
        ]);
        ff_args.extend(post_input);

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
            "starting PipeWire -> FFmpeg desktop video stream"
        );

        let mut ff_child = match Command::new("ffmpeg")
            .args(&ff_args)
            .stdin(gst_stdout_std)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                let _ = gst_child.kill().await;
                if backend != EncoderBackend::Software {
                    warn!(display = %display_id, encoder = enc_name, "ffmpeg spawn failed ({e}); falling back to software");
                    backend = EncoderBackend::Software;
                    continue;
                }
                warn!(display = %display_id, "ffmpeg unavailable ({e})");
                return;
            }
        };

        let mut stdout = ff_child.stdout.take().unwrap();
        if let Some(stderr) = ff_child.stderr.take() {
            spawn_stderr_drain(stderr, "desktop-pw-ffmpeg");
        }

        let mut splitter = VideoFrameSplitter::new(cfg.codec);
        let mut buf = vec![0u8; 64 * 1024];
        let mut frames_this_run: u64 = 0;
        let mut frames_sent: u64 = 0;
        let mut last_sent_ch: u8 = 0;
        let mut awaiting_initial_idr = true;
        let mut restart_for_keyframe = false;
        let mut flush_pending = false;
        let flush_sleep = tokio::time::sleep(AU_IDLE_FLUSH);
        tokio::pin!(flush_sleep);

        loop {
            tokio::select! {
                _ = &mut flush_sleep, if flush_pending => {
                    flush_pending = false;
                    if let Some(au) = splitter.flush_pending() {
                        emit_desktop_au(
                            au,
                            cfg.codec,
                            package_type,
                            &mut frame_index,
                            &mut frames_this_run,
                            &mut frames_sent,
                            &video_channel,
                            &sender,
                            &mut last_sent_ch,
                            &mut awaiting_initial_idr,
                            &display_id,
                            Some("first PipeWire desktop video frame transmitted to HMD"),
                        );
                    }
                }
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        info!(
                            display = %display_id,
                            channel = video_channel.load(Ordering::Relaxed),
                            frames = frames_this_run,
                            "stopping PipeWire desktop video stream"
                        );
                        let _ = ff_child.kill().await;
                        let _ = gst_child.kill().await;
                        break 'pipeline_loop;
                    }
                }
                Some(()) = keyframe_rx.recv() => {
                    if last_kf_restart.elapsed() >= Duration::from_millis(250) {
                        last_kf_restart = Instant::now();
                        debug!(display = %display_id, "keyframe requested -> restarting PipeWire encoder for immediate IDR");
                        restart_for_keyframe = true;
                        break;
                    }
                }
                res = stdout.read(&mut buf) => {
                    match res {
                        Ok(0) => {
                            warn!(display = %display_id, encoder = enc_name, frames = frames_this_run, use_portal_fd = use_fd, "PipeWire desktop ffmpeg EOF");
                            break;
                        }
                        Ok(n) => {
                            for au in splitter.push(&buf[..n]) {
                                emit_desktop_au(
                                    au,
                                    cfg.codec,
                                    package_type,
                                    &mut frame_index,
                                    &mut frames_this_run,
                                    &mut frames_sent,
                                    &video_channel,
                                    &sender,
                                    &mut last_sent_ch,
                                    &mut awaiting_initial_idr,
                                    &display_id,
                                    Some("first PipeWire desktop video frame transmitted to HMD"),
                                );
                            }
                            flush_pending = n < buf.len() && splitter.has_pending();
                            if flush_pending {
                                flush_sleep.as_mut().reset(tokio::time::Instant::now() + AU_IDLE_FLUSH);
                            }
                        }
                        Err(e) => {
                            warn!(display = %display_id, "PipeWire desktop ffmpeg read error: {e}");
                            break;
                        }
                    }
                }
            }
        }

        let _ = ff_child.kill().await;
        let _ = gst_child.kill().await;
        if frames_this_run > 0 {
            portal_reopens = 0;
        }

        if restart_for_keyframe {
            continue;
        }
        if frames_this_run == 0 && use_fd && portal_reopens == 0 {
            portal_reopens += 1;
            warn!(display = %display_id, "PipeWire capture with portal fd=3 produced 0 frames; re-opening ScreenCast session");
            vdisp_mgr.reopen_physical().await;
            continue;
        }
        if frames_this_run == 0 && use_fd {
            warn!(
                display = %display_id,
                "PipeWire capture with portal fd=3 produced 0 frames; retrying direct PipeWire socket"
            );
            skip_portal_fd = true;
            continue;
        }
        if frames_this_run == 0 && backend != EncoderBackend::Software {
            warn!(
                display = %display_id,
                encoder = enc_name,
                "PipeWire hardware encoder produced 0 frames; falling back to software encoder"
            );
            backend = EncoderBackend::Software;
            continue;
        }
        break;
    }
}

#[cfg(test)]
mod direct_screencopy_tests {
    use super::*;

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
    fn nvenc_scales_before_rotation_and_bounds_keyframe_wait() {
        let cfg = VideoEncoderConfig {
            width: 900,
            height: 1440,
            fps: 30,
            codec: VideoCodecType::KH265,
            ..Default::default()
        };
        for (swap, size) in [(true, "1440:900"), (false, "900:1440")] {
            let args = direct_nvenc_args(&cfg, "DP-1", swap);
            assert!(args.windows(2).any(|p| p == ["-B", "30"]));
            assert!(!args.iter().any(|s| s == "-r"));
            assert!(args.contains(&format!("fps=30,scale={size}:flags=fast_bilinear")));
            for opt in ["g=15", "delay=0", "rc-lookahead=0", "forced-idr=1"] {
                assert!(args.windows(2).any(|p| p == ["-p", opt]));
            }
        }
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
}
