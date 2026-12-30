use super::*;

impl PeerSession {
    pub(super) async fn send_haptic_event(&mut self, ev: &ControllerVibrationEvent) -> anyhow::Result<()> {
        if let Some(ch) = self.vr_event_channel {
            let wire = encode_notify_event_message_into(
                &mut self.tx_slab,
                event_cmd::NOTIFY_EVENT,
                event_types::CONTROLLER_VIBRATION,
                ev,
            );
            let _ = self.sender.try_send_ctrl(ch, wire)?;
        }
        Ok(())
    }

    pub(super) async fn apply_tracking_cmd(&mut self, cmd: TrackingControlCmd) -> anyhow::Result<()> {
        let desktop = self.app_connected && !self.active_desktop.is_empty();
        if !desktop && matches!(&cmd, TrackingControlCmd::SendPchInput(_)
            | TrackingControlCmd::SetMouseCursorStyle(_)) {
            return Ok(());
        }
        if !self.tracking_focus() && matches!(&cmd,
            TrackingControlCmd::StartBodyTrackingCalib { .. }
            | TrackingControlCmd::RecenterVrSpace | TrackingControlCmd::ResetVrSpaceCalibration)
        {
            return Ok(());
        }
        let apply_os_layout = matches!(&cmd, TrackingControlCmd::UpdateDisplayLayout(_));
        match cmd {
            TrackingControlCmd::SetFaceTracking { enable, mode } => {
                self.cfg.enable_face_tracking = enable && self.hmd_supports_face_tracking();
                self.cfg.face_tracking_mode = mode;
                self.send_face_tracking_state(self.cfg.enable_face_tracking, mode).await?;
            }
            TrackingControlCmd::SetEyeTracking { enable } => {
                if self.hmd_supports_eye_tracking() {
                    self.cfg.enable_eye_tracking = enable;
                    self.send_eye_tracking_state(enable).await?;
                } else {
                    self.cfg.enable_eye_tracking = false;
                }
            }
            TrackingControlCmd::SetHandTracking { enable } => {
                self.cfg.enable_hand_tracking = enable;
                if !enable {
                    self.vr_hub.set_hand_tracking_active(false);
                }
                self.send_hand_tracking_state(enable).await?;
            }
            TrackingControlCmd::SetBodyTracking {
                enable,
                alg_mode,
                tracker_mask,
            } => {
                self.cfg.enable_body_tracking = enable;
                self.cfg.body_tracking_alg_mode = alg_mode;
                self.cfg.body_tracker_mask = tracker_mask;
                self.vr_hub.set_body_tracker_enabled_mask(tracker_mask);
                if !enable {
                    self.vr_hub.set_body_tracking_active(false);
                }
                self.send_body_tracking_state(enable, alg_mode, 1).await?;
                self.send_body_tracker_config(enable, tracker_mask).await?;
            }
            TrackingControlCmd::AssignMotionTracker { session_id, slot, tracker_id } => {
                if self.app_connected && session_id == self.session_id { self.vr_hub.assign_motion_tracker(slot, tracker_id); }
            }
            TrackingControlCmd::StartBodyTrackingCalib { calib_mode } => {
                self.send_start_body_tracking_calib_app(calib_mode, true)
                    .await?;
            }
            TrackingControlCmd::SetTrackingOrigin { level } => {
                self.cfg.tracking_origin = level;
                self.vr_hub.set_tracking_origin(level);
                self.send_tracking_origin(level).await?;
            }
            TrackingControlCmd::SetLocalSpaceHeight { height } => {
                self.cfg.local_space_height = height;
                self.vr_hub.set_local_space_height(height);
                self.send_local_space_height(height).await?;
            }
            TrackingControlCmd::SetHeightOffset { offset_m } => {
                self.cfg.height_offset_m = offset_m;
                self.vr_hub.set_height_offset(offset_m);
            }
            TrackingControlCmd::SetPoseAdjustment {
                hmd,
                left_ctrl,
                right_ctrl,
            } => {
                self.cfg.hmd_pose_adjustment = hmd;
                self.cfg.left_ctrl_pose_adjustment = left_ctrl;
                self.cfg.right_ctrl_pose_adjustment = right_ctrl;
                self.vr_hub.set_pose_adjustments(hmd, left_ctrl, right_ctrl);
                self.send_device_pose_adjustment(hmd, left_ctrl, right_ctrl)
                    .await?;
            }
            TrackingControlCmd::RecenterVrSpace => {
                self.vr_hub.recenter_vr_space();
            }
            TrackingControlCmd::ResetVrSpaceCalibration => {
                self.cfg.hmd_pose_adjustment = PoseAdjustment::default();
                self.cfg.left_ctrl_pose_adjustment = PoseAdjustment::default();
                self.cfg.right_ctrl_pose_adjustment = PoseAdjustment::default();
                self.cfg.height_offset_m = 0.0;
                self.vr_hub.reset_space_calibration();
                self.send_device_pose_adjustment(
                    PoseAdjustment::default(),
                    PoseAdjustment::default(),
                    PoseAdjustment::default(),
                )
                .await?;
            }
            TrackingControlCmd::PushConfigJson(contents) => {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&contents) {
                    if let Some(open) = json["game"]["performancePanel"].as_bool() {
                        self.cfg.performance_panel = open;
                    }
                    if let Some(enabled) = json["game"]["autoBitrate"].as_bool() {
                        self.set_auto_bitrate(enabled);
                    }
                }
                let contents = self.sanitize_config_json(contents);
                let ev = ChangeConfigEvent { contents };
                self.send_switch_notify(event_types::CHANGE_CONFIG, &ev)
                    .await?;
                debug!("{}", crate::i18n::tr("pushed live ChangeConfigEvent to HMD", "已向头显推送实时 ChangeConfigEvent"));
            }
            TrackingControlCmd::SetHalfFrameRate(flag) => {
                self.cfg.asw_enabled = flag;
                if !self.cfg.dpvr_mode {
                    let ev = ChangeHalfFrameRateFlagEvent {
                        half_frame_rate_flag: flag,
                    };
                    self.send_switch_notify(event_types::CHANGE_HALF_FRAME_RATE_FLAG, &ev)
                        .await?;
                    debug!(
                        asw = flag,
                        "{}",
                        crate::i18n::tr("sent ChangeHalfFrameRateFlagEvent (SSW/ASW) to HMD", "已向头显发送 ChangeHalfFrameRateFlagEvent (SSW/ASW)")
                    );
                }
            }
            TrackingControlCmd::SetPchEnabled(enable) => {
                self.user_pch_enabled = enable;
                if self.uses_legacy_protocol() {
                    if self.mod_caps.pch {
                        self.cfg.pch_enabled = enable;
                        let cmd = mod_bridge::encode_pch_enable(enable);
                        self.send_switch_notify(event_types::DYNAMIC_COMMAND, &cmd)
                            .await?;
                    } else {
                        self.cfg.pch_enabled = false;
                    }
                    return Ok(());
                }
                self.cfg.pch_enabled = enable;
                let ev = PchEnableEvent { enable };
                self.send_switch_notify(event_types::PCH_ENABLE, &ev)
                    .await?;
                debug!(
                    enable,
                    "{}",
                    crate::i18n::tr("sent PCHEnableEvent (mouse/keyboard sharing) to HMD", "已向头显发送 PCHEnableEvent（键鼠共享）")
                );
            }
            TrackingControlCmd::SetPchActive { active, .. } => {
                if active && self.pch_supported() {
                    self.pch_keyboard_pending.clear();
                    self.pch_keyboard_releasing = false;
                    self.input.trace_seam_boundary("pch_takeover");
                    self.input.release_headset_keys();
                }
                let main_display_id = self.primary_pch_display();
                let target_id = main_display_id.unwrap_or(1);
                let request = PchRequestEvent {
                    cursor_screen_object_id: target_id,
                    mouse_position_x: self.input.pad_x(&target_id.to_string(), 1.0),
                    mouse_position_y: 0.5,
                    active,
                };
                let visible = self.pch_display_is_visible(request.cursor_screen_object_id);
                self.request_pch_handover(request, visible).await?;
                if !active {
                    self.finish_pch_keyboard_release();
                }
            }
            TrackingControlCmd::SetPchRequest {
                active,
                display_id,
                pos_x,
                pos_y,
            } => {
                if active && self.pch_supported() {
                    self.pch_keyboard_pending.clear();
                    self.pch_keyboard_releasing = false;
                    self.input.trace_seam_boundary("pch_takeover");
                    self.input.release_headset_keys();
                }
                let visible = self.pch_display_is_visible(display_id);
                let target_id = if visible {
                    display_id
                } else {
                    self.primary_pch_display().unwrap_or(1)
                };
                let raw_x = if visible { pos_x } else { 0.5 };
                let request = PchRequestEvent {
                    cursor_screen_object_id: target_id,
                    mouse_position_x: self.input.pad_x(&target_id.to_string(), raw_x),
                    mouse_position_y: if visible { pos_y } else { 0.5 },
                    active,
                };
                self.request_pch_handover(request, visible).await?;
                if !active {
                    self.finish_pch_keyboard_release();
                }
            }
            TrackingControlCmd::ReleasePchCapture { .. } => {}
            TrackingControlCmd::SendPchInput(ev) => {
                if !self.pch_supported() { return Ok(()); }
                if is_droppable_relative_mouse_move(&ev) {
                    self.send_switch_notify_droppable(event_types::INPUT_DEVICE_EVENT, &ev)
                        .await?;
                } else {
                    self.send_switch_notify(event_types::INPUT_DEVICE_EVENT, &ev)
                        .await?;
                }
            }
            TrackingControlCmd::UpdateDisplayLayout(displays) | TrackingControlCmd::RefreshDisplayList(displays) => {
                self.reconcile_desktop_outputs(&displays);
                self.release_idle_desktop();
                self.displays = displays.clone();
                let apply_here = desktop || (self.tracking_focus() && self.status.as_ref()
                    .is_none_or(|s| s.read().is_ok_and(|st| st.desktop_peer().is_none())));
                if apply_os_layout && self.cfg.sync_layout_to_os && apply_here {
                    let displays_for_os = displays.clone();
                    match tokio::task::spawn_blocking(move || {
                        apply_os_display_layout(&displays_for_os)
                    })
                    .await
                    {
                        Ok(Ok(msg)) => push_runtime_log(&self.status, msg),
                        Ok(Err(e)) => warn!(err = %e, "{}", crate::i18n::tr("apply_os_display_layout failed", "应用系统显示器布局失败")),
                        Err(e) => warn!(err = %e, "{}", crate::i18n::tr("apply_os_display_layout task panicked", "应用系统显示器布局任务异常")),
                    }
                }
                self.sync_displays_to_runtime();
                self.publish_display_layout().await?;
            }
            TrackingControlCmd::ResizeVirtualDisplay { session_id, display_id, resolution, fps } => {
                if session_id != self.session_id || !self.app_connected { return Ok(()); }
                if !self.vdisp_mgr.is_virtual_display(&display_id).await { 
                    self.record_desktop_telemetry(|st| {
                        st.display_resize_result = Some((
                            crate::i18n::tr(
                                "Virtual display no longer exists",
                                "虚拟显示器已不存在",
                            ).into(),
                            false,
                        ));
                    });
                    return Ok(());
                }
                let resp = self.handle_set_display_mode(SetDisplayResolutionRequest {
                    request_id: Uuid::new_v4().to_string(), display_id, resolution: Some(resolution),
                }, fps).await;
                let ok = resp.result.as_ref().is_some_and(|r| r.result_code == 0);
                let message = if ok {
                    let r = resp.resolution.as_ref().unwrap_or(&resolution);
                    let hz = self.displays.iter().find(|d| d.display_id == resp.display_id).map_or(0.0, |d| d.refresh_rate_khz as f32/1000.0);
                    format!("{}: {}×{} @ {:.1} Hz", resp.display_id, r.width, r.height, hz)
                } else {
                    resp.result
                        .map(|r| r.description)
                        .unwrap_or_else(|| crate::i18n::tr("Resize failed", "调整分辨率失败").into())
                };
                self.record_desktop_telemetry(|st| st.display_resize_result = Some((message, ok)));
            }
            TrackingControlCmd::SetTouchInput(enable) => {
                self.cfg.desktop_touch = enable;
                if desktop { self.input.switch_touch_mode(enable, &self.displays); }
            }
            TrackingControlCmd::SetCursorPolicy(policy) => {
                self.cfg.cursor_policy = Some(policy);
                self.input.set_cursor_policy(policy);
            }
            TrackingControlCmd::SetSyncLayoutToOs(enable) => {
                self.cfg.sync_layout_to_os = enable;
                info!(enable, "{}", crate::i18n::tr("updated sync_layout_to_os", "已更新 sync_layout_to_os 设置"));
            }
            TrackingControlCmd::SetAudioRouting {
                keep_pc_output,
                keep_pc_mic,
            } => {
                self.cfg.audio_keep_pc_output = keep_pc_output;
                self.cfg.audio_keep_pc_mic = keep_pc_mic;
                info!(
                    keep_pc_output,
                    keep_pc_mic, "{}", crate::i18n::tr("updated audio routing (next stream start)", "已更新音频路由（下次串流启动时生效）")
                );
            }
            TrackingControlCmd::SetAudioPaused(paused) => {
                self.set_audio_paused(paused);
                let ev = ChangeAudioPauseStateEvent { pause_flag: paused };
                self.send_switch_notify(event_types::CHANGE_AUDIO_PAUSE_STATE, &ev)
                    .await?;
                debug!(paused, "{}", crate::i18n::tr("sent ChangeAudioPauseStateEvent on Switch channel", "已在 Switch 通道发送 ChangeAudioPauseStateEvent"));
            }
            TrackingControlCmd::SetMouseCursorStyle(style_raw) => {
                let style = MouseCursorStyle::try_from(style_raw)
                    .unwrap_or(MouseCursorStyle::KMouseCursorStyleDefault);
                self.send_mouse_cursor_style(style).await?;
            }
            TrackingControlCmd::SteamVrDriverStateChanged(connected) => {
                if !connected && self.active_vr.is_some() {
                    // SteamVR quit, not the headset: its audio streams are still open, and a
                    // restarted SteamVR reuses them, so the audio keeps running.
                    self.stop_vr_streaming_keep_audio(true);
                    self.release_vr_control();
                }
                if self.app_connected {
                    let state = if !connected {
                        SteamVrState::KSteamVrStateInstalled
                    } else if self.active_vr.is_some() {
                        SteamVrState::KSteamVrStateStreaming
                    } else {
                        SteamVrState::KSteamVrStateConnected
                    };
                    let ev = UpdateSteamVrStateEvent {
                        steamvr_state: state as i32,
                    };
                    let _ = self
                        .send_switch_notify(event_types::UPDATE_STEAMVR_STATE, &ev)
                        .await;
                    debug!(connected, ?state, "{}", crate::i18n::tr("pushed UpdateSteamVRStateEvent to HMD", "已向头显推送 UpdateSteamVRStateEvent"));
                }
            }
            TrackingControlCmd::UpdateVrConfig {
                dpvr_mode,
                dpvr_clarity_mode,
                dpvr_rotation,
                dpvr_color_mode,
                dpvr_gamma,
                vr_width,
                vr_height,
                vr_fps,
            } => {
                self.cfg.dpvr_mode = dpvr_mode && !self.uses_legacy_protocol();
                self.cfg.dpvr_clarity_mode = dpvr_clarity_mode.clamp(1, 3);
                self.cfg.dpvr_rotation = dpvr_rotation.min(3);
                self.cfg.dpvr_color_mode = dpvr_color_mode;
                self.cfg.dpvr_gamma = if dpvr_gamma.is_finite() {
                    dpvr_gamma.clamp(0.5, 1.5)
                } else {
                    1.0
                };
                self.cfg.vr_width = vr_width.clamp(320, 8192) & !1;
                self.cfg.vr_height = vr_height.clamp(320, 8192) & !1;
                self.cfg.vr_fps = vr_fps.clamp(30, 144);
                if self.active_vr.is_none() {
                    self.apply_cfg_to_vr_driver();
                } else {
                    self.vr_config_dirty = true;
                }
                // Official service: "game.dpMode changed via client ChangeConfigEvent, broadcast
                // UpdateDeviceStateEvent to prepared peers" — tell the HMD about the new config.
                if self.app_connected {
                    let ev = UpdateDeviceStateEvent {
                        hmd_device_info: self.hmd_device_info.clone(),
                        external_device_info: Some(self.cfg.local_device_info()),
                        connection_type: self.connection_type() as i32,
                        state_type: PicoConnectStateType::KPicoConnectStateConnected as i32,
                        config_json_string: self.session_wire_cfg().connection_config_json_for(self.dp_announced, self.peer_name()),
                    };
                    if let Err(e) = self
                        .send_switch_notify(event_types::UPDATE_DEVICE_STATE, &ev)
                        .await
                    {
                        warn!(err = %e, "{}", crate::i18n::tr("failed sending UpdateDeviceStateEvent after config change", "配置变更后发送 UpdateDeviceStateEvent 失败"));
                    }
                }
                info!(
                    dpvr = self.cfg.dpvr_mode,
                    dp_mode = self.cfg.effective_dp_mode(),
                    w = self.vr_driver_width,
                    h = self.vr_driver_height,
                    fps = self.vr_driver_fps,
                    deferred = self.vr_config_dirty,
                    "{}",
                    crate::i18n::tr("updated live VR/DP-VR session config", "已更新实时 VR/DP-VR 会话配置")
                );
            }
        }
        Ok(())
    }

    pub(super) async fn send_face_tracking_state(
        &mut self,
        enable: bool,
        mode: FaceTrackingMode,
    ) -> anyhow::Result<()> {
        let enable = enable && self.hmd_supports_face_tracking();
        let ev = ChangeFaceTrackingStateEvent {
            enable_flag: enable,
            facial_simulation_mode: if enable { mode as i32 } else { 0 },
        };
        // HMD `SwitchPDCDevice::ProcessPeerChangeFaceTrackingStateEvent` handles this on the PDC
        // switch connection (not the PICO Connect channel, which rejects it as an invalid event
        // type, and not the VR EventStream).
        self.send_tracking_notify(event_types::CHANGE_FACE_TRACKING_STATE, &ev)
            .await?;
        debug!(
            enable,
            mode = ?mode,
            wire_mode = ev.facial_simulation_mode,
            "{}",
            crate::i18n::tr("sent ChangeFaceTrackingStateEvent on Switch channel", "已在 Switch 通道发送 ChangeFaceTrackingStateEvent")
        );
        Ok(())
    }

    pub(super) async fn send_eye_tracking_state(&mut self, enable: bool) -> anyhow::Result<()> {
        let ev = ChangeEyeTrackingStateEvent {
            enable_flag: enable,
        };
        // HMD `SwitchPDCDevice::ProcessPeerChangeEyeTrackingStateEvent` handles this on the PDC
        // switch connection.
        self.send_tracking_notify(event_types::CHANGE_EYE_TRACKING_STATE, &ev)
            .await?;
        debug!(enable, "{}", crate::i18n::tr("sent ChangeEyeTrackingStateEvent on Switch channel", "已在 Switch 通道发送 ChangeEyeTrackingStateEvent"));
        Ok(())
    }

    pub(super) async fn send_hand_tracking_state(&mut self, enable: bool) -> anyhow::Result<()> {
        let ev = ChangeHandTrackingStateEvent {
            enable_flag: enable,
        };
        // HMD `SwitchPDCDevice::ProcessPeerChangeHandTrackingStateEvent` handles this on the PDC
        // switch connection.
        self.send_tracking_notify(event_types::CHANGE_HAND_TRACKING_STATE, &ev)
            .await?;
        debug!(
            enable,
            "{}",
            crate::i18n::tr("sent ChangeHandTrackingStateEvent on Switch channel", "已在 Switch 通道发送 ChangeHandTrackingStateEvent")
        );
        Ok(())
    }

    pub(super) async fn send_body_tracking_state(
        &mut self,
        enable: bool,
        alg_mode: i32,
        body_joint_set: i32,
    ) -> anyhow::Result<()> {
        let ev = ChangeBodyTrackingStateEvent {
            enable_flag: enable,
            body_joint_set,
            bone_length: None,
            alg_mode,
        };
        // HMD `SwitchPDCDevice::ProcessPeerChangeBodyTrackingStateEvent` handles this on the PDC
        // switch connection.
        self.send_tracking_notify(event_types::CHANGE_BODY_TRACKING_STATE, &ev)
            .await?;
        debug!(
            enable,
            alg_mode,
            body_joint_set,
            "{}", crate::i18n::tr("sent ChangeBodyTrackingStateEvent on Switch channel", "已在 Switch 通道发送 ChangeBodyTrackingStateEvent")
        );
        Ok(())
    }

    pub(super) async fn send_body_tracker_config(
        &mut self,
        enable: bool,
        tracker_mask: u32,
    ) -> anyhow::Result<()> {
        let config = [0, 1, 2, 4, 5, 9, 10, 11, 16, 17, 18, 19, 20, 21]
            .into_iter()
            .map(|jt| {
                let on = enable
                    && BODY_TRACKER_JOINTS
                        .iter()
                        .enumerate()
                        .any(|(slot, &j)| j == jt && (tracker_mask & (1u32 << slot)) != 0);
                BodyTrackerConfig {
                    joint_type: jt as i32,
                    enable_flag: on,
                }
            })
            .collect();
        let ev = ChangeBodyTrackerConfigEvent { config };
        self.send_switch_notify(event_types::CHANGE_BODY_TRACKER_CONFIG, &ev)
            .await?;
        Ok(())
    }

    pub(super) async fn send_start_body_tracking_calib_app(
        &mut self,
        calib_mode: i32,
        show_prompt: bool,
    ) -> anyhow::Result<()> {
        let ev = StartBodyTrackingCalibAppEvent {
            calib_flag_string: b"pico_connect_linux".to_vec(),
            calib_mode,
            show_prompt,
        };
        self.send_switch_notify(event_types::START_BODY_TRACKING_CALIB_APP, &ev)
            .await?;
        debug!(
            calib_mode,
            show_prompt,
            "{}", crate::i18n::tr("sent StartBodyTrackingCalibAppEvent on Switch channel", "已在 Switch 通道发送 StartBodyTrackingCalibAppEvent")
        );
        Ok(())
    }

    pub(super) async fn send_tracking_origin(&mut self, level: TrackingOriginLevel) -> anyhow::Result<()> {
        let ev = DeviceTrackingOriginEvent { level: level as i32 };
        self.send_switch_notify(event_types::DEVICE_TRACKING_ORIGIN, &ev)
            .await?;
        debug!(origin = ?level, "{}", crate::i18n::tr("sent DeviceTrackingOriginEvent on Switch channel", "已在 Switch 通道发送 DeviceTrackingOriginEvent"));
        Ok(())
    }

    pub(super) async fn send_local_space_height(&mut self, height: f32) -> anyhow::Result<()> {
        let ev = UpdateLocalSpaceHeightEvent { height };
        self.send_switch_notify(event_types::UPDATE_LOCAL_SPACE_HEIGHT, &ev)
            .await?;
        debug!(height, "{}", crate::i18n::tr("sent UpdateLocalSpaceHeightEvent on Switch channel", "已在 Switch 通道发送 UpdateLocalSpaceHeightEvent"));
        Ok(())
    }

    pub(super) async fn send_mouse_cursor_style(&mut self, style: MouseCursorStyle) -> anyhow::Result<()> {
        if self.uses_legacy_protocol() { return Ok(()); }
        let ev = MouseCursorStyleEvent {
            style: style as i32,
        };
        self.send_switch_notify(event_types::MOUSE_CURSOR_STYLE, &ev)
            .await?;
        tracing::trace!(?style, "{}", crate::i18n::tr("sent MouseCursorStyleEvent on Switch channel", "已在 Switch 通道发送 MouseCursorStyleEvent"));
        Ok(())
    }

    pub(super) async fn send_device_pose_adjustment(
        &mut self,
        hmd: PoseAdjustment,
        left_ctrl: PoseAdjustment,
        right_ctrl: PoseAdjustment,
    ) -> anyhow::Result<()> {
        let ev = DevicePoseAdjustmentEvent {
            data_arr: vec![
                hmd.to_proto(DeviceType::KDeviceTypeHead, None),
                left_ctrl.to_proto(DeviceType::KDeviceTypeHandController, Some(SideType::KSideLeft)),
                right_ctrl.to_proto(
                    DeviceType::KDeviceTypeHandController,
                    Some(SideType::KSideRight),
                ),
            ],
        };
        self.send_switch_notify(event_types::DEVICE_POSE_ADJUSTMENT, &ev)
            .await?;
        debug!("{}", crate::i18n::tr("sent DevicePoseAdjustmentEvent on Switch channel", "已在 Switch 通道发送 DevicePoseAdjustmentEvent"));
        Ok(())
    }

    pub(super) async fn send_connect_peer_service_req(&self) -> anyhow::Result<()> {
        let req = ConnectPeerServiceReq {
            device_info: Some(self.cfg.local_device_info()),
            service_info: Some(self.cfg.local_service_info()),
            connection_id: self.connection_id.clone(),
            telemetry_trace_id: Uuid::new_v4().to_string(),
        };
        let wire = encode_request_proto(
            streaming_cmd::CONNECT_PEER_SERVICE,
            self.alloc_req_id(),
            &req,
        );
        self.sender.send(CHANNEL_RPC_MAIN, wire).await
    }

    pub(super) async fn ensure_switch_channel_allocated(&mut self) -> anyhow::Result<u8> {
        if let Some(ch) = self.local_switch_channel {
            return Ok(ch);
        }
        let ch = self.alloc_channel()?;
        self.local_switch_channel = Some(ch);
        self.channel_roles
            .insert(ch, ChannelRole::PicoConnectSwitch);

        let ev = AllocateSwitchChannelEvent {
            switch_type: event_types::SWITCH_TYPE_PICO_CONNECT.to_string(),
            channel_id: ch as i32,
        };
        let msg = make_event_message(event_types::ALLOCATE_SWITCH_CHANNEL, &ev);
        // Official `StreamingServiceExternal::NotifyConnectionRequest -> ProcessAllocateSwitchChannelReq`
        // expects `AllocateSwitchChannelEvent` over `PROCESS_SERVICE_REQUEST` (cmd_id = 201).
        let wire = encode_request_proto(
            streaming_cmd::PROCESS_SERVICE_REQUEST,
            self.alloc_req_id(),
            &msg,
        );
        if let Err(e) = self.sender.send(CHANNEL_RPC_MAIN, wire).await {
            self.local_switch_channel = None;
            self.channel_roles.remove(&ch);
            return Err(e);
        }
        debug!(channel = ch, "{}", crate::i18n::tr("allocated local PICOConnect switch channel", "已分配本地 PICOConnect 开关通道"));
        Ok(ch)
    }

    pub(super) async fn tx_switch_channel(&mut self) -> anyhow::Result<u8> {
        if let Some(ch) = self.remote_switch_channel {
            return Ok(ch);
        }
        self.ensure_switch_channel_allocated().await
    }

    /// TX channel for tracking-state events. The headset registers
    /// `SwitchPDCDevice::ProcessPeer{ChangeHand,Face,Eye,Body}TrackingStateEvent` on its `"PDC"`
    /// switch connection and dispatches switch events per connection. Sent on the PICO Connect
    /// channel the 10.6.6 app drops them: `switch_pico_connect_device.cpp:779
    /// NotifyReceiveSwitchEvent: invalid event type= ChangeHandTrackingStateEvent`. The VR runtime
    /// still enabled hand tracking from the `"handTracking"` field of `SetStreamingSessionParam`,
    /// which is why only live toggles appeared broken. Fall back to the PICO Connect channel for
    /// headset apps that do not allocate a PDC switch device.
    pub(super) async fn tx_tracking_channel(&mut self) -> anyhow::Result<u8> {
        if let Some(ch) = self.remote_pdc_channel {
            return Ok(ch);
        }
        self.tx_switch_channel().await
    }

    pub(super) async fn send_tracking_notify<M: Message>(
        &mut self,
        event_type: &str,
        payload: &M,
    ) -> anyhow::Result<()> {
        let ch = self.tx_tracking_channel().await?;
        let wire = encode_event_message_into(&mut self.tx_slab, event_type, payload);
        self.sender.send(ch, wire).await
    }

    /// Official `SwitchPicoConnectExternal::AllocateRemoteChannel -> SendPeerResetConnectPermission`:
    /// Once the HMD allocates its remote `"PICOConnect"` switch channel, the PC MUST send a raw
    /// `ResetConnectPermissionEvent` on that channel so the headset recognizes the PC app is ready
    /// and sends `ApplyConnectPermissionRequest` to display this host in its scan list.
    pub(super) async fn send_reset_connect_permission(&mut self) -> anyhow::Result<()> {
        let Some(remote_ch) = self.remote_switch_channel else {
            return Ok(());
        };
        let ev = ResetConnectPermissionEvent {
            reason: Some(crate::proto::ps_rpc::Result {
                // `ps_common::Result(module = 0x10, code = 0x3FD, "Init Connect Permission")`
                // encoded as `(0x10 << 24) | 0x3FD` = `0x100003FD`.
                result_code: 0x1000_03FD,
                description: "Init Connect Permission".to_string(),
            }),
            state_type: PicoConnectStateType::KPicoConnectStateIdle as i32,
        };
        let wire = encode_event_message_into(
            &mut self.tx_slab,
            event_types::RESET_CONNECT_PERMISSION,
            &ev,
        );
        self.sender.send(remote_ch, wire).await?;
        debug!(
            channel = remote_ch,
            "{}",
            crate::i18n::tr("sent ResetConnectPermissionEvent (Init Connect Permission) on PICOConnect switch channel", "已在 PICOConnect 开关通道发送 ResetConnectPermissionEvent（初始化连接权限）")
        );
        Ok(())
    }

    /// Handle Channel 0 service events (`AllocateSwitchChannelEvent` / `ReleaseSwitchChannelEvent`).
    /// Returns `Ok(true)` if the peer just allocated its remote `"PICOConnect"` switch channel.
    pub(super) fn handle_channel0_service_event_contents(
        &mut self,
        event_type: &[u8],
        contents: &[u8],
    ) -> anyhow::Result<bool> {
        let raw_etype = String::from_utf8_lossy(event_type);
        let etype = raw_etype.rsplit('.').next().unwrap_or(raw_etype.as_ref());
        match etype {
            event_types::ALLOCATE_SWITCH_CHANNEL => {
                let ev = AllocateSwitchChannelEvent::decode(contents)?;
                debug!(
                    switch_type = %ev.switch_type,
                    channel = ev.channel_id,
                    "{}",
                    crate::i18n::tr("HMD allocated remote switch channel", "头显已分配远端开关通道")
                );
                let is_pico_connect = ev
                    .switch_type
                    .eq_ignore_ascii_case(event_types::SWITCH_TYPE_PICO_CONNECT)
                    || ev.switch_type.eq_ignore_ascii_case("pico_connect");
                let is_pdc = ev
                    .switch_type
                    .eq_ignore_ascii_case(event_types::SWITCH_TYPE_PDC)
                    || ev.switch_type.eq_ignore_ascii_case("pdc");
                if ev.channel_id > 0 && ev.channel_id < 254 {
                    if is_pico_connect {
                        self.remote_switch_channel = Some(ev.channel_id as u8);
                        return Ok(true);
                    }
                    if is_pdc {
                        self.remote_pdc_channel = Some(ev.channel_id as u8);
                        debug!(
                            channel = ev.channel_id,
                            "{}",
                            crate::i18n::tr(
                                "HMD allocated remote PDC switch channel (tracking state events)",
                                "头显已分配远端 PDC 开关通道（追踪状态事件）"
                            )
                        );
                    }
                }
            }
            event_types::RELEASE_SWITCH_CHANNEL => {
                let ev = ReleaseSwitchChannelEvent::decode(contents)?;
                debug!(
                    switch_type = %ev.switch_type,
                    channel = ev.channel_id,
                    "{}",
                    crate::i18n::tr("HMD released remote switch channel", "头显已释放远端开关通道")
                );
                if ev.channel_id > 0 && ev.channel_id < 254 {
                    let ch = ev.channel_id as u8;
                    if self.remote_switch_channel == Some(ch) {
                        self.remote_switch_channel = None;
                    }
                    if self.remote_pdc_channel == Some(ch) {
                        self.remote_pdc_channel = None;
                    }
                }
            }
            other => debug!(event_type = %other, "{}", crate::i18n::tr("unhandled Channel 0 service event", "未处理的通道 0 服务事件")),
        }
        Ok(false)
    }

    /// Official `SwitchConnectionManager::SendToConnection`: switch channel messages are sent as
    /// RAW serialized `ps_rpc::EventMessage` directly in the channel payload (no `ps_rpc::Rpc`
    /// `0x20C9` / `0x30` / `0x40` header).
    pub(super) async fn send_switch_notify<M: Message>(
        &mut self,
        event_type: &str,
        payload: &M,
    ) -> anyhow::Result<()> {
        let ch = self.tx_switch_channel().await?;
        let wire = encode_event_message_into(&mut self.tx_slab, event_type, payload);
        self.sender.send(ch, wire).await
    }

    pub(super) async fn send_switch_notify_droppable<M: Message>(
        &mut self,
        event_type: &str,
        payload: &M,
    ) -> anyhow::Result<()> {
        let ch = self.tx_switch_channel().await?;
        let wire = encode_event_message_into(&mut self.tx_slab, event_type, payload);
        let _ = self.sender.try_send_ctrl(ch, wire)?;
        Ok(())
    }

    pub(super) async fn send_switch_request<M: Message>(
        &mut self,
        event_type: &str,
        payload: &M,
    ) -> anyhow::Result<u32> {
        let ch = self.tx_switch_channel().await?;
        let req_id = self.alloc_req_id();
        let wire = encode_event_message_into(&mut self.tx_slab, event_type, payload);
        self.sender.send(ch, wire).await?;
        Ok(req_id)
    }

}
