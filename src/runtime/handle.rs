use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::{broadcast, watch};

use crate::desktop::input::CursorPolicy;
use crate::desktop::niri_pch::spawn_experimental_niri_pch;
use crate::desktop::pch_portal::{PchEdge, PchPortalHandle, spawn_wayland_pch_barrier};
use crate::desktop::virtual_display::VirtualDisplayManager;
use crate::proto::ps_rpc::ControllerVibrationEvent;
use crate::proto::ps_rpc::pico_connect::InputDeviceEvent;
use crate::session::ServerConfig;
use crate::vr::session::VrTrackingHub;
use crate::vr::steamvr_install::write_driver_full_config;

use super::state::{RuntimeState, TrackingControlCmd};

/// Live handle to a running PICO Connect server instance.
pub struct RuntimeHandle {
    pub status: Arc<RwLock<RuntimeState>>,
    pub vr_hub: Arc<VrTrackingHub>,
    pub vdisp_mgr: VirtualDisplayManager,
    pub haptic_tx: broadcast::Sender<ControllerVibrationEvent>,
    pub tracking_cmd_tx: broadcast::Sender<TrackingControlCmd>,
    pub(super) desktop_input_tx: watch::Sender<crate::session::LiveDesktopInput>,
    pub pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    pub(super) live_cfg: Arc<RwLock<ServerConfig>>,
    pub(super) clipboard_tx: watch::Sender<bool>,
    pub(super) edge_portal: Mutex<Option<PchPortalHandle>>,
    pub(super) stop_tx: watch::Sender<bool>,
    pub(super) service_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl RuntimeHandle {
    /// Resolve after the listener, active sessions and virtual displays have drained.
    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        if let Some(displays) = self.signal_stop() {
            self.service_tasks.push(displays);
        }
        // A failing worker must not detach the remaining socket owners.
        let mut result = Ok(());
        for task in self.service_tasks.drain(..) {
            result = result.and(task.await);
        }
        let encoded = self.vr_hub.stop_encoded_receiver().await;
        crate::media::audio::drain_audio().await;
        result?;
        encoded?;
        Ok(())
    }

    pub fn stop(&self) {
        drop(self.signal_stop());
    }

    fn signal_stop(&self) -> Option<tokio::task::JoinHandle<()>> {
        if self.stop_tx.send_replace(true) {
            return None; // Drop must not close displays twice.
        }
        self.set_edge_capture(None);
        let displays = tokio::runtime::Handle::try_current().ok().map(|rt| {
            let mgr = self.vdisp_mgr.clone();
            rt.spawn(async move {
                mgr.close_all().await;
            })
        });
        if let Ok(mut st) = self.status.write() {
            st.running = false;
            st.mark_changed();
            if let Some(peer) = &st.connected_peer {
                self.vr_hub.release(peer.session_id);
                self.vr_hub.reset_tracking_inputs();
                self.vr_hub.reset_device_batteries();
            }
            st.connected_peers.clear();
            st.vr_reservation = None;
            st.wifi_links.clear();
            st.discovered_peers.clear();
            st.discovery_seen.clear();
            st.connected_peer = None;
            st.clear_telemetry();
            let before = st.displays.len();
            st.displays.retain(|d| {
                d.display_type
                    != crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePicoVirtual as i32
                    && !d.display_id.starts_with("virtual-")
            });
            if st.displays.len() != before {
                st.displays_revision = st.displays_revision.wrapping_add(1);
            }
            st.push_log(crate::i18n::tr(
                "PICO Connect service stopped",
                "PICO Connect 服务已停止",
            ));
        }
        displays
    }

    /// Unlike broadcast commands, revocation must reach lagging and connecting peers.
    pub fn set_desktop_clipboard(&self, enabled: bool) {
        self.clipboard_tx.send_if_modified(|current| {
            let changed = *current != enabled;
            *current = enabled;
            changed
        });
        if let Ok(mut cfg) = self.live_cfg.write() {
            cfg.desktop_clipboard = enabled;
        }
    }

    /// Desktop HDR switch and calibration. The calibration reaches running HDR streams at
    /// once; the switch applies to desktop streams started from now on.
    pub fn set_desktop_hdr(&self, hdr: crate::desktop::hdr::DesktopHdr) {
        crate::desktop::hdr::set_live(hdr);
        if let Ok(mut cfg) = self.live_cfg.write() {
            cfg.desktop_hdr = hdr.sanitized();
        }
    }

    pub fn send_tracking_cmd(&self, cmd: TrackingControlCmd) {
        let _ = self.tracking_cmd_tx.send(cmd);
    }

    pub fn set_desktop_input(&self, cfg: &ServerConfig, calibration: Option<crate::desktop::input::FlickCalibration>) {
        if let Ok(mut live) = self.live_cfg.write() {
            live.desktop_input_tuning.clone_from(&cfg.desktop_input_tuning);
            live.back_button_key = cfg.back_button_key;
        }
        self.desktop_input_tx.send_replace((cfg.desktop_input_tuning.clone(), cfg.back_button_key, calibration));
    }

    pub fn set_cursor_policy(&self, policy: CursorPolicy) {
        if let Ok(mut cfg) = self.live_cfg.write() {
            cfg.cursor_policy = Some(policy);
        }
        self.send_tracking_cmd(TrackingControlCmd::SetCursorPolicy(policy));
    }

    fn active_peer_version(&self) -> Option<String> {
        self.status
            .read()
            .ok()
            .and_then(|s| s.connected_peer.as_ref().map(|p| p.protocol_version.clone()))
    }

    /// Update live server config for future sessions and push VR/DP-VR settings to active session(s).
    /// Use `cfg` for the next headset sessions (the running one gets a command).
    pub fn set_live_config(&self, cfg: &ServerConfig) {
        if let Ok(mut guard) = self.live_cfg.write() {
            let running_encoder = (
                guard.encoder_backend,
                guard.encoder_gpu.take(),
                guard.encoder_routing,
                std::mem::take(&mut guard.display_encoders),
                guard.vr_encoder.take(),
                guard.desktop_bitrate_kbps,
                std::mem::take(&mut guard.desktop_budget),
            );
            let running_protocol = guard.protocol;
            let running_version = guard.app_version_name.clone();
            let running_package = guard.package_type;
            let running_experimental = guard.experimental_1067_dynamic_extension;
            *guard = cfg.clone();
            guard.protocol = running_protocol;
            guard.app_version_name = running_version;
            // Keep the resolved device paired with its backend until restart.
            (
                guard.encoder_backend,
                guard.encoder_gpu,
                guard.encoder_routing,
                guard.display_encoders,
                guard.vr_encoder,
                guard.desktop_bitrate_kbps,
                guard.desktop_budget,
            ) = running_encoder;
            // Packetization is a restart-bound setting, never a live stream mutation.
            guard.package_type = running_package;
            guard.experimental_1067_dynamic_extension = running_experimental;
            // Restrict only by server-wide protocol selection so one connected legacy peer
            // does not disable modern capabilities for future sessions.
            guard.restrict_protocol_features(None);
            crate::apply_runtime_tuning(guard.tuning);
        }
    }

    pub fn update_vr_config(&self, cfg: &ServerConfig) {
        self.set_live_config(cfg);
        let mut cfg = self.live_cfg.read().map(|g| g.clone()).unwrap_or_else(|_| cfg.clone());
        let profile = self
            .active_peer_version()
            .as_deref()
            .map(crate::session::ProtocolProfile::from_version)
            .unwrap_or_else(|| cfg.protocol_profile(None));
        cfg.restrict_protocol_features_for(profile);
        let vr_active = self
            .status
            .read()
            .map(|s| s.connected_peer.as_ref().is_some_and(|p| p.vr_streaming))
            .unwrap_or(false);
        if !vr_active {
            let (eff_w, eff_h) = cfg.effective_vr_resolution();
            let eff_fps = cfg.effective_vr_fps();
            let dp_mode = cfg.effective_dp_mode();
            self.vr_hub.set_render_resolution(eff_w, eff_h);
            self.vr_hub.set_dp_mode(dp_mode, cfg.dpvr_rotation);
            self.vr_hub.set_refresh_rate(eff_fps as f32);
            let _ = write_driver_full_config(eff_w, eff_h, eff_fps, dp_mode, cfg.dpvr_rotation);
        }
        self.send_tracking_cmd(TrackingControlCmd::UpdateVrConfig {
            dpvr_mode: cfg.dpvr_mode,
            dpvr_clarity_mode: cfg.dpvr_clarity_mode,
            dpvr_rotation: cfg.dpvr_rotation,
            dpvr_color_mode: cfg.dpvr_color_mode.clone(),
            dpvr_gamma: cfg.dpvr_gamma,
            vr_width: cfg.vr_width,
            vr_height: cfg.vr_height,
            vr_fps: cfg.vr_fps,
        });
    }

    pub fn send_pch_input(&self, ev: InputDeviceEvent) {
        let _ = self.pch_input_tx.send(ev);
    }

    pub fn trigger_test_haptic(&self, side_type: i32, amplitude: f32, duration: f32) {
        let _ = self.haptic_tx.send(ControllerVibrationEvent {
            side_type,
            amplitude,
            duration,
            frequency: 160.0,
        });
    }

    /// Arm Wayland InputCapture edge crossing on `edge`, replacing any running barrier, or
    /// disarm it with `None`.
    pub fn set_edge_capture(&self, edge: Option<PchEdge>) {
        let Ok(mut guard) = self.edge_portal.lock() else {
            return;
        };
        if let Some(prev) = guard.take() {
            prev.stop();
        }
        let exp_niri = self
            .live_cfg
            .read()
            .is_ok_and(|c| c.experimental_niri_pch);
        *guard = edge.map(|edge| {
            if exp_niri {
                spawn_experimental_niri_pch(
                    edge,
                    self.tracking_cmd_tx.clone(),
                    self.pch_input_tx.clone(),
                    Arc::clone(&self.status),
                )
            } else {
                spawn_wayland_pch_barrier(
                    edge,
                    self.tracking_cmd_tx.clone(),
                    self.pch_input_tx.clone(),
                    Arc::clone(&self.status),
                )
            }
        });
    }

    /// Whether an edge-crossing barrier is armed (its portal session is still running).
    pub fn edge_capture_active(&self) -> bool {
        self.edge_portal
            .lock()
            .is_ok_and(|g| g.as_ref().is_some_and(PchPortalHandle::is_alive))
    }

    /// Hand the cursor back to the Linux desktop while it is in the headset.
    pub fn release_edge_cursor(&self) {
        if let Ok(guard) = self.edge_portal.lock()
            && let Some(p) = guard.as_ref()
        {
            p.release_cursor();
        }
    }
}

impl Drop for RuntimeHandle {
    fn drop(&mut self) {
        self.stop();
    }
}
