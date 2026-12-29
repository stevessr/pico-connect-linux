use super::*;

impl PeerSession {
    pub(super) async fn handle_vr_event_stream(&mut self, _channel: u8, payload: Bytes) -> anyhow::Result<()> {
        if !self.app_connected || (self.active_vr.is_none() && self.active_desktop.is_empty()) { return Ok(()); }
        let mut em = std::mem::take(&mut self.decode_scratch.vr_event);
        em.clear();
        let decode_res = match decode_rpc(payload) {
            Ok(RpcMessage::Notify { body, .. }) => em.merge(body.as_ref()).map(|()| true),
            Ok(RpcMessage::Request(req)) => em.merge(req.body.as_slice()).map(|()| true),
            Ok(_) => Ok(false),
            Err(e) => {
                self.decode_scratch.vr_event = em;
                return Err(e.into());
            }
        };
        let has_event = match decode_res {
            Ok(v) => v,
            Err(e) => {
                self.decode_scratch.vr_event = em;
                return Err(e.into());
            }
        };
        if has_event {
            self.dispatch_vr_event_message(&em);
        }
        self.decode_scratch.vr_event = em;
        Ok(())
    }

    pub(super) fn record_motion_tracker_locations_throttled(
        &mut self,
        ev: &crate::proto::ps_rpc::LocateMotionTrackerData,
    ) {
        let now = Instant::now();
        if self
            .last_motion_tracker_ui_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < Duration::from_millis(100))
        {
            return;
        }
        let mut updated = false;
        self.record_telemetry_if(|st| {
            let before = st.motion_tracker_locations.len();
            st.record_tracker_locations(ev);
            updated = st.motion_tracker_locations.len() != before
                || !st.motion_tracker_locations.is_empty();
            updated
        });
        if updated {
            self.last_motion_tracker_ui_at = Some(now);
        }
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
                let mut ev = std::mem::take(&mut self.decode_scratch.vr_motion_tracker);
                ev.clear();
                if ev.merge(em.contents.as_slice()).is_ok() {
                    // Throttle GUI RuntimeState clones and state_revision bumps to <=10 Hz;
                    // the live SteamVR hub below still receives every sample.
                    self.record_motion_tracker_locations_throttled(&ev);
                    if self.app_connected && self.cfg.enable_body_tracking && self.active_vr.is_some() { self.vr_hub.on_motion_tracker_locations(&ev); }
                }
                self.decode_scratch.vr_motion_tracker = ev;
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
                self.decode_scratch.vr_pose.clear();
                if self.decode_scratch.vr_pose.merge(em.contents.as_slice()).is_ok() {
                    self.vr_hub.on_device_pose(&self.decode_scratch.vr_pose);
                }
            }
            event_types::VIEW_LOCATIONS => {
                self.decode_scratch.vr_view_locations.clear();
                if self.decode_scratch.vr_view_locations.merge(em.contents.as_slice()).is_ok() {
                    self.vr_hub.on_view_locations(&self.decode_scratch.vr_view_locations);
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
                if self.hmd_supports_face_tracking() {
                    self.decode_scratch.vr_face.clear();
                    if self.decode_scratch.vr_face.merge(em.contents.as_slice()).is_ok() {
                        self.vr_hub.on_face_tracking(&self.decode_scratch.vr_face);
                    }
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
                self.decode_scratch.vr_hand.clear();
                if self.decode_scratch.vr_hand.merge(em.contents.as_slice()).is_ok() {
                    self.vr_hub.on_hand_tracking(&self.decode_scratch.vr_hand);
                }
            }
            event_types::BODY_JOINT_LOCATIONS => {
                self.decode_scratch.vr_body.clear();
                if self.decode_scratch.vr_body.merge(em.contents.as_slice()).is_ok() {
                    self.vr_hub.on_body_tracking(&self.decode_scratch.vr_body);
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
