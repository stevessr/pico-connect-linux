use super::*;

impl PeerSession {
    pub(super) async fn handle_vr_event_stream(&mut self, _channel: u8, payload: Bytes) -> anyhow::Result<()> {
        if !self.app_connected || (self.active_vr.is_none() && self.active_desktop.is_empty()) {
            return Ok(());
        }
        let body = match decode_rpc_borrowed(&payload)? {
            BorrowedRpcMessage::Notify { body, .. } => body,
            BorrowedRpcMessage::Request { body, .. } => body,
            _ => return Ok(()),
        };
        let em = decode_event_message_borrowed(body)?;
        self.dispatch_vr_event_contents(em.event_type, em.contents);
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

    #[cfg(test)]
    pub(super) fn dispatch_vr_event_message(&mut self, em: &EventMessage) {
        self.dispatch_vr_event_contents(&em.event_type, &em.contents);
    }

    pub(super) fn dispatch_vr_event_contents(&mut self, event_type: &[u8], contents: &[u8]) {
        let raw_etype = String::from_utf8_lossy(event_type);
        let etype = raw_etype.rsplit('.').next().unwrap_or(raw_etype.as_ref());
        match etype {
            _ if !self.tracking_focus() && etype != event_types::CONTROLLER_BUTTON => return,
            // Descriptor-backed optional messages: consume if received, but do
            // not initiate a request on an unverified headset channel.
            event_types::MOTION_TRACKER_INVENTORY => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionConnectState::decode(contents) {
                    self.record_telemetry(|st| st.record_tracker_inventory(ev));
                }
            }
            event_types::MOTION_TRACKER_POWER_KEY => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerPowerKeyEvent::decode(contents) {
                    self.record_telemetry(|st| st.record_tracker_power_key(ev.tracker_id, ev.is_long_click));
                }
            }
            event_types::REQUEST_MOTION_TRACKER_COMPLETE => {
                if let Ok(ev) = crate::proto::ps_rpc::RequestMotionTrackerCompleteEvent::decode(contents) {
                    // SDK completion is distinct from connected state. Never infer that every granted ID is online.
                    if ev.tracker_ids.len() <= 64 {
                        self.record_telemetry(|st| st.motion_tracker_request = Some(ev));
                    }
                }
            }
            event_types::LOCATE_MOTION_TRACKER_DATA => {
                let mut ev = std::mem::take(&mut self.decode_scratch.vr_motion_tracker);
                ev.clear();
                if ev.merge(contents).is_ok() {
                    // Throttle GUI RuntimeState clones and state_revision bumps to <=10 Hz;
                    // the live SteamVR hub below still receives every sample.
                    self.record_motion_tracker_locations_throttled(&ev);
                    if self.app_connected && self.cfg.enable_body_tracking && self.active_vr.is_some() { self.vr_hub.on_motion_tracker_locations(&ev); }
                }
                self.decode_scratch.vr_motion_tracker = ev;
            }
            event_types::MOTION_TRACKER_CONNECTION_STATE => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerConnectionStateChangedEvent::decode(contents) {
                    self.record_telemetry(|st| st.record_tracker_connection(ev.tracker_id, ev.state));
                    if self.app_connected { self.vr_hub.on_motion_tracker_connection(ev.tracker_id, ev.state); }
                }
            }
            event_types::UPDATE_STREAMING_STATISTICS => {
                if let Ok(ev) = UpdateStreamingStatisticsEvent::decode(contents) {
                    self.record_telemetry(|st| st.stream_telemetry = Some((Instant::now(), ev)));
                }
            }
            event_types::UPDATE_DESKTOP_STREAMING_STATISTICS => {
                if let Ok(ev) = UpdateDesktopStreamingStatisticsEvent::decode(contents) {
                    self.record_desktop_telemetry(|st| st.desktop_telemetry = Some((Instant::now(), ev)));
                }
            }
            event_types::DEVICE_POSE => {
                self.decode_scratch.vr_pose.clear();
                if self.decode_scratch.vr_pose.merge(contents).is_ok() {
                    self.vr_hub.on_device_pose(&self.decode_scratch.vr_pose);
                }
            }
            event_types::VIEW_LOCATIONS => {
                self.decode_scratch.vr_view_locations.clear();
                if self.decode_scratch.vr_view_locations.merge(contents).is_ok() {
                    self.vr_hub.on_view_locations(&self.decode_scratch.vr_view_locations);
                }
            }
            event_types::CONTROLLER_BUTTON => {
                if let Ok(ev) = ControllerButtonEvent::decode(contents) {
                    if self.tracking_focus() { self.vr_hub.on_controller_button(&ev); }
                    // Outside VR and PCH, thumbsticks scroll the streamed desktop.
                    self.dispatch_desktop_controller(&ev, true);
                }
            }
            event_types::CONTROLLER_STATE => {
                if let Ok(ev) = ControllerStateEvent::decode(contents) {
                    self.vr_hub.on_controller_state(&ev);
                }
            }
            event_types::FOV_CHANGED => {
                if let Ok(ev) = FovChangedEvent::decode(contents) {
                    self.vr_hub.on_fov_changed(&ev);
                }
            }
            event_types::IPD_CHANGED => {
                if let Ok(ev) = IpdChangedEvent::decode(contents) {
                    self.vr_hub.on_ipd_changed(&ev);
                }
            }
            event_types::DEVICE_BATTERY_VOLUMES => {
                if let Ok(ev) = DeviceBatteryVolumesEvent::decode(contents) {
                    self.vr_hub.on_battery_volumes(&ev);
                }
            }
            event_types::FACIAL_SIMULATION_DATA => {
                if self.hmd_supports_face_tracking() {
                    self.decode_scratch.vr_face.clear();
                    if self.decode_scratch.vr_face.merge(contents).is_ok() {
                        self.vr_hub.on_face_tracking(&self.decode_scratch.vr_face);
                    }
                }
            }
            event_types::EYE_TRACKING_DATA => {
                if self.hmd_supports_eye_tracking()
                    && let Ok(ev) = EyeTrackingDataEvent::decode(contents)
                {
                    self.vr_hub.on_eye_tracking(&ev);
                }
            }
            event_types::HAND_TRACKING_DATA => {
                // Preserve inner `joint_locations` / `joint_velocities` Vec capacities across 90 Hz frames.
                let mut pool = std::mem::take(&mut self.decode_scratch.vr_hand.hand_joints);
                let mut used = 0usize;
                let mut ok = true;
                let mut cur = contents;
                while !cur.is_empty() {
                    let Ok((tag, wire_type)) = prost::encoding::decode_key(&mut cur) else {
                        ok = false;
                        break;
                    };
                    if tag == 1 && wire_type == prost::encoding::WireType::LengthDelimited {
                        let Ok(len) = prost::encoding::decode_varint(&mut cur) else {
                            ok = false;
                            break;
                        };
                        let len = len as usize;
                        if len > cur.len() {
                            ok = false;
                            break;
                        }
                        let (item, rest) = cur.split_at(len);
                        cur = rest;
                        if used >= pool.len() {
                            pool.push(crate::proto::ps_rpc::HandJointLocations::default());
                        }
                        let slot = &mut pool[used];
                        slot.side_type = 0;
                        slot.timestamp_ns = 0;
                        slot.is_active = false;
                        slot.joint_locations.clear();
                        slot.joint_velocities.clear();
                        slot.aim_state = None;
                        slot.interaction_state = None;
                        if slot.merge(item).is_err() {
                            ok = false;
                            break;
                        }
                        used += 1;
                    } else if prost::encoding::skip_field(
                        wire_type,
                        tag,
                        &mut cur,
                        prost::encoding::DecodeContext::default(),
                    )
                    .is_err()
                    {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let mut excess = pool.split_off(used);
                    self.decode_scratch.vr_hand.hand_joints = pool;
                    self.vr_hub.on_hand_tracking(&self.decode_scratch.vr_hand);
                    // Put unused slots back so a brief 1-hand frame does not free the other hand's Vecs.
                    self.decode_scratch.vr_hand.hand_joints.append(&mut excess);
                } else {
                    self.decode_scratch.vr_hand.hand_joints = pool;
                    self.decode_scratch.vr_hand.clear();
                    if self.decode_scratch.vr_hand.merge(contents).is_ok() {
                        self.vr_hub.on_hand_tracking(&self.decode_scratch.vr_hand);
                    }
                }
            }
            event_types::BODY_JOINT_LOCATIONS => {
                self.decode_scratch.vr_body.clear();
                if self.decode_scratch.vr_body.merge(contents).is_ok() {
                    self.vr_hub.on_body_tracking(&self.decode_scratch.vr_body);
                }
            }
            event_types::UPDATE_BODY_TRACKER_STATE => {
                if let Ok(ev) = UpdateBodyTrackerStateEvent::decode(contents) {
                    self.vr_hub.on_body_tracker_state(&ev);
                }
            }
            event_types::UPDATE_BODY_TRACKING_STATE => {
                if let Ok(ev) = UpdateBodyTrackingStateEvent::decode(contents) {
                    self.vr_hub.on_body_tracking_state(&ev);
                }
            }
            event_types::DEVICE_TRACKING_ORIGIN => {
                if let Ok(ev) = DeviceTrackingOriginEvent::decode(contents) {
                    self.vr_hub.on_tracking_origin(&ev);
                }
            }
            event_types::UPDATE_LOCAL_SPACE_HEIGHT => {
                if let Ok(ev) = UpdateLocalSpaceHeightEvent::decode(contents) {
                    self.vr_hub.on_local_space_height(&ev);
                }
            }
            event_types::DEVICE_POSE_ADJUSTMENT => {
                if let Ok(ev) = DevicePoseAdjustmentEvent::decode(contents) {
                    self.vr_hub.on_device_pose_adjustment(&ev);
                }
            }
            other => {
                trace!(event_type = %other, "{}", crate::i18n::tr("VR EventStream event", "VR EventStream 事件"));
            }
        }
    }
}
