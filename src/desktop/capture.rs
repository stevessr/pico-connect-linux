//! Linux Desktop Screen Capture & Streaming pipeline.
//!
//! Captures the Linux desktop via:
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

/// Spawn a desktop video streaming task sending frames on `video_channel` (updated dynamically
/// when the HMD returns its remote RX channel in `SetStreamingSessionParamResponse`).
#[allow(clippy::too_many_arguments)]
pub fn spawn_desktop_video_streamer(
    display_id: String,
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

        'encoder_loop: while !*stop_rx.borrow() {
            let (enc_name, pre_input, post_input) =
                build_ffmpeg_encoder_args(&cfg, backend, Some(&scale_filter));
            let size_arg = format!("{}x{}", cfg.width, cfg.height);
            let fps_arg = cfg.fps.to_string();

            let mut args: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
            args.extend(pre_input);
            match effective_capture {
                CaptureSource::X11 => {
                    let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
                    args.extend([
                        "-f".into(), "x11grab".into(),
                        "-framerate".into(), fps_arg,
                        "-video_size".into(), size_arg,
                        "-i".into(), display,
                    ]);
                }
                _ => {
                    args.extend([
                        "-re".into(),
                        "-f".into(), "lavfi".into(),
                        "-i".into(), format!("testsrc2=size={size_arg}:rate={fps_arg}"),
                    ]);
                }
            }
            args.extend(post_input);

            info!(
                display = %display_id,
                channel = video_channel.load(Ordering::Relaxed),
                capture = ?effective_capture,
                encoder = enc_name,
                width = cfg.width,
                height = cfg.height,
                fps = cfg.fps,
                bitrate_kbps = cfg.bitrate_kbps,
                "starting desktop video stream"
            );

            let mut child = match Command::new("ffmpeg")
                .args(&args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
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
                spawn_stderr_drain(stderr, "desktop-ffmpeg");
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
                                "stopping desktop video stream"
                            );
                            let _ = child.kill().await;
                            break 'encoder_loop;
                        }
                    }
                    Some(()) = keyframe_rx.recv() => {
                        if last_kf_restart.elapsed() >= Duration::from_millis(250) {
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

            if restart_for_keyframe {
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
        VideoCodecType::KH265 => ("nvh265enc", "video/x-h265,stream-format=byte-stream,alignment=au"),
        VideoCodecType::KH264 => ("nvh264enc", "video/x-h264,stream-format=byte-stream,alignment=au"),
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
            if use_fd {
                if let Some(ref owned_fd) = pw.pw_fd {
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
            let mut restart_for_keyframe = false;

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
                                warn!(display = %display_id, encoder = nv_enc, frames = frames_this_run, use_portal_fd = use_fd, "GPU PipeWire stream EOF");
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
                                            "first GPU PipeWire desktop video frame transmitted to HMD"
                                        );
                                    }
                                    sender.try_send_video(ch, pkt);
                                    frame_index = frame_index.wrapping_add(1);
                                    frames_this_run += 1;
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
        if use_fd {
            if let Some(ref owned_fd) = pw.pw_fd {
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
        let gst_stdout_std: Stdio = match gst_child
            .stdout
            .take()
            .and_then(|s| s.into_owned_fd().ok())
        {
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
