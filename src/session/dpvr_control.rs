use super::*;

impl PeerSession {
    /// Take the PICO DP connector away from the KDE desktop so `driver_pico_linux.so` can lease
    /// it and drive the DP-VR timing (official: `ApplyLocalDpModeToDirectMode`).
    pub(super) async fn release_dp_output_for_vr(&mut self) {
        // Test switch: keep KWin driving the PICO DP output during DP-VR (no lease), to compare the
        // HMD's DP-VR capture of KWin's signal vs. the driver's Vulkan/DRM-lease signal.
        if crate::vr::steamvr_bridge::pico_data_dir()
            .join("dp-no-release")
            .exists()
        {
            warn!(
                "{}",
                crate::i18n::tr("dp-no-release flag present: leaving PICO DP output to KDE during DP-VR (test mode)", "存在 dp-no-release 标志：DP-VR 期间将 PICO DP 输出保留给 KDE（测试模式）")
            );
            return;
        }
        // The HMD suspends its DP-in link while a USB session connects (`closeDPLink`) and only
        // brings it back a few seconds after it is told `dpMode`, at which point KWin re-enables
        // DP-1 as a desktop monitor. Keep watching for a while and take it away from KDE as soon
        // as it (re)appears, so the driver can lease it.
        DPVR_OUTPUT_OWNER.store(self.session_id, Ordering::Release);
        self.dp_watch_stop.store(true, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        self.dp_watch_stop = Arc::clone(&stop);
        let released = Arc::clone(&self.dp_output_released);
        let status = self.status.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while !stop.load(Ordering::Relaxed) && tokio::time::Instant::now() < deadline {
                match tokio::task::spawn_blocking(|| set_pico_hmd_outputs_enabled(false, || false))
                    .await
                {
                    Ok(Ok(changed)) if !changed.is_empty() => {
                        released.store(true, Ordering::Relaxed);
                        info!(outputs = ?changed, "{}", crate::i18n::tr("released PICO DP output from KDE desktop for DP-VR lease", "已从 KDE 桌面释放 PICO DP 输出以用于 DP-VR 独占"));
                        push_runtime_log(
                            &status,
                            format!(
                                "DP-VR: disabled {} in KDE so SteamVR can lease it",
                                changed.join(", ")
                            ),
                        );
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => debug!("{}", crate::tr_fmt!("PICO DP output release check failed: {e}", "检查 PICO DP 输出释放状态失败：{e}")),
                    Err(e) => warn!(err = %e, "{}", crate::i18n::tr("release PICO DP output task failed", "释放 PICO DP 输出任务失败")),
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
    }

    /// Give the PICO DP connector back to the KDE desktop (DP desktop mode) if this session took it.
    pub(super) async fn restore_dp_output(&mut self) {
        self.dp_watch_stop.store(true, Ordering::Relaxed);
        release_dpvr_output_owner(self.session_id);
        if !self.dp_output_released.swap(false, Ordering::Relaxed) {
            return;
        }
        // Another session (e.g. the one that replaced this one) may already be using the output
        // for DP-VR; enabling it in KDE would revoke that session's lease.
        match tokio::task::spawn_blocking(|| set_pico_hmd_outputs_enabled(true, dpvr_output_held))
            .await
        {
            Ok(Ok(changed)) => {
                info!(outputs = ?changed, "{}", crate::i18n::tr("restored PICO DP output to KDE desktop", "已将 PICO DP 输出恢复到 KDE 桌面"));
            }
            Ok(Err(e)) => warn!(err = %e, "{}", crate::i18n::tr("failed to restore PICO DP output", "恢复 PICO DP 输出失败")),
            Err(e) => warn!(err = %e, "{}", crate::i18n::tr("restore PICO DP output task failed", "恢复 PICO DP 输出任务失败")),
        }
    }

    pub(super) async fn dpvr_step(&mut self) {
        let Some(sw) = self.dpvr_switch.as_mut() else {
            return;
        };
        let report = self.vr_hub.dp_driver_status();
        let manual = self.vr_hub.take_dp_reconnect_request();
        if manual {
            info!(?report, "{}", crate::i18n::tr("DP reconnect requested from the GUI", "GUI 请求重新连接 DP"));
        }
        match sw.step(Instant::now(), report, manual) {
            DpvrAction::None => {}
            DpvrAction::Announce => {
                info!(?report, "{}", crate::i18n::tr("PC DP output ready; switching the HMD to DP-VR", "电脑 DP 输出已就绪，正在将头显切换到 DP-VR"));
                self.dp_announced = false;
                self.announce_dp_mode(true).await;
                self.resend_dpvr_session_param().await;
            }
            DpvrAction::RelinkAndAnnounce => {
                info!(
                    ?report,
                    "{}", crate::i18n::tr("PC DP output ready; restarting it and switching the HMD to DP-VR", "电脑 DP 输出已就绪，正在重启输出并将头显切换到 DP-VR")
                );
                self.vr_hub.request_dp_relink();
                self.dp_announced = false;
                self.announce_dp_mode(true).await;
                self.resend_dpvr_session_param().await;
            }
            DpvrAction::Withdraw => {
                warn!(
                    ?report,
                    "{}", crate::i18n::tr("DP connector still lacks the DP-VR mode; re-announcing the DP mode to the HMD", "DP 接口仍未提供 DP-VR 模式，正在重新向头显通告 DP 模式")
                );
                push_runtime_log(
                    &self.status,
                    "DP-VR: HMD did not switch its DP input; re-announcing DP mode".to_string(),
                );
                self.announce_dp_mode(false).await;
            }
            DpvrAction::Relink => {
                info!(
                    ?report,
                    "{}", crate::i18n::tr("restarting the DP output so the HMD sees a fresh link start", "正在重启 DP 输出以便头显检测到新链路")
                );
                push_runtime_log(&self.status, "DP-VR: restarting the DP output".to_string());
                self.vr_hub.request_dp_relink();
            }
        }
    }

    /// Tell the HMD the current DP mode via `UpdateDeviceStateEvent` (it then re-muxes its DP-in).
    pub(super) async fn announce_dp_mode(&mut self, announce: bool) {
        if !self.app_connected || self.dp_announced == announce {
            return;
        }
        self.dp_announced = announce;
        let ev = UpdateDeviceStateEvent {
            hmd_device_info: self.hmd_device_info.clone(),
            external_device_info: Some(self.cfg.local_device_info()),
            connection_type: self.connection_type() as i32,
            state_type: PicoConnectStateType::KPicoConnectStateConnected as i32,
            config_json_string: self.session_wire_cfg().connection_config_json_for(announce, self.peer_name()),
        };
        match self
            .send_switch_notify(event_types::UPDATE_DEVICE_STATE, &ev)
            .await
        {
            Ok(()) => debug!(
                dp_mode = if announce {
                    self.cfg.effective_dp_mode()
                } else {
                    0
                },
                "{}",
                crate::i18n::tr("announced DP mode to HMD via UpdateDeviceStateEvent", "已通过 UpdateDeviceStateEvent 向头显通告 DP 模式")
            ),
            Err(e) => warn!(err = %e, "{}", crate::i18n::tr("failed sending UpdateDeviceStateEvent (DP mode)", "发送 UpdateDeviceStateEvent (DP 模式) 失败")),
        }
    }

    /// Re-send the DP-VR `SetStreamingSessionParamRequest` (the HMD answers `Invalid Param`
    /// until it receives the DP-VR signal from the leased connector).
    pub(super) async fn resend_dpvr_session_param(&mut self) {
        if self.active_vr.is_none() || !self.cfg.dpvr_mode {
            return;
        }
        let Some((content_type, session_param)) = self.dpvr_session_param.clone() else {
            return;
        };
        let set_req = SetStreamingSessionParamRequest {
            request_id: Uuid::new_v4().to_string().into_bytes(),
            content_type,
            session_param: Some(session_param),
            config_json: self.session_wire_cfg().default_game_config_json_for(self.peer_name()).into_bytes(),
            audio_config: Vec::new(),
        };
        debug!(
            attempt = self.dpvr_param_retries,
            "{}",
            crate::i18n::tr("re-sending DP-VR SetStreamingSessionParamRequest", "正在重发 DP-VR SetStreamingSessionParamRequest")
        );
        if let Err(e) = self
            .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
            .await
        {
            warn!(err = %e, "{}", crate::i18n::tr("failed re-sending DP-VR SetStreamingSessionParamRequest", "重发 DP-VR SetStreamingSessionParamRequest 失败"));
        }
    }
}
