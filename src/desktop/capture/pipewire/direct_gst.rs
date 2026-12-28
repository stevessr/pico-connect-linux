use std::os::fd::AsRawFd;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use super::super::hdr_test::{
    hdr_test_frame_p010, hdr_test_gst_args, hdr_test_metadata, hdr_test_mode, prepare_hevc_cll_sei,
};
use super::super::{
    FramePacing, STREAM_STALL_TIMEOUT, emit_desktop_au, emit_desktop_au_with_sei,
    strip_leading_aud,
};
use super::{
    GdpFrames, NvencEncoder, NvencInput, NvencPipeline, Step, StreamState, die_with_parent,
    gst_element_available, inherit_portal_fd, nvenc_gst_args, vaapi_gst_args,
};
use crate::desktop::virtual_display::PipeWireSource;
use crate::media::encoder::{EncoderBackend, spawn_stderr_drain};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;

pub(in crate::desktop::capture) fn insert_gdp_framing(args: &mut Vec<String>) {
    // HDR and low-latency pipelines have different numbers of sink properties.
    let sink = args.iter().rposition(|arg| arg == "fdsink").expect("encoded stdout sink");
    args.splice(sink..sink, ["gdppay", "crc-header=false", "!"].map(String::from));
}

/// Fast path 1: single-process GStreamer PipeWire -> GL/CUDA -> NVENC (zero CPU convert/scale).
pub(super) async fn run_nvenc_gst_attempt(
    state: &mut StreamState,
    pw: PipeWireSource,
    encoder: NvencEncoder,
    use_fd: bool,
    keyframe_rx: &mut mpsc::Receiver<()>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Step {
    let display_id = state.display_id.as_str();
    let active_sender = state
        .sender
        .for_desktop_encoder(EncoderBackend::Nvenc, state.cfg.device.as_deref());
    // videocrop works on system memory only, so cropped streams skip the GL path.
    let crop = pw.crop.filter(|c| !c.is_empty());
    let zero_copy = state.nv_zero_copy && crop.is_none();
    let input = if zero_copy {
        NvencInput::ZeroCopy
    } else if state.cuda_scale {
        NvencInput::CudaScale
    } else {
        NvencInput::CpuScale
    };
    // The 10.6.7 descriptor has no 10-bit codec field. Never send the
    // synthetic Main10 test chart to a legacy-profile peer.
    let hdr_test =
        !state.package_type.legacy_dynamic && hdr_test_mode() && state.cfg.codec == VideoCodecType::KH265;
    if hdr_test && state.hdr_test_frame.is_none() {
        let path =
            std::env::temp_dir().join(format!("pico-hdr-test-{}.p010", std::process::id()));
        let frame = hdr_test_frame_p010(state.out_w, state.out_h);
        match std::fs::write(&path, frame) {
            Ok(()) => state.hdr_test_frame = Some(path),
            Err(e) => warn!("{}", crate::tr_fmt!("HDR test chart not written: {e}", "HDR 测试图写入失败：{e}")),
        }
    }
    let hdr_meta = if hdr_test && state.hdr_test_frame.is_some() {
        hdr_test_metadata()
    } else {
        None
    };
    let mut gst_args = if let (true, Some(frame)) = (hdr_test, state.hdr_test_frame.as_ref()) {
        warn!(display = %display_id, metadata = ?hdr_meta, "{}", crate::i18n::tr("HDR test mode: streaming a PQ / BT.2020 test chart instead of the desktop", "HDR 测试模式：正在串流 PQ / BT.2020 测试图而非桌面"));
        hdr_test_gst_args(
            &frame.to_string_lossy(),
            state.out_w,
            state.out_h,
            state.cfg.fps,
            state.cfg.bitrate_kbps,
            hdr_meta,
        )
    } else {
        nvenc_gst_args(&NvencPipeline {
            node_id: pw.node_id,
            portal_fd: use_fd,
            input,
            crop,
            width: state.out_w,
            height: state.out_h,
            max_fps: state.cfg.fps,
            bitrate_kbps: state.cfg.bitrate_kbps,
            encoder,
        })
    };
    // Direct capture deliberately has no keepalive: an isolated edit
    // must be delimited by GDP, not by waiting for another picture.
    insert_gdp_framing(&mut gst_args);
    let bitrate_kbps = state.cfg.bitrate_kbps.clamp(4_000, crate::session::MAX_DESKTOP_BITRATE_KBPS);

    // Our helper instead of gst-launch-1.0: it takes keyframe requests on stdin.
    let mut gst_cmd = crate::desktop::gst_pipeline::command(&gst_args);
    gst_cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    die_with_parent(&mut gst_cmd);
    if use_fd && let Some(ref owned_fd) = pw.pw_fd {
        let raw_fd = owned_fd.as_raw_fd();
        unsafe {
            gst_cmd.pre_exec(move || inherit_portal_fd(raw_fd));
        }
    }

    info!(
        display = %display_id,
        channel = state.video_channel.load(Ordering::Relaxed),
        pw_node = pw.node_id,
        use_portal_fd = use_fd,
        encoder = encoder.element,
        capture_size = ?pw.capture_size,
        encoded_size = %format!("{}x{}", state.out_w, state.out_h),
        path = input.describe(),
        framed_output = true,
        max_fps = state.cfg.fps,
        bitrate_kbps,
        "{}",
        crate::i18n::tr("starting NVENC desktop stream", "正在启动 NVENC 桌面视频流")
    );

    let mut gst_child = match gst_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("gst-launch-1.0 spawn failed; falling back to FFmpeg", "gst-launch-1.0 启动失败；回退到 FFmpeg"));
            if state.fallback_screencopy && state.frame_index == state.start_index {
                return Step::Stop(true);
            }
            state.direct_gst_nvenc = None;
            return Step::Continue;
        }
    };
    drop(pw.pw_fd);

    let mut stdout = gst_child.stdout.take().unwrap();
    let mut control = gst_child.stdin.take();
    if let Some(stderr) = gst_child.stderr.take() {
        spawn_stderr_drain(stderr, "pipewire-nvenc-gst");
    }

    let mut framing_failed = false;
    let mut gdp = GdpFrames::default();
    let mut frames = Vec::new();
    let mut frames_this_run: u64 = 0;
    let mut frames_sent: u64 = 0;
    let mut last_sent_ch: u8 = 0;
    let mut awaiting_initial_idr = true;
    let mut restart_for_keyframe = false;
    let mut pacing = FramePacing::default();
    let startup_timeout = tokio::time::sleep(STREAM_STALL_TIMEOUT);
    tokio::pin!(startup_timeout);

    loop {
        tokio::select! {
            _ = &mut startup_timeout, if frames_this_run == 0 => {
                framing_failed = true;
                warn!(display = %display_id, "{}", crate::i18n::tr("GPU PipeWire startup stalled; trying fallback", "GPU PipeWire 启动超时；正在尝试备用路径"));
                break;
            }
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    info!(
                        display = %display_id,
                        channel = state.video_channel.load(Ordering::Relaxed),
                        frames = frames_this_run,
                        "{}",
                        crate::i18n::tr("stopping GPU PipeWire desktop video stream", "正在停止 GPU PipeWire 桌面视频流")
                    );
                    let _ = gst_child.kill().await;
                    return Step::Stop(false);
                }
            }
            Some(()) = keyframe_rx.recv() => {
                // A newly started encoder already begins with a keyframe. Initial
                // channel negotiation can arrive while the portal is still starting.
                if frames_this_run != 0 && state.last_kf_restart.elapsed() >= Duration::from_millis(250) {
                    state.last_kf_restart = Instant::now();
                    let asked = match control.as_mut() {
                        Some(c) => matches!(tokio::time::timeout(Duration::from_millis(100), c.write_all(b"k")).await, Ok(Ok(()))),
                        None => false,
                    };
                    if asked {
                        info!(display = %display_id, "keyframe requested -> forcing an IDR");
                    } else {
                        warn!(display = %display_id, "keyframe requested; encoder control closed -> restarting GPU PipeWire encoder");
                        restart_for_keyframe = true;
                        break;
                    }
                }
            }
            res = stdout.read_buf(gdp.read_buf_mut(64 * 1024)) => {
                match res {
                    Ok(0) => {
                        warn!(display = %display_id, encoder = encoder.element, frames = frames_this_run, use_portal_fd = use_fd, "{}", crate::i18n::tr("GPU PipeWire stream EOF", "GPU PipeWire 流已结束 (EOF)"));
                        break;
                    }
                    Ok(_) => {
                        if let Err(e) = gdp.drain_into(&mut frames) {
                            warn!(display = %display_id, "GPU PipeWire frame reader: {e}");
                            framing_failed = true;
                            break;
                        }
                        for au in frames.drain(..) {
                            let au = strip_leading_aud(state.cfg.codec, au);
                            let (sei_prefix, au) = match hdr_meta {
                                Some(m) => prepare_hevc_cll_sei(au, m.max_cll, m.max_fall),
                                None => (None, au),
                            };
                            let bytes = au.len() + sei_prefix.as_ref().map_or(0, |(_, len)| *len);
                            emit_desktop_au_with_sei(
                                au,
                                sei_prefix.as_ref().map(|(sei, len)| &sei[..*len]),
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
                                Some(crate::i18n::tr("first GPU PipeWire desktop video frame transmitted to HMD", "已向头显发送首帧 GPU PipeWire 桌面视频帧")),
                            );
                            pacing.frame(bytes, display_id);
                        }
                    }
                    Err(e) => {
                        warn!(display = %display_id, err = %e, "{}", crate::i18n::tr("GPU PipeWire read error", "GPU PipeWire 读取错误"));
                        break;
                    }
                }
            }
        }
    }

    let _ = gst_child.kill().await;
    if *stop_rx.borrow() || stop_rx.has_changed().is_err() {
        return Step::Stop(false);
    }
    if restart_for_keyframe {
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
    if framing_failed || frames_this_run == 0 {
        if zero_copy && !framing_failed {
            // A DMA import failure can still use GDP with CPU input.
            state.nv_zero_copy = false;
            return Step::Continue;
        }
        // Re-open the exclusive portal and switch permanently to the
        // paced NV12 + length-framed FFmpeg path for this stream.
        warn!(display = %display_id, "GPU PipeWire framing unavailable; using PipeWire -> FFmpeg");
        state.direct_gst_nvenc = None;
        state.skip_portal_fd = false;
        return Step::Continue;
    }
    if state.reconnect.should_retry(stop_rx, display_id).await {
        return Step::Continue;
    }
    Step::Stop(false)
}

pub(super) fn vaapi_gst_pipeline(
    state: &StreamState,
    pw: &PipeWireSource,
    use_fd: bool,
) -> Option<Vec<String>> {
    let vaapi_gst_el = if !state.tried_vaapi_gst
        && state.backend == EncoderBackend::Vaapi
        && state.direct_gst_nvenc.is_none()
        && pw.crop.is_none_or(|c| c.is_empty())
        && !state.cfg.bit_depth_10
        && gst_element_available("vapostproc")
        && gst_element_available("gdppay")
    {
        match state.cfg.codec {
            VideoCodecType::KH264 if gst_element_available("vah264lpenc") => Some(true),
            VideoCodecType::KH264 if gst_element_available("vah264enc") => Some(false),
            VideoCodecType::KH265 if gst_element_available("vah265lpenc") => Some(true),
            VideoCodecType::KH265 if gst_element_available("vah265enc") => Some(false),
            _ => None,
        }
    } else {
        None
    };
    let lp = vaapi_gst_el?;
    vaapi_gst_args(
        pw.node_id,
        use_fd,
        state.out_w,
        state.out_h,
        state.cfg.fps,
        state.cfg.bitrate_kbps,
        state.cfg.codec,
        lp,
    )
}

/// Fast path 2: single-process GStreamer PipeWire DMA-BUF -> `vapostproc` -> `va*enc` -> `gdppay`.
pub(super) async fn run_vaapi_gst_attempt(
    state: &mut StreamState,
    pw: PipeWireSource,
    use_fd: bool,
    va_args: Vec<String>,
    keyframe_rx: &mut mpsc::Receiver<()>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Step {
    let display_id = state.display_id.as_str();
    state.tried_vaapi_gst = true;
    let active_sender = state
        .sender
        .for_desktop_encoder(EncoderBackend::Vaapi, state.cfg.device.as_deref());
    let mut gst_cmd = crate::desktop::gst_pipeline::command(&va_args);
    gst_cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    die_with_parent(&mut gst_cmd);
    if use_fd && let Some(ref owned_fd) = pw.pw_fd {
        let raw_fd = owned_fd.as_raw_fd();
        unsafe { gst_cmd.pre_exec(move || inherit_portal_fd(raw_fd)); }
    }
    if let Ok(mut gst_child) = gst_cmd.spawn() {
        drop(pw.pw_fd);
        let mut stdout = gst_child.stdout.take().unwrap();
        let mut control = gst_child.stdin.take();
        if let Some(stderr) = gst_child.stderr.take() {
            spawn_stderr_drain(stderr, "pipewire-vaapi-gst");
        }
        let mut gdp = GdpFrames::default();
        let mut frames = Vec::new();
        let mut frames_this_run: u64 = 0;
        let mut frames_sent: u64 = 0;
        let mut last_sent_ch: u8 = 0;
        let mut awaiting_initial_idr = true;
        let startup_timeout = tokio::time::sleep(STREAM_STALL_TIMEOUT);
        tokio::pin!(startup_timeout);
        loop {
            tokio::select! {
                _ = &mut startup_timeout, if frames_this_run == 0 => break,
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        let _ = gst_child.kill().await;
                        return Step::Stop(false);
                    }
                }
                Some(()) = keyframe_rx.recv() => {
                    if let Some(c) = control.as_mut() {
                        let _ = c.write_all(b"k").await;
                    }
                }
                res = stdout.read_buf(gdp.read_buf_mut(64 * 1024)) => {
                    match res {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if gdp.drain_into(&mut frames).is_err() { break; }
                            for au in frames.drain(..) {
                                let au = strip_leading_aud(state.cfg.codec, au);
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
                                    Some("first GStreamer VA-API DMA-BUF desktop frame sent"),
                                );
                            }
                        }
                    }
                }
            }
        }
        let _ = gst_child.kill().await;
        if *stop_rx.borrow() || stop_rx.has_changed().is_err() {
            return Step::Stop(false);
        }
        if frames_this_run > 0 && state.reconnect.should_retry(stop_rx, display_id).await {
            state.tried_vaapi_gst = false;
            return Step::Continue;
        }
    } else {
        drop(pw.pw_fd);
    }
    Step::Continue
}
