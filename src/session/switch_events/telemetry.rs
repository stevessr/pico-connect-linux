use super::super::*;

impl PeerSession {
    pub(super) async fn handle_telemetry_switch_event(
        &mut self,
        etype: &str,
        contents: &[u8],
    ) -> anyhow::Result<()> {
        match etype {
        // ======================== MISC / TELEMETRY ========================
        event_types::SET_STREAMING_SESSION_PARAM_RESP => {
            if let Ok(resp) = SetStreamingSessionParamResponse::decode(contents) {
                debug!(
                    content_type = resp.content_type,
                    result = ?resp.result,
                    has_session_param = resp.session_param.is_some(),
                    desc = ?resp.session_param.as_ref().map(|sp| String::from_utf8_lossy(&sp.description).to_string()),
                    videos = resp.session_param.as_ref().map(|sp| sp.video_streams.len()).unwrap_or(0),
                    audios = resp.session_param.as_ref().map(|sp| sp.audio_streams.len()).unwrap_or(0),
                    events = resp.session_param.as_ref().map(|sp| sp.event_streams.len()).unwrap_or(0),
                    "{}",
                    crate::i18n::tr("HMD SetStreamingSessionParamResponse", "收到头显 SetStreamingSessionParamResponse")
                );
                // Untyped video replies must never fall through to the generic
                // audio/event rebinder after cancellation, replacement or commit.
                // Keep legacy VR-only responses and idle stop replies separate.
                let untyped = resp.content_type == StreamingContentType::KStreamingContentUndef as i32;
                let vr_only = untyped && self.active_vr.is_some()
                    && resp.session_param.as_ref().is_some_and(|sp| !sp.video_streams.is_empty()
                        && sp.video_streams.iter().all(|v| {
                            matches!(v.stream_id.as_slice(), b"left_eye" | b"right_eye")
                                && self.video_tx_channels.contains_key(&v.stream_id)
                        }));
                if untyped && vr_only && resp.result.as_ref().is_some_and(|r| r.result_code != 0) {
                    return Ok(());
                }
                if resp.content_type == StreamingContentType::KStreamingContentDesktop as i32
                    || (untyped && !vr_only && (self.pending_desktop.is_some()
                        || !self.active_desktop.is_empty()
                        || resp.result.as_ref().is_some_and(|r| r.result_code != 0)
                        || resp.session_param.as_ref().is_some_and(|sp| !sp.video_streams.is_empty())))
                {
                    self.accept_desktop_ack(&resp).await?;
                    return Ok(());
                }
                if resp.content_type == StreamingContentType::KStreamingContentSteamVrApp as i32
                    && self.cfg.dpvr_mode
                    && self.active_vr.is_some()
                    && self.dpvr_session_param.is_some()
                {
                    let failed = resp.result.as_ref().is_some_and(|r| r.result_code != 0);
                    if !failed {
                        self.dpvr_param_retries = 0;
                        self.dpvr_param_retry_at = None;
                    } else if self.dpvr_param_retries < 30 {
                        self.dpvr_param_retries += 1;
                        self.dpvr_param_retry_at =
                            Some(tokio::time::Instant::now() + Duration::from_secs(1));
                        warn!(
                            attempt = self.dpvr_param_retries,
                            "{}",
                            crate::i18n::tr("HMD rejected DP-VR session param (DP-VR signal not up yet?), retrying in 1s", "头显拒绝了 DP-VR 会话参数（DP-VR 信号尚未就绪？），1s 后重试")
                        );
                    } else {
                        warn!("{}", crate::i18n::tr("HMD kept rejecting DP-VR session param; giving up", "头显持续拒绝 DP-VR 会话参数；放弃重试"));
                        push_runtime_log(
                            &self.status,
                            "DP-VR: HMD rejected the session (no DP-VR signal?)".to_string(),
                        );
                    }
                }
                let experimental_extension = self
                    .session_wire_cfg()
                    .uses_experimental_1067_extension(self.peer_name());
                if experimental_extension && resp.result.as_ref().is_some_and(|r| r.result_code != 0) {
                    warn!(result = ?resp.result, "{}", crate::i18n::tr("10.6.7 experimental DynamicExtension rejected; no video channels bound", "10.6.7 实验性 DynamicExtension 被拒绝，未绑定视频通道"));
                    push_runtime_log(&self.status, "10.6.7 DynamicExtension rejected by headset; stop streaming and select Dynamic (48 B) before retrying".to_owned());
                    return Ok(());
                }
                if let Some(sp) = resp.session_param {
                    for vs in &sp.video_streams {
                        if experimental_extension && vs.package_config.as_ref().is_some_and(|pc| pc.packet_type != PackageType::KDynamicExtension as i32) {
                            warn!(stream_id = ?vs.stream_id, "{}", crate::i18n::tr("10.6.7 headset returned a different packet format; refusing to bind this video stream", "10.6.7 头显返回了不同的数据包格式，拒绝绑定此视频流"));
                            push_runtime_log(&self.status, "10.6.7 packet format mismatch; stop streaming and select Dynamic (48 B) before retrying".to_owned());
                            continue;
                        }
                        if let Some(cc) = &vs.connection_config {
                            let Ok(remote_ch) = u8::try_from(cc.channel) else {
                                warn!(channel = cc.channel, "{}", crate::i18n::tr("headset video channel exceeds transport channel range", "头显视频通道超出传输通道范围"));
                                continue;
                            };
                            let desc = String::from_utf8_lossy(&vs.description);
                            let sid = String::from_utf8_lossy(&vs.stream_id);
                            tracing::debug!(
                                stream_id = %sid,
                                desc = %desc,
                                remote_ch,
                                dir = cc.direction,
                                "{}", crate::i18n::tr("HMD remote VideoStream channel", "头显远端 VideoStream 通道")
                            );
                            if remote_ch > 0
                                && !self.desktop_video_streams.values().any(|d| d.stream_id == vs.stream_id)
                                && let Some((tx_ch, kf_tx)) =
                                    self.video_tx_channels.get(&vs.stream_id)
                            {
                                let prev = tx_ch.swap(remote_ch, Ordering::Relaxed);
                                if prev != remote_ch {
                                    debug!(
                                        desc = %desc,
                                        prev_ch = prev,
                                        remote_ch,
                                        "{}",
                                        crate::i18n::tr("retargeted video sender to HMD remote channel + triggered IDR", "已将视频发送器重定向到头显远端通道并触发 IDR 关键帧")
                                    );
                                    let _ = kf_tx.try_send(());
                                }
                            }
                        }
                    }
                    for aus in &sp.audio_streams {
                        self.bind_speaker_channel(aus);
                    }
                    for es in &sp.event_streams {
                        if let Some(cc) = &es.connection_config {
                            let remote_ch = cc.channel as u8;
                            tracing::debug!(
                                stream_id = %String::from_utf8_lossy(&es.stream_id),
                                remote_ch,
                                dir = cc.direction,
                                "{}", crate::i18n::tr("HMD remote EventStream channel", "头显远端 EventStream 通道")
                            );
                            if remote_ch > 0 {
                                self.remote_event_channel = Some(remote_ch);
                            }
                            if remote_ch > 0
                                && (resp.content_type
                                    == StreamingContentType::KStreamingContentSteamVrApp as i32
                                    || resp.content_type
                                        == StreamingContentType::KStreamingContentOpenXrApp
                                            as i32)
                            {
                                let prev = self.vr_event_channel;
                                self.vr_event_channel = Some(remote_ch);
                                if prev != Some(remote_ch) {
                                    debug!(
                                        prev_ch = ?prev,
                                        remote_ch,
                                        "{}",
                                        crate::i18n::tr("retargeted VR EventStream sender to HMD remote channel", "已将 VR EventStream 发送器重定向到头显远端通道")
                                    );
                                }
                            }
                        }
                    }
                    if resp.content_type
                        == StreamingContentType::KStreamingContentSteamVrApp as i32
                        || resp.content_type
                            == StreamingContentType::KStreamingContentOpenXrApp as i32
                    {
                        // Re-enable tracking once HMD confirms StreamingSessionDevice / OpenXR is active
                        if self.cfg.enable_face_tracking {
                            let _ = self
                                .send_face_tracking_state(true, self.cfg.face_tracking_mode)
                                .await;
                        }
                        if self.should_enable_eye_tracking() {
                            let _ = self.send_eye_tracking_state(true).await;
                        }
                        if self.cfg.enable_hand_tracking {
                            let _ = self.send_hand_tracking_state(true).await;
                        }
                        if self.cfg.enable_body_tracking {
                            let _ = self
                                .send_body_tracking_state(
                                    true,
                                    self.cfg.body_tracking_alg_mode,
                                    1,
                                )
                                .await;
                        }
                    }
                }
            }
        }
        event_types::CHANGE_CONFIG => {
            if let Ok(ev) = ChangeConfigEvent::decode(contents) {
                debug!(config = %ev.contents, "{}", crate::i18n::tr("HMD ChangeConfigEvent", "收到头显 ChangeConfigEvent"));
            }
        }
        event_types::DYNAMIC_COMMAND => {
            if let Ok(ev) = DynamicCommandEvent::decode(contents) {
                match mod_bridge::parse_command(&ev.command) {
                    Some(mod_bridge::ModCommand::Caps(caps)) => {
                        if self.uses_legacy_protocol() {
                            self.mod_caps = caps;
                            if caps.clipboard {
                                self.cfg.desktop_clipboard = self
                                    .clipboard_rx
                                    .as_ref()
                                    .is_some_and(|rx| *rx.borrow());
                            }
                            if caps.pch {
                                self.cfg.pch_enabled = self.user_pch_enabled;
                            }
                            self.update_connected_status();
                            self.sync_clipboard();
                            push_runtime_log(
                                &self.status,
                                format!(
                                    "PICO Connect 10.6 mod bridge enabled (clipboard={}, pch={}, kbd={}, maxDisplays={})",
                                    caps.clipboard, caps.pch, caps.kbd, caps.max_displays
                                ),
                            );
                            if caps.pch {
                                let enable_ev = mod_bridge::encode_pch_enable(self.cfg.pch_enabled);
                                let _ = self
                                    .send_switch_notify(event_types::DYNAMIC_COMMAND, &enable_ev)
                                    .await;
                            }
                        }
                    }
                    Some(mod_bridge::ModCommand::Clip(clip_ev)) => {
                        if self.uses_legacy_protocol()
                            && self.mod_caps.clipboard
                            && self.cfg.desktop_clipboard
                            && self.clipboard_connected()
                        {
                            self.sync_clipboard();
                            if let Some(bridge) = &mut self.clipboard {
                                bridge.receive_event(clip_ev);
                            }
                        }
                    }
                    Some(mod_bridge::ModCommand::PchAck { active }) => {
                        if self.uses_legacy_protocol() && self.mod_caps.pch {
                            self.handle_pch_active(active, false).await?;
                        }
                    }
                    None => {
                        debug!(cmd = %ev.command, "{}", crate::i18n::tr("HMD DynamicCommandEvent", "收到头显 DynamicCommandEvent"));
                    }
                }
            }
        }
        event_types::UPDATE_BODY_TRACKER_STATE => {
            if let Ok(ev) = UpdateBodyTrackerStateEvent::decode(contents) {
                self.vr_hub.on_body_tracker_state(&ev);
            }
        }
        event_types::UPDATE_BODY_TRACKING_STATE => {
            if let Ok(ev) = UpdateBodyTrackingStateEvent::decode(contents) {
                self.vr_hub.on_body_tracking_state(&ev);
            }
        }
        event_types::UPDATE_PERFORMANCE_PANEL_STATE => {
            if let Ok(ev) = crate::proto::ps_rpc::pico_connect::UpdatePerformancePanelStateEvent::decode(contents) {
                self.cfg.performance_panel = ev.open_flag;
                self.record_telemetry(|st| st.peer_performance_panel = Some(ev.open_flag));
            }
        }
        event_types::DESKTOP_STREAMING_HMD => {
            if let Ok(ev) = DesktopStreamingHmdEvent::decode(contents) {
                debug!(
                    wifi_ch = %ev.wireless_channel,
                    rssi = %ev.wireless_rssi,
                    speed = %ev.wireless_speed,
                    "{}", crate::i18n::tr("DesktopStreamingHmdEvent", "收到桌面串流事件 DesktopStreamingHmdEvent")
                );
                self.record_telemetry(|st| st.link_telemetry = Some((Instant::now(), ev)));
            }
        }
        // Descriptor-backed optional messages: consume if received, but do
        // not initiate a request on an unverified headset channel.
        event_types::MOTION_TRACKER_INVENTORY => {
            if let Ok(ev) = crate::proto::ps_rpc::MotionConnectState::decode(contents) {
                self.record_telemetry(|st| st.record_tracker_inventory(ev));
            }
        }
        event_types::MOTION_TRACKER_POWER_KEY => {
            if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerPowerKeyEvent::decode(contents) {
                self.record_telemetry(|st| st.record_tracker_power_key(ev.tracker_id, ev.is_long_click));
            }
        }
        event_types::REQUEST_MOTION_TRACKER_COMPLETE => {
            if let Ok(ev) = crate::proto::ps_rpc::RequestMotionTrackerCompleteEvent::decode(contents) {
                // SDK completion is distinct from connected state. Never infer that every granted ID is online.
                if ev.tracker_ids.len() <= 64 {
                    self.record_telemetry(|st| st.motion_tracker_request = Some(ev));
                }
            }
        }
        event_types::LOCATE_MOTION_TRACKER_DATA => {
            let mut ev = std::mem::take(&mut self.decode_scratch.vr_motion_tracker);
            ev.clear();
            if ev.merge(contents).is_ok() {
                self.record_motion_tracker_locations_throttled(&ev);
                if self.app_connected && self.cfg.enable_body_tracking && self.active_vr.is_some() { self.vr_hub.on_motion_tracker_locations(&ev); }
            }
            self.decode_scratch.vr_motion_tracker = ev;
        }
        event_types::MOTION_TRACKER_CONNECTION_STATE => {
            if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerConnectionStateChangedEvent::decode(contents) {
                self.record_telemetry(|st| st.record_tracker_connection(ev.tracker_id, ev.state));
                if self.app_connected { self.vr_hub.on_motion_tracker_connection(ev.tracker_id, ev.state); }
            }
        }
        event_types::UPDATE_STREAMING_STATISTICS => {
            if let Ok(ev) = UpdateStreamingStatisticsEvent::decode(contents) {
                trace!(ts = ev.timestamp_ms, "{}", crate::i18n::tr("UpdateStreamingStatisticsEvent", "收到串流统计更新 UpdateStreamingStatisticsEvent"));
                self.record_telemetry(|st| st.stream_telemetry = Some((Instant::now(), ev)));
            }
        }
        event_types::UPDATE_DESKTOP_STREAMING_STATISTICS => {
            if let Ok(ev) =
                UpdateDesktopStreamingStatisticsEvent::decode(contents)
            {
                trace!(
                    fps = ev.frame_rate,
                    bitrate = ev.bitrate_kbps,
                    delay_ms = ev.total_delay,
                    "{}", crate::i18n::tr("UpdateDesktopStreamingStatisticsEvent", "收到桌面串流统计更新 UpdateDesktopStreamingStatisticsEvent")
                );
                self.record_desktop_telemetry(|st| st.desktop_telemetry = Some((Instant::now(), ev)));
            }
        }
        event_types::DEVICE_BATTERY_VOLUMES => {
            if let Ok(ev) = DeviceBatteryVolumesEvent::decode(contents) {
                self.vr_hub.on_battery_volumes(&ev);
            }
        }
        // Desktop peers can use the switch channel instead of a VR event stream.
        // Accept poses only for the focused peer with an active stream.
        event_types::DEVICE_POSE => {
            if self.tracking_focus()
                && (self.active_vr.is_some() || !self.active_desktop.is_empty())
            {
                self.decode_scratch.vr_pose.clear();
                if self.decode_scratch.vr_pose.merge(contents).is_ok() {
                    self.vr_hub.on_device_pose(&self.decode_scratch.vr_pose);
                }
            }
        }
        event_types::CONTROLLER_STATE => {
            self.decode_scratch.vr_controller_state.clear();
            if self.decode_scratch.vr_controller_state.merge(contents).is_ok() {
                self.vr_hub
                    .on_controller_state(&self.decode_scratch.vr_controller_state);
            }
        }
        event_types::CONTROLLER_BUTTON => {
            if let Ok(ev) = ControllerButtonEvent::decode(contents) {
                if self.tracking_focus() { self.vr_hub.on_controller_button(&ev); }
                self.dispatch_desktop_controller(&ev, false);
            }
        }
        event_types::CHANGE_AUDIO_PAUSE_STATE => {
            if let Ok(ev) = ChangeAudioPauseStateEvent::decode(contents) {
                self.set_audio_paused(ev.pause_flag);
                debug!(
                    paused = ev.pause_flag,
                    "{}", crate::i18n::tr("HMD ChangeAudioPauseStateEvent updated", "头显已更新音频暂停状态（ChangeAudioPauseStateEvent）")
                );
            }
        }
        event_types::CHANGE_AUDIO_STREAM_PARAM => {
            if let Ok(ev) = ChangeAudioStreamParamEvent::decode(contents) {
                for aus in &ev.audio_streams {
                    self.bind_speaker_channel(aus);
                }
                debug!(
                    streams = ev.audio_streams.len(),
                    "{}", crate::i18n::tr("HMD ChangeAudioStreamParamEvent updated", "头显已更新音频流参数（ChangeAudioStreamParamEvent）")
                );
            }
        }
            _ => {}
        }
        Ok(())
    }
}
