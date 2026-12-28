use super::{
    Encoder, OutputUnknown, VPL_SLOTS, VplSurface, low_power_enabled, pico_vpl_bind_slot_planes,
    pico_vpl_submit, pico_vpl_vpp,
};
use crate::{
    desktop::{
        capture::{DESKTOP_AU_SLAB_BYTES, native_transform, package_desktop_au_slice_timed_into},
        desktop_adaptation::DesktopAbrState,
        native_desktop::{DmabufPlaneKey, DmabufSlotCache, PwFrame},
        native_screencopy::{Capture, OutputUnavailable, wait_for_idle},
        niri::Layout,
        virtual_display::PipeWireSource,
    },
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{VideoEncoderConfig, is_desktop_keyframe_au},
    },
    proto::ps_rpc::video_codec_config::VideoCodecType,
    transport::tcp::PeerSender,
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, c_char, c_void},
    os::fd::IntoRawFd,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

pub(in crate::desktop) fn waiting_for_output(err: &anyhow::Error) -> bool {
    err.is::<OutputUnavailable>() || err.is::<OutputUnknown>()
}

fn active_layout(output: &str, stop: &watch::Receiver<bool>) -> Result<Layout> {
    let layout = tokio::runtime::Handle::current()
        .block_on(Layout::query_for_capture(stop))
        .context(OutputUnknown)?;
    ensure!(layout.output_enabled(output), OutputUnavailable);
    Ok(layout)
}

#[allow(clippy::too_many_arguments)]
pub(in crate::desktop) fn run_pipewire(
    mut pw: PipeWireSource,
    cfg: &VideoEncoderConfig,
    pad: u32,
    rotation: u32,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: &watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    crate::thread_sched::configure_realtime_media_thread("desktop-vpl-pw");
    unsafe extern "C" {
        fn pico_pw_open(
            fd: i32, node: u32, fps: u32,
            bgra: *const u64, bgra_count: usize,
            rgba: *const u64, rgba_count: usize,
        ) -> *mut c_void;
        fn pico_pw_next(p: *mut c_void, timeout: i32, frame: *mut PwFrame) -> i32;
        fn pico_pw_release(p: *mut c_void);
        fn pico_pw_close(p: *mut c_void);
    }
    struct PwGuard(*mut c_void);
    impl Drop for PwGuard {
        fn drop(&mut self) {
            if !self.0.is_null() { unsafe { pico_pw_close(self.0) }; }
        }
    }
    let mods = [0u64];
    let fd = pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
    let cap = PwGuard(unsafe {
        pico_pw_open(fd, pw.node_id, cfg.fps, mods.as_ptr(), mods.len(), mods.as_ptr(), mods.len())
    });
    ensure!(!cap.0.is_null(), "native PipeWire open failed for oneVPL");
    let lp = low_power_enabled(cfg);
    let vcs = cfg.device.as_deref().map_or(0, crate::media::gpu::intel_vcs_engines);
    let tile_cols = if cfg.codec == VideoCodecType::KH265 && lp && vcs >= 2 && cfg.width + pad >= 512 { 2 } else { 0 };
    let kbps = cfg.bitrate_kbps.clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS);
    let mut encoder = match Encoder::open_at_rate(cfg, pad, rotation, lp, tile_cols, kbps, 1) {
        Ok(e) => e,
        Err(err) if lp => {
            warn!(%err, "oneVPL PipeWire low_power unavailable; retrying standard");
            Encoder::open_at_rate(cfg, pad, rotation, false, 0, kbps, 1)?
        }
        Err(err) => return Err(err),
    };
    info!(node = pw.node_id, codec = ?cfg.codec, "native PipeWire DMA-BUF -> Intel oneVPL active");
    let mut abr = DesktopAbrState::new(kbps);
    let node_label = format!("pw-{}", pw.node_id);
    let mut bound = DmabufSlotCache::<VPL_SLOTS>::new();
    let mut next_slot = 0usize;
    let mut frame = PwFrame::empty();
    let mut started = false;
    let mut need_idr = true;
    let mut last_ch = 0u8;
    let mut last_encode = Instant::now();
    let heartbeat = Duration::from_secs(1);
    let mut pkt_slab = bytes::BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);

    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = channel.load(Ordering::Acquire);
        if sender.defer_unbound_desktop(ch) {
            if last_ch != 0 {
                last_ch = 0;
                started = false;
                need_idr = true;
            }
            continue;
        }
        if ch != last_ch {
            last_ch = ch;
            need_idr = true;
            abr.reset_channel();
        }
        while keyframe.try_recv().is_ok() { need_idr = true; }
        let (next_kbps, changed, congested) = abr.poll(&sender, "vpl", &node_label, ch, &mut need_idr);
        if changed && let Err(err) = encoder.set_bitrate(next_kbps) {
            warn!(%err, next_kbps, "oneVPL PipeWire bitrate update failed");
        }
        if congested {
            abr.wait_for_writer(&sender, ch);
            continue;
        }
        let rc = unsafe { pico_pw_next(cap.0, 15, &mut frame) };
        ensure!(rc >= 0, "native PipeWire capture failed");
        let (encoded, encode_us) = if rc > 0 {
            if frame.fd < 0 {
                unsafe { pico_pw_release(cap.0) };
                anyhow::bail!("PipeWire did not negotiate DMA-BUF");
            }
            let key = DmabufPlaneKey::from_frame(&frame)?;
            let slot = if let Some(s) = bound.get(key) { s } else {
                let (n, fds, strides, offsets) = DmabufPlaneKey::plane_layout(&frame);
                let s = next_slot % VPL_SLOTS;
                next_slot = next_slot.wrapping_add(1);
                let mut err = [0 as c_char; 256];
                let brc = unsafe {
                    pico_vpl_bind_slot_planes(
                        encoder.raw, s as i32, n as u32,
                        fds.as_ptr(), strides.as_ptr(), offsets.as_ptr(),
                        frame.width, frame.height, frame.fourcc, frame.modifier,
                        0, 0, 0, 0, err.as_mut_ptr(),
                    )
                };
                ensure!(brc == 0, "{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
                bound.insert(key, s);
                s
            };
            let mut err = [0 as c_char; 256];
            let enc_t0 = Instant::now();
            let surf = unsafe { pico_vpl_vpp(encoder.raw, slot as i32, err.as_mut_ptr()) };
            if surf.is_null() {
                unsafe { pico_pw_release(cap.0) };
                anyhow::bail!("{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
            }
            let vpl_surf = VplSurface(surf);
            let sub = unsafe { pico_vpl_submit(encoder.raw, vpl_surf.into_raw(), i32::from(need_idr), err.as_mut_ptr()) };
            let sync_res = encoder.sync_slot(slot);
            unsafe { pico_pw_release(cap.0) };
            ensure!(sub >= 0, "{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
            sync_res?;
            let res = if sub == 0 { None } else { encoder.collect()? };
            (res, enc_t0.elapsed().as_micros().max(1) as u64)
        } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
            let enc_t0 = Instant::now();
            let res = encoder.encode_packet(None, need_idr)?;
            (res, enc_t0.elapsed().as_micros().max(1) as u64)
        } else { (None, 0) };
        if let Some((_, au)) = encoded {
            let is_key = is_desktop_keyframe_au(cfg.codec, au);
            let pkt =
                package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, encode_us);
            *index = index.wrapping_add(1);
            sender.record_desktop_encode_us(ch, encode_us);
            let ok = sender.try_send_native_desktop_frame(ch, pkt, is_key, cfg.fps);
            if ok { started = true; need_idr = false; last_encode = Instant::now(); }
            else { need_idr = true; }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(in crate::desktop) fn run(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    crate::thread_sched::configure_realtime_media_thread("desktop-vpl");
    if *stop.borrow() || stop.has_changed().is_err() {
        return Ok(());
    }
    let layout = active_layout(output, &stop)?;
    let output_refresh_mhz = layout.output_refresh_mhz(output);
    let transform = layout.output_transform(output).context(OutputUnknown)?;
    let rotation = native_transform(transform).context("unsupported rotation")?;
    let lp = low_power_enabled(cfg);
    let tiled = std::env::var_os("PICO_QSV_TILED").is_none_or(|v| v != "0");
    let vcs = cfg
        .device
        .as_deref()
        .map_or(0, crate::media::gpu::intel_vcs_engines);
    let tile_cols = if cfg.codec == VideoCodecType::KH265 && lp && vcs >= 2 && cfg.width + pad >= 512 {
        2
    } else {
        0
    };
    let modes = [(lp, tile_cols, tiled), (false, 0, false)];
    let mut last_err = None;
    for (idx, (low_power, tiles, use_tiled)) in modes.into_iter().enumerate() {
        if idx > 0 && (low_power, tiles, use_tiled) == modes[0] {
            continue;
        }
        match stream(
            output,
            cfg,
            pad,
            rotation,
            output_refresh_mhz,
            low_power,
            tiles,
            use_tiled,
            &sender,
            &channel,
            package,
            &stop,
            keyframe,
            index,
        ) {
            Ok(()) => return Ok(()),
            Err(_) if *stop.borrow() || stop.has_changed().is_err() => return Ok(()),
            Err(err) if waiting_for_output(&err) => return Err(err),
            Err(err) => {
                if let Err(status) = active_layout(output, &stop) {
                    return Err(status);
                }
                if idx == 0 {
                    warn!(%output, %err, low_power, tiles, use_tiled, "retrying standard native VPL");
                }
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("native VPL failed")))
}

#[allow(clippy::too_many_arguments)]
fn stream(
    output: &str,
    cfg: &VideoEncoderConfig,
    pad: u32,
    rotation: u32,
    output_refresh_mhz: Option<u32>,
    low_power: bool,
    tile_cols: u32,
    tiled: bool,
    sender: &PeerSender,
    channel: &Arc<AtomicU8>,
    package: VideoPacketFormat,
    stop: &watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>,
    index: &mut u32,
) -> Result<()> {
    let node = cfg.device.as_deref().context("missing VPL DRM node")?;
    let measuring = sender.benchmark_origin.is_some();
    let mut cap = Capture::open_qsv(output, cfg.fps, node, measuring, tiled)?;
    cap.set_output_refresh_mhz(output_refresh_mhz);
    let kbps = cfg
        .bitrate_kbps
        .clamp(500, crate::session::MAX_DESKTOP_BITRATE_KBPS);
    let async_depth = std::env::var("PICO_VPL_ASYNC_DEPTH")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(2, |d| d.clamp(1, 2));
    let mut encoder =
        Encoder::open_at_rate(cfg, pad, rotation, low_power, tile_cols, kbps, async_depth)?;
    info!(
        %output,
        %node,
        rotation,
        low_power,
        tile_cols,
        async_depth,
        tiled,
        width = cfg.width,
        height = cfg.height,
        fps = cfg.fps,
        codec = ?cfg.codec,
        "Intel oneVPL DMA-BUF -> VA VPP -> direct VPL active"
    );

    let fps = u64::from(cfg.fps.clamp(1, crate::refresh_rate::MAX_DESKTOP_FPS));
    let frame_interval = Duration::from_nanos(1_000_000_000 / fps);
    let capture_budget = frame_interval.min(Duration::from_millis(50));
    let heartbeat = if measuring {
        frame_interval
    } else {
        Duration::from_secs(1)
    };
    let mut abr = DesktopAbrState::new(kbps);
    let mut need_idr = true;
    let mut started = false;
    let mut last_channel = 0u8;
    let mut last_encode = Instant::now();

    let mut idle_stop = stop.clone();
    let mut idle_runtime = tokio::runtime::Handle::try_current().ok();
    let mut pkt_slab = bytes::BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);
    let mut emit_au = |au: &[u8],
                       ch: u8,
                       encode_us: u64,
                       index: &mut u32,
                       started: &mut bool,
                       need_idr: &mut bool,
                       last_encode: &mut Instant| {
        let key = is_desktop_keyframe_au(cfg.codec, au);
        let pkt =
            package_desktop_au_slice_timed_into(&mut pkt_slab, package, *index, au, encode_us);
        *index = index.wrapping_add(1);
        sender.record_desktop_encode_us(ch, encode_us);
        let accepted = sender.try_send_native_desktop_frame(ch, pkt, key, cfg.fps);
        if accepted {
            *started = true;
            *need_idr = false;
            *last_encode = Instant::now();
        } else {
            *need_idr = true;
        }
        debug!(%output, key, accepted, bytes = au.len(), "VPL desktop frame");
    };

    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = channel.load(Ordering::Acquire);
        if sender.defer_unbound_desktop(ch) {
            while encoder.inflight() > 0 { let _ = encoder.collect()?; }
            if last_channel != 0 {
                last_channel = 0;
                started = false;
                need_idr = true;
            }
            continue;
        }
        if ch != last_channel {
            last_channel = ch;
            need_idr = true;
            abr.reset_channel();
        }
        while keyframe.try_recv().is_ok() {
            need_idr = true;
        }
        let (next_kbps, changed, congested) = abr.poll(sender, "vpl", output, ch, &mut need_idr);
        if changed && let Err(err) = encoder.set_bitrate(next_kbps) {
            warn!(%output, %err, next_kbps, "oneVPL bitrate update failed");
        }
        if congested && encoder.inflight() == 0 {
            abr.wait_for_writer(sender, ch);
            continue;
        }
        if started && !need_idr && encoder.inflight() == 0 && cap.idle_fd().is_some() {
            let remaining = heartbeat.saturating_sub(last_encode.elapsed());
            if !remaining.is_zero() && idle_runtime.is_some() {
                wait_for_idle(
                    &cap, &mut idle_runtime, &mut idle_stop, keyframe, remaining,
                    ch, &channel, &sender, &mut need_idr,
                );
                if *stop.borrow() || stop.has_changed().is_err() { break; }
                if channel.load(Ordering::Acquire) != ch { continue; }
            }
        }
        if async_depth >= 2 {
            let timeout = if encoder.inflight() > 0 { Duration::ZERO } else { capture_budget };
            let fresh = cap.next_qsv_fenced(timeout, |slot| encoder.sync_slot(slot))?;
            if let Some(frame) = fresh.as_ref() {
                let enc_t0 = Instant::now();
                if encoder.inflight() >= 2
                    && let Some((_, au)) = encoder.collect()?
                {
                    let us = enc_t0.elapsed().as_micros().max(1) as u64;
                    emit_au(au, ch, us, index, &mut started, &mut need_idr, &mut last_encode);
                }
                let _ = encoder.submit(Some(frame), need_idr)?;
            } else if encoder.inflight() > 0 {
                let enc_t0 = Instant::now();
                if let Some((_, au)) = encoder.collect()? {
                    let us = enc_t0.elapsed().as_micros().max(1) as u64;
                    emit_au(au, ch, us, index, &mut started, &mut need_idr, &mut last_encode);
                }
            } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
                let _ = encoder.submit(None, need_idr)?;
            }
        } else {
            let fresh = cap.next_qsv_fenced(capture_budget, |slot| encoder.sync_slot(slot))?;
            let enc_t0 = Instant::now();
            let encoded = if let Some(frame) = fresh.as_ref() {
                encoder.encode_packet(Some(frame), need_idr)?
            } else if started && (need_idr || last_encode.elapsed() >= heartbeat) {
                encoder.encode_packet(None, need_idr)?
            } else {
                None
            };
            let us = enc_t0.elapsed().as_micros().max(1) as u64;
            if let Some((_, au)) = encoded {
                emit_au(au, ch, us, index, &mut started, &mut need_idr, &mut last_encode);
            }
        }
    }
    while encoder.inflight() > 0 {
        let ch = channel.load(Ordering::Acquire);
        let enc_t0 = Instant::now();
        if let Some((_, au)) = encoder.collect()? {
            let us = enc_t0.elapsed().as_micros().max(1) as u64;
            emit_au(au, ch, us, index, &mut started, &mut need_idr, &mut last_encode);
        }
    }
    Ok(())
}
