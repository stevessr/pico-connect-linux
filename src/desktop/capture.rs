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

use crate::desktop::virtual_display::{PipeWireCrop, PipeWireSource, VirtualDisplayManager};
use crate::media::dynamic_packet::{
    DynamicExtension, PicoDynamicHeader, PoseHeader, serialize_dynamic_extension_packet,
};
use crate::media::encoder::{
    CaptureSource, EncoderBackend, VideoEncoderConfig, VideoFrameSplitter,
    build_ffmpeg_encoder_args, effective_backend, spawn_stderr_drain,
};
use crate::proto::ps_rpc::package_config::PackageType;
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;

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

fn package_desktop_au(package_type: PackageType, frame_index: u32, au: Bytes) -> Bytes {
    let t_ms = now_ms();
    let t_ns = now_ns();
    match package_type {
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
            let hdr = PicoDynamicHeader {
                frame_index,
                pose: PoseHeader::identity(),
                gaze_x: 0.5,
                gaze_y: 0.5,
                timestamp_ns: t_ns,
                stat_encode_start: 0,
                stat_encode_finish: 0,
                stat_present_cost: 0,
            };
            hdr.serialize(&au)
        }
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
    let mut args: Vec<String> = [
        "-o",
        output,
        "--no-dmabuf",
        "-D",
        "-r",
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

fn vaapi_prefer_low_power() -> bool {
    if let Ok(v) = std::env::var("PICO_VAAPI_LOW_POWER") {
        return v != "0";
    }
    std::fs::read_to_string("/sys/class/drm/renderD128/device/vendor")
        .map(|s| s.trim().eq_ignore_ascii_case("0x8086"))
        .unwrap_or(false)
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
    package_type: PackageType,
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
        let resolved_capture = match capture_source {
            CaptureSource::Auto if physical_output.is_some() && prefer_screencopy() => {
                CaptureSource::Screencopy
            }
            CaptureSource::Screencopy if physical_output.is_none() => CaptureSource::PipeWire,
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
            && cfg.backend != EncoderBackend::Software
            && !cfg.bit_depth_10
            && matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
        {
            let output = physical_output.clone().unwrap();
            transform = tokio::task::spawn_blocking(move || {
                OutputTransform::parse(&super::backend::primary().output_transform(&output)?)
            })
            .await
            .ok()
            .flatten();
        }

        let mut dma = transform
            .filter(|_| matches!(cfg.backend, EncoderBackend::Auto | EncoderBackend::Vaapi));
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
                        physical_output.as_deref().unwrap(),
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
                        physical_output.as_deref().unwrap(),
                        nvenc.unwrap().swap,
                    );
                }
                CaptureSource::Screencopy => {
                    let output = physical_output
                        .as_deref()
                        .expect("physical screencopy output");
                    // wf-recorder handles wl_output transforms and shm stride. NUT
                    // preserves frame dimensions/pixel format without a lossy encode.
                    let mut screencopy = screencopy_command();
                    die_with_parent(&mut screencopy);
                    let proc = screencopy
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
            let mut restart_for_keyframe = false;

            let startup = tokio::time::sleep(Duration::from_secs(5));
            tokio::pin!(startup);
            loop {
                tokio::select! {
                    _ = &mut startup, if dma.is_some() && frames_this_run == 0 => {
                        warn!(%display_id, "DMA-BUF capture timed out before first access unit");
                        break;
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
                                for au in splitter.push(&buf[..n]) {
                                    let pkt = package_desktop_au(package_type, frame_index, au);
                                    let ch = video_channel.load(Ordering::Relaxed);
                                    sender.try_send_video(ch, pkt);
                                    frame_index = frame_index.wrapping_add(1);
                                    frames_this_run += 1;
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

/// Frame pacing of an encoded desktop stream, logged every 10 s (compare with the headset's
/// `[VIDEO_DECODE] input_interval_ms_*` statistics).
#[derive(Default)]
struct FramePacing {
    window_start: Option<Instant>,
    last: Option<Instant>,
    frames: u32,
    bytes: u64,
    interval_sum_ms: f64,
    interval_max_ms: f64,
}

impl FramePacing {
    const WINDOW: Duration = Duration::from_secs(10);

    fn frame(&mut self, bytes: usize, display_id: &str) {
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
            info!(
                display = %display_id,
                fps = format!("{:.1}", f64::from(self.frames) / secs),
                interval_avg_ms = format!("{:.1}", self.interval_sum_ms / f64::from(self.frames - 1)),
                interval_max_ms = format!("{:.1}", self.interval_max_ms),
                kbps = (self.bytes as f64 * 8.0 / 1000.0 / secs) as u64,
                "desktop stream pacing"
            );
            *self = FramePacing {
                last: self.last,
                ..Default::default()
            };
        }
    }
}

/// Make a capture child die with the server: a leftover `gst-launch-1.0` keeps the ScreenCast
/// stream busy (the next one fails with "target not found").
fn die_with_parent(cmd: &mut Command) {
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

/// Whether a GStreamer element is installed (e.g. `cudaconvertscale`, which nvcodec only
/// registers when NVIDIA's NVRTC is loadable).
fn gst_element_available(name: &str) -> bool {
    std::process::Command::new("gst-inspect-1.0")
        .args(["--exists", name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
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
        // No `keepalive-time`: to resend the last frame pipewiresrc holds the compositor's buffer
        // until the next one. A static desktop simply sends no new frames.
        "max-buffers=4".into(),
    ]);
    let fps = p.max_fps.clamp(15, 240);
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
        "max-size-buffers=2".into(),
        "leaky=downstream".into(),
        "!".into(),
    ]);
    a.extend(tail);
    a.extend([
        "!".into(),
        p.encoder.element.into(),
        "preset=p1".into(),
        "tune=low-latency".into(),
        "zerolatency=true".into(),
        "rc-mode=cbr".into(),
        format!("bitrate={}", p.bitrate_kbps.clamp(4_000, 80_000)),
        // Keyframes only when the stream starts or the headset asks for one (as Moonlight /
        // Sunshine do): a 4K keyframe is ~10x a normal frame and a GOP of one second made the
        // picture stutter every second. The TCP link does not lose frames by itself.
        "gop-size=-1".into(),
        "bframes=0".into(),
        "aud=false".into(),
    ]);
    match p.encoder.parser {
        Some(parser) => a.extend(["!".into(), parser.into(), "config-interval=-1".into()]),
        None => a.push("repeat-sequence-header=true".into()),
    }
    a.extend([
        "!".into(),
        p.encoder.out_caps.into(),
        "!".into(),
        "fdsink".into(),
        "fd=1".into(),
    ]);
    a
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
    video_channel: Arc<AtomicU8>,
    package_type: PackageType,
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
        nvenc_encoder(cfg.codec)
    } else {
        None
    };
    // GPU-resident DMA-BUF -> GL -> NVENC; turned off for this stream if it yields no frames.
    let mut nv_zero_copy = direct_gst_nvenc.is_some();
    let cuda_scale = direct_gst_nvenc.is_some() && gst_element_available("cudaconvertscale");
    // The headset was told this size; the encoder always outputs exactly it.
    let (out_w, out_h) = (cfg.width.max(2) & !1, cfg.height.max(2) & !1);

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
        if let Some(encoder) = direct_gst_nvenc {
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
            let gst_args = nvenc_gst_args(&NvencPipeline {
                node_id: pw.node_id,
                portal_fd: use_fd,
                input,
                crop,
                width: out_w,
                height: out_h,
                max_fps: cfg.fps,
                bitrate_kbps: cfg.bitrate_kbps,
                encoder,
            });
            let bitrate_kbps = cfg.bitrate_kbps.clamp(4_000, 80_000);

            let mut gst_cmd = Command::new("gst-launch-1.0");
            gst_cmd
                .args(&gst_args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            die_with_parent(&mut gst_cmd);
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
                encoder = encoder.element,
                capture_size = ?pw.capture_size,
                encoded_size = %format!("{out_w}x{out_h}"),
                path = input.describe(),
                max_fps = cfg.fps,
                bitrate_kbps,
                "starting NVENC desktop stream"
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
            let mut restart_for_keyframe = false;
            let mut pacing = FramePacing::default();

            loop {
                tokio::select! {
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
                                warn!(display = %display_id, encoder = encoder.element, frames = frames_this_run, use_portal_fd = use_fd, "GPU PipeWire stream EOF");
                                break;
                            }
                            Ok(n) => {
                                for au in splitter.push(&buf[..n]) {
                                    let au = strip_leading_aud(cfg.codec, au);
                                    let pkt = package_desktop_au(package_type, frame_index, au);
                                    let ch = video_channel.load(Ordering::Relaxed);
                                    if frames_this_run == 0 {
                                        info!(
                                            display = %display_id,
                                            channel = ch,
                                            bytes = pkt.len(),
                                            "first GPU PipeWire desktop video frame transmitted to HMD"
                                        );
                                    }
                                    let bytes = pkt.len();
                                    sender.try_send_video(ch, pkt);
                                    frame_index = frame_index.wrapping_add(1);
                                    frames_this_run += 1;
                                    pacing.frame(bytes, &display_id);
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
                if zero_copy {
                    warn!(display = %display_id, "zero-copy DMA-BUF -> GL -> NVENC produced 0 frames; retrying with system-memory frames");
                    nv_zero_copy = false;
                    continue;
                }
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
        die_with_parent(&mut gst_cmd);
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

        let mut ff_cmd = Command::new("ffmpeg");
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
        let mut restart_for_keyframe = false;

        loop {
            tokio::select! {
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
                                let pkt = package_desktop_au(package_type, frame_index, au);
                                let ch = video_channel.load(Ordering::Relaxed);
                                if frames_this_run == 0 {
                                    info!(
                                        display = %display_id,
                                        channel = ch,
                                        bytes = pkt.len(),
                                        "first PipeWire desktop video frame transmitted to HMD"
                                    );
                                }
                                sender.try_send_video(ch, pkt);
                                frame_index = frame_index.wrapping_add(1);
                                frames_this_run += 1;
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
            assert!(args.contains(&format!("fps=30,scale={size}:flags=fast_bilinear")));
            for opt in ["g=15", "delay=0", "rc-lookahead=0"] {
                assert!(args.windows(2).any(|p| p == ["-p", opt]));
            }
        }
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
            bitrate_kbps: 200_000,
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
        assert!(a.contains(&"bitrate=80000".to_string()));
        assert!(
            a.contains(&"gop-size=-1".to_string()),
            "keyframes only on request"
        );
        let enc = a.iter().position(|x| x == "nvautogpuh265enc").unwrap();
        assert_eq!(
            a[a.len() - 7..],
            [
                "h265parse",
                "config-interval=-1",
                "!",
                AUTO.out_caps,
                "!",
                "fdsink",
                "fd=1"
            ],
            "every keyframe gets VPS/SPS/PPS from the parser"
        );
        assert!(!a[enc..].iter().any(|x| x == "repeat-sequence-header=true"));
    }

    #[test]
    fn legacy_encoder_repeats_headers_itself() {
        let a = pipeline(NvencInput::ZeroCopy, LEGACY);
        assert!(a.contains(&"repeat-sequence-header=true".to_string()));
        assert!(!a.iter().any(|x| x == "h265parse"));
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
}
