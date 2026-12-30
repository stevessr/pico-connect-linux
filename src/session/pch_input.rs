use super::*;

impl PeerSession {
    pub(super) async fn send_pch_request_wire(&mut self, req: &PchRequestEvent) -> anyhow::Result<()> {
        if self.uses_legacy_protocol() && self.mod_caps.pch {
            let cmd = mod_bridge::encode_pch_request(req);
            self.send_switch_notify(event_types::DYNAMIC_COMMAND, &cmd)
                .await
        } else {
            self.send_switch_notify(event_types::PCH_REQUEST, req).await
        }
    }

    pub(super) async fn handle_pch_active(
        &mut self,
        active: bool,
        show_cursor: bool,
    ) -> anyhow::Result<()> {
        debug!(
            active,
            show_cursor,
            pch_requested_by_pc = self.pch_requested_by_pc,
            "{}",
            crate::i18n::tr("HMD PCHActiveEvent", "收到头显 PCHActiveEvent")
        );
        if active {
            if self.pch_requested_by_pc {
                let target = self.pending_pch_activation.as_ref().map(|p| p.display_id);
                let waited_ms = if let Some(pending) = &self.pending_pch_activation {
                    let now = tokio::time::Instant::now();
                    if now >= pending.deadline || !self.pch_display_is_visible(pending.display_id) {
                        self.force_release_pch_to_pc().await;
                        return Ok(());
                    }
                    Some(pch_confirm_wait(pending.deadline, now).as_millis() as u64)
                } else {
                    None
                };

                // Modded 10.6.6 does not expect a PCHActiveEvent bounce.
                if !(self.uses_legacy_protocol() && self.mod_caps.pch) {
                    let confirm = PchActiveEvent {
                        active: true,
                        show_cursor: false,
                    };
                    self.send_switch_notify(event_types::PCH_ACTIVE, &confirm)
                        .await?;
                }

                if let Some(waited_ms) = waited_ms {
                    self.pending_pch_activation = None;
                    self.pch_active_display = target;
                    self.pch_activated_at = Some(Instant::now());
                    if let Some(st) = &self.status
                        && let Ok(mut guard) = st.write()
                    {
                        if !guard.pch_active {
                            guard.pch_active = true;
                            guard.mark_changed();
                        }
                    }
                    info!(waited_ms, "confirmed PCH activation");
                }
            } else {
                // Reset unsolicited or late PREPARE messages so the headset
                // can accept the next PCHRequestEvent(active=true).
                let main_display_id = self.primary_pch_display().unwrap_or(1);
                let reset_req = PchRequestEvent {
                    cursor_screen_object_id: main_display_id,
                    mouse_position_x: self.input.pad_x(&main_display_id.to_string(), 0.5),
                    mouse_position_y: 0.5,
                    active: false,
                };
                let _ = self.send_pch_request_wire(&reset_req).await;
                debug!("{}", crate::i18n::tr("reset unsolicited HMD PCH PREPARE state to INACTIVE", "已将头显主动发起的 PCH PREPARE 状态重置为 INACTIVE"));
            }
        } else {
            // HMD exited reverse control (e.g. cursor moved back onto a PC desktop window!)
            self.pch_keyboard_releasing |=
                self.pch_requested_by_pc && self.tracking_cmd_tx.is_some();
            self.pch_requested_by_pc = false;
            self.pch_activated_at = None;
            self.cancel_pending_pch_activation();
            self.pch_left_pc_window = false;
            if let Some(st) = &self.status
                && let Ok(mut guard) = st.write()
            {
                guard.pch_active = false;
            }
            if let Some(tx) = &self.tracking_cmd_tx {
                let _ = tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
            }
        }
        Ok(())
    }

    pub(super) fn cancel_pending_pch_activation(&mut self) {
        if self.pending_pch_activation.take().is_some() {
            // The headset ACK carries no request or display ID. Give it a confirmation
            // window to arrive while there is no new handover it could be mistaken for.
            self.pch_retry_after = Some(tokio::time::Instant::now() + PCH_CONFIRM_TIMEOUT);
        }
    }

    /// Unconditionally return PCH mouse/keyboard control back to the Linux desktop
    /// (e.g. before a KDE Wayland portal dialog pops up so the user can interact with it).
    pub(super) async fn force_release_pch_to_pc(&mut self) {
        let was_active = self.pch_requested_by_pc;
        self.pch_keyboard_releasing |= was_active && self.tracking_cmd_tx.is_some();
        self.pch_requested_by_pc = false;
        self.pch_activated_at = None;
        self.cancel_pending_pch_activation();
        self.pch_left_pc_window = false;
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            if guard.pch_active {
                guard.pch_active = false;
                guard.mark_changed();
            }
        }
        if was_active {
            let main_display_id = self.primary_pch_display().unwrap_or(1);
            let req_ev = PchRequestEvent {
                cursor_screen_object_id: main_display_id,
                mouse_position_x: self.input.pad_x(&main_display_id.to_string(), 0.5),
                mouse_position_y: 0.5,
                active: false,
            };
            let _ = self.send_pch_request_wire(&req_ev).await;
        }
        if let Some(tx) = &self.tracking_cmd_tx {
            let _ = tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
        }
        info!(
            was_active,
            "{}",
            crate::i18n::tr("forced PCH cursor release back to Linux desktop for portal dialog", "已强制将 PCH 光标释放回 Linux 桌面以响应门户弹窗")
        );
    }

    pub(super) fn release_pch_on_disconnect(&mut self) {
        self.screen_keyboard.close_owned();
        self.pch_keyboard_pending.clear();
        self.keyboard_sources.clear();
        self.pch_keyboard_releasing = false;
        self.input.release_buttons();
        self.input.release_headset_keys();
        self.pch_retry_after = None;
        if self.pch_requested_by_pc {
            self.pch_requested_by_pc = false;
            self.pch_activated_at = None;
            self.pending_pch_activation = None;
            self.pch_left_pc_window = false;
            if let Some(st) = &self.status
                && let Ok(mut guard) = st.write()
            {
                guard.pch_active = false;
            }
            if let Some(tx) = &self.tracking_cmd_tx {
                let _ = tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
            }
        }
    }

    /// Tell the headset to drop its PC-side virtual input device.
    ///
    /// The headset's `ps_engine::UInputDevice::ProcessEvent` closes its `/dev/uinput`
    /// device when it receives `kInputDeviceNone`, which releases every key and button
    /// that is still held. The official client does the same from
    /// `DesktopActivity.resetPcKeyboard()`. Without this, keys or buttons that were
    /// still down when PCH ended stay pressed on the headset.
    pub(super) async fn release_hmd_input_device(&mut self) {
        let ev = InputDeviceEvent {
            r#type: InputDeviceType::KInputDeviceNone as i32,
            ..Default::default()
        };
        if let Err(e) = self
            .send_switch_notify(event_types::INPUT_DEVICE_EVENT, &ev)
            .await
        {
            warn!(?e, "{}", crate::i18n::tr("failed to release headset input device after PCH", "PCH 结束后释放头显输入设备失败"));
        }
    }

    pub(super) async fn request_pch_handover(
        &mut self,
        request: PchRequestEvent,
        target_visible: bool,
    ) -> anyhow::Result<()> {
        if !self.app_connected {
            return Ok(());
        }
        if request.active {
            let portal_active = self
                .status
                .as_ref()
                .is_some_and(|st| st.read().is_ok_and(|g| g.portal_dialog_active()));
            if !self.pch_supported()
                || !self.cfg.pch_enabled
                || portal_active
                || !target_visible
                || self
                    .pch_retry_after
                    .is_some_and(|until| tokio::time::Instant::now() < until)
            {
                self.force_release_pch_to_pc().await;
                return Ok(());
            }
            if self.pch_requested_by_pc {
                return Ok(());
            }
            self.input.release_buttons();
            self.pending_pch_activation = Some(PendingPchActivation {
                display_id: request.cursor_screen_object_id,
                deadline: tokio::time::Instant::now() + PCH_CONFIRM_TIMEOUT,
            });
            self.pch_retry_after = None;
        } else {
            self.cancel_pending_pch_activation();
        }

        self.pch_requested_by_pc = request.active;
        self.pch_activated_at = None;
        self.pch_left_pc_window = false;
        self.send_pch_request_wire(&request).await?;
        if !request.active {
            self.release_hmd_input_device().await;
        }
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            if guard.pch_active {
                guard.pch_active = false;
                guard.mark_changed();
            }
        }
        info!(
            active = request.active,
            display_id = request.cursor_screen_object_id,
            pos_x = request.mouse_position_x,
            pos_y = request.mouse_position_y,
            "sent PCHRequestEvent to HMD"
        );
        Ok(())
    }

    pub(super) async fn return_pch_cursor_to_pc(&mut self, display_id: &str, norm_x: f32, norm_y: f32) {
        self.pch_keyboard_releasing |= self.pch_requested_by_pc && self.tracking_cmd_tx.is_some();
        self.pch_requested_by_pc = false;
        self.pch_activated_at = None;
        self.cancel_pending_pch_activation();
        self.pch_left_pc_window = false;

        let target = display_id
            .parse::<u64>()
            .ok()
            .filter(|id| self.pch_display_is_visible(*id));
        let (request_x, request_y) = if target.is_some() {
            (norm_x, norm_y)
        } else {
            (0.5, 0.5)
        };
        let req_ev = PchRequestEvent {
            cursor_screen_object_id: target.or_else(|| self.primary_pch_display()).unwrap_or(1),
            mouse_position_x: request_x,
            mouse_position_y: request_y,
            active: false,
        };
        let _ = self.send_pch_request_wire(&req_ev).await;
        self.release_hmd_input_device().await;

        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            if guard.pch_active {
                guard.pch_active = false;
                guard.mark_changed();
            }
        }

        // Map `(display_id, norm_x, norm_y)` back to Wayland logical `(x, y)` inset by 24px
        // from all outer monitor edges so releasing InputCapture doesn't bounce back into a 1px barrier.
        let desktop_x = self.input.unpad_x(display_id, norm_x);
        let cursor_pos = self
            .displays
            .iter()
            .find(|d| d.display_id == display_id)
            .and_then(|d| {
                let (_, mut rects) = crate::desktop::display::cached_logical_rects();
                crate::desktop::display::request_logical_rects_refresh();
                if rects.is_empty() {
                    rects = crate::desktop::display::detect_logical_rects_bounded(
                        Duration::from_millis(120),
                    );
                }
                fill_missing_display_rects(&mut rects, &self.displays);
                rects.get(&d.display_name).map(|lr| {
                    let raw_x = lr.x as f64 + (desktop_x.clamp(0.0, 1.0) as f64) * (lr.width as f64);
                    let raw_y = lr.y as f64 + (norm_y.clamp(0.0, 1.0) as f64) * (lr.height as f64);
                    let inset_x = (24.0_f64).min((lr.width as f64) * 0.25);
                    let inset_y = (24.0_f64).min((lr.height as f64) * 0.25);
                    let tx = raw_x.clamp(lr.x as f64 + inset_x, (lr.x + lr.width) as f64 - inset_x);
                    let ty =
                        raw_y.clamp(lr.y as f64 + inset_y, (lr.y + lr.height) as f64 - inset_y);
                    (tx, ty)
                })
            });

        debug!(
            display_id,
            norm_x,
            desktop_x,
            norm_y,
            ?cursor_pos,
            "{}",
            crate::i18n::tr("HMD cursor re-entered PC window -> returning cursor focus to Linux desktop", "头显光标重新进入 PC 窗口 -> 正在将光标焦点交还给 Linux 桌面")
        );
        if let Some(tx) = &self.tracking_cmd_tx {
            let _ = tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos });
        }
    }

    pub(super) fn route_headset_input_device(&mut self, ev: InputDeviceEvent) {
        if is_input_reset(&ev) {
            self.pch_keyboard_pending.clear();
            // On activation all injected keys were released. Do not send an artificial
            // mouse or keyboard release into an active compositor capture.
            if !self.pch_requested_by_pc && !self.pch_keyboard_releasing {
                self.input.handle_input_device(&ev);
            }
            return;
        }
        // A switch channel can outlive the desktop. Ignore late keyboard packets,
        // but always allow the reset above to release any outstanding keys.
        let keyboard = is_headset_keyboard(&ev);
        if keyboard {
            if !self.app_connected || self.active_desktop.is_empty() {
                return;
            }
            if ev.down && self.keyboard_sources.insert(ev.r#type()) {
                let name = ev.r#type().as_str_name();
                debug!(device_type = name, "{}", crate::i18n::tr("received headset keyboard InputDeviceEvent", "收到头显键盘事件 InputDeviceEvent"));
                push_runtime_log(&self.status, format!("HMD InputDeviceEvent: {name}"));
            }
        }
        if self.pch_requested_by_pc || self.pch_keyboard_releasing {
            if !keyboard {
                return;
            }
            if !self.pch_keyboard_releasing {
                let Some(tx) = &self.tracking_cmd_tx else { return; };
                if tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None }).is_err() {
                    return;
                }
                self.pch_keyboard_releasing = true;
            }
            // Bound the queue even if a capture backend fails to acknowledge release.
            if self.pch_keyboard_pending.len() < 256 {
                self.pch_keyboard_pending.push(ev);
            } else {
                self.pch_keyboard_pending.clear();
            }
            return;
        }
        self.input.handle_input_device(&ev);
    }

    pub(super) fn dispatch_desktop_controller(&mut self, ev: &ControllerButtonEvent, stream: bool) {
        let accepted = self.active_vr.is_none() && !self.active_desktop.is_empty() && !self.pch_requested_by_pc;
        self.input.trace_seam_controller_ingress(stream, accepted);
        if accepted {
            // PICO 4 Ultra's controller service reports the (-jy, -jx) joystick convention
            // verbatim even in 20.6.7 / Modern mode, so key the swap on hardware too.
            self.input.handle_controller_button(
                ev,
                self.uses_legacy_protocol() || self.peer_name().is_some_and(is_p4u_device_name),
            );
        }
    }

    pub(super) fn finish_pch_keyboard_release(&mut self) {
        self.pch_keyboard_releasing = false;
        for ev in std::mem::take(&mut self.pch_keyboard_pending) {
            self.input.handle_input_device(&ev);
        }
    }
}
