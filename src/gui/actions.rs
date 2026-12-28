//! Everything the GUI does to the server: start/stop, live config pushes, displays, input, SteamVR.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use uuid::Uuid;

use pico_connect_linux::desktop::display::{apply_os_display_layout_async, detect_displays};
use pico_connect_linux::desktop::pch_portal::PchEdge;
use pico_connect_linux::proto::ps_rpc::pico_connect::{InputDeviceEvent, InputDeviceType};
use pico_connect_linux::proto::ps_rpc::{SideType, Vector};
use pico_connect_linux::runtime::{PortalDialogGuard, RuntimeHandle, TrackingControlCmd, start_server_runtime};
use pico_connect_linux::vr::steamvr_install::{
    inspect_steamvr_status, install_and_register_steamvr, launch_steamvr, unregister_steamvr,
    write_driver_full_config, write_hand_gestures,
};

use crate::state::{Event, Gui, HDR_POLL_SECS, STEAMVR_POLL_SECS, TOAST_SECS};
use pico_connect_linux::vr::steam_control::{self, Stopped};

/// How long a first press of "Restart Steam" waits for the confirming second one.
pub const STEAM_RESTART_CONFIRM_SECS: f64 = 4.0;

fn restart_message(zh: bool, what: &str, st: Stopped) -> String {
    match (zh, st.found, st.killed) {
        (true, 0, _) => format!("{what} 未在运行，已启动"),
        (true, _, 0) => format!("{what} 已重启"),
        (true, _, k) => format!("{what} 已重启（强制结束了 {k} 个卡住的进程）"),
        (false, 0, _) => format!("{what} was not running; started it"),
        (false, _, 0) => format!("{what} restarted"),
        (false, _, k) => format!("{what} restarted ({k} stuck processes killed)"),
    }
}

/// What changed in the VR render settings, so the right hub setters run without a server.
#[derive(Clone, Copy)]
pub enum VrChange {
    Resolution,
    RefreshRate,
    DpMode,
}

struct Started {
    service_id: String,
    handle: RuntimeHandle,
    settings: crate::settings::Settings,
}

type Outcome = anyhow::Result<Option<Box<Started>>>;

pub struct Completion {
    // None denotes shutdown; only starts are bound to a settings generation.
    generation: Option<u64>,
    result: Outcome,
}

impl Gui {
    // Serialize lifecycle operations. Only the callback can dispatch a queued
    // request. A failed operation consumes its intent, never schedules a retry.
    fn dispatch(&mut self, generation: Option<u64>, job: impl Future<Output = Outcome> + Send + 'static) {
        debug_assert!(!self.core.service_busy);
        self.core.service_busy = true;
        let tx = self.core.tx.clone();
        let task = self.core.rt.spawn(job);
        self.core.rt.spawn(async move {
            // JoinError includes panics and cancellation, not just I/O errors.
            let result = task.await.unwrap_or_else(|e| Err(e.into()));
            let _ = tx.send(Event::Service(Completion { generation, result }));
        });
    }

    pub fn start_service(&mut self) {
        if self.running() || self.pending_start.is_some() {
            return;
        }
        self.core.generation = self.core.generation.wrapping_add(1);
        self.pending_start = Some(self.core.generation);
        self.launch_pending();
    }

    fn launch_pending(&mut self) {
        let Some(id) = self.pending_start else { return; };
        if self.core.service_busy {
            self.toast(self.t("正在应用设置…", "Applying settings…"), true);
            return;
        }
        let settings = crate::settings::Settings::capture(self);
        if self.demo {
            self.st.running = true;
            self.started(settings);
            return;
        }
        let service_id = format!("xre_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let mut cfg = self.cfg.clone();
        cfg.service_id.clone_from(&service_id);
        let ipc = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("pico-connect-vr.sock");
        let (port, usb) = (self.bind_port, self.enable_usb);
        let hub = Arc::clone(&self.core.hub);
        let status = Arc::clone(&self.core.status);
        self.dispatch(Some(id), async move {
            let handle = start_server_runtime(cfg, port, usb, Some(ipc), true, hub, status).await?;
            Ok(Some(Box::new(Started { service_id, handle, settings })))
        });
        self.toast(self.t("正在启动…", "Starting…"), true);
    }

    fn started(&mut self, settings: crate::settings::Settings) {
        self.pending_start = None;
        self.service_settings = Some(settings);
        self.toast(self.t("服务已启动", "Service started"), true);
    }

    fn stop_handle(&mut self, handle: RuntimeHandle) {
        self.dispatch(None, async move {
            handle.shutdown().await?;
            Ok(None)
        });
    }

    fn service_completed(&mut self, done: Completion) {
        self.core.service_busy = false;
        let obsolete = done.generation.is_some() && done.generation != self.pending_start;
        match done.result {
            Ok(None) => {
                if self.pending_start.is_some() {
                    self.launch_pending();
                } else {
                    self.toast(self.t("服务已停止", "Service stopped"), true);
                }
            }
            Ok(Some(started)) if !obsolete => {
                self.cfg.service_id = started.service_id;
                self.core.handle = Some(started.handle);
                self.started(started.settings);
            }
            Ok(Some(started)) => self.stop_handle(started.handle),
            Err(_) if obsolete => self.launch_pending(),
            Err(e) => {
                self.pending_start = None;
                self.service_settings = None;
                let label = if done.generation.is_some() {
                    self.t("启动服务失败", "Failed to start service")
                } else {
                    self.t("停止服务失败", "Failed to stop service")
                };
                let message = format!("{label}: {e:#}");
                if let Ok(mut st) = self.core.status.write() {
                    st.running = false;
                    st.push_log(message.clone());
                }
                self.toast(message, false);
            }
        }
    }

    pub fn stop_service(&mut self) {
        let cancelled = self.pending_start.take().is_some();
        self.pad_active = false;
        self.edge_armed = false;
        self.service_settings = None;
        if self.demo {
            self.st.running = false;
            self.st.connected_peer = None;
        } else if let Some(h) = self.core.handle.take() {
            self.stop_handle(h);
        }
        let msg = if cancelled {
            self.t("已取消启动", "Start cancelled")
        } else if self.core.service_busy {
            self.t("正在停止…", "Stopping…")
        } else {
            self.t("服务已停止", "Service stopped")
        };
        self.toast(msg, true);
    }

    pub fn restart_service(&mut self) {
        self.stop_service();
        self.start_service();
    }

    pub fn shutdown(&mut self) {
        self.persist_settings(true);
        // The event loop is exiting: signal the live service synchronously
        // rather than depending on another callback being delivered.
        if let Some(h) = self.core.handle.take() {
            let _g = self.core.rt.enter();
            h.stop();
        }
        self.stop_service();
        if !self.demo {
            self.core.rt.block_on(pico_connect_linux::media::audio::drain_audio());
        }
        self.core.hub.shutdown();
    }

    fn send(&self, cmd: TrackingControlCmd) {
        if let Some(h) = &self.core.handle {
            h.send_tracking_cmd(cmd);
        }
    }

    pub fn push_config(&self) {
        self.send(TrackingControlCmd::PushConfigJson(
            self.cfg.default_config_json(),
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
        if let Some(peer) = &self.st.connected_peer { self.send(TrackingControlCmd::AssignMotionTracker { session_id: peer.session_id, slot, tracker_id }); }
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

    /// Explicit actions need a useful answer even when no command can be sent.
    fn headset_ready(&mut self) -> bool {
        let message = if !self.running() {
            self.t("服务未启动，请先启动服务", "Start the service first.")
        } else if self.st.connected_peer.is_none() {
            self.t("尚未连接头显，请先在头显中连接此电脑", "Connect to this PC from the headset first.")
        } else if self.demo {
            self.t("演示模式不会向头显发送请求", "Demo mode does not send requests to a headset.")
        } else {
            return true;
        };
        self.toast(message.to_owned(), false);
        false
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

    fn apply_edge_capture(&mut self) {
        let Some(h) = &self.core.handle else { return };
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let on = self.modern_protocol() && self.cfg.pch_edge_capture && self.cfg.pch_enabled && wayland;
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
        if active && !self.modern_protocol() { return; }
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

    // ---- Displays ----------------------------------------------------------------------

    pub fn rescan_displays(&self) {
        let tx = self.core.tx.clone();
        let mgr = self.core.handle.as_ref().map(|h| h.vdisp_mgr.clone());
        let done = self
            .t("显示器列表已刷新", "Display list refreshed")
            .to_owned();
        self.core.rt.spawn(async move {
            let mut displays = tokio::task::spawn_blocking(detect_displays)
                .await
                .unwrap_or_default();
            if let Some(mgr) = mgr {
                displays = mgr.merge_detected_displays(displays).await;
            }
            let _ = tx.send(Event::Displays(displays));
            let _ = tx.send(Event::Toast(done, true));
        });
    }

    /// Show the system dialog to choose which monitors the headset may stream.
    pub fn reselect_monitors(&mut self) {
        let Some(mgr) = self.core.handle.as_ref().map(|h| h.vdisp_mgr.clone()) else {
            let m = self.t("请先启动服务", "Start the service first").to_owned();
            self.toast(m, false);
            return;
        };
        let tx = self.core.tx.clone();
        let (ok_zh, ok_en) = ("已更新共享的显示器", "Shared monitors updated");
        let fail = self
            .t("未更改共享的显示器", "Shared monitors unchanged")
            .to_owned();
        let ok = self.t(ok_zh, ok_en).to_owned();
        self.core.rt.spawn(async move {
            let displays = tokio::task::spawn_blocking(detect_displays)
                .await
                .unwrap_or_default();
            let managed = mgr.managed_output_names();
            let displays = displays.into_iter().filter(|d| !managed.contains(&d.display_name)).collect();
            match mgr.reselect_physical_monitors(displays).await {
                Ok(ids) => {
                    let _ = tx.send(Event::Toast(format!("{ok}: {}", ids.join(", ")), true));
                }
                Err(e) => {
                    let _ = tx.send(Event::Toast(format!("{fail} ({e})"), false));
                }
            }
        });
    }

    pub fn sync_layout_to_hmd(&mut self) {
        if self.headset_ready() {
            self.send(TrackingControlCmd::UpdateDisplayLayout(
                self.displays_edit.clone(),
            ));
            let m = self
                .t(
                    "已请求同步显示器布局",
                    "Display layout sync requested",
                )
                .to_owned();
            self.toast(m, true);
        }
    }

    pub fn apply_layout_to_os(&self) {
        let tx = self.core.tx.clone();
        let displays = self.displays_edit.clone();
        self.core.rt.spawn(async move {
            let ev = match apply_os_display_layout_async(displays).await {
                Ok(msg) => Event::Toast(msg, true),
                Err(e) => Event::Toast(format!("{e}"), false),
            };
            let _ = tx.send(ev);
        });
    }

    pub fn create_virtual_display(&mut self) {
        self.create_virtual_display_with_mode(self.virtual_width, self.virtual_height, self.virtual_fps);
    }

    pub fn create_virtual_display_with_mode(&mut self, width: u32, height: u32, fps: u32) {
        let (width,height,fps) = match pico_connect_linux::desktop::virtual_display::validate_virtual_mode(width,height,fps) {
            Ok(mode) => mode,
            Err(e) => { self.toast(e.to_string(), false); return; }
        };
        let Some(h) = &self.core.handle else {
            self.toast(self.t("请先启动服务", "Start the service first").to_owned(), false);
            return;
        };
        let mgr = h.vdisp_mgr.clone();
        let status = Arc::clone(&self.core.status);
        let cmd_tx = h.tracking_cmd_tx.clone();
        let tx = self.core.tx.clone();
        self.core.rt.spawn(async move {
            let needs_dialog = mgr.needs_dialog();
            let portal_guard = needs_dialog.then(|| {
                let _ = cmd_tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
                PortalDialogGuard::new(Some(Arc::clone(&status)))
            });
            let res = mgr.create_virtual_display(width, height, fps).await;
            drop(portal_guard);
            if let Ok(mut g) = status.write() {
                match res {
                    Ok((info, node)) => {
                        g.displays = pico_connect_linux::desktop::virtual_display::merge_display_lists(std::mem::take(&mut g.displays), vec![info.clone()]);
                        g.displays_revision = g.displays_revision.wrapping_add(1);
                        g.push_log(pico_connect_linux::tr_fmt!(
                            "Created virtual display {} (PipeWire node={node:?})",
                            "已创建虚拟显示器 {} (PipeWire 节点={node:?})",
                            info.display_name
                        ));
                        let _ = cmd_tx
                            .send(TrackingControlCmd::RefreshDisplayList(g.displays.clone()));
                    }
                    Err(e) => {
                        g.push_log(pico_connect_linux::tr_fmt!(
                            "Failed to create virtual display: {e}",
                            "创建虚拟显示器失败: {e}"
                        ));
                        let _ = tx.send(Event::Toast(format!("{e:#}"), false));
                    }
                }
            }
        });
        let m = self
            .t("正在创建虚拟显示器", "Creating a virtual display")
            .to_owned();
        self.toast(m, true);
    }

    pub fn resize_virtual_display(&mut self, id: String, width: u32, height: u32) {
        self.resize_virtual_display_mode(id,width,height,None);
    }

    pub fn resize_virtual_display_mode(&mut self, id: String, width: u32, height: u32, fps: Option<u32>) {
        let Some(h) = &self.core.handle else {
            self.toast(self.t("请先启动服务", "Start the service first").to_owned(), false);
            return;
        };
        let resolution = pico_connect_linux::proto::ps_rpc::pico_connect::Resolution { width: width as f32, height: height as f32, scale: 1.0 };
        if let Some(peer) = self.st.desktop_peer().or(self.st.connected_peer.as_ref()) {
            if let Ok(mut st) = self.core.status.write() {
                if st.display_resize_result.take().is_some() {
                    st.mark_changed();
                }
            }
            h.send_tracking_cmd(TrackingControlCmd::ResizeVirtualDisplay { session_id: peer.session_id, display_id: id, resolution, fps });
            return;
        }
        let mgr = h.vdisp_mgr.clone();
        let tx = self.core.tx.clone();
        self.core.rt.spawn(async move {
            match mgr.resize_virtual_display_mode(&id, width, height, fps).await {
                Ok(actual) => {
                    let detected = tokio::task::spawn_blocking(detect_displays).await.unwrap_or_default();
                    let displays = mgr.merge_detected_displays(detected).await;
                    let _ = tx.send(Event::Displays(displays));
                    let _ = tx.send(Event::Toast(format!("{id}: {width}×{height} @ {:.1} Hz", actual.refresh_rate_khz as f32 / 1000.0), true));
                }
                Err(e) => { let _ = tx.send(Event::Toast(format!("{e:#}"), false)); }
            }
        });
    }

    pub fn close_virtual_display(&self, id: String) {
        let Some(h) = &self.core.handle else { return };
        let mgr = h.vdisp_mgr.clone();
        let status = Arc::clone(&self.core.status);
        let cmd_tx = h.tracking_cmd_tx.clone();
        self.core.rt.spawn(async move {
            if !mgr.close_virtual_display(&id).await { return; }
            if let Ok(mut g) = status.write() {
                g.displays.retain(|d| d.display_id != id);
                g.displays_revision = g.displays_revision.wrapping_add(1);
                g.push_log(pico_connect_linux::tr_fmt!(
                    "Closed virtual display {id}",
                    "已关闭虚拟显示器 {id}"
                ));
                let _ = cmd_tx.send(TrackingControlCmd::RefreshDisplayList(g.displays.clone()));
            }
        });
    }

    // ---- Desktop HDR -------------------------------------------------------------------

    /// Re-check in the background whether the HDR desktop can work (`kms_hdr::check_support`).
    pub fn poll_hdr_support(&mut self) {
        if self.demo || self.hdr_inflight {
            return;
        }
        self.hdr_inflight = true;
        self.last_hdr_poll = self.now;
        let tx = self.core.tx.clone();
        self.core.rt.spawn_blocking(move || {
            let _ = tx.send(Event::HdrSupport(
                pico_connect_linux::desktop::kms_hdr::check_support(),
            ));
        });
    }

    // ---- SteamVR -----------------------------------------------------------------------

    pub fn poll_steamvr(&mut self) {
        if self.demo {
            return;
        }
        if self.steamvr_inflight {
            self.steamvr_repoll = true;
            return;
        }
        self.steamvr_inflight = true;
        self.last_steamvr_poll = self.now;
        let tx = self.core.tx.clone();
        self.core.rt.spawn_blocking(move || {
            let _ = tx.send(Event::SteamVrLogs(
                pico_connect_linux::vr::steamvr_logs::read_steamvr_logs(),
            ));
            let _ = tx.send(Event::SteamVr(inspect_steamvr_status()));
        });
    }

    pub fn install_steamvr(&mut self, vk_layer: bool) {
        let (w, h) = self.cfg.effective_vr_resolution();
        let (fps, dm, rot) = (
            self.cfg.effective_vr_fps(),
            self.cfg.effective_dp_mode(),
            self.cfg.dpvr_rotation,
        );
        let tx = self.core.tx.clone();
        self.core.rt.spawn_blocking(move || {
            let _ = write_driver_full_config(w, h, fps, dm, rot);
            let ev = match install_and_register_steamvr(vk_layer) {
                Ok(msg) => Event::Toast(msg, true),
                Err(e) => Event::Toast(format!("{e}"), false),
            };
            let _ = tx.send(ev);
            let _ = tx.send(Event::SteamVr(inspect_steamvr_status()));
        });
    }

    pub fn unregister_steamvr(&self) {
        let tx = self.core.tx.clone();
        self.core.rt.spawn_blocking(move || {
            let ev = match unregister_steamvr() {
                Ok(msg) => Event::Toast(msg, true),
                Err(e) => Event::Toast(format!("{e}"), false),
            };
            let _ = tx.send(ev);
            let _ = tx.send(Event::SteamVr(inspect_steamvr_status()));
        });
    }

    pub fn launch_steamvr(&self) {
        let tx = self.core.tx.clone();
        let ok = self.t("SteamVR 正在启动", "Launching SteamVR").to_owned();
        self.core.rt.spawn_blocking(move || {
            let ev = match launch_steamvr() {
                Ok(()) => Event::Toast(ok, true),
                Err(e) => Event::Toast(format!("{e}"), false),
            };
            let _ = tx.send(ev);
        });
    }

    /// Whether "Restart Steam" is waiting for its confirming second press.
    pub fn steam_restart_armed(&self) -> bool {
        self.steam_restart_armed_at
            .is_some_and(|t| self.now - t < STEAM_RESTART_CONFIRM_SECS)
    }

    pub fn restart_steamvr(&mut self) {
        if self.steam_restarting {
            return;
        }
        self.steam_restarting = true;
        self.toast(
            self.t("正在重启 SteamVR…", "Restarting SteamVR…")
                .to_owned(),
            true,
        );
        let tx = self.core.tx.clone();
        let zh = self.lang == crate::state::Lang::Zh;
        self.core.rt.spawn_blocking(move || {
            let ev = match steam_control::restart_steamvr() {
                Ok(st) => Event::SteamRestarted(restart_message(zh, "SteamVR", st), true),
                Err(e) => Event::SteamRestarted(format!("{e:#}"), false),
            };
            let _ = tx.send(ev);
        });
    }

    /// First press arms, a second press within a few seconds restarts Steam (it closes games).
    pub fn restart_steam(&mut self) {
        if self.steam_restarting {
            return;
        }
        if !self.steam_restart_armed() {
            self.steam_restart_armed_at = Some(self.now);
            return;
        }
        self.steam_restart_armed_at = None;
        self.steam_restarting = true;
        self.toast(
            self.t(
                "正在重启 Steam，卡死时最多等 20 秒再强制结束…",
                "Restarting Steam; a hung Steam is killed after 20 s…",
            )
            .to_owned(),
            true,
        );
        let tx = self.core.tx.clone();
        let zh = self.lang == crate::state::Lang::Zh;
        self.core.rt.spawn_blocking(move || {
            let ev = match steam_control::restart_steam() {
                Ok(st) => Event::SteamRestarted(restart_message(zh, "Steam", st), true),
                Err(e) => Event::SteamRestarted(format!("{e:#}"), false),
            };
            let _ = tx.send(ev);
        });
    }

    pub fn test_haptic(&mut self, left: bool) {
        if !self.headset_ready() { return; }
        let Some(h) = &self.core.handle else { return };
        let side = if left {
            SideType::KSideLeft
        } else {
            SideType::KSideRight
        };
        h.trigger_test_haptic(side as i32, 0.7, 0.25);
        let m = if left {
            self.t("已请求左手柄振动", "Left controller vibration requested")
        } else {
            self.t("已请求右手柄振动", "Right controller vibration requested")
        };
        let m = m.to_owned();
        self.toast(m, true);
    }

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
                Event::Toast(msg, ok) => self.toast(msg, ok),
                Event::SteamRestarted(msg, ok) => {
                    self.steam_restarting = false;
                    self.toast(msg, ok);
                    self.poll_steamvr();
                }
            }
        }
        if !self.demo {
            let mut st_changed = false;
            if let Ok(g) = self.core.status.read()
                && g.state_revision != self.st_rev
            {
                self.st = g.clone();
                self.st_rev = g.state_revision;
                st_changed = true;
                dirty = true;
            }
            let captured = self
                .core
                .hub
                .steamvr_frames_captured
                .load(Ordering::Relaxed);
            if captured != self.captured {
                self.captured = captured;
                dirty = true;
            }
            let live_vr_page = matches!(
                self.page,
                crate::state::Page::Overview
                    | crate::state::Page::Tracking
                    | crate::state::Page::Desktop
            );
            let vr_rev = self.core.hub.revision();
            let vr_due = (live_vr_page && (vr_rev != self.vr_rev || self.now - self.vr_checked_at >= 1.0))
                || (!live_vr_page && vr_rev != self.vr_rev && self.now - self.vr_checked_at >= 1.0);
            if st_changed || (self.st.connected_peer.is_some() && vr_due) {
                self.vr = self.core.hub.snapshot();
                self.vr_rev = vr_rev;
                self.vr_checked_at = self.now;
                dirty = true;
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


#[cfg(test)]
mod restart_tests {
    use super::*;
    use crate::state::Lang;
    use std::net::TcpListener;

    fn complete(gui: &mut Gui) {
        let Event::Service(done) = gui.core.rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
            else { panic!("unexpected event") };
        gui.service_completed(done);
    }

    #[test]
    fn restart_shutdown_callback_uses_latest_apply_and_respects_stop() {
        for cancel in [false, true] {
            let mut g = Gui::new(true);
            let (tx, rx) = tokio::sync::oneshot::channel();
            g.dispatch(None, async move { rx.await?; Ok(None) });
            g.restart_service();
            g.bind_port = 4321;
            g.restart_service();
            if cancel {
                g.stop_service();
            }
            assert!(!g.running() && g.core.service_busy);
            tx.send(()).unwrap();
            complete(&mut g);
            assert_eq!(g.running(), !cancel);
            assert!(g.pending_start.is_none() && !g.core.service_busy);
            if !cancel {
                assert!(g.service_settings == Some(crate::settings::Settings::capture(&g)));
            }
        }
    }

    #[test]
    fn restart_dropped_shutdown_signal_surfaces_error_without_launching() {
        let mut g = Gui::new(true);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        g.dispatch(None, async move { rx.await?; Ok(None) });
        g.restart_service();
        drop(tx);
        complete(&mut g);
        assert!(!g.running() && g.pending_start.is_none() && !g.toast.unwrap().ok);
    }

    #[test]
    fn restart_obsolete_failure_cannot_cancel_new_apply() {
        let mut g = Gui::new(true);
        g.pending_start = Some(0);
        g.dispatch(Some(0), async { anyhow::bail!("obsolete failure") });
        g.restart_service();
        complete(&mut g);
        assert!(g.running() && g.toast.unwrap().ok);
    }

    #[test]
    fn restart_shutdown_panic_reports_failure_and_disarms_start() {
        let mut g = Gui::new(true);
        g.dispatch(None, async { panic!("shutdown failed") });
        g.restart_service();
        complete(&mut g);
        assert!(!g.running() && g.pending_start.is_none() && !g.toast.unwrap().ok);
    }

    #[test]
    fn restart_busy_tcp_port_fails_once_until_manual_start() {
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut g = Gui::new(false);
        g.lang = Lang::En;
        g.bind_port = occupied.local_addr().unwrap().port();
        let id = g.cfg.service_id.clone();
        g.restart_service();
        complete(&mut g);
        let toast = g.toast.as_ref().unwrap();
        assert!(!toast.ok && toast.msg.contains(&format!("TCP :{}", g.bind_port)));
        assert!(g.pending_start.is_none() && !g.core.service_busy && !g.running());
        assert!(g.service_settings.is_none() && g.cfg.service_id == id);
        g.start_service();
        assert_eq!(g.core.generation, 2);
        complete(&mut g);
        assert!(!g.toast.as_ref().unwrap().ok && !g.core.service_busy);
        drop(occupied);
        g.demo = true; // Manual start uses demo, never touch host integration.
        g.tick(100.0);
        assert!(!g.running());
        g.start_service();
        assert!(g.running());
    }
}
