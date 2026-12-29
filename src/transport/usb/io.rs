use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nusb::transfer::{Direction, EndpointType, RequestBuffer, TransferError};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::tuning::{
    USB_OUT_CHUNK_TIMEOUT, append_usb_chunk, classify_usb_speed, input_packet_limit,
    usb_in_concurrent, usb_out_coalesce_enabled, usb_out_timeout_remaining, usb_out_tuning,
};
use crate::transport::TransportPacket;
use crate::transport::framing::{PacketDecoder, packet_header};
use crate::transport::tcp::{PeerSender, UsbLinkSpeed};

pub(super) fn open_pico_usb_bulk(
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
    let (out_fail_tx, mut out_fail_rx) = watch::channel(false);
    let coalesce_out = usb_out_coalesce_enabled();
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
            seq: u64,
            submitted_at: Instant,
            started_next: bool,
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
            pkt: crate::transport::OutboundPacket,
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
        let mut done_pkts: VecDeque<(u64, UsbPacketDone)> = VecDeque::with_capacity(usb_inflight * 2);
        let mut next_urb_seq: u64 = 0;
        let mut out_queue = iface_out.bulk_out_queue(ep_out);
        let mut cur_pkt: Option<ActiveUsbPacket> = None;
        let mut tx_pkts: u64 = 0;
        let mut tx_bytes: u64 = 0;
        let mut max_chunk_ms: u64 = 0;
        let mut inflight_pkt_max_ms: u64 = 0;
        let mut last_stat = Instant::now();
        let mut stopped = false;
        let mut out_failed = false;
        let mut ctrl_closed = false;
        let deadline = tokio::time::sleep(USB_OUT_CHUNK_TIMEOUT);
        tokio::pin!(deadline);
        let mut deadline_armed = false;

        loop {
            // Fill all available URB slots across packet boundaries without draining between packets.
            while out_queue.pending() < usb_inflight {
                if cur_pkt.is_none() {
                    if let Some((p, at)) = ctrl_rx.try_recv_timed() {
                        cur_pkt = make_active(p.into(), at, false, &label_out);
                    } else if let Ok(video) = video_rx.try_recv() {
                        if let Some(p) = video.into_current() {
                            cur_pkt = make_active(p, None, true, &label_out);
                        }
                    } else {
                        break;
                    }
                    continue;
                }
                let mut buf = pool
                    .pop()
                    .unwrap_or_else(|| Vec::with_capacity(usb_chunk));
                buf.clear();
                let urb_seq = next_urb_seq;
                next_urb_seq = next_urb_seq.wrapping_add(1);
                loop {
                    let active = cur_pkt.as_mut().unwrap();
                    active.offset = append_usb_chunk(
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
                    if active.offset >= active.wire_len {
                        let done = cur_pkt.take().unwrap();
                        tx_pkts += 1;
                        tx_bytes += done.wire_len as u64;
                        done_pkts.push_back((
                            urb_seq,
                            UsbPacketDone {
                                started: done.started,
                                is_video: done.is_video,
                                audio_since: done.audio_since,
                            },
                        ));
                    }
                    if !coalesce_out || buf.len() >= usb_chunk || cur_pkt.is_some() {
                        break;
                    }
                    // Opt-in small-packet coalescing: only append already-ready packets
                    // without waiting so latency never increases.
                    if let Some((p, at)) = ctrl_rx.try_recv_timed() {
                        cur_pkt = make_active(p.into(), at, false, &label_out);
                    } else if let Ok(video) = video_rx.try_recv() {
                        if let Some(p) = video.into_current() {
                            cur_pkt = make_active(p, None, true, &label_out);
                        }
                    }
                    if cur_pkt.is_none() {
                        break;
                    }
                }
                if buf.is_empty() {
                    pool.push(buf);
                    continue;
                }
                out_queue.submit(buf);
                inflight_meta.push_back(UsbChunkMeta {
                    seq: urb_seq,
                    submitted_at: Instant::now(),
                    started_next: cur_pkt.is_some(),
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
                    } else if let Some(meta) = meta {
                        // Bulk OUT completions are FIFO per endpoint, so all prior
                        // chunks of this packet have already updated inflight_pkt_max_ms.
                        let mut any_done = false;
                        while let Some((_, done)) = done_pkts
                            .front()
                            .is_some_and(|(seq, _)| *seq == meta.seq)
                            .then(|| done_pkts.pop_front())
                            .flatten()
                        {
                            any_done = true;
                            if let Some(since) = done.audio_since {
                                speaker.record_write(Instant::now().saturating_duration_since(since));
                            } else if done.is_video {
                                usb_feedback.record_video_write(done.started.elapsed(), inflight_pkt_max_ms);
                            }
                        }
                        if any_done {
                            // If a coalesced next packet spans out of this URB, carry this URB's
                            // duration forward instead of zeroing it.
                            inflight_pkt_max_ms = if meta.started_next { dt_ms } else { 0 };
                        }
                    }
                }
                c = ctrl_rx.recv_timed(), if can_accept_next => {
                    match c {
                        Some((p, at)) => cur_pkt = make_active(p.into(), at, false, &label_out),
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
                                Some((p, at)) => cur_pkt = make_active(p.into(), at, false, &label_out),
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
                out_failed = !stopped;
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
                done_pkts.clear();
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
        drop(out_queue);
        if out_failed {
            // Wake Bulk IN so a stalled/dead OUT endpoint tears down the half-open
            // transport and releases the claimed interface promptly.
            let _ = out_fail_tx.send(true);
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
        let mut watch_out_fail = true;

        loop {
            let poll_fast = !dp_desktop_mode
                && (last_window_pkts >= 100
                    || rx_pkts >= 50
                    || total_rx_urbs >= CONNECTED_MIN_URBS);
            tokio::select! {
                res = stop_in.changed() => {
                    if res.is_err() || *stop_in.borrow() { break; }
                }
                res = out_fail_rx.changed(), if watch_out_fail => {
                    if res.is_ok() && *out_fail_rx.borrow() {
                        warn!(device = %label_in, "{}", crate::i18n::tr("USB bulk OUT failed; closing IN task to release interface", "USB bulk OUT 已失败；正在关闭 IN 任务以释放接口"));
                        break;
                    }
                    watch_out_fail = false;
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
                            let allow_clipboard = *clipboard_rx.borrow();
                            loop {
                                let limit = input_packet_limit(&dec, allow_clipboard);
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
