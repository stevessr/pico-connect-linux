use std::os::fd::AsRawFd;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::super::screencopy::{OutputTransform, rotation_of};
use super::super::{STREAM_STALL_TIMEOUT, emit_desktop_au};
use super::{Step, StreamState, die_with_parent, gst_element_available, inherit_portal_fd};
use crate::desktop::virtual_display::PipeWireSource;
use crate::media::encoder::{
    EncoderBackend, EncoderPipe, VideoEncoderConfig, build_ffmpeg_encoder_args, spawn_stderr_drain,
};

// Input is raw NV12 with a known size. FFmpeg's "nobuffer" discards
// the first probed picture, which may be the only desktop update.
pub(in crate::desktop::capture) fn pipewire_encoder(
    cfg: &VideoEncoderConfig,
    backend: EncoderBackend,
) -> (&'static str, Vec<String>, EncoderPipe) {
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

pub(in crate::desktop::capture) fn pipewire_input_caps(import_dmabuf: bool, fps: u32) -> String {
    let memory = if import_dmabuf { "(memory:DMABuf)" } else { "" };
    format!("video/x-raw{memory},max-framerate={fps}/1")
}

/// Fallback path: PipeWire (GStreamer) -> FFmpeg (VA-API / Software / AV1).
pub(super) async fn run_ffmpeg_attempt(
    state: &mut StreamState,
    pw: PipeWireSource,
    use_fd: bool,
    keyframe_rx: &mut mpsc::Receiver<()>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Step {
    let display_id = state.display_id.as_str();
    let path_arg = format!("path={}", pw.node_id);
    // Never let WirePlumber link a different source (e.g. a USB capture card / webcam) when
    // the target node is gone: a stale portal node id must fail, not stream the wrong video.
    let no_fallback_arg =
        "stream-properties=props,node.dont-fallback=(boolean)true,node.dont-reconnect=(boolean)true"
            .to_string();

    // Exactly the size the headset was told (see `align_stream_size`).
    let enc_w = state.cfg.width.max(320) & !1;
    let enc_h = state.cfg.height.max(240) & !1;
    let (src_w, src_h) = pw.capture_size.unwrap_or((enc_w, enc_h));
    let rotation = rotation_of(&state.physical_output);
    let gst_caps = format!("video/x-raw,format=NV12,width={enc_w},height={enc_h}");

    let mut gst_args: Vec<String> = vec!["-q".into(), "pipewiresrc".into()];
    if use_fd {
        gst_args.push("fd=3".into());
    }
    gst_args.extend([
        path_arg,
        no_fallback_arg,
        "do-timestamp=true".into(),
        format!("keepalive-time={}", (1000 / state.cfg.fps.max(1)).max(1)),
        // Keep the same PipeWire buffer floor as the NVENC pipeline above: KWin needs
        // at least two negotiated buffers (max-buffers=1 fails with EINVAL).
        "max-buffers=2".into(),
        "!".into(),
        pipewire_input_caps(state.import_dmabuf, state.cfg.fps),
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
    if state.import_dmabuf && (!gl_ready || pw.crop.as_ref().is_some_and(|c| !c.is_empty())) {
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
            return Step::Stop(false);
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
                return Step::Stop(false);
            }
        };

    let mut ff_cfg = state.cfg.clone();
    ff_cfg.width = enc_w;
    ff_cfg.height = enc_h;
    let (enc_name, ff_args, mut splitter) = pipewire_encoder(&ff_cfg, state.backend);

    info!(
        display = %display_id,
        channel = state.video_channel.load(Ordering::Relaxed),
        pw_node = pw.node_id,
        use_portal_fd = use_fd,
        encoder = enc_name,
        width = enc_w,
        height = enc_h,
        fps = state.cfg.fps,
        bitrate_kbps = state.cfg.bitrate_kbps,
        "{}",
        crate::i18n::tr("starting PipeWire -> FFmpeg desktop video stream", "正在启动 PipeWire -> FFmpeg 桌面视频流")
    );

    let active_sender = state.sender.for_desktop_encoder(state.backend, ff_cfg.device.as_deref());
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
            if !state.measuring && state.backend != EncoderBackend::Software {
                warn!(display = %display_id, encoder = enc_name, err = %e, "{}", crate::i18n::tr("ffmpeg spawn failed; falling back to software", "ffmpeg 启动失败；回退到软件编码"));
                state.backend = EncoderBackend::Software;
                return Step::Continue;
            }
            warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("ffmpeg unavailable", "ffmpeg 不可用"));
            return Step::Stop(false);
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
                        channel = state.video_channel.load(Ordering::Relaxed),
                        frames = frames_this_run,
                        "{}",
                        crate::i18n::tr("stopping PipeWire desktop video stream", "正在停止 PipeWire 桌面视频流")
                    );
                    let _ = ff_child.kill().await;
                    let _ = gst_child.kill().await;
                    return Step::Stop(false);
                }
            }
            Some(()) = keyframe_rx.recv() => {
                if frames_this_run != 0 && state.last_kf_restart.elapsed() >= Duration::from_millis(250) {
                    state.last_kf_restart = Instant::now();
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
                                state.cfg.codec,
                                state.cfg.fps,
                                state.package_type,
                                &mut state.frame_index,
                                &mut frames_this_run,
                                &mut frames_sent,
                                &state.video_channel,
                                &active_sender,
                                &mut last_sent_ch,
                                &mut awaiting_initial_idr,
                                display_id,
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

    if *stop_rx.borrow() || stop_rx.has_changed().is_err() {
        return Step::Stop(false);
    }
    if restart_for_keyframe {
        return Step::Continue;
    }
    if frames_this_run == 0
        && !state.measuring && !state.import_dmabuf
        && !*stop_rx.borrow()
        && ["glupload", "glcolorconvert", "gldownload"]
            .into_iter()
            .all(gst_element_available)
    {
        warn!(display = %display_id, "PipeWire capture produced 0 frames; retrying with GL DMA-BUF import");
        state.import_dmabuf = true;
        return Step::Continue;
    }
    if frames_this_run == 0
        && state.wayfire_monitor
        && state.portal_reopens == 0
        && !state.measuring
        && !*stop_rx.borrow()
    {
        state.portal_reopens += 1;
        state.vdisp_mgr.invalidate_wayfire_capture(display_id, pw.node_id).await;
        return Step::Continue;
    }
    if frames_this_run == 0
        && use_fd
        && state.portal_reopens == 0
        && !state.measuring && let Some(generation) = pw.physical_generation
    {
        state.portal_reopens += 1;
        warn!(display = %display_id, "PipeWire capture with portal fd=3 produced 0 frames; re-opening ScreenCast session");
        state.vdisp_mgr.reopen_physical(generation).await;
        return Step::Continue;
    }
    if frames_this_run == 0 && use_fd && !state.measuring && !pw.portal_fd_required {
        warn!(
            display = %display_id,
            "{}",
            crate::i18n::tr("PipeWire capture with portal fd=3 produced 0 frames; retrying direct PipeWire socket", "使用门户 fd=3 的 PipeWire 采集未输出帧；重试直连 PipeWire 套接字")
        );
        state.skip_portal_fd = true;
        return Step::Continue;
    }
    if !state.measuring && frames_this_run == 0 && state.backend != EncoderBackend::Software {
        warn!(
            display = %display_id,
            encoder = enc_name,
            "{}",
            crate::i18n::tr("PipeWire hardware encoder produced 0 frames; falling back to software encoder", "PipeWire 硬件编码器未输出帧；回退到软件编码器")
        );
        state.backend = EncoderBackend::Software;
        return Step::Continue;
    }
    if frames_this_run == 0 && state.fallback_screencopy && state.frame_index == state.start_index {
        return Step::Stop(true);
    }
    if frames_this_run > 0 && state.reconnect.should_retry(stop_rx, display_id).await {
        return Step::Continue;
    }
    Step::Stop(false)
}
