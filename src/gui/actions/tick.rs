use std::sync::atomic::Ordering;

use pico_connect_linux::runtime::TrackingControlCmd;

use crate::state::{Event, Gui, HDR_POLL_SECS, STEAMVR_POLL_SECS, TOAST_SECS};

impl Gui {
    // ---- Per-frame ---------------------------------------------------------------------

    /// Pull live state and background results. Runs at the start of every frame.
    pub fn calibrate_flick(&mut self, side: usize) {
        if self.flick_calibration.is_some() {
            self.flick_calibration = None;
            self.toast(self.t("已取消测量", "Measurement cancelled").to_owned(), false);
        } else if !self.demo && (self.core.handle.is_none() || self.st.desktop_peer().is_none()) {
            self.toast(self.t("请先连接头显并开启桌面串流", "Connect a headset and stream the desktop first").to_owned(), false);
            return;
        } else {
            self.flick_calibration = Some(pico_connect_linux::desktop::input::FlickCalibration::new(side));
        }
        if let Some(h) = &self.core.handle { h.set_desktop_input(&self.cfg, self.flick_calibration.clone()); }
    }

    fn sync_desktop_input(&mut self) {
        let mut changed = false;
        if let Some(cal) = &self.flick_calibration {
            let enabled = self.cfg.desktop_input_tuning.as_ref().is_some_and(|t| t.stick_flick[cal.side]);
            if !enabled || (!self.demo && (self.core.handle.is_none() || self.st.desktop_peer().is_none())) {
                self.flick_calibration = None;
                self.toast(self.t("桌面或摇杆已停用，测量取消", "Desktop or flicks disabled; measurement cancelled").to_owned(), false);
                changed = true;
            } else if let (Some([out, back]), Some(limit)) = (cal.measured_ms(), cal.suggested_ms()) {
                self.cfg.desktop_input_tuning.as_mut().unwrap().stick_flick_limits_ms = limit;
                self.flick_calibration = None;
                self.toast(format!("{} {out} → {} ms · {} {back} → {} ms", self.t("拨出", "Out"), limit[0], self.t("回中", "Back"), limit[1]), true);
                changed = true;
            } else if cal.expired() {
                self.flick_calibration = None;
                self.toast(self.t("测量超时：未收到完整拨动，原时限不变", "Timed out without a complete flick; window unchanged").to_owned(), false);
                changed = true;
            }
        }
        if let Some(base) = &mut self.service_settings
            && (base.desktop_input_tuning != self.cfg.desktop_input_tuning || base.back_button_key != self.cfg.back_button_key) {
                base.desktop_input_tuning.clone_from(&self.cfg.desktop_input_tuning);
                base.back_button_key = self.cfg.back_button_key;
                changed = true;
            }
        if changed && let Some(h) = &self.core.handle { h.set_desktop_input(&self.cfg, self.flick_calibration.clone()); }
    }

    pub fn tick(&mut self, now: f64) -> bool {
        self.now = now;
        let mut dirty = false;
        while let Ok(ev) = self.core.rx.try_recv() {
            dirty = true;
            match ev {
                Event::Service(done) => self.service_completed(done),
                Event::AudioDevices(result) => {
                    let action = self.audio_pending.take();
                    self.audio_checked_at = self.now;
                    let manual = action != Some(pico_connect_linux::media::audio::DeviceAction::Inspect);
                    match result {
                        Ok(devices) => {
                            self.audio_status = Some(devices);
                            self.audio_error = None;
                            if manual { self.toast(self.t("音频设备已更新", "Audio devices updated"), true); }
                        }
                        Err(e) => {
                            self.audio_status = None;
                            self.audio_error = Some(format!("{e:#}"));
                            if manual { self.toast(format!("{e:#}"), false); }
                        }
                    }
                }
                Event::EncoderSpeed(report) => crate::pages::encoder_picker::finish_benchmark(self, report),
                Event::Encoders(devices) => {
                    self.encoder_picker.devices = Some(devices);
                    self.encoder_picker.scanning = false;
                }
                Event::SteamVr(st) => {
                    self.steamvr = st;
                    self.steamvr_inflight = false;
                    if std::mem::take(&mut self.steamvr_repoll) {
                        self.poll_steamvr();
                    }
                }
                Event::SteamVrLogs(logs) => self.steamvr_logs = logs,
                Event::HdrSupport(h) => {
                    self.hdr_support = Some(h);
                    self.hdr_inflight = false;
                }
                Event::Displays(d) => {
                    let mut rev = self.displays_rev;
                    if let Ok(mut g) = self.core.status.write() {
                        g.displays = d.clone();
                        g.displays_revision = g.displays_revision.wrapping_add(1);
                        g.mark_changed();
                        rev = g.displays_revision;
                    }
                    self.send(TrackingControlCmd::RefreshDisplayList(d.clone()));
                    self.set_displays(d, rev);
                }
                Event::NiriVirtuals(list) => {
                    self.niri_virtuals = list;
                    self.niri_virtuals_inflight = false;
                }
                Event::Toast(msg, ok) => self.toast(msg, ok),
                Event::SteamRestarted(msg, ok) => {
                    self.steam_restarting = false;
                    self.toast(msg, ok);
                    self.poll_steamvr();
                }
            }
        }
        if !self.window_visible {
            self.persist_settings(false);
            return false;
        }
        if !self.demo {
            let mut st_changed = false;
            let prev_pch = self.supports_pch();
            if let Ok(g) = self.core.status.read()
                && g.state_revision != self.st_rev
            {
                self.st = g.clone();
                self.st_rev = g.state_revision;
                st_changed = true;
                dirty = true;
            }
            if st_changed && self.supports_pch() != prev_pch {
                self.apply_edge_capture();
            }
            if self.page == crate::state::Page::SteamVr
                && self.now - self.captured_checked_at >= 0.5
            {
                self.captured_checked_at = self.now;
                let captured = self
                    .core
                    .hub
                    .steamvr_frames_captured
                    .load(Ordering::Relaxed);
                if captured != self.captured {
                    self.captured = captured;
                    dirty = true;
                }
            }
            let live_vr_page = matches!(
                self.page,
                crate::state::Page::Overview
                    | crate::state::Page::Desktop
                    | crate::state::Page::Tracking
            );
            if live_vr_page {
                let vr_rev = self.core.hub.revision();
                let streaming = self
                    .st
                    .connected_peer
                    .as_ref()
                    .is_some_and(|p| p.vr_streaming || p.desktop_streaming)
                    || self
                        .st
                        .connected_peers
                        .values()
                        .any(|p| p.vr_streaming || p.desktop_streaming);
                let vr_min_interval = if matches!(
                    self.page,
                    crate::state::Page::Overview | crate::state::Page::Desktop
                ) && streaming
                {
                    0.1
                } else {
                    0.0
                };
                let vr_due = (vr_rev != self.vr_rev
                    && self.now - self.vr_checked_at >= vr_min_interval)
                    || self.now - self.vr_checked_at >= 1.0;
                if st_changed || (self.st.connected_peer.is_some() && vr_due) {
                    self.vr = self.core.hub.snapshot();
                    self.vr_rev = vr_rev;
                    self.vr_checked_at = self.now;
                    dirty = true;
                }
            }
        }
        // Auto detection can change the protocol when a headset connects.
        let prev_page = self.page;
        let prev_edge = self.edge_armed;
        let prev_pad = self.pad_active;
        let prev_toast = self.toast.is_some();
        let prev_cal = self.flick_calibration.is_some();
        let prev_displays_rev = self.displays_rev;
        let prev_saved_dirty = self.settings_dirty_since.is_some();
        let prev_steam_armed = self.steam_restart_armed_at.is_some();
        self.ensure_visible_page();
        self.sync_desktop_input();
        crate::pages::encoder_picker::stop_if_inactive(self);
        if self.st.displays_revision != self.displays_rev {
            self.set_displays(self.st.displays.clone(), self.st.displays_revision);
        }
        self.edge_armed = self
            .core
            .handle
            .as_ref()
            .is_some_and(|h| h.edge_capture_active());
        if self.pad_active && self.page != crate::state::Page::Desktop {
            self.set_pad_active(false);
        }
        if self.page == crate::state::Page::SteamVr
            && self.now - self.last_steamvr_poll > STEAMVR_POLL_SECS
        {
            self.poll_steamvr();
        }
        if self.page == crate::state::Page::Stream && self.now - self.last_hdr_poll > HDR_POLL_SECS
        {
            self.poll_hdr_support();
        }
        if self.page == crate::state::Page::Desktop
            && self.now - self.last_niri_virtuals_poll > 5.0
        {
            self.poll_niri_virtuals();
        }
        if self
            .toast
            .as_ref()
            .is_some_and(|t| self.now - t.at >= TOAST_SECS)
        {
            self.toast = None;
        }
        if self.steam_restart_armed_at.is_some() && !self.steam_restart_armed() {
            self.steam_restart_armed_at = None;
        }
        if self.page == crate::state::Page::Stream
            && self.stream_tab == crate::pages::stream::StreamTab::Shared
            && self.now - self.audio_checked_at >= 5.0
        {
            self.audio_devices(pico_connect_linux::media::audio::DeviceAction::Inspect);
        }
        self.clamp_bitrate();
        self.persist_settings(false);
        if prev_page != self.page
            || prev_edge != self.edge_armed
            || prev_pad != self.pad_active
            || prev_toast != self.toast.is_some()
            || prev_cal != self.flick_calibration.is_some()
            || prev_displays_rev != self.displays_rev
            || prev_saved_dirty != self.settings_dirty_since.is_some()
            || prev_steam_armed != self.steam_restart_armed_at.is_some()
        {
            dirty = true;
        }
        dirty
    }
}
