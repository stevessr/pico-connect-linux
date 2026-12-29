use super::*;

impl PeerSession {
    /// Run the session event loop until the peer disconnects.
    /// If `initiate_handshake` is true (e.g. outbound TCP connection), proactively sends
    /// `ConnectPeerServiceReq` on channel 0.
    pub async fn run(mut self, mut rx: mpsc::Receiver<TransportPacket>, initiate_handshake: bool) {
        info!(peer = %self.sender.peer_addr(), initiate = initiate_handshake, "{}", crate::i18n::tr("starting PICO peer session", "正在启动 PICO 对等会话"));

        // The peer may request our config before providing its device info.
        self.cfg.desktop_clipboard &= !self.uses_legacy_protocol();

        let outbound_tcp = initiate_handshake && !self.sender.is_usb();
        if outbound_tcp {
            tokio::time::sleep(TCP_REGISTRATION_GRACE).await;
            if self.stop_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                return;
            }
        }
        if initiate_handshake && let Err(e) = self.send_connect_peer_service_req().await {
            warn!(err = %e, "{}", crate::i18n::tr("failed sending initial ConnectPeerServiceReq", "发送初始 ConnectPeerServiceReq 失败"));
            return;
        }

        let now = tokio::time::Instant::now();
        let mut keepalive_tick =
            tokio::time::interval_at(now + Duration::from_secs(5), Duration::from_secs(5));
        let mut usb_retry_tick =
            tokio::time::interval_at(now + Duration::from_millis(400), Duration::from_millis(800));
        let mut clocksync_tick =
            tokio::time::interval_at(now + Duration::from_secs(3), Duration::from_secs(3));
        let mut joystick_scroll_tick = tokio::time::interval(Duration::from_millis(16));
        let mut dpvr_tick = tokio::time::interval(Duration::from_millis(100));
        dpvr_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut shared_monitors = self.vdisp_mgr.subscribe_shared();
        joystick_scroll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut abr_tick = tokio::time::interval(crate::transport::tcp::TCP_INFO_POLL_INTERVAL);
        abr_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut clock_seq: u32 = 1;
        let mut waiting_for_switch = outbound_tcp;
        let switch_deadline = now + TCP_SWITCH_TIMEOUT;
        let mut panel_tick = tokio::time::interval(Duration::from_secs(1));
        panel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut clipboard_tick = tokio::time::interval(Duration::from_millis(100));
        clipboard_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut haptic_rx = self.haptic_rx.take();
        let mut desktop_input_rx = self.desktop_input_rx.take();
        let mut tracking_cmd_rx = self.tracking_cmd_rx.take();
        let mut vdisp_done_rx = self.vdisp_done_rx.take();
        let mut pch_input_rx = self.pch_input_rx.take();
        let mut stop_rx = self.stop_rx.take();
        let mut transport_resync_rx = self.sender.subscribe_resync();

        loop {
            if self.clipboard.is_some() && !self.clipboard_connected() {
                self.clipboard = None;
            }
            self.apply_headset_render_resolution();
            if self.remote_switch_channel.is_some() || self.app_connected {
                waiting_for_switch = false;
            }

            // Interactive input must not wait behind internal housekeeping.
            // Biased order serves stop/resync, PC->HMD PCH input, then inbound
            // HMD packets (motion/controller) before haptics and periodic timers.
            tokio::select! {
                biased;
                change = async { self.clipboard_rx.as_mut().unwrap().changed().await }, if self.clipboard_rx.is_some() => {
                    // Even off -> on coalesced by watch is a new authorization epoch.
                    self.clipboard = None;
                    self.cfg.desktop_clipboard = change.is_ok()
                        && !self.uses_legacy_protocol()
                        && *self.clipboard_rx.as_mut().unwrap().borrow_and_update();
                    if change.is_err() {
                        self.clipboard_rx = None;
                    }
                }
                _ = clipboard_tick.tick(), if self.cfg.desktop_clipboard && self.active_vr.is_none() && !self.active_desktop.is_empty() && self.clipboard_connected() => {
                    if let Err(err) = self.tick_clipboard() {
                        debug!(%err, "clipboard control channel closed");
                        break;
                    }
                }
                stop_res = async {
                    if let Some(rx) = stop_rx.as_mut() {
                        rx.changed().await
                    } else {
                        std::future::pending::<Result<(), watch::error::RecvError>>().await
                    }
                } => {
                    if stop_res.is_err() || stop_rx.as_ref().map(|r| *r.borrow()).unwrap_or(true) {
                        info!(peer = %self.sender.peer_addr(), "{}", crate::i18n::tr("stopping peer session on shutdown", "关闭时正在停止对等会话"));
                        break;
                    }
                }
                _ = tokio::time::sleep_until(switch_deadline), if waiting_for_switch => {
                    // Channel 0 keepalives alone do not make a PC visible. A failed
                    // switch registration needs a fresh TCP connection, not another
                    // allocation on the dead proxy. Leave other sessions untouched.
                    let peer = self.sender.peer_addr();
                    let msg = crate::tr_fmt!("No PICOConnect channel from {peer}; retrying discovery",
                        "{peer} 未建立 PICOConnect 通道，将重新发现");
                    warn!("{msg}");
                    push_runtime_log(&self.status, msg);
                    break;
                }
                resync_res = async {
                    if let Some(rx) = transport_resync_rx.as_mut() {
                        rx.changed().await
                    } else {
                        std::future::pending::<Result<(), watch::error::RecvError>>().await
                    }
                } => {
                    match resync_res {
                        Ok(()) => {
                            let mut triggered = 0usize;
                            // A drop on one screen must not restart every
                            // encoder. Reconnect explicitly gates all channels.
                            for (channel, keyframe_tx) in self.video_tx_channels.values() {
                                let ch = channel.load(Ordering::Acquire);
                                if ch != 0 && self.sender.video_network_feedback(&[ch]).is_some_and(|f| f.needs_idr) {
                                    let _ = keyframe_tx.try_send(());
                                    triggered += 1;
                                }
                            }
                            if triggered > 0 {
                                debug!(
                                    peer = %self.sender.peer_addr(),
                                    streams = triggered,
                                    "{}",
                                    crate::i18n::tr("triggered IDR keyframe resync after TCP congestion purge or reconnect", "TCP 拥塞清理或重连后已触发 IDR 关键帧重同步")
                                );
                            }
                        }
                        Err(_) => {
                            transport_resync_rx = None;
                        }
                    }
                }
                // Run before the potentially continuous pose/input stream.
                _ = abr_tick.tick(), if self.vr_abr.is_some() || self.usb_vr_guard.is_some() => {
                    self.adapt_vr_bitrate();
                }
                pinp = async {
                    if let Some(rx) = pch_input_rx.as_mut() {
                        rx.recv().await
                    } else {
                        std::future::pending::<Result<InputDeviceEvent, broadcast::error::RecvError>>().await
                    }
                } => {
                    match pinp {
                        Ok(mut ev) => {
                            if self.app_connected
                                && self.pch_requested_by_pc
                                && !self.pch_keyboard_releasing
                                && self.pending_pch_activation.is_none()
                            {
                                // PICO Connect 10.6.6 `UInputDevice::ProcessEvent` reads `relative.x`
                                // for `REL_WHEEL` (keycode 101), whereas v20.6.7+ uses `relative.y`.
                                if self.uses_legacy_protocol()
                                    && ev.r#type == InputDeviceType::KInputDeviceMouse as i32
                                    && ev.keycode == 101
                                    && let Some(ref mut rel) = ev.relative
                                    && rel.x == 0.0
                                    && rel.y != 0.0
                                {
                                    rel.x = rel.y;
                                    rel.y = 0.0;
                                }
                                if is_droppable_relative_mouse_move(&ev) {
                                    // Coalesce consecutive relative mouse deltas in the same burst
                                    // while preserving exact order around clicks, scrolls, and keys.
                                    let mut queued_other: Option<InputDeviceEvent> = None;
                                    const MAX_COALESCE: usize = 64;
                                    for _ in 0..MAX_COALESCE {
                                        let Some(rx) = pch_input_rx.as_mut() else { break; };
                                        match rx.try_recv() {
                                            Ok(next) if is_droppable_relative_mouse_move(&next) => {
                                                if let (Some(dst), Some(src)) = (ev.relative.as_mut(), next.relative.as_ref()) {
                                                    dst.x += src.x;
                                                    dst.y += src.y;
                                                }
                                            }
                                            Ok(other) => {
                                                queued_other = Some(other);
                                                break;
                                            }
                                            Err(broadcast::error::TryRecvError::Lagged(n)) => {
                                                trace!(skipped = n, "{}", crate::i18n::tr("PCH input broadcast lagged", "PCH 输入广播接收滞后"));
                                                break;
                                            }
                                            Err(broadcast::error::TryRecvError::Empty) => break,
                                            Err(broadcast::error::TryRecvError::Closed) => {
                                                pch_input_rx = None;
                                                break;
                                            }
                                        }
                                    }
                                    if ev
                                        .relative
                                        .as_ref()
                                        .is_some_and(|r| r.x != 0.0 || r.y != 0.0)
                                    {
                                        let _ = self
                                            .send_switch_notify_droppable(
                                                event_types::INPUT_DEVICE_EVENT,
                                                &ev,
                                            )
                                            .await;
                                    }
                                    if let Some(mut other) = queued_other {
                                        if self.uses_legacy_protocol()
                                            && other.r#type == InputDeviceType::KInputDeviceMouse as i32
                                            && other.keycode == 101
                                            && let Some(ref mut rel) = other.relative
                                            && rel.x == 0.0
                                            && rel.y != 0.0
                                        {
                                            rel.x = rel.y;
                                            rel.y = 0.0;
                                        }
                                        let _ = self.send_switch_notify(event_types::INPUT_DEVICE_EVENT, &other).await;
                                    }
                                } else {
                                    let _ = self.send_switch_notify(event_types::INPUT_DEVICE_EVENT, &ev).await;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            trace!(skipped = n, "{}", crate::i18n::tr("PCH input broadcast lagged", "PCH 输入广播接收滞后"));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            pch_input_rx = None;
                        }
                    }
                }
                pkt = rx.recv() => {
                    match pkt {
                        Some(mut p) => {
                            const MAX_RX_BURST: usize = 16;
                            let mut disconnected = false;
                            for i in 0..MAX_RX_BURST {
                                if let Err(e) = self.handle_packet(p).await {
                                    warn!(peer = %self.sender.peer_addr(), err = %e, "{}", crate::i18n::tr("packet handling error", "数据包处理出错"));
                                }
                                if i + 1 == MAX_RX_BURST
                                    || stop_rx.as_ref().is_some_and(|r| r.has_changed().unwrap_or(true) || *r.borrow())
                                    || pch_input_rx.as_ref().is_some_and(|r| !r.is_empty())
                                {
                                    break;
                                }
                                match rx.try_recv() {
                                    Ok(next) => p = next,
                                    Err(mpsc::error::TryRecvError::Empty) => break,
                                    Err(mpsc::error::TryRecvError::Disconnected) => {
                                        disconnected = true;
                                        break;
                                    }
                                }
                            }
                            if disconnected {
                                info!(peer = %self.sender.peer_addr(), "{}", crate::i18n::tr("peer session disconnected", "对等会话已断开"));
                                push_runtime_log(
                                    &self.status,
                                    crate::tr_fmt!("HMD disconnected ({})", "头显已断开 ({})", self.sender.peer_addr()),
                                );
                                break;
                            }
                        }
                        None => {
                            info!(peer = %self.sender.peer_addr(), "{}", crate::i18n::tr("peer session disconnected", "对等会话已断开"));
                            push_runtime_log(
                                &self.status,
                                crate::tr_fmt!("HMD disconnected ({})", "头显已断开 ({})", self.sender.peer_addr()),
                            );
                            break;
                        }
                    }
                }
                haptic = async {
                    if let Some(rx) = haptic_rx.as_mut() {
                        rx.recv().await
                    } else {
                        std::future::pending::<Result<ControllerVibrationEvent, broadcast::error::RecvError>>().await
                    }
                } => {
                    match haptic {
                        Ok(ev) => {
                            if self.tracking_focus() { let _ = self.send_haptic_event(&ev).await; }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            trace!(skipped = n, "{}", crate::i18n::tr("haptic broadcast lagged", "触觉反馈广播接收滞后"));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            haptic_rx = None;
                        }
                    }
                }
                settings = async {
                    let Some(rx) = &mut desktop_input_rx else { return std::future::pending().await; };
                    rx.changed().await.ok()?;
                    Some(rx.borrow_and_update().clone())
                } => {
                    if let Some(settings) = settings { self.apply_desktop_input(settings); }
                    else { desktop_input_rx = None; }
                }
                tcmd = async {
                    if let Some(rx) = tracking_cmd_rx.as_mut() {
                        rx.recv().await
                    } else {
                        std::future::pending::<Result<TrackingControlCmd, broadcast::error::RecvError>>().await
                    }
                } => {
                    match tcmd {
                        Ok(cmd) => {
                            let _ = self.apply_tracking_cmd(cmd).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            debug!(skipped = n, "{}", crate::i18n::tr("tracking control command broadcast lagged", "追踪控制命令广播接收滞后"));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            tracking_cmd_rx = None;
                        }
                    }
                }
                done = async {
                    if let Some(rx) = vdisp_done_rx.as_mut() {
                        rx.recv().await
                    } else {
                        std::future::pending::<Option<AddVirtualDisplayDone>>().await
                    }
                } => {
                    match done {
                        Some(d) => {
                            if let Err(e) = self.finish_add_virtual_display(d).await {
                                warn!(err = %e, "{}", crate::i18n::tr("AddVirtualDisplayResponse send failed", "发送 AddVirtualDisplayResponse 失败"));
                            }
                        }
                        None => vdisp_done_rx = None,
                    }
                }
                _ = async {
                    match &self.pending_pch_activation {
                        Some(pending) => tokio::time::sleep_until(pending.deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    warn!(
                        timeout_ms = PCH_CONFIRM_TIMEOUT.as_millis() as u64,
                        "headset did not confirm PCH activation in time, returning input to Linux"
                    );
                    self.force_release_pch_to_pc().await;
                }
                _ = usb_retry_tick.tick(), if initiate_handshake && !self.peer_connected && self.sender.is_usb() => {
                    debug!(peer = %self.sender.peer_addr(), "{}", crate::i18n::tr("retrying ConnectPeerServiceReq on USB CSP link", "正在 USB CSP 链路上重试 ConnectPeerServiceReq"));
                    if self.send_connect_peer_service_req().await.is_err() {
                        break;
                    }
                }
                _ = dpvr_tick.tick(), if self.dpvr_switch.is_some() => {
                    self.dpvr_step().await;
                }
                _ = async {
                    match self.dpvr_param_retry_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.dpvr_param_retry_at = None;
                    self.resend_dpvr_session_param().await;
                }
                _ = async {
                    match &self.pending_desktop {
                        Some(plan) => tokio::time::sleep_until(plan.deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => self.cancel_desktop_plan("Desktop channel acknowledgement timed out"),
                Some(stopped) = self.desktop_workers.failed() => {
                    self.desktop_worker_failed(stopped);
                }
                _ = keepalive_tick.tick(), if self.peer_connected => {
                    let req = KeepAliveReq {
                        timestamp: now_ms(),
                        service_id: self.cfg.service_id.clone(),
                        connection_id: self.connection_id.clone(),
                        service_version: self.local_service_version(),
                    };
                    let wire = encode_request_proto(
                        streaming_cmd::KEEP_ALIVE,
                        self.alloc_req_id(),
                        &req,
                    );
                    if self.sender.try_send_ctrl(CHANNEL_RPC_MAIN, wire).is_err() {
                        break;
                    }
                }
                Ok(()) = shared_monitors.changed() => {
                    self.cancel_desktop_plan("Shared displays changed");
                    // The user (re)chose the monitors to share: update the headset's list.
                    if self.peer_connected && !self.displays.is_empty() {
                        info!(shared = ?self.vdisp_mgr.shared_physical(), "{}", crate::i18n::tr("shared monitors changed: updating the headset's display list", "共享显示器已变化，正在更新头显的显示器列表"));
                        if let Err(e) = self.publish_display_layout().await {
                            warn!("{}", crate::tr_fmt!("UpdateDisplayLayoutEvent: {e}", "更新显示器布局失败（UpdateDisplayLayoutEvent）：{e}"));
                        }
                    }
                }
                _ = joystick_scroll_tick.tick(),
                    if self.input.pointer_release_pending()
                        || (self.active_vr.is_none()
                            && !self.active_desktop.is_empty()
                            && !self.pch_requested_by_pc
                            && self.input.joystick_scroll_active()) =>
                {
                    // Release deadlines must still run during a stream or
                    // input-mode transition, even if scrolling is suspended.
                    self.input.tick_click_release();
                    if self.active_vr.is_none() && !self.active_desktop.is_empty() && !self.pch_requested_by_pc {
                        self.input.tick_joystick_scroll();
                    }
                }
                style = async {
                    match self.cursor_observer.as_mut() {
                        Some(obs) => obs.next_changed().await,
                        None => std::future::pending::<Option<crate::proto::ps_rpc::pico_connect::MouseCursorStyle>>().await,
                    }
                },
                    if self.cursor_observer.is_some()
                        && self.active_vr.is_none()
                        && !self.active_desktop.is_empty()
                        && !self.pch_requested_by_pc =>
                {
                    match style {
                        Some(style) => { let _ = self.send_mouse_cursor_style(style).await; }
                        None => { self.cursor_observer = None; }
                    }
                }
                _ = panel_tick.tick(),
                    if self.active_vr.is_some()
                        || !self.active_desktop.is_empty()
                        || self.vr_setup_until.is_some()
                        || self.video_sample.is_some()
                        || self.session_gpu_monitor.is_some()
                        || self.modern_panel_wire_sent_at.is_some() =>
                {
                    if self.active_vr.is_none() && self.vr_setup_until.is_some_and(|t| Instant::now() >= t) {
                        self.release_vr_control();
                    }
                    if let Err(e) = self.publish_stream_statistics() { debug!(err = %e, "{}", crate::i18n::tr("stream statistics update failed", "更新串流统计失败")); }
                    self.adapt_desktop_resolution();
                }
                _ = clocksync_tick.tick(), if self.peer_connected && !self.uses_legacy_protocol() => {
                    let req = ClockSyncReq {
                        sequence: clock_seq,
                        t1_us: now_us(),
                    };
                    clock_seq = clock_seq.wrapping_add(1);
                    let wire = encode_request_proto(
                        streaming_cmd::CLOCK_SYNC,
                        self.alloc_req_id(),
                        &req,
                    );
                    if self.sender.try_send_ctrl(CHANNEL_RPC_MAIN, wire).is_err() {
                        break;
                    }
                }
            }
        }

        self.closing = true;
        self.clipboard = None;
        self.release_pch_on_disconnect();
        self.stop_desktop_streaming();
        self.stop_vr_streaming();
        self.stop_audio_streams();
        self.restore_dp_output().await;
        self.clear_connected_status();
    }
}
