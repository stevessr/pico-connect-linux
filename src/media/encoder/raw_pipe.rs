use std::collections::VecDeque;
use std::process::Stdio;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::{
    EncoderBackend, EncoderPipe, VideoEncoderConfig, build_ffmpeg_encoder_args,
    effective_backend,
};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;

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
                    res = stdout.read_buf(splitter.read_buf_mut(64 * 1024)) => {
                        match res {
                            Ok(0) => break,
                            Ok(_) => {
                                if let Err(e) = splitter.drain_into(&mut aus) {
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
