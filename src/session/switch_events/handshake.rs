use super::super::*;

impl PeerSession {
    pub(super) async fn handle_handshake_switch_event(
        &mut self,
        etype: &str,
        em: &EventMessage,
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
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
            _ => {}
        }
        Ok(())
    }
}
