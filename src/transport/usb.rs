//! Direct USB bulk transport for PICO headsets (`nusb` pure-Rust libusb alternative).
//!
//! Matches the exact 30-entry `kDefaultUsbDeviceDescriptorInfoList` extracted from
//! `ps_service::ServiceDetectorImpl::StartUsbServer()` in PICO Connect v20.6.7.8:
//! - Vendor 0x2D40 (PICO): PIDs 0x00B4..=0x00B7, 0x00C0..=0x00CB, 0x00CD..=0x00D8
//! - Vendor 0x05C6 (Qualcomm): PIDs 0x9101, 0x9102
//! - Vendor-specific CSP interface (class 0xFF, subclass 0xFF, protocol 0x00; fallback 0xFF)
//!   with bulk IN/OUT endpoints.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nusb::transfer::{Direction, EndpointType, Queue, RequestBuffer, TransferError};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::TransportPacket;
use super::framing::{MAX_PACKET_LEN, PacketDecoder};
use super::tcp::{PeerSender, QueuedVideoQueue, STALE_VIDEO_AGE, bump_resync};

const USB_QUEUE_MAINT_INTERVAL: Duration = Duration::from_millis(50);
const USB_RESYNC_COOLDOWN: Duration = Duration::from_millis(1000);

/// Exact VID/PID table from `ServiceDetectorImpl::StartUsbServer()`.
pub const PICO_USB_DEVICES: &[(u16, u16)] = &[
    (0x2D40, 0x00C0),
    (0x2D40, 0x00C1),
    (0x2D40, 0x00C2),
    (0x2D40, 0x00C3),
    (0x2D40, 0x00C4),
    (0x2D40, 0x00C5),
    (0x2D40, 0x00C6),
    (0x2D40, 0x00C7),
    (0x2D40, 0x00C8),
    (0x2D40, 0x00C9),
    (0x2D40, 0x00CA),
    (0x2D40, 0x00CB),
    (0x2D40, 0x00CD),
    (0x2D40, 0x00CE),
    (0x2D40, 0x00CF),
    (0x2D40, 0x00D0),
    (0x2D40, 0x00D1),
    (0x2D40, 0x00D2),
    (0x2D40, 0x00D3),
    (0x2D40, 0x00D4),
    (0x2D40, 0x00D5),
    (0x2D40, 0x00D6),
    (0x2D40, 0x00D7),
    (0x2D40, 0x00D8),
    (0x2D40, 0x00B4),
    (0x2D40, 0x00B5),
    (0x2D40, 0x00B6),
    (0x2D40, 0x00B7),
    (0x05C6, 0x9101),
    (0x05C6, 0x9102),
];

pub fn is_pico_usb_device(vid: u16, pid: u16) -> bool {
    PICO_USB_DEVICES.contains(&(vid, pid))
}

/// Spawn a stoppable USB watcher that polls for attached PICO headsets and emits connected transports.
pub fn spawn_usb_watcher(
    new_conn_tx: mpsc::Sender<(PeerSender, mpsc::Receiver<TransportPacket>)>,
    mut stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let active_devices = Arc::new(Mutex::new(HashSet::<(u8, u8)>::new()));
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        debug!("USB watcher stopped");
                        break;
                    }
                }
                _ = new_conn_tx.closed() => {
                    break;
                }
                _ = tick.tick() => {
                    let list_res = tokio::task::spawn_blocking(|| {
                        nusb::list_devices().map(|iter| iter.collect::<Vec<_>>())
                    })
                    .await;
                    match list_res {
                        Ok(Ok(devices)) => {
                            let mut seen = HashSet::new();
                            for dev_info in devices {
                                if !is_pico_usb_device(dev_info.vendor_id(), dev_info.product_id()) {
                                    continue;
                                }
                                let key = (dev_info.bus_number(), dev_info.device_address());
                                seen.insert(key);
                                if !active_devices.lock().unwrap().insert(key) {
                                    continue;
                                }
                                let label = format!(
                                    "usb:{:04x}:{:04x}@{}:{}",
                                    dev_info.vendor_id(),
                                    dev_info.product_id(),
                                    key.0,
                                    key.1
                                );
                                match open_pico_usb_bulk(
                                    &dev_info,
                                    label.clone(),
                                    key,
                                    Arc::clone(&active_devices),
                                    stop_rx.clone(),
                                ) {
                                    Ok((sender, rx)) => {
                                        info!(device = %label, "{}", crate::i18n::tr("opened PICO USB bulk transport", "已打开 PICO USB 批量传输"));
                                        if new_conn_tx.send((sender, rx)).await.is_err() {
                                            return;
                                        }
                                    }
                                    Err(e) => {
                                        active_devices.lock().unwrap().remove(&key);
                                        debug!(device = %label, "USB open skipped: {e}");
                                    }
                                }
                            }
                            active_devices.lock().unwrap().retain(|k| seen.contains(k));
                        }
                        Ok(Err(e)) => {
                            debug!("USB enumerate failed: {e}");
                        }
                        Err(e) => {
                            debug!("USB enumerate task join error: {e}");
                        }
                    }
                }
            }
        }
    });
}

fn open_pico_usb_bulk(
    dev_info: &nusb::DeviceInfo,
    label: String,
    key: (u8, u8),
    active_devices: Arc<Mutex<HashSet<(u8, u8)>>>,
    stop_rx: watch::Receiver<bool>,
) -> anyhow::Result<(PeerSender, mpsc::Receiver<TransportPacket>)> {
    let device = dev_info.open()?;
    let config = device.active_configuration()?;

    // Find vendor-specific CSP interface (official 30-entry table: class=0xFF, subclass=0xFF, protocol=0x00;
    // also accept protocol=0xFF for legacy firmware compatibility) with bulk IN & OUT endpoints.
    let mut chosen = None;
    for iface in config.interfaces() {
        for alt in iface.alt_settings() {
            if alt.class() == 0xFF
                && alt.subclass() == 0xFF
                && (alt.protocol() == 0x00 || alt.protocol() == 0xFF)
            {
                let mut ep_in = None;
                let mut ep_out = None;
                for ep in alt.endpoints() {
                    if ep.transfer_type() == EndpointType::Bulk {
                        match ep.direction() {
                            Direction::In => ep_in = Some((ep.address(), ep.max_packet_size())),
                            Direction::Out => ep_out = Some((ep.address(), ep.max_packet_size())),
                        }
                    }
                }
                if let (Some((i, i_mps)), Some((o, o_mps))) = (ep_in, ep_out) {
                    chosen = Some((iface.interface_number(), i, i_mps, o, o_mps));
                    break;
                }
            }
        }
        if chosen.is_some() {
            break;
        }
    }

    let (iface_num, ep_in, ep_in_mps, ep_out, ep_out_mps) =
        chosen.ok_or_else(|| anyhow::anyhow!("no PICO CSP bulk interface (ff/ff/00) found"))?;

    // Match official `ps_base::UsbDeviceAsync::Activate` receive buffer sizing:
    // `4 * wMaxPacketSize` (2048 B on USB 2.0 HS, 4096 B on USB 3.0 SS).
    let rx_buf_size = (ep_in_mps.max(512) * 4).clamp(2048, 16384);

    let interface = device.claim_interface(iface_num)?;
    // In DP desktop mode (2d40:00cb) the HMD only runs the permission handshake and then
    // re-enumerates as 00c5; never poke its endpoints there.
    let dp_desktop_mode = dev_info.product_id() == 0x00cb;
    let device_for_reset = device.clone();
    info!(
        device = %label,
        iface = iface_num,
        ep_in = format_args!("0x{:02x}", ep_in),
        ep_in_mps,
        rx_buf_size,
        ep_out = format_args!("0x{:02x}", ep_out),
        ep_out_mps,
        "{}",
        crate::i18n::tr("claimed PICO USB CSP interface", "已认领 PICO USB CSP 接口")
    );
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<TransportPacket>(256);
    let video_queue = Arc::new(QueuedVideoQueue::new());
    let (resync_tx, resync_rx) = watch::channel(0u64);
    let (in_tx, in_rx) = mpsc::channel::<TransportPacket>(1024);

    // USB Bulk OUT task: pipelined multi-URB queue fed by `QueuedVideoQueue` with zero-copy framing.
    let iface_out = interface.clone();
    let label_out = label.clone();
    let mut stop_out = stop_rx.clone();
    let video_queue_out = Arc::clone(&video_queue);
    tokio::spawn(async move {
        const USB_OUT_CONCURRENT: usize = 8;
        let chunk_size = usb_out_chunk_size();
        let mut out_queue = iface_out.bulk_out_queue(ep_out);
        let mut buf_pool: Vec<Vec<u8>> = Vec::with_capacity(USB_OUT_CONCURRENT);
        let mut inflight_starts: VecDeque<Instant> = VecDeque::with_capacity(USB_OUT_CONCURRENT);
        let mut tx_pkts: u64 = 0;
        let mut tx_bytes: u64 = 0;
        let mut max_chunk_ms: u64 = 0;
        let mut last_stat = Instant::now();
        let mut queue_tick = tokio::time::interval(USB_QUEUE_MAINT_INTERVAL);
        queue_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_maint_at: Option<Instant> = None;
        let mut last_resync: Option<Instant> = None;
        loop {
            let pkt = tokio::select! {
                biased;
                res = stop_out.changed() => {
                    if res.is_err() || *stop_out.borrow() { break; }
                    continue;
                }
                c = ctrl_rx.recv() => match c {
                    Some(p) => p,
                    None => break,
                },
                _ = queue_tick.tick(), if last_maint_at.is_none_or(|t: Instant| t.elapsed() >= USB_QUEUE_MAINT_INTERVAL) => {
                    let now = Instant::now();
                    last_maint_at = Some(now);
                    maintain_usb_video_queue(&video_queue_out, &resync_tx, &mut last_resync, now);
                    continue;
                }
                v = video_queue_out.pop_async() => match v {
                    Some(q) => {
                        let now = Instant::now();
                        if video_queue_out.take_overflowed() {
                            maybe_bump_usb_resync(&resync_tx, &mut last_resync, now);
                        }
                        if q.enqueued_at.elapsed() > q.max_age {
                            let (_, _, _, global_resync) =
                                video_queue_out.purge_after_dropped_frame(q.pkt.channel);
                            // `purge_after_dropped_frame` also raises `overflowed`; clear it so
                            // the next packet doesn't fire a duplicate resync for the same drop.
                            let _ = video_queue_out.take_overflowed();
                            if global_resync {
                                maybe_bump_usb_resync(&resync_tx, &mut last_resync, now);
                            }
                            continue;
                        }
                        q.pkt
                    }
                    None => break,
                },
            };

            if video_queue_out.take_overflowed() {
                maybe_bump_usb_resync(&resync_tx, &mut last_resync, Instant::now());
            }
            if pkt.payload.len() > MAX_PACKET_LEN {
                warn!(
                    device = %label_out,
                    err = %super::framing::FramingError::PacketTooLarge(pkt.payload.len()),
                    "{}",
                    crate::i18n::tr("USB encode error", "USB 编码错误")
                );
                continue;
            }

            let total_wire_len = 5 + pkt.payload.len();
            let mut offset = 0usize;
            let mut failed = false;
            inflight_starts.clear();

            while offset < total_wire_len || out_queue.pending() > 0 {
                while offset < total_wire_len && out_queue.pending() < USB_OUT_CONCURRENT {
                    let mut buf = buf_pool.pop().unwrap_or_else(|| Vec::with_capacity(chunk_size));
                    if fill_usb_packet_chunk(pkt.channel, &pkt.payload, &mut offset, chunk_size, &mut buf) {
                        inflight_starts.push_back(Instant::now());
                        out_queue.submit(buf);
                    }
                }
                if out_queue.pending() == 0 {
                    break;
                }
                let deadline = tokio::time::sleep(Duration::from_secs(10));
                tokio::pin!(deadline);
                let comp = loop {
                    tokio::select! {
                        res = stop_out.changed() => {
                            if res.is_err() || *stop_out.borrow() {
                                cancel_and_drain_usb_out(&mut out_queue, &mut buf_pool, USB_OUT_CONCURRENT).await;
                                failed = true;
                                break None;
                            }
                        }
                        _ = &mut deadline => {
                            cancel_and_drain_usb_out(&mut out_queue, &mut buf_pool, USB_OUT_CONCURRENT).await;
                            warn!(
                                device = %label_out,
                                ch = pkt.channel,
                                bytes = total_wire_len,
                                "{}",
                                crate::i18n::tr("USB bulk OUT chunk timed out (10s)", "USB bulk OUT 分块发送超时 (10s)")
                            );
                            failed = true;
                            break None;
                        }
                        c = out_queue.next_complete() => {
                            break Some(c);
                        }
                    }
                };
                if let Some(c) = comp {
                    let t0 = inflight_starts.pop_front().unwrap_or_else(Instant::now);
                    let dt_ms = t0.elapsed().as_millis() as u64;
                    if dt_ms > max_chunk_ms {
                        max_chunk_ms = dt_ms;
                    }
                    let status = c.status;
                    if buf_pool.len() < USB_OUT_CONCURRENT {
                        buf_pool.push(c.data.reuse());
                    }
                    if let Err(e) = status {
                        cancel_and_drain_usb_out(&mut out_queue, &mut buf_pool, USB_OUT_CONCURRENT).await;
                        if matches!(e, TransferError::Stall) {
                            warn!(device = %label_out, ch = pkt.channel, "{}", crate::i18n::tr("USB bulk OUT stalled, clearing halt", "USB bulk OUT 停滞，正在清除 halt 状态"));
                            let _ = out_queue.clear_halt();
                        } else {
                            debug!(device = %label_out, ch = pkt.channel, "USB bulk OUT stopped: {e}");
                        }
                        failed = true;
                        break;
                    }
                } else {
                    break;
                }
            }
            if failed {
                break;
            }
            tx_pkts += 1;
            tx_bytes += total_wire_len as u64;
            if last_stat.elapsed() >= Duration::from_secs(2) {
                if max_chunk_ms >= 200 {
                    warn!(
                        device = %label_out,
                        tx_pkts,
                        tx_bytes,
                        max_chunk_ms,
                        "{}",
                        crate::i18n::tr("USB bulk OUT slow chunk", "USB bulk OUT 分块发送过慢")
                    );
                } else {
                    debug!(
                        device = %label_out,
                        tx_pkts,
                        tx_bytes,
                        max_chunk_ms,
                        "USB bulk OUT 2s stats"
                    );
                }
                tx_pkts = 0;
                tx_bytes = 0;
                max_chunk_ms = 0;
                last_stat = Instant::now();
            }
        }
        video_queue_out.close();
    });

    // USB Bulk IN task: multi-URB cancel-safe Queue matching official `4 * wMaxPacketSize`,
    // releases claimed interface & clears active_devices entry on exit.
    let label_in = label.clone();
    let mut stop_in = stop_rx;
    tokio::spawn(async move {
        const USB_IN_CONCURRENT: usize = 8;
        // HMD -> PC carries RPC/Switch/Audio/Tracking only (never > 64 KiB in practice);
        // cap at 2 MiB so any framing desync fails fast instead of silently swallowing 32 MiB.
        const USB_IN_MAX_PACKET_LEN: usize = 256 * 1024;

        let mut dec = PacketDecoder::new();
        let mut in_queue = interface.bulk_in_queue(ep_in);
        for _ in 0..USB_IN_CONCURRENT {
            in_queue.submit(RequestBuffer::new(rx_buf_size));
        }

        let mut stat_tick = tokio::time::interval(Duration::from_secs(2));
        stat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        stat_tick.tick().await; // consume immediate first tick
        // While streaming, the HMD sends ~100-500 packets/s (90 Hz poses, mic audio, hand/face
        // tracking), so a few hundred ms of silence already means the HMD's gadget IN endpoint
        // wedged (observed in DP-VR: its writes return EAGAIN while our URBs stay pending, no
        // USB error on either side). Detect that quickly instead of freezing tracking for seconds.
        let mut fast_tick = tokio::time::interval(Duration::from_millis(200));
        fast_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // CLEAR_FEATURE(HALT) is destructive on the HMD side: its queued CSP TX requests complete
        // with -EPIPE and are dropped. The HMD legitimately pauses for ~1 s (e.g. while its DP-in
        // switches to DP-VR), while a real wedge never recovers on its own, so wait 2.5 s.
        const ACTIVE_STALL: Duration = Duration::from_millis(2500);
        // Once the peer handshake ran, a connected HMD sends 1-2 packets/s (KeepAlive every ~1 s
        // plus ClockSync answers), so 1.5 s of silence already means the IN endpoint wedged.
        // Observed whenever the HMD changes its DP-in link (Connect click -> closeDPLink, DP mode
        // switch, entering DP-VR); the HMD's Connect handshake times out after 5 s, so recover fast.
        const CONNECTED_STALL: Duration = Duration::from_millis(2500);
        const CONNECTED_MIN_URBS: u64 = 5;
        // A reset itself causes a short gap; never chain resets back-to-back.
        const FAST_RESET_BACKOFF: Duration = Duration::from_secs(5);
        let mut last_fast_reset: Option<Instant> = None;
        // Endpoint resets done since the last received byte. When the HMD gadget wedges after a
        // DP-in link change, CLEAR_FEATURE(HALT) sometimes does not revive it, but a fresh
        // enumeration does (same as re-plugging); escalate to a USB port reset then.
        let mut resets_without_rx: u32 = 0;
        let mut last_window_pkts: u64 = 0;
        let mut fast_resets: u64 = 0;

        let mut rx_urbs: u64 = 0;
        let mut rx_bytes: u64 = 0;
        let mut rx_pkts: u64 = 0;
        let mut total_rx_urbs: u64 = 0;
        let mut total_rx_bytes: u64 = 0;
        let mut dropped_ch3: u64 = 0;
        let mut last_rx = Instant::now();

        loop {
            tokio::select! {
                res = stop_in.changed() => {
                    if res.is_err() || *stop_in.borrow() { break; }
                }
                _ = in_tx.closed() => {
                    debug!(device = %label_in, "USB session closed receiver, releasing interface");
                    break;
                }
                _ = stat_tick.tick() => {
                    let stall_ms = last_rx.elapsed().as_millis() as u64;
                    let dec_buf = dec.buffered_len();
                    let dec_hdr = dec.peek_header();
                    // Once the link has carried data, the HMD answers every KeepAlive / ClockSync
                    // (we send one every 3-5 s, the connected HMD sends its own every 1 s), so
                    // multi-second IN silence means the CSP endpoints are wedged. Seen right after
                    // the HMD applies `game.dpMode` (`SetDynamicLinkMode` -> DP-in link retrain on
                    // the Type-C port): both directions stall without any USB disconnect, our OUT
                    // URBs "complete" but never reach the HMD and its writes fail with EAGAIN —
                    // a data-toggle desync. CLEAR_FEATURE(ENDPOINT_HALT) on both bulk endpoints
                    // resets the toggles on both sides; if that does not help, close the transport
                    // so the watcher re-claims the interface.
                    // Outside of streaming the HMD is legitimately silent for long stretches
                    // (permission granted and waiting for a click, or about to re-enumerate
                    // 00cb -> 00c5), so only act on a link that has clearly been carrying traffic,
                    // only reset the IN endpoint (clearing OUT can block for seconds while the
                    // HMD switches mode) and never tear the transport down from here.
                    let seen_rx = total_rx_urbs >= 30;
                    if (seen_rx && stall_ms >= 5000) || dec_buf > 65536 {
                        warn!(
                            device = %label_in,
                            rx_urbs,
                            rx_bytes,
                            rx_pkts,
                            total_rx_urbs,
                            total_rx_bytes,
                            dropped_ch3,
                            dec_buf,
                            dec_hdr = ?dec_hdr,
                            stall_ms,
                            pending = in_queue.pending(),
                            "{}",
                            crate::i18n::tr("USB bulk IN stall or large decoder backlog", "USB bulk IN 停滞或解码器积压过多")
                        );
                    } else if rx_urbs > 0 || dec_buf > 0 {
                        debug!(
                            device = %label_in,
                            rx_urbs,
                            rx_bytes,
                            rx_pkts,
                            dropped_ch3,
                            dec_buf,
                            dec_hdr = ?dec_hdr,
                            "USB bulk IN 2s stats"
                        );
                    }
                    last_window_pkts = rx_pkts;
                    rx_urbs = 0;
                    rx_bytes = 0;
                    rx_pkts = 0;
                    dropped_ch3 = 0;
                }
                _ = fast_tick.tick() => {
                    let active = last_window_pkts >= 100 || rx_pkts >= 50;
                    let threshold = if active {
                        Some(ACTIVE_STALL)
                    } else if total_rx_urbs >= CONNECTED_MIN_URBS {
                        Some(CONNECTED_STALL)
                    } else {
                        None
                    };
                    let backoff_ok = last_fast_reset.is_none_or(|t| t.elapsed() >= FAST_RESET_BACKOFF);
                    if !dp_desktop_mode
                        && threshold.is_some_and(|t| last_rx.elapsed() >= t)
                        && backoff_ok
                        && in_queue.pending() > 0
                    {
                        if resets_without_rx >= 2 {
                            warn!(
                                device = %label_in,
                                stall_ms = last_rx.elapsed().as_millis() as u64,
                                "{}",
                                crate::i18n::tr("USB bulk IN still dead after endpoint resets; resetting the USB device (re-enumeration)", "端点重置后 USB bulk IN 仍无响应；正在重置 USB 设备（重新枚举）")
                            );
                            in_queue.cancel_all();
                            if let Err(e) = device_for_reset.reset() {
                                warn!(device = %label_in, err = %e, "{}", crate::i18n::tr("USB device reset failed", "USB 设备重置失败"));
                            }
                            break;
                        }
                        resets_without_rx += 1;
                        fast_resets += 1;
                        last_fast_reset = Some(Instant::now());
                        warn!(
                            device = %label_in,
                            stall_ms = last_rx.elapsed().as_millis() as u64,
                            last_window_pkts,
                            active,
                            fast_resets,
                            total_rx_urbs,
                            "{}",
                            crate::i18n::tr("USB bulk IN silent; resetting IN endpoint", "USB bulk IN 无数据；正在重置 IN 端点")
                        );
                        in_queue.cancel_all();
                        let drain_deadline = tokio::time::sleep(Duration::from_millis(300));
                        tokio::pin!(drain_deadline);
                        while in_queue.pending() > 0 {
                            tokio::select! {
                                _ = &mut drain_deadline => break,
                                c = in_queue.next_complete() => {
                                    // Cancelled URBs still return the bytes they received; keep
                                    // them so a spurious reset does not break frame alignment.
                                    if !c.data.is_empty() {
                                        dec.push(&c.data);
                                    }
                                }
                            }
                        }
                        if let Err(e) = in_queue.clear_halt() {
                            warn!(device = %label_in, err = %e, "{}", crate::i18n::tr("USB bulk IN fast clear_halt failed", "USB bulk IN 快速 clear_halt 失败"));
                            break;
                        }
                        for _ in 0..USB_IN_CONCURRENT {
                            in_queue.submit(RequestBuffer::new(rx_buf_size));
                        }
                    }
                }
                comp = in_queue.next_complete() => {
                    match comp.status {
                        Ok(()) => {
                            rx_urbs += 1;
                            total_rx_urbs += 1;
                            resets_without_rx = 0;
                            rx_bytes += comp.data.len() as u64;
                            total_rx_bytes += comp.data.len() as u64;
                            last_rx = Instant::now();
                            dec.push(&comp.data);
                            // Re-submit immediately before decoding to keep xHCI ring continuously primed
                            in_queue.submit(RequestBuffer::reuse(comp.data, rx_buf_size));

                            let mut fatal = false;
                            loop {
                                match dec.decode_next_with_limit(USB_IN_MAX_PACKET_LEN) {
                                    Ok(Some(pkt)) => {
                                        rx_pkts += 1;
                                        // Never let high-rate mic/tracking packets (ch >= 3) stall USB
                                        // bulk IN reads if PeerSession momentarily lags, avoiding AB-BA
                                        // USB gadget deadlocks; keep ch 0..=2 (RPC & Switch) reliable.
                                        if pkt.channel >= 3 {
                                            match in_tx.try_send(pkt) {
                                                Ok(()) => {}
                                                Err(mpsc::error::TrySendError::Full(_)) => {
                                                    dropped_ch3 += 1;
                                                }
                                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                                    fatal = true;
                                                    break;
                                                }
                                            }
                                        } else if in_tx.send(pkt).await.is_err() {
                                            fatal = true;
                                            break;
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(e) => {
                                        let preview: Vec<String> = dec
                                            .peek_bytes(16)
                                            .iter()
                                            .map(|b| format!("{b:02x}"))
                                            .collect();
                                        warn!(
                                            device = %label_in,
                                            dec_buf = dec.buffered_len(),
                                            head_hex = %preview.join(" "),
                                            err = %e,
                                            "{}",
                                            crate::i18n::tr("USB framing error; re-aligning stream", "USB 帧解析错误；正在重新对齐数据流")
                                        );
                                        dec.begin_resync();
                                        break;
                                    }
                                }
                            }
                            if fatal {
                                break;
                            }
                        }
                        Err(TransferError::Stall) => {
                            warn!(device = %label_in, "{}", crate::i18n::tr("USB bulk IN stalled, clearing halt and re-priming queue", "USB bulk IN 停滞，正在清除 halt 并重新填充接收队列"));
                            in_queue.cancel_all();
                            while in_queue.pending() > 0 {
                                let c = in_queue.next_complete().await;
                                if !c.data.is_empty() {
                                    dec.push(&c.data);
                                }
                            }
                            if let Err(e) = in_queue.clear_halt() {
                                warn!(device = %label_in, err = %e, "{}", crate::i18n::tr("USB bulk IN clear_halt failed", "USB bulk IN clear_halt 失败"));
                                break;
                            }
                            for _ in 0..USB_IN_CONCURRENT {
                                in_queue.submit(RequestBuffer::new(rx_buf_size));
                            }
                        }
                        Err(e) => {
                            debug!(device = %label_in, "USB bulk IN stopped: {e}");
                            break;
                        }
                    }
                }
            }
        }
        drop(in_queue);
        active_devices.lock().unwrap().remove(&key);
    });

    Ok((PeerSender::new_managed(ctrl_tx, video_queue, label, resync_rx, true), in_rx))
}

fn usb_out_chunk_size() -> usize {
    static BYTES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        let kb = std::env::var("PICO_USB_OUT_CHUNK_KB")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(16)
            .clamp(4, 64);
        kb * 1024
    })
}

/// Write the next USB bulk chunk of `[channel][be32 len][payload]` directly into `buf`.
fn fill_usb_packet_chunk(
    channel: u8,
    payload: &[u8],
    offset: &mut usize,
    chunk_size: usize,
    buf: &mut Vec<u8>,
) -> bool {
    let total = 5 + payload.len();
    if *offset >= total {
        return false;
    }
    buf.clear();
    let target = chunk_size.min(total - *offset);
    buf.reserve(target);
    if *offset < 5 {
        let mut hdr = [0u8; 5];
        hdr[0] = channel;
        hdr[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        let hdr_take = (5 - *offset).min(target);
        buf.extend_from_slice(&hdr[*offset..*offset + hdr_take]);
        *offset += hdr_take;
        let rem = target - hdr_take;
        if rem > 0 {
            buf.extend_from_slice(&payload[..rem]);
            *offset += rem;
        }
    } else {
        let start = *offset - 5;
        buf.extend_from_slice(&payload[start..start + target]);
        *offset += target;
    }
    true
}

fn maybe_bump_usb_resync(
    resync_tx: &watch::Sender<u64>,
    last_resync: &mut Option<Instant>,
    now: Instant,
) -> bool {
    if last_resync.is_some_and(|t| now.saturating_duration_since(t) < USB_RESYNC_COOLDOWN) {
        return false;
    }
    *last_resync = Some(now);
    bump_resync(resync_tx);
    true
}

fn maintain_usb_video_queue(
    video_queue: &QueuedVideoQueue,
    resync_tx: &watch::Sender<u64>,
    last_resync: &mut Option<Instant>,
    now: Instant,
) {
    if video_queue.take_overflowed() {
        maybe_bump_usb_resync(resync_tx, last_resync, now);
    }
    let (stale_cnt, _, _, global_resync) = video_queue.purge_if_stale(STALE_VIDEO_AGE);
    if stale_cnt > 0 && global_resync {
        maybe_bump_usb_resync(resync_tx, last_resync, now);
    }
}

async fn cancel_and_drain_usb_out(
    out_queue: &mut Queue<Vec<u8>>,
    buf_pool: &mut Vec<Vec<u8>>,
    max_pool: usize,
) {
    out_queue.cancel_all();
    let drain_deadline = tokio::time::sleep(Duration::from_millis(300));
    tokio::pin!(drain_deadline);
    while out_queue.pending() > 0 {
        tokio::select! {
            _ = &mut drain_deadline => break,
            c = out_queue.next_complete() => {
                if buf_pool.len() < max_pool {
                    buf_pool.push(c.data.reuse());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn chunker_frames_empty_small_boundary_and_large_payloads() {
        let chunk_size = 16 * 1024;
        for len in [0usize, 17, chunk_size - 5, chunk_size, 250 * 1024] {
            let payload: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(7)).collect();
            let mut offset = 0usize;
            let mut dec = PacketDecoder::new();
            let mut buf = Vec::with_capacity(chunk_size);
            while fill_usb_packet_chunk(3, &payload, &mut offset, chunk_size, &mut buf) {
                assert!(!buf.is_empty() && buf.len() <= chunk_size);
                dec.push(&buf);
            }
            assert!(!fill_usb_packet_chunk(3, &payload, &mut offset, chunk_size, &mut buf));
            let pkt = dec.decode_next().unwrap().expect("decoded packet");
            assert!(dec.decode_next().unwrap().is_none());
            assert_eq!(pkt.channel, 3);
            assert_eq!(&pkt.payload[..], &payload[..]);
        }
    }

    #[test]
    fn usb_queue_maintenance_resyncs_empty_overflow_with_cooldown() {
        let q = QueuedVideoQueue::new();
        let (resync_tx, resync_rx) = watch::channel(0u64);
        let mut last_resync = None;

        // Fill per-channel VR/video queue until it overflows and empties waiting for IDR.
        assert!(q.push_frame(
            TransportPacket { channel: 3, payload: Bytes::from_static(b"idr") },
            true,
        ));
        for _ in 0..3 {
            assert!(q.push_frame(
                TransportPacket { channel: 3, payload: Bytes::from_static(b"p") },
                false,
            ));
        }
        assert!(!q.push_frame(
            TransportPacket { channel: 3, payload: Bytes::from_static(b"overflow") },
            false,
        ));

        let t0 = Instant::now();
        maintain_usb_video_queue(&q, &resync_tx, &mut last_resync, t0);
        assert_eq!(*resync_rx.borrow(), 1);

        // Cooldown prevents immediate duplicate resync bursts.
        let (_, _, _, global_resync) = q.purge_after_dropped_frame(3);
        assert!(global_resync);
        let _ = q.take_overflowed();
        assert!(!maybe_bump_usb_resync(&resync_tx, &mut last_resync, t0 + Duration::from_millis(200)));
        assert_eq!(*resync_rx.borrow(), 1);

        // After cooldown expires, a subsequent resync fires cleanly.
        assert!(maybe_bump_usb_resync(&resync_tx, &mut last_resync, t0 + USB_RESYNC_COOLDOWN));
        assert_eq!(*resync_rx.borrow(), 2);
    }
}
