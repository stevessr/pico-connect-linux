use super::super::*;

impl PeerSession {
    pub(super) async fn handle_steamvr_switch_event(
        &mut self,
        etype: &str,
        em: &EventMessage,
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
        match etype {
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
            super::require_control!(self, reply_req_id, channel, SteamVr, req, LAUNCH_STEAMVR_RESP, LaunchSteamVrResponse);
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
            super::require_control!(self, reply_req_id, channel, SteamVr, req, INITIALIZE_STEAMVR_DRIVER_RESP, InitializeSteamVrDriverResponse);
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
            super::require_control!(self, reply_req_id, channel, SteamVr, req, START_STEAMVR_DRIVER_RESP, StartSteamVrDriverResponse);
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
            super::require_control!(self, reply_req_id, channel, SteamVr, req, STOP_STEAMVR_DRIVER_RESP, StopSteamVrDriverResponse);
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
            super::require_control!(self, reply_req_id, channel, SteamVr, req, START_STEAMVR_STREAMING_RESP, StartSteamVrStreamingResponse);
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
            super::require_control!(self, reply_req_id, channel, SteamVr, req, STOP_STEAMVR_STREAMING_RESP, StopSteamVrStreamingResponse);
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
            _ => {}
        }
        Ok(())
    }
}
