use super::*;

impl PeerSession {
    pub(super) async fn handle_packet(&mut self, pkt: TransportPacket) -> anyhow::Result<()> {
        if pkt.channel == CHANNEL_RPC_MAIN {
            return self.handle_main_rpc(pkt.payload).await;
        }

        // Dispatch by dynamic channel role
        match self.channel_roles.get(&pkt.channel) {
            Some(ChannelRole::PicoConnectSwitch) => {
                self.handle_switch_channel(pkt.channel, pkt.payload).await
            }
            Some(ChannelRole::VrEventStream) => {
                self.handle_vr_event_stream(pkt.channel, pkt.payload).await
            }
            Some(ChannelRole::VideoKeyframeFeedback { keyframe_tx }) => {
                if let Ok(CONTROL_REQUEST_KEYFRAME) = parse_control_packet(&pkt.payload) {
                    let _ = keyframe_tx.try_send(());
                }
                Ok(())
            }
            Some(ChannelRole::AudioMicReceiver { mic_tx }) => {
                let _ = mic_tx.try_send(pkt.payload);
                Ok(())
            }
            Some(ChannelRole::AudioSpeaker) => Ok(()),
            None => {
                trace!(
                    channel = pkt.channel,
                    len = pkt.payload.len(),
                    "{}", crate::i18n::tr("ignoring packet on unmapped channel", "忽略未映射通道上的数据包")
                );
                Ok(())
            }
        }
    }

    pub(super) async fn handle_main_rpc(&mut self, payload: Bytes) -> anyhow::Result<()> {
        match decode_rpc(payload)? {
            RpcMessage::Request(req) => {
                match req.cmd_id {
                    streaming_cmd::CONNECT_PEER_SERVICE => {
                        let c = ConnectPeerServiceReq::decode(req.body.as_slice())?;
                        let is_other_pc = c.service_info.as_ref().is_some_and(|s| {
                            s.service_type
                                == StreamingServiceType::KStreamingServiceMrExternal as i32
                        });
                        debug!(
                            hmd = ?c.device_info.as_ref().map(|d| &d.device_name),
                            os = ?c.device_info.as_ref().map(|d| &d.device_os_type),
                            conn_id = %c.connection_id,
                            is_other_pc,
                            "{}",
                            crate::i18n::tr("Peer ConnectPeerServiceReq", "收到对端 ConnectPeerServiceReq")
                        );
                        if is_other_pc {
                            debug!(peer = %self.sender.peer_addr(), "{}", crate::i18n::tr("ignoring ConnectPeerServiceReq from another PC host", "忽略来自其他电脑的 ConnectPeerServiceReq"));
                            let resp = ConnectPeerServiceResp {
                                result: err_result(-1, "peer is external PC host"),
                                device_info: Some(self.cfg.local_device_info()),
                                service_info: Some(self.cfg.local_service_info()),
                                connection_id: self.connection_id.clone(),
                                telemetry_trace_id: c.telemetry_trace_id,
                            };
                            let wire = encode_response_proto(req.request_id, 0, &resp);
                            let _ = self.sender.send(CHANNEL_RPC_MAIN, wire).await;
                            return Ok(());
                        }
                        self.hmd_device_info = c.device_info;
                        if let Some(sv) = c
                            .service_info
                            .as_ref()
                            .map(|s| s.service_version.trim())
                            .filter(|s| !s.is_empty())
                        {
                            self.hmd_service_version = Some(sv.to_string());
                        }
                        self.sync_controller_model();
                        if !c.connection_id.is_empty() {
                            self.connection_id = c.connection_id.clone();
                        }
                        self.peer_connected = true;
                        push_runtime_log(
                            &self.status,
                            format!(
                                "HMD discovered & ready (waiting for Connect): {} ({})",
                                self.hmd_device_info
                                    .as_ref()
                                    .map(|d| d.device_name.as_str())
                                    .unwrap_or("PICO HMD"),
                                self.sender.peer_addr()
                            ),
                        );
                        let resp = ConnectPeerServiceResp {
                            result: ok_result(),
                            device_info: Some(self.cfg.local_device_info()),
                            service_info: Some(self.local_service_info()),
                            connection_id: self.connection_id.clone(),
                            telemetry_trace_id: c.telemetry_trace_id,
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                        self.ensure_switch_channel_allocated().await?;
                    }
                    streaming_cmd::COMPATIBLE_CONNECT_PEER_SERVICE => {
                        let c = CompatibleConnectPeerServiceReq::decode(req.body.as_slice())?;
                        debug!(device_name = %c.device_name, "{}", crate::i18n::tr("HMD CompatibleConnectPeerServiceReq", "收到头显 CompatibleConnectPeerServiceReq"));
                        if !c.service_version.trim().is_empty() {
                            self.hmd_service_version = Some(c.service_version.trim().to_string());
                        }
                        self.hmd_device_info = Some(DeviceInfo {
                            device_id: c.device_id,
                            device_name: c.device_name,
                            device_os_type: c.device_os_type,
                            device_version: c.service_version,
                        });
                        self.sync_controller_model();
                        self.peer_connected = true;
                        self.apply_headset_render_resolution();
                        let resp = CompatibleConnectPeerServiceResp {
                            result: ok_result(),
                            service_id: self.cfg.service_id.clone(),
                            service_name: "StreamingServiceExternal".to_string(),
                            service_version: self.local_service_version(),
                            device_id: self.cfg.device_id.clone(),
                            device_name: self.cfg.device_name.clone(),
                            device_os_type: self.cfg.device_os_type.clone(),
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                        self.ensure_switch_channel_allocated().await?;
                    }
                    streaming_cmd::DISCONNECT_PEER_SERVICE => {
                        let d = DisconnectPeerServiceReq::decode(req.body.as_slice())?;
                        debug!(reason = d.reason_code, "{}", crate::i18n::tr("HMD DisconnectPeerServiceReq", "收到头显 DisconnectPeerServiceReq"));
                        let resp = DisconnectPeerServiceResp {
                            result: ok_result(),
                            service_id: self.cfg.service_id.clone(),
                            connection_id: self.connection_id.clone(),
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                        self.peer_connected = false;
                        self.app_connected = false;
                        self.release_pch_on_disconnect();
                        self.stop_desktop_streaming();
                        self.stop_vr_streaming();
                        self.clear_connected_status();
                    }
                    streaming_cmd::KEEP_ALIVE => {
                        let ka = KeepAliveReq::decode(req.body.as_slice())?;
                        if !self.peer_connected && self.sender.is_usb() {
                            debug!(
                                peer = %self.sender.peer_addr(),
                                req_id = req.request_id,
                                hmd_service_id = %ka.service_id,
                                hmd_conn_id = %ka.connection_id,
                                hmd_ver = %ka.service_version,
                                "{}", crate::i18n::tr("KeepAliveReq on USB before ConnectPeerServiceResp", "USB 在 ConnectPeerServiceResp 之前收到 KeepAliveReq")
                            );
                            // If the HMD is still pinging a stale previous connection_id before
                            // accepting our fresh ConnectPeerServiceReq, do not ACK it — letting
                            // the stale session expire immediately unblocks handshake!
                            if !ka.connection_id.is_empty()
                                && ka.connection_id != self.connection_id
                            {
                                return Ok(());
                            }
                        } else {
                            trace!(ts = ka.timestamp, "{}", crate::i18n::tr("KeepAliveReq", "收到保活请求 KeepAliveReq"));
                        }
                        if !ka.service_version.trim().is_empty()
                            && self.hmd_service_version.is_none()
                        {
                            self.hmd_service_version = Some(ka.service_version.trim().to_string());
                        }
                        let resp = KeepAliveResp {
                            timestamp: ka.timestamp,
                            service_id: self.cfg.service_id.clone(),
                            connection_id: self.connection_id.clone(),
                            service_version: self.local_service_version(),
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.try_send_ctrl(CHANNEL_RPC_MAIN, wire)?;
                    }
                    streaming_cmd::CLOCK_SYNC => {
                        let t2 = now_us();
                        let cs = ClockSyncReq::decode(req.body.as_slice())?;
                        let t3 = now_us();
                        let resp = ClockSyncResp {
                            sequence: cs.sequence,
                            t1_us: cs.t1_us,
                            t2_us: t2,
                            t3_us: t3,
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.try_send_ctrl(CHANNEL_RPC_MAIN, wire)?;
                    }
                    streaming_cmd::PROCESS_SERVICE_REQUEST => {
                        let em = EventMessage::decode(req.body.as_slice())?;
                        let allocated_remote_switch = self.handle_channel0_service_event(&em)?;
                        // Official peer expects `EventMessage { contents: ps_rpc::Result("Success") }`
                        let ok_em = EventMessage {
                            event_id: 0,
                            event_type: Vec::new(),
                            contents: crate::proto::ps_rpc::Result {
                                result_code: 0,
                                description: "Success".to_string(),
                            }
                            .encode_to_vec(),
                        };
                        let wire = encode_response_proto(req.request_id, 0, &ok_em);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                        if allocated_remote_switch {
                            // Ensure HMD has our local switch channel before prompting it to
                            // send `ApplyConnectPermissionRequest`.
                            let _ = self.ensure_switch_channel_allocated().await;
                            if let Err(e) = self.send_reset_connect_permission().await {
                                warn!(err = %e, "{}", crate::i18n::tr("failed sending ResetConnectPermissionEvent", "发送 ResetConnectPermissionEvent 失败"));
                            }
                        }
                    }
                    streaming_cmd::COMPATIBLE_CREATE_SESSION => {
                        let cr = CreateSessionReq::decode(req.body.as_slice())?;
                        let sid = cr.session_param.map(|s| s.session_id).unwrap_or_default();
                        let resp = CreateSessionResp {
                            result: ok_result(),
                            session_id: sid,
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                    }
                    streaming_cmd::COMPATIBLE_UPDATE_SESSION_STATE => {
                        let up = UpdateSessionStateReq::decode(req.body.as_slice())?;
                        let sid = up.session_param.map(|s| s.session_id).unwrap_or_default();
                        let resp = UpdateSessionStateResp {
                            result: ok_result(),
                            session_id: sid,
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                    }
                    other => {
                        debug!(cmd_id = other, "{}", crate::i18n::tr("unhandled Channel 0 request", "未处理的通道 0 请求"));
                        let wire =
                            encode_response_proto(req.request_id, -1, &EventMessage::default());
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                    }
                }
            }
            RpcMessage::Response(resp) => {
                // Check if this is ConnectPeerServiceResp or ClockSyncResp
                if let Ok(c) = ConnectPeerServiceResp::decode(resp.body.as_slice())
                    && c.device_info.is_some()
                    && !self.peer_connected
                {
                    let is_other_pc = c.service_info.as_ref().is_some_and(|s| {
                        s.service_type == StreamingServiceType::KStreamingServiceMrExternal as i32
                    });
                    if is_other_pc {
                        debug!(
                            peer = %self.sender.peer_addr(),
                            name = ?c.device_info.as_ref().map(|d| &d.device_name),
                            "{}", crate::i18n::tr("ignoring ConnectPeerServiceResp from another PC host", "忽略来自其他电脑的 ConnectPeerServiceResp")
                        );
                        return Ok(());
                    }
                    info!(
                        hmd = ?c.device_info.as_ref().map(|d| &d.device_name),
                        "{}",
                        crate::i18n::tr("ConnectPeerServiceResp accepted (standby discovery link ready)", "ConnectPeerServiceResp 已接受（待命发现链路就绪）")
                    );
                    self.hmd_device_info = c.device_info;
                    if let Some(sv) = c
                        .service_info
                        .as_ref()
                        .map(|s| s.service_version.trim())
                        .filter(|s| !s.is_empty())
                    {
                        self.hmd_service_version = Some(sv.to_string());
                    }
                    self.sync_controller_model();
                    self.peer_connected = true;
                    push_runtime_log(
                        &self.status,
                        format!(
                            "HMD discovered & ready (waiting for Connect): {} ({})",
                            self.hmd_device_info
                                .as_ref()
                                .map(|d| d.device_name.as_str())
                                .unwrap_or("PICO HMD"),
                            self.sender.peer_addr()
                        ),
                    );
                    self.ensure_switch_channel_allocated().await?;
                }
                if let Ok(cs) = ClockSyncResp::decode(resp.body.as_slice())
                    && cs.t2_us != 0
                    && cs.t3_us != 0
                {
                    let t4 = now_us();
                    // NTP clock offset: ((t2 - t1) + (t3 - t4)) / 2
                    let offset = ((cs.t2_us - cs.t1_us) + (cs.t3_us - t4)) / 2;
                    if self.tracking_focus() { self.vr_hub.update_clock_offset(offset); }
                    trace!(seq = cs.sequence, offset_us = offset, "{}", crate::i18n::tr("ClockSync updated", "已更新时钟同步 ClockSync"));
                }
            }
            RpcMessage::Notify { cmd_id, body } => match cmd_id {
                streaming_cmd::PROCESS_SERVICE_NOTIFY => {
                    let em = EventMessage::decode(body.as_ref())?;
                    if self.handle_channel0_service_event(&em)? {
                        let _ = self.ensure_switch_channel_allocated().await;
                        if let Err(e) = self.send_reset_connect_permission().await {
                            warn!("{}", crate::tr_fmt!("failed sending ResetConnectPermissionEvent: {e}", "发送 ResetConnectPermissionEvent 失败：{e}"));
                        }
                    }
                }
                streaming_cmd::COMPATIBLE_PROCESS_SERVICE_EVENT => {
                    let ev = CompatibleServiceEventNotify::decode(body.as_ref())?;
                    if let Some(em) = ev.event {
                        let _ = self
                            .handle_pico_connect_event(em, None, CHANNEL_RPC_MAIN)
                            .await;
                    }
                }
                _ => trace!(cmd_id, "{}", crate::i18n::tr("ignored Channel 0 notify", "已忽略通道 0 通知")),
            },
            RpcMessage::Raw(_) => {}
        }
        Ok(())
    }

    pub(super) async fn handle_switch_channel(&mut self, channel: u8, payload: Bytes) -> anyhow::Result<()> {
        // Official PICO Connect v20.6.7 `SwitchConnectionManager::NotifyReceiveData` carries
        // RAW serialized `ps_rpc::EventMessage` directly in the switch channel payload (protobuf
        // field tags 0x08 / 0x12 / 0x1A; no `ps_rpc::Rpc` 0x20C9 / 0x30 / 0x40 framing).
        if matches!(payload.first(), Some(0x08 | 0x12 | 0x1A))
            && let Ok(em) = EventMessage::decode(payload.as_ref())
            && !em.event_type.is_empty()
            && em
                .event_type
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_')
        {
            debug!(
                channel,
                event_type = %String::from_utf8_lossy(&em.event_type),
                len = em.contents.len(),
                "{}", crate::i18n::tr("received raw EventMessage on PICOConnect switch channel", "在 PICOConnect Switch 通道收到原始 EventMessage")
            );
            return self.handle_pico_connect_event(em, None, channel).await;
        }

        // Fallback for legacy/test EventServer-framed switch packets (`0x20C9` / `0x30` / `0x40`).
        match decode_rpc(payload)? {
            RpcMessage::Notify { cmd_id, body } => {
                if cmd_id == event_cmd::NOTIFY_EVENT {
                    let em = EventMessage::decode(body.as_ref())?;
                    self.handle_pico_connect_event(em, None, channel).await?;
                }
            }
            RpcMessage::Request(req) => {
                if req.cmd_id == event_cmd::REQUEST_EVENT {
                    let em = EventMessage::decode(req.body.as_slice())?;
                    self.handle_pico_connect_event(em, Some(req.request_id), channel)
                        .await?;
                }
            }
            RpcMessage::Response(resp) => {
                trace!(
                    req_id = resp.request_id,
                    err = resp.error_code,
                    "{}", crate::i18n::tr("switch RPC response", "Switch 通道 RPC 响应")
                );
                if let Ok(em) = EventMessage::decode(resp.body.as_slice())
                    && !em.event_type.is_empty()
                {
                    let _ = self.handle_pico_connect_event(em, None, channel).await;
                }
            }
            RpcMessage::Raw(_) => {}
        }
        Ok(())
    }

    pub(super) async fn reply_event<M: Message>(
        &mut self,
        reply_req_id: Option<u32>,
        channel: u8,
        event_type: &str,
        msg: &M,
    ) -> anyhow::Result<()> {
        if let Some(req_id) = reply_req_id {
            let wire = encode_response_event_message(req_id, 0, event_type, msg);
            self.sender.send(channel, wire).await
        } else {
            // Official `SwitchConnectionManager::SendToConnection`: send RAW `EventMessage`
            // on the remote switch channel (or fallback to `channel` when not set).
            let tx_ch = self.remote_switch_channel.unwrap_or(channel);
            let wire = encode_event_message(event_type, msg);
            self.sender.send(tx_ch, wire).await
        }
    }

    pub(super) async fn handle_pico_connect_event(
        &mut self,
        em: EventMessage,
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
        let raw_etype = String::from_utf8_lossy(&em.event_type);
        let etype = raw_etype.rsplit('.').next().unwrap_or(raw_etype.as_ref());
        let result = self
            .dispatch_switch_event(etype, &em, reply_req_id, channel)
            .await;
        // Also release on failed startup or a resize that removed the last stream.
        self.release_idle_desktop();
        if self.active_vr.is_none()
            && matches!(
                etype,
                event_types::STOP_STEAMVR_DRIVER_REQ
                    | event_types::STOP_STEAMVR_STREAMING_REQ
                    | event_types::START_STEAMVR_STREAMING_REQ
            )
        {
            self.release_vr_control();
        }
        result
    }

    pub(super) async fn dispatch_switch_event(
        &mut self,
        etype: &str,
        em: &EventMessage,
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
        // Reply with the request's own wire type and ID. A busy stream is not a
        // failed handshake; the other client can still use the independent role.
        macro_rules! require_control {
            ($role:ident, $req:ident, $event:ident, $response:ident) => {
                if !self.try_control(Control::$role) {
                    let message = if Control::$role == Control::SteamVr {
                        crate::i18n::tr("SteamVR control unavailable", "SteamVR 已被占用或尚未连接")
                    } else {
                        crate::i18n::tr("Desktop control unavailable", "桌面已被占用或尚未连接")
                    };
                    push_runtime_log(&self.status, format!("{} ({})", message, self.sender.peer_addr()));
                    return self.reply_event(reply_req_id, channel, event_types::$event, &$response {
                        request_id: $req.request_id,
                        result: err_result(-1, message),
                        ..Default::default()
                    }).await;
                }
            };
        }
        if matches!(
            etype,
            event_types::MOTION_EVENT
                | event_types::MULTI_MOTION_EVENT
                | event_types::MULTIPLE_TOUCH_EVENT
                | event_types::TOGGLE_VIRTUAL_KEYBOARD
                | event_types::INPUT_DEVICE_EVENT
                | event_types::XR_SHELL_INPUT_BUTTON
                | event_types::PCH_REQUEST
                | event_types::PCH_ENABLE
                | event_types::PCH_WINDOW_MAP
                | event_types::CHANGE_DISPLAY_WINDOW_LAYOUT
        ) && (!self.app_connected || self.active_desktop.is_empty())
        {
            return Ok(());
        }
        if matches!(
            etype,
            event_types::UPDATE_BODY_TRACKER_STATE
                | event_types::UPDATE_BODY_TRACKING_STATE
                | event_types::LOCATE_MOTION_TRACKER_DATA
                | event_types::MOTION_TRACKER_CONNECTION_STATE
                | event_types::DEVICE_BATTERY_VOLUMES
                | event_types::CONTROLLER_STATE
                | event_types::CHANGE_FRAME_RATE
                | event_types::CHANGE_HALF_FRAME_RATE_FLAG
        ) && !self.tracking_focus()
        {
            return Ok(());
        }
        match etype {
            // ======================== HANDSHAKE & PERMISSION ========================
            event_types::APPLY_CONNECT_PERMISSION_REQ => {
                let req = ApplyConnectPermissionRequest::decode(em.contents.as_slice())?;
                info!(
                    hmd = ?req.device_info.as_ref().map(|d| &d.device_name),
                    "{}",
                    crate::i18n::tr("ApplyConnectPermissionRequest -> auto-approved", "ApplyConnectPermissionRequest -> 已自动批准")
                );
                if req.device_info.is_some() {
                    self.hmd_device_info = req.device_info;
                    self.sync_controller_model();
                }
                push_runtime_log(
                    &self.status,
                    format!(
                        "HMD permission approved (visible in headset list): {} ({})",
                        self.hmd_device_info
                            .as_ref()
                            .map(|d| d.device_name.as_str())
                            .unwrap_or("PICO HMD"),
                        self.sender.peer_addr()
                    ),
                );
                let peer_name = self.hmd_device_info.as_ref().map(|d| d.device_name.as_str());
                let mut app_info = self.cfg.app_info(peer_name);
                if self.cfg.app_version_name.is_none() && app_info.app_version_name == DEFAULT_APP_VERSION {
                    app_info.app_version_name = crate::headset::PeerProtocol::Modern
                        .app_version_name_for_service(self.hmd_service_version.as_deref());
                }
                info!(
                    advertised = %app_info.app_version_name,
                    hmd_service_version = ?self.hmd_service_version,
                    "PICO Connect version reported to the headset"
                );
                let resp = ApplyConnectPermissionResponse {
                    result: ok_result(),
                    device_info: Some(self.cfg.local_device_info()),
                    connection_type: self.connection_type() as i32,
                    state_type: PicoConnectStateType::KPicoConnectStateIdle as i32,
                    app_info: Some(app_info),
                    config_json_string: self.cfg.connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::APPLY_CONNECT_PERMISSION_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::CONNECT_TO_EXTERNAL_DEVICE_REQ => {
                let req = ConnectToExternalDeviceRequest::decode(em.contents.as_slice())?;
                info!(
                    hmd = ?req.hmd_device_info.as_ref().map(|d| &d.device_name),
                    local_addr = %req.local_address,
                    "{}",
                    crate::i18n::tr("ConnectToExternalDeviceRequest -> connected!", "ConnectToExternalDeviceRequest -> 已连接！")
                );
                if req.hmd_device_info.is_some() {
                    self.hmd_device_info = req.hmd_device_info;
                    self.sync_controller_model();
                }
                if !self.hmd_supports_eye_tracking() {
                    self.cfg.enable_eye_tracking = false;
                }
                if !self.hmd_supports_face_tracking() { self.cfg.enable_face_tracking=false; }
                self.app_connected = true;
                self.update_connected_status();
                if self.tracking_focus() && self.active_vr.is_none() && self.hmd_device_info.is_some() {
                    self.apply_cfg_to_vr_driver();
                }
                push_runtime_log(
                    &self.status,
                    format!(
                        "HMD connected: {} ({})",
                        self.hmd_device_info
                            .as_ref()
                            .map(|d| d.device_name.as_str())
                            .unwrap_or("PICO HMD"),
                        self.sender.peer_addr()
                    ),
                );
                let resp = ConnectToExternalDeviceResponse {
                    result: ok_result(),
                    hmd_device_info: self.hmd_device_info.clone(),
                    external_device_info: Some(self.cfg.local_device_info()),
                    connection_type: self.connection_type() as i32,
                    state_type: PicoConnectStateType::KPicoConnectStateConnected as i32,
                    config_json_str: self.cfg.connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::CONNECT_TO_EXTERNAL_DEVICE_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::DISCONNECT_FROM_PEER_DEVICE_REQ => {
                let req = DisconnectFromPeerDeviceRequest::decode(em.contents.as_slice())?;
                info!(reason = ?req.reason, "{}", crate::i18n::tr("DisconnectFromPeerDeviceRequest", "收到 DisconnectFromPeerDeviceRequest 断开连接请求"));
                self.app_connected = false;
                self.release_pch_on_disconnect();
                self.stop_desktop_streaming();
                self.stop_vr_streaming();
                self.clear_connected_status();
                push_runtime_log(
                    &self.status,
                    format!(
                        "HMD disconnected from session: {} ({})",
                        self.hmd_device_info
                            .as_ref()
                            .map(|d| d.device_name.as_str())
                            .unwrap_or("PICO HMD"),
                        self.sender.peer_addr()
                    ),
                );
                let resp = DisconnectFromPeerDeviceResponse {
                    result: ok_result(),
                    hmd_device_info: self.hmd_device_info.clone(),
                    external_device_info: Some(self.cfg.local_device_info()),
                    connection_type: self.connection_type() as i32,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::DISCONNECT_FROM_PEER_DEVICE_RESP,
                    &resp,
                )
                .await?;
            }

            // ======================== DESKTOP STREAMING ========================
            event_types::START_DISPLAY_DETECT_REQ => {
                let req = StartDisplayDetectRequest::decode(em.contents.as_slice())?;
                // `kscreen-doctor -j` normally answers in ~20 ms, but while KWin is handling the
                // PICO DP-1 hotplug/modeset of a 00cb -> 00c5 mode switch it can block for 4-5 s.
                // The HMD gives up waiting for StartDisplayDetectResponse (black screen, no
                // StartDisplayStreamingRequest), so never wait more than 1 s: fall back to the
                // cached display list and let the late detection finish in the background.
                let cached: Vec<DisplayInfo> = self
                    .displays
                    .iter()
                    .filter(|d| d.display_type != DisplayType::KDisplayTypePicoVirtual as i32)
                    .cloned()
                    .collect();
                let detect = tokio::task::spawn_blocking(detect_displays);
                let displays = if cached.is_empty() {
                    detect.await.unwrap_or_default()
                } else {
                    match tokio::time::timeout(Duration::from_secs(1), detect).await {
                        Ok(Ok(d)) if !d.is_empty() => d,
                        Ok(_) => cached,
                        Err(_) => {
                            warn!(
                                cached = cached.len(),
                                "{}",
                                crate::i18n::tr("display detection still blocked after 1s (KWin busy with DP hotplug?), answering with cached displays", "显示器检测阻塞超过 1s（KWin 可能正在处理 DP 热插拔），使用缓存的显示器列表响应")
                            );
                            cached
                        }
                    }
                };
                let displays = self.vdisp_mgr.merge_detected_displays(displays).await;
                self.reconcile_desktop_outputs(&displays);
                self.displays = displays;
                self.sync_displays_to_runtime();
                debug!(
                    count = self.displays.len(),
                    displays = ?self.displays.iter().map(|d| (
                        &d.display_id,
                        &d.display_name,
                        d.main_display,
                        (d.origin_x, d.origin_y),
                        d.current_resolution.as_ref().map(|r| (r.width, r.height, r.scale))
                    )).collect::<Vec<_>>(),
                    "{}",
                    crate::i18n::tr("StartDisplayDetectRequest", "收到 StartDisplayDetectRequest 显示器检测请求")
                );
                let resp = StartDisplayDetectResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    display_infos: self.displays_for_hmd(&self.displays),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::START_DISPLAY_DETECT_RESP,
                    &resp,
                )
                .await?;
                if !self.uses_legacy_protocol() {
                    if let Err(error) = self.sync_pch_window_maps(&resp.display_infos, true).await {
                        warn!(%error, "failed to register desktop PCH window maps");
                    }
                    // Desktop detection can start after the runtime's enable event was sent.
                    let enable = self.cfg.pch_enabled;
                    if let Err(error) = self
                        .send_switch_notify(event_types::PCH_ENABLE, &PchEnableEvent { enable })
                        .await
                    {
                        warn!(%error, "failed to synchronize PCH when opening the desktop");
                    }
                }
            }
            event_types::STOP_DISPLAY_DETECT_REQ => {
                let req = StopDisplayDetectRequest::decode(em.contents.as_slice())?;
                let resp = StopDisplayDetectResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::STOP_DISPLAY_DETECT_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::LAUNCH_DISPLAY_REQ => {
                let req = LaunchDisplayRequest::decode(em.contents.as_slice())?;
                let dinfo = self
                    .displays
                    .iter()
                    .find(|d| d.display_id == req.display_id)
                    .cloned()
                    .or_else(|| self.displays.first().cloned());
                let resp = LaunchDisplayResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    display_info: dinfo,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::LAUNCH_DISPLAY_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::ADD_VIRTUAL_DISPLAY_REQ => {
                let req = AddVirtualDisplayRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, ADD_VIRTUAL_DISPLAY_RESP, AddVirtualDisplayResponse);
                let fps = req.frame_rate.max(60) as u32;
                let needs_dialog = self.vdisp_mgr.needs_dialog();
                if needs_dialog {
                    self.force_release_pch_to_pc().await;
                }
                let status = self.status.clone();
                let vdisp_mgr = self.vdisp_mgr.clone();
                let done_tx = self.vdisp_done_tx.clone();
                let desktop_permit = self.desktop_control.clone();
                let request_id = req.request_id;
                tokio::spawn(async move {
                    let _permit = desktop_permit;
                    let _portal_guard = if needs_dialog {
                        Some(PortalDialogGuard::new(status))
                    } else {
                        None
                    };
                    let res = vdisp_mgr
                        .create_virtual_display(1920, 1080, fps)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    let _ = done_tx.send(AddVirtualDisplayDone {
                        request_id,
                        reply_req_id,
                        channel,
                        res,
                    });
                });
            }
            event_types::CLOSE_DISPLAY_REQ => {
                let req = CloseDisplayRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, CLOSE_DISPLAY_RESP, CloseDisplayResponse);
                let previous = self.displays_for_hmd(&self.displays);
                let mut closed_ids = Vec::new();
                for did in &req.display_id {
                    if self.vdisp_mgr.close_virtual_display(did).await {
                        self.stop_desktop_video_only(Some(std::slice::from_ref(did)));
                        self.displays.retain(|d| d.display_id != *did);
                        closed_ids.push(did.clone());
                        push_runtime_log(&self.status, format!("Closed virtual display: {did}"));
                    }
                }
                if !closed_ids.is_empty() {
                    self.stop_desktop_video_only(Some(&closed_ids));
                    self.sync_displays_to_runtime();
                }
                let resp = CloseDisplayResponse {
                    request_id: req.request_id,
                    result: if closed_ids.len() == req.display_id.len() { ok_result() } else { err_result(-1, "One or more virtual displays could not be closed") },
                    display_id: closed_ids.clone(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::CLOSE_DISPLAY_RESP,
                    &resp,
                )
                .await?;
                let current = self.displays_for_hmd(&self.displays);
                self.notify_display_changes(&previous, &current).await;
                for id in closed_ids {
                    if let Some(map) = self.pch_window_maps.get(&id) {
                        self.send_pch_window_map(PchWindowMapEvent {
                            delete: true,
                            ..map.clone()
                        })
                        .await?;
                    }
                }
            }
            event_types::SET_DISPLAY_RESOLUTION_REQ => {
                let req = SetDisplayResolutionRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, SET_DISPLAY_RESOLUTION_RESP, SetDisplayResolutionResponse);
                let resp = self.handle_set_display_resolution(req).await;
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::SET_DISPLAY_RESOLUTION_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::START_DISPLAY_STREAMING_REQ => {
                let req = StartDisplayStreamingRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, START_DISPLAY_STREAMING_RESP, StartDisplayStreamingResponse);
                info!(
                    streams = req.streaming_params.len(),
                    params = ?req.streaming_params.iter().map(|p| (
                        &p.display_id,
                        p.resolution.as_ref().map(|r| (r.width, r.height)),
                        p.capture_resolution.as_ref().map(|r| (r.width, r.height)),
                        p.frame_rate,
                        p.bitrate_kbps,
                        p.rotation_clockwise_degree
                    )).collect::<Vec<_>>(),
                    "{}",
                    crate::i18n::tr("StartDisplayStreamingRequest", "收到 StartDisplayStreamingRequest 开始桌面串流请求")
                );
                let start = DeferredStart { req, reply_req_id, channel };
                if let Some(plan) = &mut self.pending_desktop
                    && plan.queued.len() < 8
                    && let [p] = start.req.streaming_params.as_slice()
                    && !plan.demands.contains_key(&p.display_id)
                    && plan.queued.iter().all(|q| q.req.streaming_params[0].display_id != p.display_id)
                {
                    // A headset can send one Start per monitor in a burst. Keep the
                    // original RPC context and reply only once its own Set is sent.
                    plan.queued.push_back(start);
                } else {
                    self.answer_desktop_start(start).await?;
                }
            }
            event_types::CHANGE_DISPLAY_STREAMING_PARAM_REQ => {
                let req = ChangeDisplayStreamingParamRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, CHANGE_DISPLAY_STREAMING_PARAM_RESP, ChangeDisplayStreamingParamResponse);
                debug!(
                    streams = req.streaming_params.len(),
                    params = ?req.streaming_params.iter().map(|p| (
                        &p.display_id,
                        p.resolution.as_ref().map(|r| (r.width, r.height)),
                        p.capture_resolution.as_ref().map(|r| (r.width, r.height)),
                        p.frame_rate,
                        p.bitrate_kbps,
                        p.rotation_clockwise_degree
                    )).collect::<Vec<_>>(),
                    "{}",
                    crate::i18n::tr("ChangeDisplayStreamingParamRequest", "收到 ChangeDisplayStreamingParamRequest 修改串流参数请求")
                );
                let (result, applied) = match self.change_desktop_streaming_params(&req.streaming_params).await {
                    Ok(applied) => (ok_result(), applied),
                    Err(e) => {
                        push_runtime_log(&self.status, format!("Desktop stream request failed: {e}"));
                        self.release_idle_desktop();
                        (err_result(-1, e.to_string()), Vec::new())
                    }
                };
                let resp = ChangeDisplayStreamingParamResponse {
                    request_id: req.request_id,
                    result,
                    streaming_params: applied,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::CHANGE_DISPLAY_STREAMING_PARAM_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::STOP_DISPLAY_STREAMING_REQ => {
                let req = StopDisplayStreamingRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, STOP_DISPLAY_STREAMING_RESP, StopDisplayStreamingResponse);
                info!(
                    stop_all = req.stop_all_flag,
                    ids = ?req.display_ids,
                    "{}",
                    crate::i18n::tr("StopDisplayStreamingRequest", "收到 StopDisplayStreamingRequest 停止桌面串流请求")
                );
                let stop_all = req.stop_all_flag || req.display_ids.is_empty();
                if stop_all {
                    self.stop_desktop_video_only(None);
                } else {
                    self.stop_desktop_video_only(Some(&req.display_ids));
                }
                // Match official SwitchPicoConnectExternal::ProcessPeerStopDisplayStreamingRequest:
                // send an updated SetStreamingSessionParamRequest (with content_type = Undef when
                // stop_all or no desktop video streams remain, else Desktop) BEFORE replying
                // StopDisplayStreamingResponse, so HMD's StreamingSessionDevice transitions
                // GetContentType() back to kStreamingContentUndef and allows StartSteamVRStreamingRequest!
                if let Some(session_id) = self.desktop_session_id.clone() {
                    let all_stopped = stop_all || self.desktop_video_streams.is_empty();
                    let next_content_type = if all_stopped {
                        StreamingContentType::KStreamingContentUndef as i32
                    } else {
                        StreamingContentType::KStreamingContentDesktop as i32
                    };
                    let mut remaining_videos: Vec<VideoStream> =
                        self.desktop_video_streams.values().cloned().collect();
                    sort_video_streams_by_display(&mut remaining_videos);
                    let session_param = SessionParam {
                        session_id,
                        description: b"desktop".to_vec(),
                        connection_type: self.connection_type() as i32,
                        audio_streams: self.active_audio_streams.clone(),
                        video_streams: remaining_videos,
                        event_streams: self.desktop_event_stream.iter().cloned().collect(),
                        udp_probe: None,
                    };
                    let set_req = SetStreamingSessionParamRequest {
                        request_id: Uuid::new_v4().to_string().into_bytes(),
                        content_type: next_content_type,
                        session_param: Some(session_param),
                        config_json: self
                            .cfg
                            .connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()))
                            .into_bytes(),
                        audio_config: Vec::new(),
                    };
                    if let Err(e) = self
                        .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
                        .await
                    {
                        warn!(
                            ?e,
                            "{}",
                            crate::i18n::tr("failed to send SetStreamingSessionParamRequest on StopDisplayStreamingRequest", "处理 StopDisplayStreamingRequest 时发送 SetStreamingSessionParamRequest 失败")
                        );
                    } else {
                        debug!(
                            content_type = next_content_type,
                            remaining_videos = self.desktop_video_streams.len(),
                            "{}",
                            crate::i18n::tr("sent SetStreamingSessionParamRequest after StopDisplayStreamingRequest", "处理 StopDisplayStreamingRequest 后已发送 SetStreamingSessionParamRequest")
                        );
                    }
                }
                let resp = StopDisplayStreamingResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::STOP_DISPLAY_STREAMING_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::SET_PRIVACY_MODE_REQ => {
                let req = SetPrivacyModeRequest::decode(em.contents.as_slice())?;
                let resp = SetPrivacyModeResponse {
                    request_id: req.request_id,
                    result: err_result(-1, "Privacy mode is not implemented on this capture backend"),
                    privacy_mode: 0,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::SET_PRIVACY_MODE_RESP,
                    &resp,
                )
                .await?;
            }

            // ======================== DESKTOP INPUT EVENTS ========================
            event_types::MOTION_EVENT => {
                if let Ok(ev) = MotionEvent::decode(em.contents.as_slice()) {
                    if self.pch_requested_by_pc {
                        // Never inject into PC /dev/uinput while InputCapture is active (would echo back into EIS!).
                        // Instead, detect when the HMD cursor leaves a PC window and later moves back onto one,
                        // and seamlessly deactivate PCH + release Wayland InputCapture at the exact re-entry point.
                        if ev.action_event == 10 {
                            // Android MotionEvent.ACTION_HOVER_EXIT
                            self.pch_left_pc_window = true;
                        } else if ev.action_event == 9 || ev.action_event == 7 {
                            // ACTION_HOVER_ENTER (9) / ACTION_HOVER_MOVE (7)
                            let grace_ok = self
                                .pch_activated_at
                                .is_some_and(|t| t.elapsed() >= Duration::from_millis(250));
                            let desktop_x = self.input.unpad_x(&ev.display_id, ev.normalized_x);
                            let well_inside = desktop_x > 0.03
                                && desktop_x < 0.97
                                && ev.normalized_y > 0.03
                                && ev.normalized_y < 0.97;
                            if grace_ok && (self.pch_left_pc_window || well_inside) {
                                self.return_pch_cursor_to_pc(
                                    &ev.display_id,
                                    ev.normalized_x,
                                    ev.normalized_y,
                                )
                                .await;
                            }
                        }
                    } else {
                        self.input.handle_motion(&ev);
                    }
                }
            }
            event_types::MULTI_MOTION_EVENT => {
                if !self.pch_requested_by_pc
                    && let Ok(ev) = MultiMotionEvent::decode(em.contents.as_slice())
                {
                    self.input.handle_multi_motion(&ev);
                }
            }
            event_types::MULTIPLE_TOUCH_EVENT => {
                if !self.pch_requested_by_pc
                    && let Ok(ev) = MultipleTouchEvent::decode(em.contents.as_slice())
                {
                    self.input.handle_touch(&ev);
                }
            }
            event_types::TOGGLE_VIRTUAL_KEYBOARD => {
                if let Ok(ev) = crate::proto::ps_rpc::pico_connect::ToggleVirtualKeyboardEvent::decode(em.contents.as_slice())
                    && ev.state == 1 && self.app_connected && !self.active_desktop.is_empty() && !self.pch_requested_by_pc && !self.pch_keyboard_releasing
                {
                    self.input.release_headset_keys();
                    match self.screen_keyboard.toggle().await {
                        Ok(message) => push_runtime_log(&self.status, message),
                        Err(e) => push_runtime_log(&self.status, format!("Screen keyboard unavailable: {e:#}")),
                    }
                }
            }
            event_types::INPUT_DEVICE_EVENT => {
                if let Ok(ev) = InputDeviceEvent::decode(em.contents.as_slice()) {
                    self.route_headset_input_device(ev);
                }
            }
            event_types::XR_SHELL_INPUT_BUTTON => {
                if let Ok(ev) = XrShellInputButtonEvent::decode(em.contents.as_slice()) {
                    debug!(
                        source_type = ev.source_type,
                        button_id = ev.button_id,
                        active = ev.active,
                        "{}", crate::i18n::tr("HMD XRShellInputButtonEvent", "收到头显 XRShellInputButtonEvent")
                    );
                    if self.pch_requested_by_pc && ev.source_type == 99 && !ev.active {
                        // HMD PSSDisplayRepository `inDisplayRegion false`: cursor left all PC display windows.
                        self.pch_left_pc_window = true;
                    }
                    if !self.pch_requested_by_pc {
                        self.input.handle_xr_shell_input_button(&ev);
                    }
                }
            }
            event_types::CLIPBOARD_UPDATE => {
                self.sync_clipboard();
                if let Some(bridge) = &mut self.clipboard {
                    bridge.receive(&em.contents);
                }
            }

            // ======================== VR / STEAMVR / OPENXR ========================
            event_types::OPERATE_GAME_ENV_CHECK => {
                let op = OperateGameEnvCheckEvent::decode(em.contents.as_slice())
                    .map(|e| e.operation)
                    .unwrap_or(0);
                debug!(
                    operation = op,
                    "{}",
                    crate::i18n::tr("OperateGameEnvCheckEvent -> reporting game environment ready (OK)", "OperateGameEnvCheckEvent -> 报告游戏环境就绪 (OK)")
                );
                let ev = UpdateGameEnvStateEvent {
                    result: ok_result(),
                };
                self.send_switch_notify(event_types::UPDATE_GAME_ENV_STATE, &ev)
                    .await?;
            }
            event_types::GET_STEAMVR_STATE_REQ => {
                let req = GetSteamVrStateRequest::decode(em.contents.as_slice())?;
                let driver_connected = self
                    .status
                    .as_ref()
                    .and_then(|s| s.read().ok().map(|g| g.steamvr_driver_connected))
                    .unwrap_or(false);
                let state = if self.active_vr.is_some() {
                    SteamVrState::KSteamVrStateStreaming
                } else if driver_connected {
                    SteamVrState::KSteamVrStateConnected
                } else {
                    SteamVrState::KSteamVrStateInstalled
                };
                let resp = GetSteamVrStateResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    state: state as i32,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::GET_STEAMVR_STATE_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::LAUNCH_STEAMVR_REQ => {
                let req = LaunchSteamVrRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, LAUNCH_STEAMVR_RESP, LaunchSteamVrResponse);
                if self.active_vr.is_none() { self.apply_cfg_to_vr_driver(); }
                let driver_connected = self
                    .status
                    .as_ref()
                    .and_then(|s| s.read().ok().map(|g| g.steamvr_driver_connected))
                    .unwrap_or(false);
                info!(
                    driver_connected,
                    "{}",
                    crate::i18n::tr("LaunchSteamVRRequest -> launching/connecting Linux SteamVR", "LaunchSteamVRRequest -> 正在启动/连接 Linux SteamVR")
                );
                let resp = LaunchSteamVrResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::LAUNCH_STEAMVR_RESP,
                    &resp,
                )
                .await?;
                if driver_connected {
                    let ev = UpdateSteamVrStateEvent {
                        steamvr_state: SteamVrState::KSteamVrStateConnected as i32,
                    };
                    let _ = self
                        .send_switch_notify(event_types::UPDATE_STEAMVR_STATE, &ev)
                        .await;
                } else {
                    if let Some(msg) = crate::vr::steamvr_install::refresh_installed_driver_logged()
                    {
                        push_runtime_log(&self.status, msg);
                    }
                    // Ensure driver readiness, restart any stale vrserver running without
                    // driver_pico_linux.so, and launch SteamVR in the background; when it
                    // connects to `vr-bridge.sock`, `SteamVrDriverStateChanged(true)` pushes
                    // `UpdateSteamVRStateEvent(Connected)` to the headset automatically.
                    tokio::spawn(async {
                        if let Err(e) =
                            tokio::task::spawn_blocking(launch_or_restart_steamvr_for_driver)
                                .await
                        {
                            warn!(?e, "{}", crate::i18n::tr("failed to launch/restart SteamVR for driver", "为驱动启动/重启 SteamVR 失败"));
                        }
                    });
                }
            }
            event_types::INITIALIZE_STEAMVR_DRIVER_REQ => {
                let req = InitializeSteamVrDriverRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, INITIALIZE_STEAMVR_DRIVER_RESP, InitializeSteamVrDriverResponse);
                if self.cfg.dpvr_mode {
                    let (dp_w, dp_h) = self.cfg.effective_vr_resolution();
                    self.vr_driver_width = dp_w;
                    self.vr_driver_height = dp_h;
                    self.vr_driver_fps = 90;
                } else {
                    if req.width > 0 {
                        self.vr_driver_width = (req.width as u32).clamp(320, 8192) & !1;
                    }
                    if req.height > 0 {
                        self.vr_driver_height = (req.height as u32).clamp(320, 8192) & !1;
                    }
                    if req.frame_rate > 0 {
                        self.vr_driver_fps = (req.frame_rate as u32).clamp(30, 144);
                    }
                }
                let dp_mode = self.cfg.effective_dp_mode();
                self.vr_config_dirty = false;
                self.vr_hub.set_refresh_rate(self.vr_driver_fps as f32);
                self.vr_hub
                    .set_render_resolution(self.vr_driver_width, self.vr_driver_height);
                self.vr_hub.set_dp_mode(dp_mode, self.cfg.dpvr_rotation);
                let _ = write_driver_full_config(
                    self.vr_driver_width,
                    self.vr_driver_height,
                    self.vr_driver_fps,
                    dp_mode,
                    self.cfg.dpvr_rotation,
                );
                info!(
                    w = self.vr_driver_width,
                    h = self.vr_driver_height,
                    fps = self.vr_driver_fps,
                    dp_mode,
                    "{}",
                    crate::i18n::tr("InitializeSteamVRDriverRequest", "收到 InitializeSteamVRDriverRequest 初始化 SteamVR 驱动请求")
                );
                let resp = InitializeSteamVrDriverResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    width: self.vr_driver_width as i32,
                    height: self.vr_driver_height as i32,
                    frame_rate: self.vr_driver_fps as i32,
                    half_frame_rate_flag: !self.cfg.dpvr_mode
                        && (self.cfg.asw_enabled || req.half_frame_rate_flag),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::INITIALIZE_STEAMVR_DRIVER_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::START_STEAMVR_DRIVER_REQ => {
                let req = StartSteamVrDriverRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, START_STEAMVR_DRIVER_RESP, StartSteamVrDriverResponse);
                info!("{}", crate::i18n::tr("StartSteamVRDriverRequest", "收到 StartSteamVRDriverRequest 启动 SteamVR 驱动请求"));
                let resp = StartSteamVrDriverResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::START_STEAMVR_DRIVER_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::STOP_STEAMVR_DRIVER_REQ => {
                let req = StopSteamVrDriverRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, STOP_STEAMVR_DRIVER_RESP, StopSteamVrDriverResponse);
                info!("{}", crate::i18n::tr("StopSteamVRDriverRequest", "收到 StopSteamVRDriverRequest 停止 SteamVR 驱动请求"));
                self.stop_vr_streaming();
                let resp = StopSteamVrDriverResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::STOP_STEAMVR_DRIVER_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::START_STEAMVR_STREAMING_REQ => {
                let req = StartSteamVrStreamingRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, START_STEAMVR_STREAMING_RESP, StartSteamVrStreamingResponse);
                info!("{}", crate::i18n::tr("StartSteamVRStreamingRequest -> launching dual-eye VR session", "StartSteamVRStreamingRequest -> 正在启动双眼 VR 串流会话"));
                let res = self
                    .start_vr_streaming(StreamingContentType::KStreamingContentSteamVrApp)
                    .await;
                let resp = StartSteamVrStreamingResponse {
                    request_id: req.request_id,
                    result: match res {
                        Ok(()) => ok_result(),
                        Err(e) => err_result(-1, e.to_string()),
                    },
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::START_STEAMVR_STREAMING_RESP,
                    &resp,
                )
                .await?;
                if resp
                    .result
                    .as_ref()
                    .map(|r| r.result_code == 0)
                    .unwrap_or(false)
                {
                    let _ = self
                        .send_switch_notify(
                            event_types::UPDATE_STEAMVR_STATE,
                            &UpdateSteamVrStateEvent {
                                steamvr_state: SteamVrState::KSteamVrStateStreaming as i32,
                            },
                        )
                        .await;
                    if self.cfg.asw_enabled && !self.cfg.dpvr_mode {
                        let _ = self
                            .send_switch_notify(
                                event_types::CHANGE_HALF_FRAME_RATE_FLAG,
                                &ChangeHalfFrameRateFlagEvent {
                                    half_frame_rate_flag: true,
                                },
                            )
                            .await;
                    }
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
                        self.vr_hub
                            .set_body_tracker_enabled_mask(self.cfg.body_tracker_mask);
                        let _ = self
                            .send_body_tracking_state(true, self.cfg.body_tracking_alg_mode, 1)
                            .await;
                    }
                    self.vr_hub.set_tracking_origin(self.cfg.tracking_origin);
                    self.vr_hub
                        .set_local_space_height(self.cfg.local_space_height);
                    self.vr_hub.set_height_offset(self.cfg.height_offset_m);
                    self.vr_hub.set_pose_adjustments(
                        self.cfg.hmd_pose_adjustment,
                        self.cfg.left_ctrl_pose_adjustment,
                        self.cfg.right_ctrl_pose_adjustment,
                    );
                }
            }
            event_types::STOP_STEAMVR_STREAMING_REQ => {
                let req = StopSteamVrStreamingRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, STOP_STEAMVR_STREAMING_RESP, StopSteamVrStreamingResponse);
                info!("{}", crate::i18n::tr("StopSteamVRStreamingRequest", "收到 StopSteamVRStreamingRequest 停止 VR 串流请求"));
                // Keep the headset audio streams open for the switch back to desktop.
                self.cancel_desktop_plan("VR mode changed");
                self.stop_vr_streaming_keep_audio(true);
                self.announce_dp_mode(false).await;
                if let Some(session_id) = self.desktop_session_id.clone() {
                    let session_param = SessionParam {
                        session_id,
                        description: b"steamvr".to_vec(),
                        connection_type: self.connection_type() as i32,
                        audio_streams: self.active_audio_streams.clone(),
                        video_streams: Vec::new(),
                        event_streams: self.desktop_event_stream.iter().cloned().collect(),
                        udp_probe: None,
                    };
                    let set_req = SetStreamingSessionParamRequest {
                        request_id: Uuid::new_v4().to_string().into_bytes(),
                        content_type: StreamingContentType::KStreamingContentUndef as i32,
                        session_param: Some(session_param),
                        config_json: self
                            .cfg
                            .connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()))
                            .into_bytes(),
                        audio_config: Vec::new(),
                    };
                    let _ = self
                        .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
                        .await;
                }
                let resp = StopSteamVrStreamingResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::STOP_STEAMVR_STREAMING_RESP,
                    &resp,
                )
                .await?;
                let driver_connected = self
                    .status
                    .as_ref()
                    .and_then(|s| s.read().ok().map(|g| g.steamvr_driver_connected))
                    .unwrap_or(false);
                let next_state = if driver_connected {
                    SteamVrState::KSteamVrStateConnected
                } else {
                    SteamVrState::KSteamVrStateInstalled
                };
                let _ = self
                    .send_switch_notify(
                        event_types::UPDATE_STEAMVR_STATE,
                        &UpdateSteamVrStateEvent {
                            steamvr_state: next_state as i32,
                        },
                    )
                    .await;
            }
            event_types::CHANGE_FRAME_RATE => {
                if let Ok(ev) = ChangeFrameRateEvent::decode(em.contents.as_slice()) {
                    if self.cfg.dpvr_mode {
                        self.vr_driver_fps = 90;
                        self.vr_hub.set_refresh_rate(90.0);
                        debug!(
                            requested = ev.frame_rate,
                            "{}",
                            crate::i18n::tr("ignoring ChangeFrameRateEvent in DP-VR mode (pinned to 90Hz)", "DP-VR 模式下忽略 ChangeFrameRateEvent（固定为 90Hz）")
                        );
                    } else if ev.frame_rate > 0 {
                        self.vr_driver_fps = (ev.frame_rate as u32).clamp(30, 144);
                        self.vr_hub.set_refresh_rate(self.vr_driver_fps as f32);
                        let _ = write_driver_full_config(
                            self.vr_driver_width,
                            self.vr_driver_height,
                            self.vr_driver_fps,
                            0,
                            self.cfg.dpvr_rotation,
                        );
                        info!(fps = self.vr_driver_fps, "{}", crate::i18n::tr("VR frame rate updated", "VR 帧率已更新"));
                    }
                }
            }
            event_types::CHANGE_HALF_FRAME_RATE_FLAG => {
                if let Ok(ev) = ChangeHalfFrameRateFlagEvent::decode(em.contents.as_slice()) {
                    self.cfg.asw_enabled = ev.half_frame_rate_flag;
                    debug!(
                        asw = ev.half_frame_rate_flag,
                        "{}",
                        crate::i18n::tr("HMD ChangeHalfFrameRateFlagEvent", "收到头显 ChangeHalfFrameRateFlagEvent")
                    );
                }
            }
            event_types::CHANGE_DISPLAY_WINDOW_LAYOUT => {
                if let Ok(ev) = ChangeDisplayWindowLayoutEvent::decode(em.contents.as_slice()) {
                    for wl in &ev.window_layouts {
                        if let Some(d) = self
                            .displays
                            .iter_mut()
                            .find(|d| d.display_id == wl.display_id)
                        {
                            d.origin_x = wl.origin_x;
                            d.origin_y = wl.origin_y;
                        }
                    }
                    if self.cfg.sync_layout_to_os {
                        let displays_for_os = self.displays.clone();
                        match tokio::task::spawn_blocking(move || {
                            apply_os_display_layout(&displays_for_os)
                        })
                        .await
                        {
                            Ok(Ok(msg)) => push_runtime_log(
                                &self.status,
                                format!("HMD layout change -> {msg}"),
                            ),
                            Ok(Err(e)) => warn!(err = %e, "{}", crate::i18n::tr("sync HMD display layout to OS failed", "同步头显显示器布局到系统失败")),
                            Err(e) => warn!(err = %e, "{}", crate::i18n::tr("sync HMD display layout task panicked", "同步头显显示器布局任务异常")),
                        }
                    } else {
                        push_runtime_log(
                            &self.status,
                            format!(
                                "HMD updated {} display position(s) (synced to control panel)",
                                ev.window_layouts.len()
                            ),
                        );
                    }
                    debug!(
                        count = ev.window_layouts.len(),
                        "{}",
                        crate::i18n::tr("HMD updated display window layout", "头显已更新显示窗口布局")
                    );
                    self.sync_displays_to_runtime();
                }
            }
            event_types::PCH_ENABLE => {
                if let Ok(ev) = PchEnableEvent::decode(em.contents.as_slice()) {
                    self.cfg.pch_enabled = ev.enable;
                    debug!(enable = ev.enable, "{}", crate::i18n::tr("HMD PCHEnableEvent", "收到头显 PCHEnableEvent"));
                }
            }
            event_types::PCH_ACTIVE => {
                if let Ok(ev) = PchActiveEvent::decode(em.contents.as_slice()) {
                    debug!(
                        active = ev.active,
                        show_cursor = ev.show_cursor,
                        pch_requested_by_pc = self.pch_requested_by_pc,
                        "{}",
                        crate::i18n::tr("HMD PCHActiveEvent", "收到头显 PCHActiveEvent")
                    );
                    if ev.active {
                        if self.pch_requested_by_pc {
                            let target = self.pending_pch_activation.as_ref().map(|p| p.display_id);
                            let waited_ms = if let Some(pending) = &self.pending_pch_activation {
                                let now = tokio::time::Instant::now();
                                if now >= pending.deadline
                                    || !self.pch_display_is_visible(pending.display_id)
                                {
                                    self.force_release_pch_to_pc().await;
                                    return Ok(());
                                }
                                Some(pch_confirm_wait(pending.deadline, now).as_millis() as u64)
                            } else {
                                None
                            };

                            // This also lets the headset retry its ACK if it missed our reply.
                            let confirm = PchActiveEvent {
                                active: true,
                                show_cursor: false,
                            };
                            self.send_switch_notify(event_types::PCH_ACTIVE, &confirm)
                                .await?;

                            if let Some(waited_ms) = waited_ms {
                                self.pending_pch_activation = None;
                                self.pch_active_display = target;
                                self.pch_activated_at = Some(Instant::now());
                                if let Some(st) = &self.status
                                    && let Ok(mut guard) = st.write()
                                {
                                    if !guard.pch_active {
                                        guard.pch_active = true;
                                        guard.mark_changed();
                                    }
                                }
                                info!(waited_ms, "confirmed PCH activation");
                            }
                        } else {
                            // Reset unsolicited or late PREPARE messages so the headset
                            // can accept the next PCHRequestEvent(active=true).
                            let main_display_id = self.primary_pch_display().unwrap_or(1);
                            let reset_req = PchRequestEvent {
                                cursor_screen_object_id: main_display_id,
                                mouse_position_x: self.input.pad_x(&main_display_id.to_string(), 0.5),
                                mouse_position_y: 0.5,
                                active: false,
                            };
                            let _ = self
                                .send_switch_notify(event_types::PCH_REQUEST, &reset_req)
                                .await;
                            debug!("{}", crate::i18n::tr("reset unsolicited HMD PCH PREPARE state to INACTIVE", "已将头显主动发起的 PCH PREPARE 状态重置为 INACTIVE"));
                        }
                    } else {
                        // HMD exited reverse control (e.g. cursor moved back onto a PC desktop window!)
                        self.pch_keyboard_releasing |= self.pch_requested_by_pc && self.tracking_cmd_tx.is_some();
                        self.pch_requested_by_pc = false;
                        self.pch_activated_at = None;
                        self.cancel_pending_pch_activation();
                        self.pch_left_pc_window = false;
                        if let Some(st) = &self.status
                            && let Ok(mut guard) = st.write()
                        {
                            guard.pch_active = false;
                        }
                        if let Some(tx) = &self.tracking_cmd_tx {
                            let _ =
                                tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
                        }
                    }
                }
            }
            event_types::PCH_REQUEST => {
                if let Ok(ev) = PchRequestEvent::decode(em.contents.as_slice()) {
                    if let Some(st) = &self.status
                        && let Ok(mut guard) = st.write()
                    {
                        if guard.pch_active != ev.active {
                            guard.pch_active = ev.active;
                            guard.mark_changed();
                        }
                    }
                    debug!(
                        active = ev.active,
                        x = ev.mouse_position_x,
                        y = ev.mouse_position_y,
                        "{}", crate::i18n::tr("HMD PCHRequestEvent", "收到头显 PCHRequestEvent")
                    );
                }
            }
            event_types::PCH_WINDOW_MAP => {
                if let Ok(ev) = PchWindowMapEvent::decode(em.contents.as_slice()) {
                    debug!(display = %ev.display_id, delete = ev.delete, "{}", crate::i18n::tr("HMD PCHWindowMapEvent", "收到头显 PCHWindowMapEvent"));
                }
            }

            // ======================== MISC / TELEMETRY ========================
            event_types::SET_STREAMING_SESSION_PARAM_RESP => {
                if let Ok(resp) = SetStreamingSessionParamResponse::decode(em.contents.as_slice()) {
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
                    let experimental_extension = self.cfg.uses_experimental_1067_extension(
                        self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
                    );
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
                if let Ok(ev) = ChangeConfigEvent::decode(em.contents.as_slice()) {
                    debug!(config = %ev.contents, "{}", crate::i18n::tr("HMD ChangeConfigEvent", "收到头显 ChangeConfigEvent"));
                }
            }
            event_types::DYNAMIC_COMMAND => {
                if let Ok(ev) = DynamicCommandEvent::decode(em.contents.as_slice()) {
                    debug!(cmd = %ev.command, "{}", crate::i18n::tr("HMD DynamicCommandEvent", "收到头显 DynamicCommandEvent"));
                }
            }
            event_types::UPDATE_BODY_TRACKER_STATE => {
                if let Ok(ev) = UpdateBodyTrackerStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_body_tracker_state(&ev);
                }
            }
            event_types::UPDATE_BODY_TRACKING_STATE => {
                if let Ok(ev) = UpdateBodyTrackingStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_body_tracking_state(&ev);
                }
            }
            event_types::UPDATE_PERFORMANCE_PANEL_STATE => {
                if let Ok(ev) = crate::proto::ps_rpc::pico_connect::UpdatePerformancePanelStateEvent::decode(em.contents.as_slice()) {
                    self.cfg.performance_panel = ev.open_flag;
                    self.record_telemetry(|st| st.peer_performance_panel = Some(ev.open_flag));
                }
            }
            event_types::DESKTOP_STREAMING_HMD => {
                if let Ok(ev) = DesktopStreamingHmdEvent::decode(em.contents.as_slice()) {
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
                if let Ok(ev) = crate::proto::ps_rpc::MotionConnectState::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_inventory(ev));
                }
            }
            event_types::MOTION_TRACKER_POWER_KEY => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerPowerKeyEvent::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_power_key(ev.tracker_id, ev.is_long_click));
                }
            }
            event_types::REQUEST_MOTION_TRACKER_COMPLETE => {
                if let Ok(ev) = crate::proto::ps_rpc::RequestMotionTrackerCompleteEvent::decode(em.contents.as_slice()) {
                    // SDK completion is distinct from connected state. Never infer that every granted ID is online.
                    if ev.tracker_ids.len() <= 64 {
                        self.record_telemetry(|st| st.motion_tracker_request = Some(ev));
                    }
                }
            }
            event_types::LOCATE_MOTION_TRACKER_DATA => {
                if let Ok(ev) = crate::proto::ps_rpc::LocateMotionTrackerData::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_locations(&ev));
                    if self.app_connected && self.cfg.enable_body_tracking && self.active_vr.is_some() { self.vr_hub.on_motion_tracker_locations(&ev); }
                }
            }
            event_types::MOTION_TRACKER_CONNECTION_STATE => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerConnectionStateChangedEvent::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_connection(ev.tracker_id, ev.state));
                    if self.app_connected { self.vr_hub.on_motion_tracker_connection(ev.tracker_id, ev.state); }
                }
            }
            event_types::UPDATE_STREAMING_STATISTICS => {
                if let Ok(ev) = UpdateStreamingStatisticsEvent::decode(em.contents.as_slice()) {
                    trace!(ts = ev.timestamp_ms, "{}", crate::i18n::tr("UpdateStreamingStatisticsEvent", "收到串流统计更新 UpdateStreamingStatisticsEvent"));
                    self.record_telemetry(|st| st.stream_telemetry = Some((Instant::now(), ev)));
                }
            }
            event_types::UPDATE_DESKTOP_STREAMING_STATISTICS => {
                if let Ok(ev) =
                    UpdateDesktopStreamingStatisticsEvent::decode(em.contents.as_slice())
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
                if let Ok(ev) = DeviceBatteryVolumesEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_battery_volumes(&ev);
                }
            }
            // Desktop peers can use the switch channel instead of a VR event stream.
            // Accept poses only for the focused peer with an active stream.
            event_types::DEVICE_POSE => {
                if self.tracking_focus()
                    && (self.active_vr.is_some() || !self.active_desktop.is_empty())
                    && let Ok(ev) = DevicePoseEvent::decode(em.contents.as_slice())
                {
                    self.vr_hub.on_device_pose(&ev);
                }
            }
            event_types::CONTROLLER_STATE => {
                if let Ok(ev) = ControllerStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_controller_state(&ev);
                }
            }
            event_types::CONTROLLER_BUTTON => {
                if let Ok(ev) = ControllerButtonEvent::decode(em.contents.as_slice()) {
                    if self.tracking_focus() { self.vr_hub.on_controller_button(&ev); }
                    self.dispatch_desktop_controller(&ev, false);
                }
            }
            event_types::CHANGE_AUDIO_PAUSE_STATE => {
                if let Ok(ev) = ChangeAudioPauseStateEvent::decode(em.contents.as_slice()) {
                    self.set_audio_paused(ev.pause_flag);
                    debug!(
                        paused = ev.pause_flag,
                        "{}", crate::i18n::tr("HMD ChangeAudioPauseStateEvent updated", "头显已更新音频暂停状态（ChangeAudioPauseStateEvent）")
                    );
                }
            }
            event_types::CHANGE_AUDIO_STREAM_PARAM => {
                if let Ok(ev) = ChangeAudioStreamParamEvent::decode(em.contents.as_slice()) {
                    for aus in &ev.audio_streams {
                        self.bind_speaker_channel(aus);
                    }
                    debug!(
                        streams = ev.audio_streams.len(),
                        "{}", crate::i18n::tr("HMD ChangeAudioStreamParamEvent updated", "头显已更新音频流参数（ChangeAudioStreamParamEvent）")
                    );
                }
            }
            other => {
                debug!(event_type = %other, len = em.contents.len(), "{}", crate::i18n::tr("unhandled PICOConnect switch event", "未处理的 PICOConnect 开关事件"));
            }
        }
        Ok(())
    }

    pub(super) async fn handle_vr_event_stream(&mut self, _channel: u8, payload: Bytes) -> anyhow::Result<()> {
        if !self.app_connected || (self.active_vr.is_none() && self.active_desktop.is_empty()) { return Ok(()); }
        let mut em = std::mem::take(&mut self.vr_event_scratch);
        em.clear();
        let decode_res = match decode_rpc(payload) {
            Ok(RpcMessage::Notify { body, .. }) => em.merge(body.as_ref()).map(|()| true),
            Ok(RpcMessage::Request(req)) => em.merge(req.body.as_slice()).map(|()| true),
            Ok(_) => Ok(false),
            Err(e) => {
                self.vr_event_scratch = em;
                return Err(e.into());
            }
        };
        let has_event = match decode_res {
            Ok(v) => v,
            Err(e) => {
                self.vr_event_scratch = em;
                return Err(e.into());
            }
        };
        if has_event {
            self.dispatch_vr_event_message(&em);
        }
        self.vr_event_scratch = em;
        Ok(())
    }

    pub(super) fn dispatch_vr_event_message(&mut self, em: &EventMessage) {
        let raw_etype = String::from_utf8_lossy(&em.event_type);
        let etype = raw_etype.rsplit('.').next().unwrap_or(raw_etype.as_ref());
        match etype {
            _ if !self.tracking_focus() && etype != event_types::CONTROLLER_BUTTON => return,
            // Descriptor-backed optional messages: consume if received, but do
            // not initiate a request on an unverified headset channel.
            event_types::MOTION_TRACKER_INVENTORY => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionConnectState::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_inventory(ev));
                }
            }
            event_types::MOTION_TRACKER_POWER_KEY => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerPowerKeyEvent::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_power_key(ev.tracker_id, ev.is_long_click));
                }
            }
            event_types::REQUEST_MOTION_TRACKER_COMPLETE => {
                if let Ok(ev) = crate::proto::ps_rpc::RequestMotionTrackerCompleteEvent::decode(em.contents.as_slice()) {
                    // SDK completion is distinct from connected state. Never infer that every granted ID is online.
                    if ev.tracker_ids.len() <= 64 {
                        self.record_telemetry(|st| st.motion_tracker_request = Some(ev));
                    }
                }
            }
            event_types::LOCATE_MOTION_TRACKER_DATA => {
                if let Ok(ev) = crate::proto::ps_rpc::LocateMotionTrackerData::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_locations(&ev));
                    if self.app_connected && self.cfg.enable_body_tracking && self.active_vr.is_some() { self.vr_hub.on_motion_tracker_locations(&ev); }
                }
            }
            event_types::MOTION_TRACKER_CONNECTION_STATE => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerConnectionStateChangedEvent::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_connection(ev.tracker_id, ev.state));
                    if self.app_connected { self.vr_hub.on_motion_tracker_connection(ev.tracker_id, ev.state); }
                }
            }
            event_types::UPDATE_STREAMING_STATISTICS => {
                if let Ok(ev) = UpdateStreamingStatisticsEvent::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.stream_telemetry = Some((Instant::now(), ev)));
                }
            }
            event_types::UPDATE_DESKTOP_STREAMING_STATISTICS => {
                if let Ok(ev) = UpdateDesktopStreamingStatisticsEvent::decode(em.contents.as_slice()) {
                    self.record_desktop_telemetry(|st| st.desktop_telemetry = Some((Instant::now(), ev)));
                }
            }
            event_types::DEVICE_POSE => {
                self.vr_pose_scratch.clear();
                if self.vr_pose_scratch.merge(em.contents.as_slice()).is_ok() {
                    self.vr_hub.on_device_pose(&self.vr_pose_scratch);
                }
            }
            event_types::VIEW_LOCATIONS => {
                if let Ok(ev) = ViewLocationsEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_view_locations(&ev);
                }
            }
            event_types::CONTROLLER_BUTTON => {
                if let Ok(ev) = ControllerButtonEvent::decode(em.contents.as_slice()) {
                    if self.tracking_focus() { self.vr_hub.on_controller_button(&ev); }
                    // Outside VR and PCH, thumbsticks scroll the streamed desktop.
                    self.dispatch_desktop_controller(&ev, true);
                }
            }
            event_types::CONTROLLER_STATE => {
                if let Ok(ev) = ControllerStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_controller_state(&ev);
                }
            }
            event_types::FOV_CHANGED => {
                if let Ok(ev) = FovChangedEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_fov_changed(&ev);
                }
            }
            event_types::IPD_CHANGED => {
                if let Ok(ev) = IpdChangedEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_ipd_changed(&ev);
                }
            }
            event_types::DEVICE_BATTERY_VOLUMES => {
                if let Ok(ev) = DeviceBatteryVolumesEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_battery_volumes(&ev);
                }
            }
            event_types::FACIAL_SIMULATION_DATA => {
                if let Ok(ev) = FacialSimulationDataEvent::decode(em.contents.as_slice()) {
                    if self.hmd_supports_face_tracking() { self.vr_hub.on_face_tracking(&ev); }
                }
            }
            event_types::EYE_TRACKING_DATA => {
                if self.hmd_supports_eye_tracking()
                    && let Ok(ev) = EyeTrackingDataEvent::decode(em.contents.as_slice())
                {
                    self.vr_hub.on_eye_tracking(&ev);
                }
            }
            event_types::HAND_TRACKING_DATA => {
                if let Ok(ev) = HandJointLocationsEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_hand_tracking(&ev);
                }
            }
            event_types::BODY_JOINT_LOCATIONS => {
                if let Ok(ev) = BodyJointLocationsEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_body_tracking(&ev);
                }
            }
            event_types::UPDATE_BODY_TRACKER_STATE => {
                if let Ok(ev) = UpdateBodyTrackerStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_body_tracker_state(&ev);
                }
            }
            event_types::UPDATE_BODY_TRACKING_STATE => {
                if let Ok(ev) = UpdateBodyTrackingStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_body_tracking_state(&ev);
                }
            }
            event_types::DEVICE_TRACKING_ORIGIN => {
                if let Ok(ev) = DeviceTrackingOriginEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_tracking_origin(&ev);
                }
            }
            event_types::UPDATE_LOCAL_SPACE_HEIGHT => {
                if let Ok(ev) = UpdateLocalSpaceHeightEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_local_space_height(&ev);
                }
            }
            event_types::DEVICE_POSE_ADJUSTMENT => {
                if let Ok(ev) = DevicePoseAdjustmentEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_device_pose_adjustment(&ev);
                }
            }
            other => {
                trace!(event_type = %other, "{}", crate::i18n::tr("VR EventStream event", "VR EventStream 事件"));
            }
        }
    }

}
