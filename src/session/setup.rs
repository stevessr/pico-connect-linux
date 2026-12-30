use super::*;

impl PeerSession {
    pub fn new(cfg: ServerConfig, sender: PeerSender, vr_hub: Arc<VrTrackingHub>) -> Self {
        Self::with_runtime(cfg, sender, vr_hub, None, None, None, None)
    }

    pub fn with_runtime(
        cfg: ServerConfig,
        sender: PeerSender,
        vr_hub: Arc<VrTrackingHub>,
        status: Option<Arc<RwLock<RuntimeState>>>,
        haptic_rx: Option<broadcast::Receiver<ControllerVibrationEvent>>,
        tracking_cmd_rx: Option<broadcast::Receiver<TrackingControlCmd>>,
        stop_rx: Option<watch::Receiver<bool>>,
    ) -> Self {
        let max_virtual_displays = cfg.max_virtual_displays;
        let user_pch_enabled = cfg.pch_enabled;
        let (eff_w, eff_h) = cfg.effective_vr_resolution();
        let vr_w = (eff_w.clamp(320, 8192)) & !1;
        let vr_h = (eff_h.clamp(320, 8192)) & !1;
        let vr_fps = cfg.effective_vr_fps();
        let initial_displays = status
            .as_ref()
            .and_then(|s| s.read().ok().map(|g| g.displays.clone()))
            .unwrap_or_default();
        let input = VirtualInputDevice::inactive();
        let (vdisp_done_tx, vdisp_done_rx) = mpsc::unbounded_channel();
        Self {
            session_id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            desktop_control: None,
            vr_control: None,
            vr_setup_until: None,
            cfg,
            sender,
            vr_hub,
            status,
            vdisp_mgr: VirtualDisplayManager::with_max_displays(max_virtual_displays),
            vdisp_done_tx,
            vdisp_done_rx: Some(vdisp_done_rx),
            haptic_rx,
            tracking_cmd_rx,
            tracking_cmd_tx: None,
            desktop_input_rx: None,
            calibration: None,
            pch_input_rx: None,
            pch_requested_by_pc: false,
            pch_keyboard_pending: Vec::new(),
            keyboard_sources: Default::default(),
            screen_keyboard: Default::default(),
            pch_keyboard_releasing: false,
            pch_activated_at: None,
            pending_pch_activation: None,
            pch_active_display: None,
            pch_retry_after: None,
            pch_left_pc_window: false,
            stop_rx,
            clipboard_rx: None,
            clipboard: None,
            mod_caps: ModCapabilities::default(),
            user_pch_enabled,
            input,
            next_req_id: AtomicU32::new(1),
            next_channel: 1,
            local_switch_channel: None,
            remote_switch_channel: None,
            remote_pdc_channel: None,
            desktop_event_channel: None,
            remote_event_channel: None,
            desktop_session_id: None,
            desktop_event_stream: None,
            desktop_video_streams: HashMap::new(),
            pending_desktop: None,
            desktop_workers: Default::default(),
            desktop_demands: Rates::new(),
            adaptive_resolutions: HashMap::new(),
            adaptive_resolution_last_change: None,
            vr_video_stream_ids: Vec::new(),
            vr_video_codec_config: None,
            video_sample: None,
            video_sample_scratch: HashMap::new(),
            modern_panel_wire_sent_at: None,
            wired_cache: None,
            vr_event_channel: None,
            connection_id: Uuid::new_v4().to_string(),
            hmd_device_info: None,
            hmd_service_version: None,
            channel_roles: ChannelRoleTable::new(),
            displays: initial_displays,
            pch_window_maps: BTreeMap::new(),
            pch_maps_sent: false,
            active_desktop: HashMap::new(),
            active_vr: None,
            vr_gpu_priority: None,
            session_gpu_monitor: None,
            active_audio: None,
            active_audio_streams: Vec::new(),
            audio_paused: Arc::new(AtomicBool::new(false)),
            cursor_observer: None,
            decode_scratch: EventDecodeScratch::default(),
            tx_slab: BytesMut::with_capacity(RPC_TX_SLAB_BYTES),
            last_motion_tracker_ui_at: None,
            video_tx_channels: HashMap::new(),
            audio_tx_channels: HashMap::new(),
            remote_mic_channel: None,
            vr_driver_width: vr_w,
            vr_driver_height: vr_h,
            vr_driver_fps: vr_fps,
            vr_config_dirty: false,
            vr_abr: None,
            usb_vr_guard: None,
            headset_render_resolution: None,
            render_size_device: None,
            peer_connected: false,
            app_connected: false,
            closing: false,
            dp_output_released: Arc::new(AtomicBool::new(false)),
            dp_watch_stop: Arc::new(AtomicBool::new(true)),
            dp_announced: false,
            dpvr_session_param: None,
            dpvr_param_retry_at: None,
            dpvr_param_retries: 0,
            dpvr_switch: None,
        }
    }

    /// Fix the driver's render size to the headset's physical panel resolution when it uses
    /// Fixed-AADT only (10.6.6 / PICO 4 Ultra) rather than Space Pro's ET-AADT high-res target.
    ///
    /// SteamVR asks the driver for the recommended render target size once, when the HMD is
    /// activated, and never again. Deciding the size only when streaming starts therefore
    /// leaves SteamVR rendering at the configured default (e.g. 3840) while the driver already
    /// samples a 2160 region of that texture, cropping the picture. Deciding it as soon as the
    /// headset identifies itself keeps the driver, the persisted driver config and the
    /// encoder in agreement from the next SteamVR start onwards.
    pub(super) fn apply_headset_render_resolution(&mut self) {
        // Re-evaluated from the session loop: the headset reports its name through several
        // different requests, so key the decision on the name rather than on one call site.
        let device = self.hmd_device_info.as_ref().map(|d| d.device_name.as_str());
        if !update_render_size_device_name(&mut self.render_size_device, device) {
            return;
        }
        if !self.hmd_device_info.as_ref().is_some_and(|d| is_p4u_device_name(&d.device_name)) {
            return;
        }
        let size = (P4U_PER_EYE_RES, P4U_PER_EYE_RES);
        if self.headset_render_resolution == Some(size) {
            return;
        }
        self.headset_render_resolution = Some(size);
        info!(
            per_eye_w = size.0,
            per_eye_h = size.1,
            "{}",
            crate::i18n::tr("10.6.6 Fixed-AADT headset detected: using its physical panel render resolution per eye", "检测到 10.6.6 Fixed-AADT 头显：按物理面板分辨率作为单眼渲染分辨率")
        );
        if self.active_vr.is_none() {
            self.apply_cfg_to_vr_driver();
        }
    }

    /// Per-eye render size for the connected headset: Fixed-AADT headsets (PICO 4 Ultra)
    /// render at their physical panel resolution before Fixed-AADT compression.
    pub(super) fn session_vr_resolution(&self) -> (u32, u32) {
        match self.headset_render_resolution {
            Some(size) => size,
            None => self.cfg.effective_vr_resolution(),
        }
    }

    pub(super) fn apply_cfg_to_vr_driver(&mut self) {
        let (eff_w, eff_h) = self.session_vr_resolution();
        let eff_fps = self.cfg.effective_vr_fps();
        let dp_mode = self.cfg.effective_dp_mode();
        self.vr_driver_width = eff_w;
        self.vr_driver_height = eff_h;
        self.vr_driver_fps = eff_fps;
        self.vr_config_dirty = false;
        if !self.tracking_focus() { return; }
        self.vr_hub.set_render_resolution(eff_w, eff_h);
        self.vr_hub.set_dp_mode(dp_mode, self.cfg.dpvr_rotation);
        self.vr_hub.set_refresh_rate(eff_fps as f32);
        let _ = write_driver_full_config(eff_w, eff_h, eff_fps, dp_mode, self.cfg.dpvr_rotation);
    }

    pub(super) fn local_service_version(&self) -> String {
        self.hmd_service_version
            .clone()
            .unwrap_or_else(|| self.cfg.local_service_info().service_version)
    }

    pub(super) fn local_service_info(&self) -> ServiceInfo {
        ServiceInfo {
            service_version: self.local_service_version(),
            ..self.cfg.local_service_info()
        }
    }

    pub fn with_virtual_displays(mut self, vdisp_mgr: VirtualDisplayManager) -> Self {
        self.vdisp_mgr = vdisp_mgr;
        self
    }

    pub(crate) fn with_desktop_input(mut self, mut rx: watch::Receiver<LiveDesktopInput>) -> Self {
        self.apply_desktop_input(rx.borrow_and_update().clone());
        self.desktop_input_rx = Some(rx);
        self
    }

    pub(super) fn apply_desktop_input(&mut self, (tuning, back, calibration): LiveDesktopInput) {
        self.input.configure_desktop_input(tuning.as_ref(), back, calibration.clone());
        self.cfg.desktop_input_tuning = tuning;
        self.cfg.back_button_key = back;
        self.calibration = calibration;
    }

    pub fn with_pch_input(mut self, pch_input_rx: broadcast::Receiver<InputDeviceEvent>) -> Self {
        self.pch_input_rx = Some(pch_input_rx);
        self
    }

    pub fn with_clipboard(mut self, mut rx: watch::Receiver<bool>) -> Self {
        // The config snapshot may predate an outbound TCP handshake or a UI toggle.
        let enabled = *rx.borrow_and_update();
        self.cfg.desktop_clipboard = enabled && rx.has_changed().is_ok();
        self.clipboard_rx = Some(rx);
        self
    }

    pub(super) fn clipboard_supported(&self) -> bool {
        !self.uses_legacy_protocol() || self.mod_caps.clipboard
    }

    pub(super) fn pch_supported(&self) -> bool {
        !self.uses_legacy_protocol() || self.mod_caps.pch
    }

    pub(super) fn clipboard_connected(&self) -> bool {
        self.app_connected && self.peer_connected && !self.closing && self.clipboard_supported()
    }

    pub(super) fn sync_clipboard(&mut self) {
        let connected = self.clipboard_connected();
        let grant = crate::clipboard::Grant(self.clipboard_rx.clone());
        if connected && self.cfg.desktop_clipboard && grant.active() {
            self.clipboard
                .get_or_insert_with(|| crate::clipboard::Bridge::new(grant));
        } else {
            // Also drops any update retained while the transport was congested.
            self.clipboard = None;
        }
    }

    pub(super) fn tick_clipboard(&mut self) -> anyhow::Result<()> {
        self.sync_clipboard();
        let channel = self.remote_switch_channel.or(self.local_switch_channel);
        let use_mod_bridge = self.uses_legacy_protocol() && self.mod_caps.clipboard;
        if let Some(bridge) = &mut self.clipboard {
            let send = |wire| match channel {
                Some(ch) => self.sender.try_send_ctrl(ch, wire),
                None => Ok(false),
            };
            if use_mod_bridge {
                bridge.flush_with(
                    |ev| {
                        make_event_message(event_types::DYNAMIC_COMMAND, &mod_bridge::encode_clip(ev))
                            .encode_to_vec()
                            .into()
                    },
                    send,
                )?;
            } else {
                bridge.flush(send)?;
            }
        }
        Ok(())
    }

    pub(super) fn sanitize_config_json(&self, contents: String) -> String {
        let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&contents) else {
            return contents;
        };
        if self.uses_legacy_protocol() {
            if let Some(game) = json.get_mut("game").and_then(|v| v.as_object_mut()) {
                game.insert("dpMode".into(), serde_json::json!(0));
                game.insert("bitDepth".into(), serde_json::json!(8));
                game.insert("bright".into(), serde_json::json!(1));
                game.insert("saturation".into(), serde_json::json!(1.0));
                game.insert("contrast".into(), serde_json::json!(1));
                game.insert("gamma".into(), serde_json::json!(1.0));
                game.insert("colorMode".into(), serde_json::json!("default"));
            }
            if let Some(connect) = json.get_mut("connect").and_then(|v| v.as_object_mut()) {
                connect.insert("autoKmReverseControl".into(), serde_json::json!(false));
            }
            if let Some(desktop) = json.get_mut("desktop").and_then(|v| v.as_object_mut()) {
                desktop.insert("clipboard".into(), serde_json::json!(false));
            }
            return json.to_string();
        }
        // An older queued picture-settings broadcast cannot re-enable sharing.
        if let Some(flag) = json.pointer_mut("/desktop/clipboard") {
            *flag = self
                .clipboard_rx
                .as_ref()
                .map_or(self.cfg.desktop_clipboard, |rx| *rx.borrow())
                .into();
            return json.to_string();
        }
        contents
    }

    pub fn with_rpc_first_dial(self, _rpc_first: bool) -> Self {
        self
    }

    pub fn with_tracking_cmd_tx(
        mut self,
        tracking_cmd_tx: broadcast::Sender<TrackingControlCmd>,
    ) -> Self {
        self.tracking_cmd_tx = Some(tracking_cmd_tx);
        self
    }

    pub(super) fn sync_displays_to_runtime(&mut self) {
        self.input.set_layout(&self.displays);
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard.desktop_peer().is_none_or(|p| p.session_id == self.session_id)
        {
            guard.displays = self.displays.clone();
            guard.displays_revision = guard.displays_revision.wrapping_add(1);
            guard.mark_changed();
        }
    }

    pub(super) async fn finish_add_virtual_display(&mut self, done: AddVirtualDisplayDone) -> anyhow::Result<()> {
        let resp = match done.res {
            Ok((vdisp, _node_id)) => {
                let (w, h) = vdisp
                    .current_resolution
                    .as_ref()
                    .map(|r| (r.width, r.height))
                    .unwrap_or((1920.0, 1080.0));
                let map_ev = PchWindowMapEvent {
                    container_id: vdisp.display_id.clone(),
                    display_id: vdisp.display_id.clone(),
                    delete: false,
                    desktop_origin_x: vdisp.origin_x,
                    desktop_origin_y: vdisp.origin_y,
                    desktop_width: w,
                    desktop_height: h,
                };
                self.displays = crate::desktop::virtual_display::merge_display_lists(std::mem::take(&mut self.displays), vec![vdisp.clone()]);
                self.sync_displays_to_runtime();
                push_runtime_log(
                    &self.status,
                    format!("Created virtual display: {}", vdisp.display_name),
                );
                if !self.uses_legacy_protocol() {
                    let _ = self
                        .send_switch_notify(event_types::PCH_WINDOW_MAP, &map_ev)
                        .await;
                }
                AddVirtualDisplayResponse {
                    request_id: done.request_id,
                    result: ok_result(),
                    display_info: Some(vdisp),
                }
            }
            Err(e) => {
                warn!(err = %e, "{}", crate::i18n::tr("AddVirtualDisplayRequest rejected or failed", "AddVirtualDisplayRequest 被拒绝或失败"));
                push_runtime_log(
                    &self.status,
                    crate::tr_fmt!("Virtual display creation cancelled/failed: {e}", "创建虚拟显示器已取消或失败: {e}"),
                );
                AddVirtualDisplayResponse {
                    request_id: done.request_id,
                    result: err_result(
                        -1,
                        format!("Virtual display creation cancelled/failed: {e}"),
                    ),
                    display_info: None,
                }
            }
        };
        self.reply_event(
            done.reply_req_id,
            done.channel,
            event_types::ADD_VIRTUAL_DISPLAY_RESP,
            &resp,
        )
        .await
    }

    pub(super) fn open_desktop_input(&mut self) {
        let mut input = VirtualInputDevice::try_open_with_touch(TouchConfig {
            enabled: self.cfg.touch_enabled,
            output: self.cfg.touch_output.clone(),
        });
        input.configure_desktop_input(self.cfg.desktop_input_tuning.as_ref(), self.cfg.back_button_key, self.calibration.clone());
        if let Some(policy) = self.cfg.cursor_policy {
            input.set_cursor_policy(policy);
        }
        input.set_layout(&self.displays);
        if self.cfg.desktop_touch {
            input.switch_touch_mode(true, &self.displays);
        }
        self.input = input;
        self.cursor_observer = CursorStyleObserver::try_open();
    }

    pub(super) fn alloc_req_id(&self) -> u32 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn alloc_channel(&mut self) -> anyhow::Result<u8> {
        for _ in 0..240 {
            let ch = self.next_channel;
            self.next_channel = if self.next_channel >= 240 {
                1
            } else {
                self.next_channel + 1
            };
            if ch != 0
                && !self.channel_roles.contains_key(&ch)
                && Some(ch) != self.local_switch_channel
            {
                return Ok(ch);
            }
        }
        Err(anyhow::anyhow!("no free dynamic channels available"))
    }

    pub(super) fn peer_name(&self) -> Option<&str> {
        self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())
    }

    pub(super) fn session_app_version(&self) -> String {
        self.cfg
            .reported_app_version_for_service(self.peer_name(), self.hmd_service_version.as_deref())
    }

    pub(super) fn session_protocol_profile(&self) -> ProtocolProfile {
        self.cfg
            .protocol_profile_for_service(self.peer_name(), self.hmd_service_version.as_deref())
    }

    /// Borrow `self.cfg` when its resolved version already matches the observed Channel 0
    /// `service_version`; otherwise return a session-scoped copy with that version applied
    /// so user preferences remain unchanged.
    pub(super) fn session_wire_cfg(&self) -> std::borrow::Cow<'_, ServerConfig> {
        let resolved = self.session_app_version();
        if resolved == self.cfg.reported_app_version(self.peer_name()) {
            std::borrow::Cow::Borrowed(&self.cfg)
        } else {
            let mut cfg = self.cfg.clone();
            cfg.app_version_name = Some(resolved);
            std::borrow::Cow::Owned(cfg)
        }
    }

    /// Tell the VR hub the headset model (controller pose offsets follow it).
    pub(super) fn sync_controller_model(&mut self) {
        if let Some(d) = &self.hmd_device_info {
            if self.tracking_focus() { self.vr_hub.set_hmd_device_name(&d.device_name); }
            let was_dp = self.cfg.dpvr_mode;
            let profile = self.session_protocol_profile();
            self.cfg.restrict_protocol_features_for(profile);
            if self.mod_caps.clipboard {
                self.cfg.desktop_clipboard = self
                    .clipboard_rx
                    .as_ref()
                    .is_some_and(|rx| *rx.borrow());
            }
            if self.mod_caps.pch {
                self.cfg.pch_enabled = self.user_pch_enabled;
            }
            if was_dp && !self.cfg.dpvr_mode && self.active_vr.is_none() { self.apply_cfg_to_vr_driver(); }
        }
    }

    pub(super) fn connection_type(&self) -> ConnectionType {
        if self.sender.is_usb() {
            ConnectionType::KConnectionUsb
        } else {
            ConnectionType::KConnectionTcp
        }
    }

    /// The selected or auto-resolved 10.x wire profile (not the headset model).
    pub(super) fn uses_legacy_protocol(&self) -> bool {
        !self.session_protocol_profile().modern()
    }

    /// PICO 4 Ultra (10.6.6) has no eye-tracking hardware, so eye-tracking capability/state
    /// must not be reported or enabled for it.
    pub(super) fn hmd_supports_face_tracking(&self) -> bool {
        device_supports_face_tracking(self.peer_name())
    }

    pub(super) fn hmd_supports_eye_tracking(&self) -> bool {
        device_supports_eye_tracking(self.peer_name())
    }

    pub(super) fn should_enable_eye_tracking(&self) -> bool {
        self.cfg.enable_eye_tracking && self.hmd_supports_eye_tracking()
    }

    /// Headsets running 10.6.6 (PICO 4 Ultra / A9210) whose `AADTModuleGLES` runs Fixed-AADT
    /// expansion (`PipeConfig[0] = 1` Curve 1 for `< 3000`, `3` Curve 2 for `>= 3000`) without
    /// eye-tracked ET-AADT support.
    pub(super) fn hmd_uses_fixed_aadt_only(&self) -> bool {
        self.session_wire_cfg().uses_fixed_aadt(self.peer_name())
    }
}
