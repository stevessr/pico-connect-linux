use super::super::*;

impl PeerSession {
    pub(super) async fn handle_input_pch_switch_event(
        &mut self,
        etype: &str,
        em: &EventMessage,
    ) -> anyhow::Result<()> {
        match etype {
        // ======================== DESKTOP INPUT EVENTS ========================
        event_types::MOTION_EVENT => {
            let mut ev = std::mem::take(&mut self.decode_scratch.motion_event);
            ev.clear();
            if ev.merge(em.contents.as_slice()).is_ok() {
                if self.pch_requested_by_pc {
                    // Never inject into PC /dev/uinput while InputCapture is active (would echo back into EIS!).
                    // Instead, detect when the HMD cursor leaves a PC window and later moves back onto one,
                    // and seamlessly deactivate PCH + release Wayland InputCapture at the exact re-entry point.
                    if ev.action_event == 10 {
                        // Android MotionEvent.ACTION_HOVER_EXIT
                        self.pch_left_pc_window = true;
                    } else if ev.action_event == 9 || ev.action_event == 7 {
                        // ACTION_HOVER_ENTER (9) / ACTION_HOVER_MOVE (7)
                        let grace_ok = self
                            .pch_activated_at
                            .is_some_and(|t| t.elapsed() >= Duration::from_millis(250));
                        let desktop_x = self.input.unpad_x(&ev.display_id, ev.normalized_x);
                        let well_inside = desktop_x > 0.03
                            && desktop_x < 0.97
                            && ev.normalized_y > 0.03
                            && ev.normalized_y < 0.97;
                        if grace_ok && (self.pch_left_pc_window || well_inside) {
                            self.return_pch_cursor_to_pc(
                                &ev.display_id,
                                ev.normalized_x,
                                ev.normalized_y,
                            )
                            .await;
                        }
                    }
                } else {
                    self.input.handle_motion(&ev);
                }
            }
            self.decode_scratch.motion_event = ev;
        }
        event_types::MULTI_MOTION_EVENT => {
            if !self.pch_requested_by_pc {
                self.decode_scratch.multi_motion_event.clear();
                if self
                    .decode_scratch
                    .multi_motion_event
                    .merge(em.contents.as_slice())
                    .is_ok()
                {
                    self.input
                        .handle_multi_motion(&self.decode_scratch.multi_motion_event);
                }
            }
        }
        event_types::MULTIPLE_TOUCH_EVENT => {
            if !self.pch_requested_by_pc {
                self.decode_scratch.touch_event.clear();
                if self
                    .decode_scratch
                    .touch_event
                    .merge(em.contents.as_slice())
                    .is_ok()
                {
                    self.input.handle_touch(&self.decode_scratch.touch_event);
                }
            }
        }
        event_types::TOGGLE_VIRTUAL_KEYBOARD => {
            if let Ok(ev) = crate::proto::ps_rpc::pico_connect::ToggleVirtualKeyboardEvent::decode(em.contents.as_slice())
                && ev.state == 1 && self.app_connected && !self.active_desktop.is_empty() && !self.pch_requested_by_pc && !self.pch_keyboard_releasing
            {
                self.input.release_headset_keys();
                match self.screen_keyboard.toggle().await {
                    Ok(message) => push_runtime_log(&self.status, message),
                    Err(e) => push_runtime_log(&self.status, format!("Screen keyboard unavailable: {e:#}")),
                }
            }
        }
        event_types::INPUT_DEVICE_EVENT => {
            if let Ok(ev) = InputDeviceEvent::decode(em.contents.as_slice()) {
                self.route_headset_input_device(ev);
            }
        }
        event_types::XR_SHELL_INPUT_BUTTON => {
            if let Ok(ev) = XrShellInputButtonEvent::decode(em.contents.as_slice()) {
                debug!(
                    source_type = ev.source_type,
                    button_id = ev.button_id,
                    active = ev.active,
                    "{}", crate::i18n::tr("HMD XRShellInputButtonEvent", "收到头显 XRShellInputButtonEvent")
                );
                if self.pch_requested_by_pc && ev.source_type == 99 && !ev.active {
                    // HMD PSSDisplayRepository `inDisplayRegion false`: cursor left all PC display windows.
                    self.pch_left_pc_window = true;
                }
                if !self.pch_requested_by_pc {
                    self.input.handle_xr_shell_input_button(&ev);
                }
            }
        }
        event_types::CLIPBOARD_UPDATE => {
            self.sync_clipboard();
            if let Some(bridge) = &mut self.clipboard {
                bridge.receive(&em.contents);
            }
        }

        event_types::CHANGE_DISPLAY_WINDOW_LAYOUT => {
            if let Ok(ev) = ChangeDisplayWindowLayoutEvent::decode(em.contents.as_slice()) {
                for wl in &ev.window_layouts {
                    if let Some(d) = self
                        .displays
                        .iter_mut()
                        .find(|d| d.display_id == wl.display_id)
                    {
                        d.origin_x = wl.origin_x;
                        d.origin_y = wl.origin_y;
                    }
                }
                if self.cfg.sync_layout_to_os {
                    let displays_for_os = self.displays.clone();
                    match tokio::task::spawn_blocking(move || {
                        apply_os_display_layout(&displays_for_os)
                    })
                    .await
                    {
                        Ok(Ok(msg)) => push_runtime_log(
                            &self.status,
                            format!("HMD layout change -> {msg}"),
                        ),
                        Ok(Err(e)) => warn!(err = %e, "{}", crate::i18n::tr("sync HMD display layout to OS failed", "同步头显显示器布局到系统失败")),
                        Err(e) => warn!(err = %e, "{}", crate::i18n::tr("sync HMD display layout task panicked", "同步头显显示器布局任务异常")),
                    }
                } else {
                    push_runtime_log(
                        &self.status,
                        format!(
                            "HMD updated {} display position(s) (synced to control panel)",
                            ev.window_layouts.len()
                        ),
                    );
                }
                debug!(
                    count = ev.window_layouts.len(),
                    "{}",
                    crate::i18n::tr("HMD updated display window layout", "头显已更新显示窗口布局")
                );
                self.sync_displays_to_runtime();
            }
        }
        event_types::PCH_ENABLE => {
            if let Ok(ev) = PchEnableEvent::decode(em.contents.as_slice()) {
                self.cfg.pch_enabled = ev.enable;
                debug!(enable = ev.enable, "{}", crate::i18n::tr("HMD PCHEnableEvent", "收到头显 PCHEnableEvent"));
            }
        }
        event_types::PCH_ACTIVE => {
            if let Ok(ev) = PchActiveEvent::decode(em.contents.as_slice()) {
                debug!(
                    active = ev.active,
                    show_cursor = ev.show_cursor,
                    pch_requested_by_pc = self.pch_requested_by_pc,
                    "{}",
                    crate::i18n::tr("HMD PCHActiveEvent", "收到头显 PCHActiveEvent")
                );
                if ev.active {
                    if self.pch_requested_by_pc {
                        let target = self.pending_pch_activation.as_ref().map(|p| p.display_id);
                        let waited_ms = if let Some(pending) = &self.pending_pch_activation {
                            let now = tokio::time::Instant::now();
                            if now >= pending.deadline
                                || !self.pch_display_is_visible(pending.display_id)
                            {
                                self.force_release_pch_to_pc().await;
                                return Ok(());
                            }
                            Some(pch_confirm_wait(pending.deadline, now).as_millis() as u64)
                        } else {
                            None
                        };

                        // This also lets the headset retry its ACK if it missed our reply.
                        let confirm = PchActiveEvent {
                            active: true,
                            show_cursor: false,
                        };
                        self.send_switch_notify(event_types::PCH_ACTIVE, &confirm)
                            .await?;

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
                        let _ = self
                            .send_switch_notify(event_types::PCH_REQUEST, &reset_req)
                            .await;
                        debug!("{}", crate::i18n::tr("reset unsolicited HMD PCH PREPARE state to INACTIVE", "已将头显主动发起的 PCH PREPARE 状态重置为 INACTIVE"));
                    }
                } else {
                    // HMD exited reverse control (e.g. cursor moved back onto a PC desktop window!)
                    self.pch_keyboard_releasing |= self.pch_requested_by_pc && self.tracking_cmd_tx.is_some();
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
                        let _ =
                            tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
                    }
                }
            }
        }
        event_types::PCH_REQUEST => {
            if let Ok(ev) = PchRequestEvent::decode(em.contents.as_slice()) {
                if let Some(st) = &self.status
                    && let Ok(mut guard) = st.write()
                {
                    if guard.pch_active != ev.active {
                        guard.pch_active = ev.active;
                        guard.mark_changed();
                    }
                }
                debug!(
                    active = ev.active,
                    x = ev.mouse_position_x,
                    y = ev.mouse_position_y,
                    "{}", crate::i18n::tr("HMD PCHRequestEvent", "收到头显 PCHRequestEvent")
                );
            }
        }
        event_types::PCH_WINDOW_MAP => {
            if let Ok(ev) = PchWindowMapEvent::decode(em.contents.as_slice()) {
                debug!(display = %ev.display_id, delete = ev.delete, "{}", crate::i18n::tr("HMD PCHWindowMapEvent", "收到头显 PCHWindowMapEvent"));
            }
        }
            _ => {}
        }
        Ok(())
    }
}
