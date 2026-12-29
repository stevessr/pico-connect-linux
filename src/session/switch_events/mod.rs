use super::*;

mod desktop;
mod handshake;
mod input_pch;
mod steamvr;
mod telemetry;

// Reply with the request's own wire type and ID. A busy stream is not a
// failed handshake; the other client can still use the independent role.
macro_rules! require_control {
    ($self:expr, $reply_req_id:expr, $channel:expr, $role:ident, $req:expr, $event:ident, $response:ident) => {
        if !$self.try_control(Control::$role) {
            let message = if Control::$role == Control::SteamVr {
                crate::i18n::tr("SteamVR control unavailable", "SteamVR 已被占用或尚未连接")
            } else {
                crate::i18n::tr("Desktop control unavailable", "桌面已被占用或尚未连接")
            };
            push_runtime_log(&$self.status, format!("{} ({})", message, $self.sender.peer_addr()));
            return $self.reply_event($reply_req_id, $channel, event_types::$event, &$response {
                request_id: $req.request_id,
                result: err_result(-1, message),
                ..Default::default()
            }).await;
        }
    };
}
pub(super) use require_control;

impl PeerSession {
    pub(super) async fn handle_switch_channel(&mut self, channel: u8, payload: Bytes) -> anyhow::Result<()> {
        // Official PICO Connect v20.6.7 `SwitchConnectionManager::NotifyReceiveData` carries
        // RAW serialized `ps_rpc::EventMessage` directly in the switch channel payload (protobuf
        // field tags 0x08 / 0x12 / 0x1A; no `ps_rpc::Rpc` 0x20C9 / 0x30 / 0x40 framing).
        // CRITICAL: keep trying this BEFORE `decode_rpc_borrowed(&payload)` because `0x12`/`0x1A`
        // share high nibble `1` with `Raw`.
        if matches!(payload.first(), Some(0x08 | 0x12 | 0x1A))
            && let Ok(em) = decode_event_message_borrowed(&payload)
            && !em.event_type.is_empty()
            && em
                .event_type
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_')
        {
            debug!(
                channel,
                event_type = %String::from_utf8_lossy(em.event_type),
                len = em.contents.len(),
                "{}", crate::i18n::tr("received raw EventMessage on PICOConnect switch channel", "在 PICOConnect Switch 通道收到原始 EventMessage")
            );
            return self.handle_pico_connect_event_borrowed(em, None, channel).await;
        }

        // Fallback for legacy/test EventServer-framed switch packets (`0x20C9` / 0x30 / 0x40).
        match decode_rpc_borrowed(&payload)? {
            BorrowedRpcMessage::Notify { cmd_id, body } if cmd_id == event_cmd::NOTIFY_EVENT => {
                let em = decode_event_message_borrowed(body)?;
                self.handle_pico_connect_event_borrowed(em, None, channel).await
            }
            BorrowedRpcMessage::Request {
                cmd_id,
                request_id,
                body,
            } if cmd_id == event_cmd::REQUEST_EVENT => {
                let em = decode_event_message_borrowed(body)?;
                self.handle_pico_connect_event_borrowed(em, Some(request_id), channel)
                    .await
            }
            BorrowedRpcMessage::Response {
                request_id,
                error_code,
                body,
            } => {
                trace!(
                    req_id = request_id,
                    err = error_code,
                    "{}", crate::i18n::tr("switch RPC response", "Switch 通道 RPC 响应")
                );
                if let Ok(em) = decode_event_message_borrowed(body)
                    && !em.event_type.is_empty()
                {
                    let _ = self.handle_pico_connect_event_borrowed(em, None, channel).await;
                }
                Ok(())
            }
            _ => Ok(()),
        }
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
            let wire = encode_event_message_into(&mut self.tx_slab, event_type, msg);
            self.sender.send(tx_ch, wire).await
        }
    }

    pub(super) async fn handle_pico_connect_event(
        &mut self,
        em: EventMessage,
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
        self.handle_pico_connect_event_ref(&em, reply_req_id, channel)
            .await
    }

    pub(super) async fn handle_pico_connect_event_ref(
        &mut self,
        em: &EventMessage,
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
        self.handle_pico_connect_event_borrowed(
            BorrowedEventMessage {
                event_id: em.event_id,
                event_type: &em.event_type,
                contents: &em.contents,
            },
            reply_req_id,
            channel,
        )
        .await
    }

    pub(super) async fn handle_pico_connect_event_borrowed(
        &mut self,
        em: BorrowedEventMessage<'_>,
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
        let raw_etype = String::from_utf8_lossy(em.event_type);
        let etype = raw_etype.rsplit('.').next().unwrap_or(raw_etype.as_ref());
        let result = self
            .dispatch_switch_event_contents(etype, em.contents, reply_req_id, channel)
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

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) async fn dispatch_switch_event(
        &mut self,
        etype: &str,
        em: &EventMessage,
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
        self.dispatch_switch_event_contents(etype, &em.contents, reply_req_id, channel)
            .await
    }

    pub(super) async fn dispatch_switch_event_contents(
        &mut self,
        etype: &str,
        contents: &[u8],
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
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
            event_types::APPLY_CONNECT_PERMISSION_REQ
            | event_types::CONNECT_TO_EXTERNAL_DEVICE_REQ
            | event_types::DISCONNECT_FROM_PEER_DEVICE_REQ => {
                self.handle_handshake_switch_event(etype, contents, reply_req_id, channel)
                    .await?;
            }
            event_types::START_DISPLAY_DETECT_REQ
            | event_types::STOP_DISPLAY_DETECT_REQ
            | event_types::LAUNCH_DISPLAY_REQ
            | event_types::ADD_VIRTUAL_DISPLAY_REQ
            | event_types::CLOSE_DISPLAY_REQ
            | event_types::SET_DISPLAY_RESOLUTION_REQ
            | event_types::START_DISPLAY_STREAMING_REQ
            | event_types::CHANGE_DISPLAY_STREAMING_PARAM_REQ
            | event_types::STOP_DISPLAY_STREAMING_REQ
            | event_types::SET_PRIVACY_MODE_REQ => {
                self.handle_desktop_switch_event(etype, contents, reply_req_id, channel)
                    .await?;
            }
            event_types::MOTION_EVENT
            | event_types::MULTI_MOTION_EVENT
            | event_types::MULTIPLE_TOUCH_EVENT
            | event_types::TOGGLE_VIRTUAL_KEYBOARD
            | event_types::INPUT_DEVICE_EVENT
            | event_types::XR_SHELL_INPUT_BUTTON
            | event_types::CLIPBOARD_UPDATE
            | event_types::CHANGE_DISPLAY_WINDOW_LAYOUT
            | event_types::PCH_ENABLE
            | event_types::PCH_ACTIVE
            | event_types::PCH_REQUEST
            | event_types::PCH_WINDOW_MAP => {
                self.handle_input_pch_switch_event(etype, contents).await?;
            }
            event_types::OPERATE_GAME_ENV_CHECK
            | event_types::GET_STEAMVR_STATE_REQ
            | event_types::LAUNCH_STEAMVR_REQ
            | event_types::INITIALIZE_STEAMVR_DRIVER_REQ
            | event_types::START_STEAMVR_DRIVER_REQ
            | event_types::STOP_STEAMVR_DRIVER_REQ
            | event_types::START_STEAMVR_STREAMING_REQ
            | event_types::STOP_STEAMVR_STREAMING_REQ
            | event_types::CHANGE_FRAME_RATE
            | event_types::CHANGE_HALF_FRAME_RATE_FLAG => {
                self.handle_steamvr_switch_event(etype, contents, reply_req_id, channel)
                    .await?;
            }
            event_types::SET_STREAMING_SESSION_PARAM_RESP
            | event_types::CHANGE_CONFIG
            | event_types::DYNAMIC_COMMAND
            | event_types::UPDATE_BODY_TRACKER_STATE
            | event_types::UPDATE_BODY_TRACKING_STATE
            | event_types::UPDATE_PERFORMANCE_PANEL_STATE
            | event_types::DESKTOP_STREAMING_HMD
            | event_types::MOTION_TRACKER_INVENTORY
            | event_types::MOTION_TRACKER_POWER_KEY
            | event_types::REQUEST_MOTION_TRACKER_COMPLETE
            | event_types::LOCATE_MOTION_TRACKER_DATA
            | event_types::MOTION_TRACKER_CONNECTION_STATE
            | event_types::UPDATE_STREAMING_STATISTICS
            | event_types::UPDATE_DESKTOP_STREAMING_STATISTICS
            | event_types::DEVICE_BATTERY_VOLUMES
            | event_types::DEVICE_POSE
            | event_types::CONTROLLER_STATE
            | event_types::CONTROLLER_BUTTON
            | event_types::CHANGE_AUDIO_PAUSE_STATE
            | event_types::CHANGE_AUDIO_STREAM_PARAM => {
                self.handle_telemetry_switch_event(etype, contents).await?;
            }
            other => {
                debug!(event_type = %other, len = contents.len(), "{}", crate::i18n::tr("unhandled PICOConnect switch event", "未处理的 PICOConnect 开关事件"));
            }
        }
        Ok(())
    }
}
