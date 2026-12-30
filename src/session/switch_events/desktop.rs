use super::super::*;

impl PeerSession {
    pub(super) async fn handle_desktop_switch_event(
        &mut self,
        etype: &str,
        contents: &[u8],
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
        match etype {
        // ======================== DESKTOP STREAMING ========================
        event_types::START_DISPLAY_DETECT_REQ => {
            let req = StartDisplayDetectRequest::decode(contents)?;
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
            let req = StopDisplayDetectRequest::decode(contents)?;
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
            let req = LaunchDisplayRequest::decode(contents)?;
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
            let req = AddVirtualDisplayRequest::decode(contents)?;
            super::require_control!(self, reply_req_id, channel, Desktop, req, ADD_VIRTUAL_DISPLAY_RESP, AddVirtualDisplayResponse);
            let requested_fps = if req.frame_rate > 1000 {
                ((req.frame_rate as u32) + 500) / 1000
            } else if req.frame_rate > 0 {
                req.frame_rate as u32
            } else {
                0
            };
            let fps = if requested_fps > 0 {
                requested_fps.clamp(60, 165)
            } else {
                self.cfg.virtual_display_fps.clamp(60, 165)
            };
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
            let req = CloseDisplayRequest::decode(contents)?;
            super::require_control!(self, reply_req_id, channel, Desktop, req, CLOSE_DISPLAY_RESP, CloseDisplayResponse);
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
            let req = SetDisplayResolutionRequest::decode(contents)?;
            super::require_control!(self, reply_req_id, channel, Desktop, req, SET_DISPLAY_RESOLUTION_RESP, SetDisplayResolutionResponse);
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
            let req = StartDisplayStreamingRequest::decode(contents)?;
            super::require_control!(self, reply_req_id, channel, Desktop, req, START_DISPLAY_STREAMING_RESP, StartDisplayStreamingResponse);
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
            let req = ChangeDisplayStreamingParamRequest::decode(contents)?;
            super::require_control!(self, reply_req_id, channel, Desktop, req, CHANGE_DISPLAY_STREAMING_PARAM_RESP, ChangeDisplayStreamingParamResponse);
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
            let req = StopDisplayStreamingRequest::decode(contents)?;
            super::require_control!(self, reply_req_id, channel, Desktop, req, STOP_DISPLAY_STREAMING_RESP, StopDisplayStreamingResponse);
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
                        .session_wire_cfg()
                        .connection_config_json_for(self.dp_announced, self.peer_name())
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
            let req = SetPrivacyModeRequest::decode(contents)?;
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
            _ => {}
        }
        Ok(())
    }
}
