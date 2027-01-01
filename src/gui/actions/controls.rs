use std::net::SocketAddr;

use pico_connect_linux::desktop::pch_portal::PchEdge;
use pico_connect_linux::proto::ps_rpc::Vector;
use pico_connect_linux::proto::ps_rpc::pico_connect::{InputDeviceEvent, InputDeviceType};
use pico_connect_linux::runtime::TrackingControlCmd;
use pico_connect_linux::vr::steamvr_install::{write_driver_full_config, write_hand_gestures};

use crate::state::{Event, Gui};

use super::VrChange;

impl Gui {
    pub fn push_config(&self) {
        self.send(TrackingControlCmd::PushConfigJson(
            self.cfg.default_config_json_for(self.peer_name()),
        ));
    }

    pub fn push_tracking(&self) {
        self.send(TrackingControlCmd::SetFaceTracking {
            enable: self.cfg.enable_face_tracking && self.cfg.supports_face_tracking(self.peer_name()),
            mode: self.cfg.face_tracking_mode,
        });
        self.send(TrackingControlCmd::SetEyeTracking {
            enable: self.cfg.enable_eye_tracking && self.cfg.supports_eye_tracking(self.peer_name()),
        });
        self.send(TrackingControlCmd::SetHandTracking {
            enable: self.cfg.enable_hand_tracking,
        });
        self.send(TrackingControlCmd::SetBodyTracking {
            enable: self.cfg.enable_body_tracking,
            alg_mode: self.cfg.body_tracking_alg_mode,
            tracker_mask: self.cfg.body_tracker_mask,
        });
        self.push_config();
    }

    pub fn assign_motion_tracker(&self, slot: usize, tracker_id: Option<u32>) {
        if let Some(peer) = &self.st.connected_peer {
            self.send(TrackingControlCmd::AssignMotionTracker {
                session_id: peer.session_id,
                slot,
                tracker_id,
            });
        }
    }

    pub fn start_body_calib(&self, calib_mode: i32) {
        self.send(TrackingControlCmd::StartBodyTrackingCalib { calib_mode });
    }

    pub fn recenter_vr_space(&self) {
        self.send(TrackingControlCmd::RecenterVrSpace);
    }

    pub fn reset_vr_space_calibration(&mut self) {
        self.cfg.height_offset_m = 0.0;
        self.cfg.hmd_pose_adjustment = Default::default();
        self.cfg.left_ctrl_pose_adjustment = Default::default();
        self.cfg.right_ctrl_pose_adjustment = Default::default();
        self.send(TrackingControlCmd::ResetVrSpaceCalibration);
    }

    pub fn push_space_calibration(&self) {
        self.send(TrackingControlCmd::SetTrackingOrigin {
            level: self.cfg.tracking_origin,
        });
        self.send(TrackingControlCmd::SetLocalSpaceHeight {
            height: self.cfg.local_space_height,
        });
        self.send(TrackingControlCmd::SetHeightOffset {
            offset_m: self.cfg.height_offset_m,
        });
        self.send(TrackingControlCmd::SetPoseAdjustment {
            hmd: self.cfg.hmd_pose_adjustment,
            left_ctrl: self.cfg.left_ctrl_pose_adjustment,
            right_ctrl: self.cfg.right_ctrl_pose_adjustment,
        });
        self.push_config();
    }

    /// Hand gesture switches go straight to the driver's file, server running or not.
    pub fn apply_stream_live_gaze(&mut self) {
        if self.demo { return; }
        if let Some(h) = &self.core.handle {
            h.set_live_config(&self.cfg);
        }
        if let Err(e) = pico_connect_linux::vr::steamvr_install::write_stream_live_gaze(
            self.cfg.stream_live_gaze,
        ) {
            let m = format!(
                "{}: {e}",
                self.t("设置写入失败", "Could not save the setting")
            );
            self.toast(m, false);
        }
    }

    pub fn apply_hand_gestures(&mut self) {
        if self.demo { return; }
        if let Err(e) = write_hand_gestures(&self.cfg.hand_gestures) {
            let m = format!(
                "{}: {e}",
                self.t("手势设置写入失败", "Could not save gesture settings")
            );
            self.toast(m, false);
        }
    }

    pub fn push_config_with_toast(&mut self) {
        if !self.headset_ready() { return; }
        self.push_config();
        let m = self
            .t(
                "已请求同步画质设置",
                "Picture settings sync requested",
            )
            .to_owned();
        self.toast(m, true);
    }

    pub fn set_half_frame_rate(&self) {
        self.send(TrackingControlCmd::SetHalfFrameRate(self.cfg.asw_enabled));
    }

    pub fn push_audio_routing(&self) {
        self.send(TrackingControlCmd::SetAudioRouting {
            keep_pc_output: self.cfg.audio_keep_pc_output,
            keep_pc_mic: self.cfg.audio_keep_pc_mic,
        });
    }

    pub fn push_pch_enabled(&mut self) {
        self.send(TrackingControlCmd::SetPchEnabled(self.cfg.pch_enabled));
        self.push_config();
        self.apply_edge_capture();
    }

    pub fn push_touch_input(&self) {
        if let Some(h) = &self.core.handle {
            h.set_live_config(&self.cfg);
        }
        self.send(TrackingControlCmd::SetTouchInput(self.cfg.desktop_touch));
    }

    pub fn push_sync_layout_to_os(&self) {
        self.send(TrackingControlCmd::SetSyncLayoutToOs(
            self.cfg.sync_layout_to_os,
        ));
    }

    /// Apply VR render settings: live through the server, or straight to the hub and driver
    /// config when no server runs.
    pub fn apply_vr(&self, change: VrChange) {
        if self.demo { return; }
        if let Some(h) = &self.core.handle {
            h.update_vr_config(&self.cfg);
            return;
        }
        let mut cfg = self.cfg.clone();
        cfg.restrict_protocol_features(self.peer_name());
        let (w, h) = cfg.effective_vr_resolution();
        let fps = cfg.effective_vr_fps();
        let dm = cfg.effective_dp_mode();
        let hub = &self.core.hub;
        match change {
            VrChange::Resolution => hub.set_render_resolution(w, h),
            VrChange::RefreshRate => hub.set_refresh_rate(fps as f32),
            VrChange::DpMode => {
                hub.set_render_resolution(w, h);
                hub.set_refresh_rate(fps as f32);
                hub.set_dp_mode(dm, self.cfg.dpvr_rotation);
            }
        }
        let _ = write_driver_full_config(w, h, fps, dm, self.cfg.dpvr_rotation);
    }

    pub fn set_vr_resolution(&mut self, w: u32, h: u32, preset: Option<&str>) {
        self.cfg.vr_width = w.clamp(320, 8192) & !1;
        self.cfg.vr_height = h.clamp(320, 8192) & !1;
        if let Some(p) = preset {
            self.cfg.vr_resolution_preset = p.to_owned();
        }
        self.sync_vr_fields();
        self.apply_vr(VrChange::Resolution);
    }

    pub fn clamp_bitrate(&mut self) {
        let max = self.cfg.max_vr_bitrate_kbps();
        self.cfg.vr_bitrate_kbps = self.cfg.vr_bitrate_kbps.clamp(20_000, max);
        let wifi = self.cfg.wireless_vr_initial_kbps();
        if self.cfg.p4u_tcp_max_bitrate_kbps != wifi {
            self.cfg.p4u_tcp_max_bitrate_kbps = wifi;
            self.wifi_vr_bitrate_field.set_value(Some(wifi as f64 / 1000.0));
        }
    }

    // ---- OSC / VRCFT -------------------------------------------------------------------

    pub fn apply_osc(&mut self) {
        match self.osc_target.text.trim().parse::<SocketAddr>() {
            Ok(addr) => {
                self.cfg.osc_target = addr;
                self.core.hub.set_osc_config(self.cfg.osc_enabled, addr);
                self.toast(format!("OSC → {addr}"), true);
            }
            Err(e) => {
                let m = format!("{}: {e}", self.t("OSC 地址无效", "Invalid OSC address"));
                self.toast(m, false);
            }
        }
    }

    pub fn apply_vrcft_eye(&mut self) {
        self.core
            .hub
            .set_vrcft_eye_options(self.cfg.vrcft_eye_options());
    }

    pub fn apply_vrcft_mode(&mut self) {
        self.core.hub.set_vrcft_mode(self.cfg.vrcft_output_mode);
        let m = self
            .t("VRCFT 输出协议已切换", "VRCFT output protocol updated")
            .to_owned();
        self.toast(m, true);
    }

    // ---- Keyboard & mouse sharing ------------------------------------------------------

    /// Turn edge crossing on or off. Saved for later launches; applied now if the server runs.
    pub fn set_edge_capture(&mut self, on: bool) {
        self.cfg.pch_edge_capture = on;
        self.apply_edge_capture();
    }

    pub fn set_experimental_niri_pch(&mut self, on: bool) {
        self.cfg.experimental_niri_pch = on;
        if let Some(h) = &self.core.handle {
            h.set_live_config(&self.cfg);
        }
        self.apply_edge_capture();
    }

    /// Choose the edge that moves the cursor into the headset.
    pub fn set_edge(&mut self, edge: PchEdge) {
        if self.cfg.pch_edge == edge {
            return;
        }
        self.cfg.pch_edge = edge;
        if self.cfg.pch_edge_capture {
            self.apply_edge_capture();
        }
    }

    pub(crate) fn apply_edge_capture(&mut self) {
        let Some(h) = &self.core.handle else { return };
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let on = self.supports_pch() && self.cfg.pch_edge_capture && self.cfg.pch_enabled && wayland;
        h.set_edge_capture(on.then_some(self.cfg.pch_edge));
        self.edge_armed = on;
    }

    /// Write the settings once they have stopped changing for a second (or right away
    /// with `now`), skipping demo sessions and unchanged settings.
    pub fn persist_settings(&mut self, now: bool) {
        if self.demo {
            return;
        }
        // Avoid cloning every Settings field at 10-30 Hz while clean; still save on quit/apply (`now`).
        if !now && self.settings_dirty_since.is_none() && self.now - self.last_settings_check < 1.0 {
            return;
        }
        self.last_settings_check = self.now;
        let cur = crate::settings::Settings::capture(self);
        if self.saved_settings.as_ref() == Some(&cur) {
            self.settings_dirty_since = None;
            return;
        }
        let since = *self.settings_dirty_since.get_or_insert(self.now);
        if now || self.now - since >= 1.0 {
            match cur.save() {
                Ok(()) => {
                    self.saved_settings = Some(cur);
                    self.settings_dirty_since = None;
                }
                Err(e) => {
                    let msg = self.t("设置未保存", "Settings not saved");
                    tracing::warn!(err = %e, "{msg}");
                    self.toast(format!("{msg}: {e}"), false);
                    // Keep the last successful snapshot; retry after 10s or on quit.
                    self.settings_dirty_since = Some(self.now + 9.0);
                }
            }
        }
    }

    pub fn release_cursor(&self) {
        if let Some(h) = &self.core.handle {
            h.release_edge_cursor();
        }
    }

    pub fn set_pad_active(&mut self, active: bool) {
        if active && !self.supports_pch() { return; }
        self.pad_active = active;
        self.pad_last = (0.0, 0.0);
        self.send(TrackingControlCmd::SetPchActive {
            active,
            show_cursor: active,
        });
    }

    fn pad_event(&self, keycode: i32, down: bool, rel: Option<(f32, f32)>) {
        if let Some(h) = &self.core.handle {
            h.send_pch_input(InputDeviceEvent {
                r#type: InputDeviceType::KInputDeviceMouse as i32,
                keycode,
                down,
                relative: rel.map(|(x, y)| Vector { x, y, z: 0.0 }),
                absolute: None,
            });
        }
    }

    pub fn pad_move(&self, dx: f32, dy: f32) {
        if dx.abs() > 0.2 || dy.abs() > 0.2 {
            self.pad_event(100, false, Some((dx, dy)));
        }
    }

    /// Mouse button `code`: 0 left, 1 right, 2 middle.
    pub fn pad_click(&self, code: i32) {
        self.pad_event(code, true, None);
        self.pad_event(code, false, None);
    }

    pub fn pad_scroll(&self, dy: f32) {
        if dy.abs() > 0.5 {
            self.pad_event(101, false, Some((0.0, dy / 15.0)));
        }
    }

    /// Restart the DP-VR output (or re-announce the DP mode when the HMD never switched its
    /// DP input); the running DP-VR session carries it out.
    pub fn reconnect_dp(&mut self) {
        self.core.hub.request_dp_reconnect();
        let msg = self
            .t(
                "正在重连 DP（DP-VR 运行中才生效）",
                "Reconnecting DP (applies while DP-VR runs)",
            )
            .to_owned();
        self.toast(msg, true);
    }

    pub fn audio_devices(&mut self, action: pico_connect_linux::media::audio::DeviceAction) {
        if self.audio_pending.is_some() || self.demo { return; }
        self.audio_pending = Some(action);
        self.audio_checked_at = self.now;
        let tx = self.core.tx.clone();
        self.core.rt.spawn(async move {
            let result = pico_connect_linux::media::audio::manage_devices(action).await;
            let _ = tx.send(Event::AudioDevices(result));
        });
    }

    pub fn refresh_vrcft(&mut self) {
        self.core.hub.request_osc_refresh();
        let msg = self
            .t(
                "正在重新查找 VRChat OSCQuery（结果见日志）",
                "Looking for VRChat OSCQuery again (see the log)",
            )
            .to_owned();
        self.toast(msg, true);
    }
}
