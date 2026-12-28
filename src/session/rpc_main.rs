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
}
