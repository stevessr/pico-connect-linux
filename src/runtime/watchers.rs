use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};

use crate::desktop::display::{
    detect_displays, pico_hmd_connector_needs_enable, set_pico_hmd_outputs_enabled,
};
use crate::desktop::niri_pch::spawn_experimental_niri_pch;
use crate::desktop::pch_portal::{PchPortalHandle, spawn_wayland_pch_barrier};
use crate::desktop::virtual_display::VirtualDisplayManager;
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, InputDeviceEvent};
use crate::session::ServerConfig;
use crate::vr::session::VrTrackingHub;
use crate::vr::steamvr_install::{ensure_steamvr_driver_ready, write_driver_full_config};

use super::state::{RuntimeState, TrackingControlCmd};

pub(super) async fn resolve_runtime_encoders(cfg: &mut ServerConfig) -> anyhow::Result<()> {
    let runtime_fmt = crate::media::encoder_probe::Format {
        codec: cfg.codec,
        ten_bit: cfg.effective_bit_depth() == 10,
    };
    let mut resolver = crate::media::encoder_probe::Resolver::default();
    (cfg.encoder_backend, cfg.encoder_gpu) = resolver.resolve_for_format(
        cfg.encoder_backend,
        cfg.encoder_gpu.as_deref(),
        runtime_fmt,
    ).await?;
    for (output, sel) in &mut cfg.display_encoders {
        let desktop_fmt = crate::media::encoder_probe::Format {
            codec: cfg.codec,
            ten_bit: cfg.qsv_color.ten_bit(sel.backend, cfg.codec, true),
        };
        let (backend, gpu) = resolver.resolve_for_format(
            sel.backend,
            sel.gpu.as_deref(),
            desktop_fmt,
        ).await?;
        tracing::info!(output = %output, ?backend, ?gpu, "Resolved display encoder override");
        sel.backend = backend;
        sel.gpu = gpu;
    }
    if let Some(ref mut vr_sel) = cfg.vr_encoder {
        let (backend, gpu) = resolver.resolve_for_format(
            vr_sel.backend,
            vr_sel.gpu.as_deref(),
            runtime_fmt,
        ).await?;
        tracing::info!(?backend, ?gpu, "Resolved VR encoder override");
        vr_sel.backend = backend;
        vr_sel.gpu = gpu;
    } else if cfg.encoder_routing == crate::media::gpu::EncoderRouting::Nearest {
        let (backend, gpu) = resolver.resolve_for_format(
            crate::media::encoder::EncoderBackend::Auto,
            None,
            runtime_fmt,
        ).await?;
        tracing::info!(?backend, ?gpu, "Resolved nearest-policy VR encoder");
        cfg.vr_encoder = Some(crate::media::gpu::EncoderSelection::new(backend, gpu));
    }
    Ok(())
}

pub(super) fn configure_vr_and_driver(
    cfg: &ServerConfig,
    vr_hub: &VrTrackingHub,
    status: &Arc<RwLock<RuntimeState>>,
) {
    vr_hub.set_osc_config(cfg.osc_enabled, cfg.osc_target);
    vr_hub.set_vrcft_mode(cfg.vrcft_output_mode);
    vr_hub.set_vrcft_eye_options(cfg.vrcft_eye_options());
    let (eff_w, eff_h) = cfg.effective_vr_resolution();
    let eff_fps = cfg.effective_vr_fps();
    let dp_mode = cfg.effective_dp_mode();
    vr_hub.set_refresh_rate(eff_fps as f32);
    vr_hub.set_render_resolution(eff_w, eff_h);
    vr_hub.set_dp_mode(dp_mode, cfg.dpvr_rotation);
    let _ = write_driver_full_config(eff_w, eff_h, eff_fps, dp_mode, cfg.dpvr_rotation);
    if let Err(e) = crate::vr::steamvr_install::write_stream_live_gaze(cfg.stream_live_gaze) {
        warn!("{}", crate::tr_fmt!("failed to write the streaming gaze setting for the SteamVR driver: {e}", "为 SteamVR 驱动写入串流视线追踪设置失败：{e}"));
    }
    if let Err(e) = crate::vr::steamvr_install::write_hand_gestures(&cfg.hand_gestures) {
        warn!(err = %e, "{}", crate::i18n::tr("failed to write hand gesture settings for the SteamVR driver", "写入 SteamVR 驱动手势设置失败"));
    }
    if let Err(e) = crate::vr::steamvr_install::write_vr_perf_profile(
        cfg.tuning.effective_vr_perf_profile(),
        false,
    ) {
        warn!(err = %e, "{}", crate::i18n::tr("failed to write SteamVR performance profile", "写入 SteamVR 性能预设失败"));
    }
    // Keep an installed driver in sync with this build (a stale one drops every tracking packet).
    if let Some(msg) = crate::vr::steamvr_install::refresh_installed_driver_logged()
        && let Ok(mut guard) = status.write()
    {
        guard.push_log(msg);
    }
    // The headset may start SteamVR itself; keep the installed input profiles current.
    if crate::vr::steamvr_install::installed_driver_dir()
        .join("driver.vrdrivermanifest")
        .exists()
        && let Err(e) = crate::vr::steamvr_install::ensure_driver_input_profiles()
    {
        warn!(err = %e, "{}", crate::i18n::tr("failed to refresh SteamVR input profiles", "刷新 SteamVR 输入配置文件失败"));
    }
}

/// Populate initial display list off the Tokio async worker thread, and pre-warm
/// the Wayland ScreenCast portal in the background so KeepAlive is never blocked
/// when the headset later sends StartDisplayStreamingRequest.
pub(super) fn spawn_initial_display_scan(
    status: Arc<RwLock<RuntimeState>>,
    vdisp_mgr: VirtualDisplayManager,
    cfg: &ServerConfig,
) {
    let capture_source = cfg.capture_source;
    let global_backend = cfg.encoder_backend;
    let routing = cfg.encoder_routing;
    let display_overrides = cfg.display_encoders.clone();
    tokio::spawn(async move {
        vdisp_mgr.clean_up_wayfire_outputs().await;
        let mut displays = tokio::task::spawn_blocking(detect_displays)
            .await
            .unwrap_or_default();
        displays = vdisp_mgr.merge_detected_displays(displays).await;
        let prewarm_portal = crate::desktop::capture::needs_physical_portal(capture_source, global_backend)
            || display_overrides
                .values()
                .any(|s| crate::desktop::capture::needs_physical_portal(capture_source, s.backend))
            || (routing == crate::media::gpu::EncoderRouting::Nearest
                && displays.iter().any(|d| {
                    d.display_type
                        == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical as i32
                        && crate::media::gpu::smart_desktop_selection(&d.display_name)
                            .map(|s| s.backend)
                            .or_else(|| crate::media::gpu::display_gpu(&d.display_name).map(|g| g.preferred()))
                            .is_some_and(|b| crate::desktop::capture::needs_physical_portal(capture_source, b))
                }));
        if let Ok(mut guard) = status.write() {
            guard.displays = displays.clone();
            guard.displays_revision = guard.displays_revision.wrapping_add(1);
            guard.mark_changed();
        }
        if prewarm_portal {
            vdisp_mgr.ensure_physical_monitors_bg(displays);
        }
    });
}

/// Use only successful native niri enumeration, never a synthetic fallback monitor.
/// Debounce two identical snapshots and reject results racing an explicit display edit.
pub(super) fn spawn_niri_output_watcher(
    status: Arc<RwLock<RuntimeState>>,
    manager: VirtualDisplayManager,
    commands: broadcast::Sender<TrackingControlCmd>,
    mut stop: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut wl_rx = crate::desktop::niri::spawn_output_watch_rx(stop.clone());
        let mut poll_tick = tokio::time::interval(std::time::Duration::from_secs(
            if wl_rx.is_some() { 30 } else { 2 },
        ));
        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut candidate: Option<Vec<DisplayInfo>> = None;
        let mut confirm_at: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                ev = async {
                    match wl_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if ev.is_none() {
                        // Wayland connection closed; drop back to 2s NIRI_SOCKET polling.
                        wl_rx = None;
                        poll_tick = tokio::time::interval(std::time::Duration::from_secs(2));
                        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        continue;
                    }
                    confirm_at = Some(tokio::time::Instant::now() + Duration::from_millis(150));
                    continue;
                }
                _ = async {
                    match confirm_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    confirm_at = None;
                }
                _ = poll_tick.tick() => {}
            }
            let revision = status.read().map(|g| g.displays_revision).unwrap_or_default();
            let detected = tokio::task::spawn_blocking(|| crate::desktop::backend::primary().detect_displays()).await.ok().flatten();
            let Some(mut detected) = detected else { candidate = None; continue; };
            // A transient empty scan must not tear down all active streams.
            if detected.is_empty() { candidate = None; continue; }
            let managed_names = manager.managed_output_names();
            let observed: std::collections::HashSet<_> = detected.iter().map(|d| d.display_name.clone()).collect();
            detected = manager.merge_detected_displays(detected).await;
            for d in &mut detected {
                if managed_names.contains(&d.display_name) && !observed.contains(&d.display_name) { d.connected = false; }
            }
            if candidate.as_ref() != Some(&detected) {
                candidate = Some(detected);
                // When event-driven, schedule the confirming snapshot shortly
                // instead of waiting for the 30s safety-net tick.
                if wl_rx.is_some() {
                    confirm_at = Some(tokio::time::Instant::now() + Duration::from_millis(200));
                }
                continue;
            }
            if let Ok(mut g) = status.write() {
                if g.displays_revision != revision || g.portal_dialog_active() || g.displays == detected { continue; }
                g.displays = detected.clone();
                g.displays_revision = g.displays_revision.wrapping_add(1);
                g.mark_changed();
                let _ = commands.send(TrackingControlCmd::RefreshDisplayList(detected));
            }
        }
    });
}

/// Ensure SteamVR OpenVR driver (`driver_pico_linux.so`) is installed, registered in
/// openvrpaths.vrpath, and unblocked in steamvr.vrsettings before SteamVR starts.
pub(super) fn spawn_steamvr_driver_setup() {
    tokio::spawn(async {
        match tokio::task::spawn_blocking(ensure_steamvr_driver_ready).await {
            Ok(Ok(true)) => {
                info!("{}", crate::i18n::tr("SteamVR driver (driver_pico_linux.so) installed/registered/enabled cleanly", "SteamVR 驱动 (driver_pico_linux.so) 已完成安装、注册并启用"));
            }
            Ok(Ok(false)) => {}
            Ok(Err(e)) => {
                warn!(err = %e, "{}", crate::i18n::tr("SteamVR driver auto-setup skipped; run `./steamvr-driver/build.sh` if SteamVR cannot find PICO HMD", "已跳过 SteamVR 驱动自动配置；若 SteamVR 找不到 PICO 头显请运行 `./steamvr-driver/build.sh`"));
            }
            Err(e) => {
                warn!(err = %e, "{}", crate::i18n::tr("SteamVR driver auto-setup task panicked", "SteamVR 驱动自动配置任务发生异常"));
            }
        }
    });
}

pub(super) fn spawn_driver_connection_watcher(
    mut driver_conn_rx: watch::Receiver<bool>,
    status: Arc<RwLock<RuntimeState>>,
    tracking_cmd_tx: broadcast::Sender<TrackingControlCmd>,
    mut stop: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                res = stop.changed() => {
                    if res.is_err() || *stop.borrow() { break; }
                }
                res = driver_conn_rx.changed() => {
                    if res.is_err() { break; }
                    let connected = *driver_conn_rx.borrow();
                    if let Ok(mut guard) = status.write() {
                        guard.steamvr_driver_connected = connected;
                        guard.push_log(if connected {
                            crate::i18n::tr(
                                "SteamVR driver (driver_pico_linux.so) connected",
                                "SteamVR 驱动 (driver_pico_linux.so) 已连接",
                            )
                        } else {
                            crate::i18n::tr(
                                "SteamVR driver disconnected",
                                "SteamVR 驱动已断开",
                            )
                        });
                    }
                    let _ = tracking_cmd_tx.send(TrackingControlCmd::SteamVrDriverStateChanged(connected));
                }
            }
        }
    });
}

/// DP-desktop keeper: KWin remembers the PICO DP output as disabled after a DP-VR lease
/// (and the HMD usually drops DP before our session ends, so it cannot be restored then).
/// While no DP-VR session holds it, re-enable it whenever it is connected but undriven,
/// otherwise the HMD's DP desktop (needed to activate USB mode) never comes up.
pub(super) fn spawn_dp_desktop_keeper(mut keeper_stop: watch::Receiver<bool>) {
    const IDLE_SCAN_INTERVAL: Duration = Duration::from_secs(8);
    const HELD_POLL_INTERVAL: Duration = Duration::from_secs(1);
    const RELEASE_FOLLOWUP_DELAY: Duration = Duration::from_secs(2);

    tokio::spawn(async move {
        let mut was_held = false;
        let mut next_delay = Duration::ZERO;
        loop {
            if !next_delay.is_zero() {
                tokio::select! {
                    res = keeper_stop.changed() => {
                        if res.is_err() || *keeper_stop.borrow() { break; }
                    }
                    _ = tokio::time::sleep(next_delay) => {}
                }
            } else if *keeper_stop.borrow() {
                break;
            }

            if crate::session::dpvr_output_held() {
                was_held = true;
                next_delay = HELD_POLL_INTERVAL;
                continue;
            }
            let just_released = std::mem::replace(&mut was_held, false);
            // Both sysfs connector probing and `kscreen-doctor -j` are blocking I/O and may take
            // a moment while KWin handles a DP hotplug; run both off the async worker pool and
            // re-check `dpvr_output_held()` right before changing output state.
            match tokio::task::spawn_blocking(|| {
                if crate::session::dpvr_output_held() || !pico_hmd_connector_needs_enable() {
                    return Ok(Vec::new());
                }
                set_pico_hmd_outputs_enabled(true, crate::session::dpvr_output_held)
            })
            .await
            {
                Ok(Ok(changed)) if !changed.is_empty() => {
                    info!(outputs = ?changed, "{}", crate::i18n::tr("re-enabled PICO DP output in KDE for DP desktop mode", "已在 KDE 中为 DP 桌面模式重新启用 PICO DP 输出"));
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => debug!("{}", crate::tr_fmt!("DP desktop keeper: {e}", "DP 桌面保持服务：{e}")),
                Err(e) => debug!("{}", crate::tr_fmt!("DP desktop keeper task failed: {e}", "DP 桌面保持任务失败：{e}")),
            }
            next_delay = if just_released {
                RELEASE_FOLLOWUP_DELAY
            } else {
                IDLE_SCAN_INTERVAL
            };
        }
    });
}

/// Automatically arm Wayland InputCapture edge barriers when PCH is enabled on Wayland
/// so both CLI and GUI users can slide the mouse off any desktop edge directly into the HMD.
pub(super) fn spawn_auto_pch_barrier(
    cfg: &ServerConfig,
    tracking_cmd_tx: &broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: &broadcast::Sender<InputDeviceEvent>,
    status: &Arc<RwLock<RuntimeState>>,
) -> Option<PchPortalHandle> {
    if cfg.pch_enabled && cfg.pch_edge_capture && cfg.experimental_niri_pch {
        Some(spawn_experimental_niri_pch(
            cfg.pch_edge,
            tracking_cmd_tx.clone(),
            pch_input_tx.clone(),
            Arc::clone(status),
        ))
    } else if cfg.pch_enabled && cfg.pch_edge_capture && std::env::var("WAYLAND_DISPLAY").is_ok() {
        Some(spawn_wayland_pch_barrier(
            cfg.pch_edge,
            tracking_cmd_tx.clone(),
            pch_input_tx.clone(),
            Arc::clone(status),
        ))
    } else {
        None
    }
}
