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

use nusb::transfer::{Direction, EndpointType, RequestBuffer, TransferError};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::TransportPacket;
use super::framing::{PacketDecoder, packet_header};
use super::tcp::{PeerSender, UsbLinkSpeed};

fn classify_usb_speed(speed: Option<nusb::Speed>, ep_out_mps: usize) -> UsbLinkSpeed {
    match speed {
        Some(nusb::Speed::Low | nusb::Speed::Full | nusb::Speed::High) => UsbLinkSpeed::HighSpeed,
        Some(nusb::Speed::Super | nusb::Speed::SuperPlus) => UsbLinkSpeed::SuperSpeed,
        Some(_) => UsbLinkSpeed::SuperSpeed,
        None if ep_out_mps >= 1024 => UsbLinkSpeed::SuperSpeed,
        None if ep_out_mps > 0 => UsbLinkSpeed::HighSpeed,
        None => UsbLinkSpeed::Unknown,
    }
}

// Chunk large frames (e.g. 200-400 KB IDR video frames) into pipelined USB bulk URBs
// so Android `/dev/usb_csp` gadget buffers stay fed without stop-and-wait latency.
// USB 3.0 SuperSpeed uses 128 KiB x 6 in-flight URBs (4-8x fewer usbfs submits/IRQs).
const USB_BULK_CHUNK: usize = 16 * 1024;
const USB_OUT_INFLIGHT: usize = 4;
const USB_BULK_CHUNK_SS: usize = 128 * 1024;
const USB_OUT_INFLIGHT_SS: usize = 6;

fn usb_in_concurrent(speed: UsbLinkSpeed) -> usize {
    match speed {
        UsbLinkSpeed::SuperSpeed => 16,
        _ => 8,
    }
}

fn usb_out_tuning(speed: UsbLinkSpeed) -> (usize, usize) {
    let (mut chunk, mut inflight) = match speed {
        UsbLinkSpeed::SuperSpeed => (USB_BULK_CHUNK_SS, USB_OUT_INFLIGHT_SS),
        _ => (USB_BULK_CHUNK, USB_OUT_INFLIGHT),
    };
    if let Some(kb) = std::env::var("PICO_USB_BULK_CHUNK_KB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        chunk = kb.clamp(16, 256) * 1024;
    }
    if let Some(n) = std::env::var("PICO_USB_OUT_INFLIGHT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        inflight = n.clamp(2, 8);
    }
    (chunk, inflight)
}

const USB_OUT_CHUNK_TIMEOUT: Duration = Duration::from_secs(10);

fn usb_out_timeout_remaining(oldest_elapsed: Duration, limit: Duration) -> Option<Duration> {
    limit.checked_sub(oldest_elapsed).filter(|d| !d.is_zero())
}

fn fill_usb_chunk(
    header: &[u8; 5],
    prefix: &[u8],
    payload: &[u8],
    offset: usize,
    chunk_size: usize,
    out: &mut Vec<u8>,
) -> usize {
    out.clear();
    let prefix_end = header.len() + prefix.len();
    let total = prefix_end + payload.len();
    if offset >= total {
        return total;
    }
    let mut rem = chunk_size.min(total - offset);
    let mut pos = offset;
    if pos < header.len() {
        let take = rem.min(header.len() - pos);
        out.extend_from_slice(&header[pos..pos + take]);
        pos += take;
        rem -= take;
    }
    if rem > 0 && pos < prefix_end {
        let pref_off = pos - header.len();
        let take = rem.min(prefix.len() - pref_off);
        out.extend_from_slice(&prefix[pref_off..pref_off + take]);
        pos += take;
        rem -= take;
    }
    if rem > 0 {
        let pay_off = pos - prefix_end;
        out.extend_from_slice(&payload[pay_off..pay_off + rem]);
        pos += rem;
    }
    pos
}

/// HMD -> PC carries RPC/Switch/Audio/Tracking only (never > 64 KiB in practice);
/// cap it so any framing desync fails fast instead of silently swallowing 32 MiB.
const USB_IN_MAX_PACKET_LEN: usize = 256 * 1024;

fn input_packet_limit(decoder: &PacketDecoder, clipboard: bool) -> usize {
    match decoder.peek_header() {
        // Only control channels carry clipboard events plus their RPC envelope, and
        // only while sharing is on; otherwise keep the fail-fast desync limit.
        Some((0..=2, _)) if clipboard => crate::clipboard::MAX_EVENT + 4096,
        _ => USB_IN_MAX_PACKET_LEN,
    }
}

#[test]
fn clipboard_usb_limit_is_restricted_to_control_channels() {
    for clipboard in [false, true] {
        for channel in [0u8, 1, 2, 3, 255] {
            let mut decoder = PacketDecoder::new();
            decoder.push(&[channel]);
            assert_eq!(
                input_packet_limit(&decoder, clipboard),
                USB_IN_MAX_PACKET_LEN
            );
            decoder.push(&1_000_000u32.to_be_bytes());
            assert_eq!(
                decoder
                    .decode_next_with_limit(input_packet_limit(&decoder, clipboard))
                    .is_ok(),
                clipboard && channel <= 2
            );
        }
    }
}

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
    clipboard_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let active_devices = Arc::new(Mutex::new(HashSet::<(u8, u8)>::new()));
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        debug!("{}", crate::i18n::tr("USB watcher stopped", "USB 监听已停止"));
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
                                    clipboard_rx.clone(),
                                ) {
                                    Ok((sender, rx)) => {
                                        info!(device = %label, "{}", crate::i18n::tr("opened PICO USB bulk transport", "已打开 PICO USB 批量传输"));
                                        if new_conn_tx.send((sender, rx)).await.is_err() {
                                            return;
                                        }
                                    }
                                    Err(e) => {
                                        active_devices.lock().unwrap().remove(&key);
                                        debug!(device = %label, "{}", crate::tr_fmt!("USB open skipped: {e}", "已跳过打开 USB 设备：{e}"));
                                    }
                                }
                            }
                            active_devices.lock().unwrap().retain(|k| seen.contains(k));
                        }
                        Ok(Err(e)) => {
                            debug!("{}", crate::tr_fmt!("USB enumerate failed: {e}", "枚举 USB 设备失败：{e}"));
                        }
                        Err(e) => {
                            debug!("{}", crate::tr_fmt!("USB enumerate task join error: {e}", "等待 USB 枚举任务结束时出错：{e}"));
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
    clipboard_rx: watch::Receiver<bool>,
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
    let usb_speed = classify_usb_speed(dev_info.speed(), ep_out_mps);
    let (usb_chunk, usb_inflight) = usb_out_tuning(usb_speed);
    let usb_in_depth = usb_in_concurrent(usb_speed);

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
        usb_speed = ?usb_speed,
        usb_chunk,
        usb_inflight,
        "{}",
        crate::i18n::tr("claimed PICO USB CSP interface", "已认领 PICO USB CSP 接口")
    );
    if usb_speed == UsbLinkSpeed::HighSpeed {
        warn!(
            device = %label,
            ep_out_mps,
            "{}",
            crate::i18n::tr(
                "PICO USB device negotiated USB 2.0 (480 Mbps); VR bitrate will be capped to protect the link and audio",
                "PICO USB 设备协商为 USB 2.0（480 Mbps）；将自动限制 VR 码率以保护链路与音频"
            )
        );
    }
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<TransportPacket>(256);
    let (in_tx, in_rx) = mpsc::channel::<TransportPacket>(1024);

    let (mut sender, mut video_rx, usb_feedback) = PeerSender::usb(ctrl_tx, label.clone(), usb_speed);
    let mut ctrl_rx = sender.priority_receiver(ctrl_rx);
    let speaker = Arc::clone(&ctrl_rx.speaker);

    // USB Bulk OUT task: continuous cross-packet URB pipelining (priority control/audio
    // ahead of bounded video) so SuperSpeed gadget endpoints never drain between frames.
    let iface_out = interface.clone();
    let label_out = label.clone();
    let mut stop_out = stop_rx.clone();
    tokio::spawn(async move {
        struct UsbPacketDone {
            started: Instant,
            is_video: bool,
            audio_since: Option<Instant>,
        }
        struct UsbChunkMeta {
            submitted_at: Instant,
            pkt_done: Option<UsbPacketDone>,
        }
        struct ActiveUsbPacket {
            header: [u8; 5],
            prefix: Option<crate::transport::PacketPrefix>,
            payload: bytes::Bytes,
            offset: usize,
            started: Instant,
            is_video: bool,
            audio_since: Option<Instant>,
            channel: u8,
            wire_len: usize,
        }
        fn make_active(
            pkt: TransportPacket,
            audio_since: Option<Instant>,
            is_video: bool,
            label: &str,
        ) -> Option<ActiveUsbPacket> {
            let total_len = pkt.total_len();
            let header = match packet_header(pkt.channel, total_len) {
                Ok(h) => h,
                Err(e) => {
                    warn!(device = %label, err = %e, "{}", crate::i18n::tr("USB encode error", "USB 编码错误"));
                    return None;
                }
            };
            let wire_len = header.len() + total_len;
            Some(ActiveUsbPacket {
                header,
                prefix: pkt.prefix,
                payload: pkt.payload,
                offset: 0,
                started: Instant::now(),
                is_video,
                audio_since,
                channel: pkt.channel,
                wire_len,
            })
        }

        let mut pool: Vec<Vec<u8>> = (0..usb_inflight)
            .map(|_| Vec::with_capacity(usb_chunk))
            .collect();
        let mut inflight_meta: VecDeque<UsbChunkMeta> = VecDeque::with_capacity(usb_inflight);
        let mut out_queue = iface_out.bulk_out_queue(ep_out);
        let mut cur_pkt: Option<ActiveUsbPacket> = None;
        let mut tx_pkts: u64 = 0;
        let mut tx_bytes: u64 = 0;
        let mut max_chunk_ms: u64 = 0;
        let mut inflight_pkt_max_ms: u64 = 0;
        let mut last_stat = Instant::now();
        let mut stopped = false;
        let mut ctrl_closed = false;
        let deadline = tokio::time::sleep(USB_OUT_CHUNK_TIMEOUT);
        tokio::pin!(deadline);
        let mut deadline_armed = false;

        loop {
            // Fill all available URB slots across packet boundaries without draining between packets.
            while out_queue.pending() < usb_inflight {
                if cur_pkt.is_none() {
                    if let Some((p, at)) = ctrl_rx.try_recv_timed() {
                        cur_pkt = make_active(p, at, false, &label_out);
                    } else if let Ok(video) = video_rx.try_recv() {
                        if let Some(p) = video.into_current() {
                            cur_pkt = make_active(p, None, true, &label_out);
                        }
                    } else {
                        break;
                    }
                    continue;
                }
                let active = cur_pkt.as_mut().unwrap();
                let mut buf = pool
                    .pop()
                    .unwrap_or_else(|| Vec::with_capacity(usb_chunk));
                active.offset = fill_usb_chunk(
                    &active.header,
                    active
                        .prefix
                        .as_ref()
                        .map_or(&[], crate::transport::PacketPrefix::as_slice),
                    &active.payload,
                    active.offset,
                    usb_chunk,
                    &mut buf,
                );
                let finished = active.offset >= active.wire_len;
                let pkt_done = if finished {
                    let done = cur_pkt.take().unwrap();
                    tx_pkts += 1;
                    tx_bytes += done.wire_len as u64;
                    Some(UsbPacketDone {
                        started: done.started,
                        is_video: done.is_video,
                        audio_since: done.audio_since,
                    })
                } else {
                    None
                };
                out_queue.submit(buf);
                inflight_meta.push_back(UsbChunkMeta {
                    submitted_at: Instant::now(),
                    pkt_done,
                });
            }

            if cur_pkt.is_none() && out_queue.pending() == 0 && ctrl_closed {
                break;
            }

            let can_accept_next = cur_pkt.is_none() && out_queue.pending() < usb_inflight && !ctrl_closed;
            let has_pending = out_queue.pending() > 0;
            let mut failed = false;
            if has_pending {
                if !deadline_armed {
                    let oldest_age = inflight_meta
                        .front()
                        .map_or(Duration::ZERO, |m| m.submitted_at.elapsed());
                    let remaining = USB_OUT_CHUNK_TIMEOUT.saturating_sub(oldest_age);
                    deadline
                        .as_mut()
                        .reset(tokio::time::Instant::now() + remaining);
                    deadline_armed = true;
                }
            } else {
                deadline_armed = false;
            }

            tokio::select! {
                biased;
                res = stop_out.changed() => {
                    if res.is_err() || *stop_out.borrow() {
                        stopped = true;
                        failed = true;
                    }
                }
                c = out_queue.next_complete(), if has_pending => {
                    let meta = inflight_meta.pop_front();
                    let dt_ms = meta
                        .as_ref()
                        .map_or(0, |m| m.submitted_at.elapsed().as_millis() as u64);
                    if dt_ms > max_chunk_ms {
                        max_chunk_ms = dt_ms;
                    }
                    if dt_ms > inflight_pkt_max_ms {
                        inflight_pkt_max_ms = dt_ms;
                    }
                    let status = c.status;
                    pool.push(c.data.reuse());
                    if let Err(e) = status {
                        if matches!(e, TransferError::Stall) {
                            warn!(device = %label_out, "{}", crate::i18n::tr("USB bulk OUT stalled, clearing halt", "USB bulk OUT 停滞，正在清除 halt 状态"));
                            let _ = out_queue.clear_halt();
                        } else {
                            debug!(device = %label_out, "{}", crate::tr_fmt!("USB bulk OUT stopped: {e}", "USB 批量输出已停止：{e}"));
                        }
                        failed = true;
                    } else if let Some(done) = meta.and_then(|m| m.pkt_done) {
                        // Bulk OUT completions are FIFO per endpoint, so all prior
                        // chunks of this packet have already updated inflight_pkt_max_ms.
                        let pkt_max = inflight_pkt_max_ms;
                        inflight_pkt_max_ms = 0;
                        if let Some(since) = done.audio_since {
                            speaker.record_write(Instant::now().saturating_duration_since(since));
                        } else if done.is_video {
                            usb_feedback.record_video_write(done.started.elapsed(), pkt_max);
                        }
                    }
                }
                c = ctrl_rx.recv_timed(), if can_accept_next => {
                    match c {
                        Some((p, at)) => cur_pkt = make_active(p, at, false, &label_out),
                        None => ctrl_closed = true,
                    }
                }
                v = video_rx.recv(), if can_accept_next => {
                    match v {
                        Some(video) => {
                            if let Some(p) = video.into_current() {
                                cur_pkt = make_active(p, None, true, &label_out);
                            }
                        }
                        None => {
                            match ctrl_rx.recv_timed().await {
                                Some((p, at)) => cur_pkt = make_active(p, at, false, &label_out),
                                None => ctrl_closed = true,
                            }
                        }
                    }
                }
                _ = &mut deadline, if has_pending => {
                    let oldest_age = inflight_meta
                        .front()
                        .map_or(Duration::ZERO, |m| m.submitted_at.elapsed());
                    if let Some(remaining) =
                        usb_out_timeout_remaining(oldest_age, USB_OUT_CHUNK_TIMEOUT)
                    {
                        deadline
                            .as_mut()
                            .reset(tokio::time::Instant::now() + remaining);
                    } else {
                        let ch = cur_pkt.as_ref().map_or(0, |a| a.channel);
                        let bytes = cur_pkt.as_ref().map_or(0, |a| a.wire_len);
                        warn!(
                            device = %label_out,
                            ch,
                            bytes,
                            "{}",
                            crate::i18n::tr("USB bulk OUT chunk timed out (10s)", "USB bulk OUT 分块发送超时 (10s)")
                        );
                        failed = true;
                    }
                }
            }

            if failed {
                out_queue.cancel_all();
                let drain = tokio::time::sleep(Duration::from_millis(300));
                tokio::pin!(drain);
                while out_queue.pending() > 0 {
                    tokio::select! {
                        _ = &mut drain => break,
                        c = out_queue.next_complete() => {
                            pool.push(c.data.reuse());
                        }
                    }
                }
                inflight_meta.clear();
                break;
            }
            if stopped {
                break;
            }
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
                        "{}", crate::i18n::tr("USB bulk OUT 2s stats", "USB 批量输出统计（最近 2 秒）")
                    );
                }
                tx_pkts = 0;
                tx_bytes = 0;
                max_chunk_ms = 0;
                last_stat = Instant::now();
            }
        }
    });

    // USB Bulk IN task: multi-URB cancel-safe Queue matching official `4 * wMaxPacketSize`,
    // releases claimed interface & clears active_devices entry on exit.
    let label_in = label.clone();
    let mut stop_in = stop_rx;
    tokio::spawn(async move {
        let mut dec = PacketDecoder::new();
        let mut in_queue = interface.bulk_in_queue(ep_in);
        for _ in 0..usb_in_depth {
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
            let poll_fast = !dp_desktop_mode
                && (last_window_pkts >= 100
                    || rx_pkts >= 50
                    || total_rx_urbs >= CONNECTED_MIN_URBS);
            tokio::select! {
                res = stop_in.changed() => {
                    if res.is_err() || *stop_in.borrow() { break; }
                }
                _ = in_tx.closed() => {
                    debug!(device = %label_in, "{}", crate::i18n::tr("USB session closed receiver, releasing interface", "USB 会话已关闭接收端，正在释放接口"));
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
                            "{}", crate::i18n::tr("USB bulk IN 2s stats", "USB 批量输入统计（最近 2 秒）")
                        );
                    }
                    last_window_pkts = rx_pkts;
                    rx_urbs = 0;
                    rx_bytes = 0;
                    rx_pkts = 0;
                    dropped_ch3 = 0;
                }
                _ = fast_tick.tick(), if poll_fast => {
                    let active = last_window_pkts >= 100 || rx_pkts >= 50;
                    let threshold = if active { ACTIVE_STALL } else { CONNECTED_STALL };
                    let backoff_ok = last_fast_reset.is_none_or(|t| t.elapsed() >= FAST_RESET_BACKOFF);
                    if last_rx.elapsed() >= threshold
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
                        for _ in 0..usb_in_depth {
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
                                let limit = input_packet_limit(&dec, *clipboard_rx.borrow());
                                match dec.decode_next_with_limit(limit) {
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
                            for _ in 0..usb_in_depth {
                                in_queue.submit(RequestBuffer::new(rx_buf_size));
                            }
                        }
                        Err(e) => {
                            debug!(device = %label_in, "{}", crate::tr_fmt!("USB bulk IN stopped: {e}", "USB 批量输入已停止：{e}"));
                            break;
                        }
                    }
                }
            }
        }
        drop(in_queue);
        active_devices.lock().unwrap().remove(&key);
    });

    Ok((sender, in_rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;

    #[test]
    fn fill_usb_chunk_matches_encode_packet_with_prefix() {
        let prefix: Vec<u8> = (0..57).map(|i| (i * 17 % 251) as u8).collect();
        for chunk_size in [1usize, 3, 5, 6, 7, 13, 30, 57, 61, 62, 63, USB_BULK_CHUNK, USB_BULK_CHUNK_SS] {
            for len in [0usize, 1, 7, 123, chunk_size.saturating_sub(5), 2048] {
                let payload: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
                let mut full = Vec::with_capacity(prefix.len() + payload.len());
                full.extend_from_slice(&prefix);
                full.extend_from_slice(&payload);
                let mut expected = BytesMut::new();
                super::super::framing::encode_packet(7, &full, &mut expected).unwrap();

                let header = packet_header(7, full.len()).unwrap();
                let mut got = Vec::new();
                let mut buf = Vec::with_capacity(chunk_size);
                let mut off = 0;
                while off < expected.len() {
                    off = fill_usb_chunk(&header, &prefix, &payload, off, chunk_size, &mut buf);
                    assert!(!buf.is_empty() && buf.len() <= chunk_size);
                    got.extend_from_slice(&buf);
                }
                assert_eq!(got, expected.as_ref(), "mismatch for chunk={chunk_size} len={len}");
            }
        }
    }

    #[test]
    fn fill_usb_chunk_matches_encode_packet() {
        for chunk_size in [USB_BULK_CHUNK, USB_BULK_CHUNK_SS] {
            for len in [
                0usize,
                1,
                123,
                chunk_size - 5,
                chunk_size,
                200 * 1024 + 17,
            ] {
                let payload: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
                let mut expected = BytesMut::new();
                super::super::framing::encode_packet(7, &payload, &mut expected).unwrap();

                let header = packet_header(7, payload.len()).unwrap();
                let mut got = Vec::new();
                let mut buf = Vec::with_capacity(chunk_size);
                let mut off = 0;
                while off < expected.len() {
                    off = fill_usb_chunk(&header, &[], &payload, off, chunk_size, &mut buf);
                    assert!(!buf.is_empty() && buf.len() <= chunk_size);
                    got.extend_from_slice(&buf);
                }
                assert_eq!(got, expected.as_ref(), "mismatch for chunk={chunk_size} len={len}");
            }
        }
    }

    #[test]
    fn usb_out_tuning_scales_for_superspeed() {
        assert_eq!(usb_out_tuning(UsbLinkSpeed::HighSpeed), (USB_BULK_CHUNK, USB_OUT_INFLIGHT));
        assert_eq!(usb_out_tuning(UsbLinkSpeed::Unknown), (USB_BULK_CHUNK, USB_OUT_INFLIGHT));
        assert_eq!(usb_out_tuning(UsbLinkSpeed::SuperSpeed), (USB_BULK_CHUNK_SS, USB_OUT_INFLIGHT_SS));
        assert_eq!(usb_in_concurrent(UsbLinkSpeed::SuperSpeed), 16);
        assert_eq!(usb_in_concurrent(UsbLinkSpeed::HighSpeed), 8);
        assert_eq!(usb_in_concurrent(UsbLinkSpeed::Unknown), 8);
    }

    #[test]
    fn classify_usb_speed_maps_known_and_fallback_values() {
        assert_eq!(classify_usb_speed(Some(nusb::Speed::Low), 64), UsbLinkSpeed::HighSpeed);
        assert_eq!(classify_usb_speed(Some(nusb::Speed::Full), 64), UsbLinkSpeed::HighSpeed);
        assert_eq!(classify_usb_speed(Some(nusb::Speed::High), 512), UsbLinkSpeed::HighSpeed);
        assert_eq!(classify_usb_speed(Some(nusb::Speed::Super), 1024), UsbLinkSpeed::SuperSpeed);
        assert_eq!(classify_usb_speed(Some(nusb::Speed::SuperPlus), 1024), UsbLinkSpeed::SuperSpeed);
        assert_eq!(classify_usb_speed(None, 1024), UsbLinkSpeed::SuperSpeed);
        assert_eq!(classify_usb_speed(None, 512), UsbLinkSpeed::HighSpeed);
        assert_eq!(classify_usb_speed(None, 0), UsbLinkSpeed::Unknown);
    }

    #[test]
    fn usb_out_timeout_remaining_rearms_while_progressing_and_expires_on_stall() {
        let limit = Duration::from_secs(10);
        assert_eq!(
            usb_out_timeout_remaining(Duration::from_secs(0), limit),
            Some(limit)
        );
        assert_eq!(
            usb_out_timeout_remaining(Duration::from_secs(3), limit),
            Some(Duration::from_secs(7))
        );
        assert_eq!(usb_out_timeout_remaining(limit, limit), None);
        assert_eq!(
            usb_out_timeout_remaining(Duration::from_secs(11), limit),
            None
        );
    }
}
