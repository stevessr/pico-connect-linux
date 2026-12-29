//! Wayland GBM -> VA VPP -> QSV. All live GPU handles belong to one worker.
mod cadence;
mod encoder;
mod pipeline;
mod stream;
#[cfg(test)]
mod tests;

use super::{
    capture::{DESKTOP_AU_SLAB_BYTES, package_desktop_au_slice_timed_into},
    native_screencopy::OutputUnavailable,
};
#[cfg(test)]
use super::native_screencopy::{Capture, QsvFrame, wait_idle};
#[cfg(test)]
use cadence::{
    ACTIVE_QSV_STREAMS, CadenceStats, TileTrial, completion_budget, fast_mode_for,
    low_power_enabled, prefer_low_power, select_for_submit, tile_cols_for,
};
use cadence::{ActiveQsvGuard, FastMode, fast_mode};
use encoder::{
    Encoder, QSV_SLOTS, QsvSurface, pico_qsv_bind_slot_planes, pico_qsv_encode, pico_qsv_vpp,
};
pub(crate) use encoder::VrQsv;
#[cfg(test)]
use pipeline::{EncodeJob, PacketOrder, Pipeline};
use stream::stream;
#[cfg(test)]
pub(super) use tests::bench_qsv_stream;

use crate::{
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
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info};

#[derive(Debug, thiserror::Error)]
#[error("niri output status unknown")]
pub(super) struct OutputUnknown;

pub(super) fn waiting_for_output(err: &anyhow::Error) -> bool {
    err.is::<OutputUnavailable>() || err.is::<OutputUnknown>()
}

// A failed query is not evidence of an encoder failure or a missing connector.
// Use a single snapshot for availability, transform and refresh.
fn active_layout(output: &str, stop: &watch::Receiver<bool>) -> Result<super::niri::Layout> {
    let layout = tokio::runtime::Handle::current()
        .block_on(super::niri::Layout::query_for_capture(stop))
        .context(OutputUnknown)?;
    ensure!(layout.output_enabled(output), OutputUnavailable);
    Ok(layout)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_pipewire(
    mut pw: super::virtual_display::PipeWireSource,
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
    use std::os::fd::IntoRawFd;
    use super::native_desktop::{DmabufPlaneKey, DmabufSlotCache, PwFrame};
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
    let _rt_guard = crate::thread_sched::enter_realtime_media_thread("desktop-qsv-pw");
    let mods = [0u64];
    let fd = pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
    let cap = PwGuard(unsafe {
        pico_pw_open(fd, pw.node_id, cfg.fps, mods.as_ptr(), mods.len(), mods.as_ptr(), mods.len())
    });
    ensure!(!cap.0.is_null(), "native PipeWire open failed for QSV");
    let _guard = ActiveQsvGuard::enter();
    let mode = fast_mode(cfg, pad);
    let mut encoder = Encoder::open(cfg, pad, rotation, mode.low_power, mode.tile_cols)?;
    info!(node = pw.node_id, codec = ?cfg.codec, "native PipeWire DMA-BUF -> QSV active");
    let mut bound = DmabufSlotCache::<QSV_SLOTS>::new();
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
        if ch != last_ch { last_ch = ch; need_idr = true; }
        while keyframe.try_recv().is_ok() { need_idr = true; }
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
                let s = next_slot % QSV_SLOTS;
                next_slot = next_slot.wrapping_add(1);
                let mut err = [0 as c_char; 256];
                let brc = unsafe {
                    pico_qsv_bind_slot_planes(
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
            let surf = unsafe { pico_qsv_vpp(encoder.raw, slot as i32, err.as_mut_ptr()) };
            if surf.is_null() {
                unsafe { pico_pw_release(cap.0) };
                anyhow::bail!("{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
            }
            let surf = QsvSurface(surf);
            let sync_res = encoder.sync_slot(slot);
            unsafe { pico_pw_release(cap.0) };
            sync_res?;
            let mut data = std::ptr::null();
            let mut pts = -1;
            let enc_t0 = Instant::now();
            let bytes = unsafe { pico_qsv_encode(encoder.raw, surf.into_raw(), i32::from(need_idr), &mut data, &mut pts, err.as_mut_ptr()) };
            let encode_us = enc_t0.elapsed().as_micros().max(1) as u64;
            ensure!(bytes >= 0, "{}", unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy());
            if bytes == 0 { (None, encode_us) } else { (Some((pts, unsafe { std::slice::from_raw_parts(data, bytes as usize) })), encode_us) }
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
pub(super) fn run(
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
    if *stop.borrow() || stop.has_changed().is_err() {
        return Ok(());
    }
    let _rt_guard = crate::thread_sched::enter_realtime_media_thread("desktop-qsv");
    let layout = active_layout(output, &stop)?;
    let _guard = ActiveQsvGuard::enter();
    let output_refresh_mhz = layout.output_refresh_mhz(output);
    let transform = layout.output_transform(output).context(OutputUnknown)?;
    let rotation = super::capture::native_transform(transform).context("unsupported rotation")?;
    with_native_retry(output, fast_mode(cfg, pad), &stop, |mode| {
        stream(
            output,
            cfg,
            pad,
            rotation,
            output_refresh_mhz,
            mode,
            &sender,
            &channel,
            package,
            &stop,
            keyframe,
            index,
        ).map_err(|err| {
            // A generic screencopy failure can precede the Wayland removal.
            // Retry another encoder only with positive evidence of a live output.
            if waiting_for_output(&err) || *stop.borrow() || stop.has_changed().is_err() {
                return err;
            }
            match active_layout(output, &stop) {
                Ok(_) => err,
                Err(status) => status,
            }
        })
    })
}

fn with_native_retry(
    output: &str,
    mode: FastMode,
    stop: &watch::Receiver<bool>,
    mut attempt: impl FnMut(FastMode) -> Result<()>,
) -> Result<()> {
    // Some drivers accept low_power/tiled modes at open but reject a later GOP.
    // Recreate the capture too: an idle display needs a fresh RGB frame for the
    // IDR. Preserve the transport index and retry once on standard linear QSV.
    let fallback = FastMode {
        low_power: false,
        tile_cols: 0,
        tiled: false,
    };
    if mode != fallback {
        match attempt(mode) {
            Ok(()) => return Ok(()),
            Err(_) if *stop.borrow() || stop.has_changed().is_err() => return Ok(()),
            Err(err) if waiting_for_output(&err) => return Err(err),
            Err(err) => {
                tracing::warn!(%output, %err, ?mode, "retrying standard native QSV")
            }
        }
    }
    attempt(fallback)
}
