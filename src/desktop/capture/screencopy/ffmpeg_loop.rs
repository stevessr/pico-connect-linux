use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::args::{
    OutputTransform, direct_nvenc_args, dmabuf_args, screencopy_command,
    should_skip_dmabuf_for_intel_hevc, vaapi_dmabuf_device_eligible, vaapi_hevc_lacks_pframes,
    vaapi_prefer_low_power,
};
use super::super::pipewire::die_with_parent;
use super::super::{STREAM_STALL_TIMEOUT, desktop_idr_recovery_timeout, emit_desktop_au};
use crate::media::dynamic_packet::VideoPacketFormat;
use crate::media::encoder::{
    CaptureSource, EncoderBackend, EncoderPipe, VideoEncoderConfig, build_ffmpeg_encoder_args,
    effective_backend, spawn_stderr_drain,
};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_ffmpeg_loop(
    display_id: String,
    screencopy_output: Option<String>,
    effective_capture: CaptureSource,
    video_channel: Arc<AtomicU8>,
    package_type: VideoPacketFormat,
    cfg: VideoEncoderConfig,
    pad_right: u32,
    sender: PeerSender,
    mut frame_index: u32,
    mut keyframe_rx: mpsc::Receiver<()>,
    mut stop_rx: watch::Receiver<bool>,
    measuring: bool,
) {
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
        && matches!(
            cfg.codec,
            VideoCodecType::KH264 | VideoCodecType::KH265 | VideoCodecType::KAv1
        );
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
            OutputTransform::parse(&crate::desktop::backend::primary().output_transform(&output)?)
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
        let actual_backend = if dma.is_some() {
            EncoderBackend::Vaapi
        } else if nvenc.is_some() {
            EncoderBackend::Nvenc
        } else {
            backend
        };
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
}
