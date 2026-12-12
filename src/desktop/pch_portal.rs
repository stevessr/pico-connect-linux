//! True Wayland / KDE Plasma 6 Seamless Edge-Crossing Mouse & Keyboard Sharing (PCH)
//! using `org.freedesktop.portal.InputCapture` (v2) + `reis` (pure-Rust `libei` / EIS).
//!
//! When enabled:
//! 1. Places an invisible 1-pixel Pointer Barrier along the chosen outer edge of the Linux desktop
//!    (Right / Left / Top / Bottom edge across all KDE monitors).
//! 2. When the user physically slides their mouse across that monitor edge, KDE KWin traps the
//!    desktop cursor, emits `Activated`, and streams real relative mouse deltas, clicks, scroll,
//!    and full Linux evdev keyboard keys over the EIS Unix socket.
//! 3. This module immediately activates PCH on the PICO headset (`PCHActiveEvent` + `PCHRequestEvent`)
//!    and forwards every mouse/keyboard event as `InputDeviceEvent` directly into the headset!
//! 4. Moving the HMD cursor back onto any PC desktop window OR pressing `Ctrl + Alt + Esc`
//!    releases the InputCapture portal and smoothly returns the cursor to the KDE desktop!

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ashpd::desktop::input_capture::{
    Barrier, BarrierPosition, Capabilities, ConnectToEISOptions, CreateSession2Options,
    CreateSessionOptions, EnableOptions, GetZonesOptions, InputCapture, ReleaseOptions,
    SetPointerBarriersOptions, StartOptions, Zones,
};
use futures_util::StreamExt;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};

use crate::desktop::display::detect_logical_rects;
use crate::proto::ps_rpc::Vector;
use crate::proto::ps_rpc::pico_connect::{InputDeviceEvent, InputDeviceType};
use crate::runtime::{RuntimeState, TrackingControlCmd, push_runtime_log};

/// Which outer edge of the Linux desktop transitions the mouse into the PICO headset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PchEdge {
    All,
    Right,
    Left,
    Top,
    Bottom,
}

impl PchEdge {
    pub fn label_en(self) -> &'static str {
        match self {
            PchEdge::All => "All outer desktop edges -> HMD",
            PchEdge::Right => "Right desktop edge -> HMD",
            PchEdge::Left => "Left desktop edge -> HMD",
            PchEdge::Top => "Top desktop edge -> HMD",
            PchEdge::Bottom => "Bottom desktop edge -> HMD",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            PchEdge::All => "桌面全部外边缘 → 进入头显",
            PchEdge::Right => "桌面最右边缘 → 进入头显",
            PchEdge::Left => "桌面最左边缘 → 进入头显",
            PchEdge::Top => "桌面最上边缘 → 进入头显",
            PchEdge::Bottom => "桌面最下边缘 → 进入头显",
        }
    }
}

/// Handle to stop or force-release an active Wayland InputCapture edge barrier session.
pub struct PchPortalHandle {
    stop_tx: watch::Sender<bool>,
    release_tx: tokio::sync::mpsc::Sender<()>,
    alive: Arc<AtomicBool>,
}

impl PchPortalHandle {
    pub(crate) fn from_parts(
        stop_tx: watch::Sender<bool>,
        release_tx: tokio::sync::mpsc::Sender<()>,
        alive: Arc<AtomicBool>,
    ) -> Self {
        Self {
            stop_tx,
            release_tx,
            alive,
        }
    }

    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }

    pub fn release_cursor(&self) {
        let _ = self.release_tx.try_send(());
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

impl Drop for PchPortalHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct AliveGuard(Arc<AtomicBool>);
impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Start the native Wayland `org.freedesktop.portal.InputCapture` + `reis` EIS barrier loop.
pub fn spawn_wayland_pch_barrier(
    edge: PchEdge,
    cmd_tx: broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    status: Arc<RwLock<RuntimeState>>,
) -> PchPortalHandle {
    let (stop_tx, stop_rx) = watch::channel(false);
    let (release_tx, release_rx) = tokio::sync::mpsc::channel::<()>(8);
    let alive = Arc::new(AtomicBool::new(true));
    let alive_thread = Arc::clone(&alive);

    // Run on a dedicated current-thread runtime + LocalSet because `reis::EiConvertEventStream` is `!Send`.
    let spawn_res = std::thread::Builder::new()
        .name("pico-pch-portal".into())
        .spawn(move || {
            let _guard = AliveGuard(alive_thread);
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                set_portal_status(&status, "Failed to initialize InputCapture runtime");
                return;
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                set_portal_status(
                    &status,
                    "Requesting Wayland InputCapture portal permission...",
                );
                if let Err(e) = run_input_capture_loop(
                    edge,
                    cmd_tx,
                    pch_input_tx,
                    Arc::clone(&status),
                    stop_rx,
                    release_rx,
                )
                .await
                {
                    let msg = format!("{e:#}");
                    if msg.contains("CreateSession failed") || super::niri::active() {
                        info!(reason = %msg, "{}", crate::i18n::tr("Wayland InputCapture PCH unavailable", "Wayland InputCapture PCH 不可用"));
                    } else {
                        warn!(reason = %msg, "{}", crate::i18n::tr("Wayland InputCapture PCH stopped", "Wayland InputCapture PCH 已停止"));
                    }
                    set_portal_status(&status, format!("Inactive: {e}"));
                    push_runtime_log(
                        &Some(Arc::clone(&status)),
                        format!("PCH edge input capture ended: {e}"),
                    );
                } else {
                    set_portal_status(&status, "Stopped");
                }
            });
        });

    if spawn_res.is_err() {
        alive.store(false, Ordering::Release);
    }

    PchPortalHandle {
        stop_tx,
        release_tx,
        alive,
    }
}

pub(crate) fn set_portal_status(status: &Arc<RwLock<RuntimeState>>, msg: impl Into<String>) {
    if let Ok(mut guard) = status.write() {
        guard.pch_portal_status = msg.into();
    }
}

fn build_edge_barriers(zones: &Zones, edge: PchEdge) -> (Vec<Barrier>, HashMap<u32, PchEdge>) {
    let regions = zones.regions();
    if regions.is_empty() {
        return (Vec::new(), HashMap::new());
    }

    let min_x = regions.iter().map(|r| r.x_offset()).min().unwrap_or(0);
    let min_y = regions.iter().map(|r| r.y_offset()).min().unwrap_or(0);
    let max_x = regions
        .iter()
        .map(|r| r.x_offset() + r.width() as i32)
        .max()
        .unwrap_or(1920);
    let max_y = regions
        .iter()
        .map(|r| r.y_offset() + r.height() as i32)
        .max()
        .unwrap_or(1080);

    let mut barriers = Vec::new();
    let mut barrier_edges = HashMap::new();
    let mut next_id = 1u32;

    let mut push_barrier = |p: BarrierPosition, dir: PchEdge| {
        if let Some(id) = NonZeroU32::new(next_id) {
            barriers.push(Barrier::new(id, p));
            barrier_edges.insert(next_id, dir);
            next_id += 1;
        }
    };

    for (i, r) in regions.iter().enumerate() {
        let rx0 = r.x_offset();
        let ry0 = r.y_offset();
        let rx1 = rx0 + r.width() as i32;
        let ry1 = ry0 + r.height() as i32;

        if edge == PchEdge::All {
            let has_left = regions.iter().enumerate().any(|(j, o)| {
                j != i
                    && o.x_offset() + o.width() as i32 == rx0
                    && o.y_offset() < ry1
                    && o.y_offset() + o.height() as i32 > ry0
            });
            let has_right = regions.iter().enumerate().any(|(j, o)| {
                j != i
                    && o.x_offset() == rx1
                    && o.y_offset() < ry1
                    && o.y_offset() + o.height() as i32 > ry0
            });
            let has_top = regions.iter().enumerate().any(|(j, o)| {
                j != i
                    && o.y_offset() + o.height() as i32 == ry0
                    && o.x_offset() < rx1
                    && o.x_offset() + o.width() as i32 > rx0
            });
            let has_bottom = regions.iter().enumerate().any(|(j, o)| {
                j != i
                    && o.y_offset() == ry1
                    && o.x_offset() < rx1
                    && o.x_offset() + o.width() as i32 > rx0
            });

            if !has_left {
                push_barrier(BarrierPosition::new(rx0, ry0, rx0, ry1 - 1), PchEdge::Left);
            }
            if !has_right {
                push_barrier(BarrierPosition::new(rx1, ry0, rx1, ry1 - 1), PchEdge::Right);
            }
            if !has_top {
                push_barrier(BarrierPosition::new(rx0, ry0, rx1 - 1, ry0), PchEdge::Top);
            }
            if !has_bottom {
                push_barrier(
                    BarrierPosition::new(rx0, ry1, rx1 - 1, ry1),
                    PchEdge::Bottom,
                );
            }
        } else {
            // Place barrier only on outer segments matching the selected desktop edge
            let pos = match edge {
                PchEdge::Right if rx1 == max_x => {
                    Some((BarrierPosition::new(rx1, ry0, rx1, ry1 - 1), PchEdge::Right))
                }
                PchEdge::Left if rx0 == min_x => {
                    Some((BarrierPosition::new(rx0, ry0, rx0, ry1 - 1), PchEdge::Left))
                }
                PchEdge::Top if ry0 == min_y => {
                    Some((BarrierPosition::new(rx0, ry0, rx1 - 1, ry0), PchEdge::Top))
                }
                PchEdge::Bottom if ry1 == max_y => Some((
                    BarrierPosition::new(rx0, ry1, rx1 - 1, ry1),
                    PchEdge::Bottom,
                )),
                _ => None,
            };
            if let Some((p, dir)) = pos {
                push_barrier(p, dir);
            }
        }
    }

    (barriers, barrier_edges)
}

async fn run_input_capture_loop(
    edge: PchEdge,
    cmd_tx: broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    status: Arc<RwLock<RuntimeState>>,
    mut stop_rx: watch::Receiver<bool>,
    mut release_rx: tokio::sync::mpsc::Receiver<()>,
) -> Result<()> {
    // Use a private session-bus connection. `InputCapture::new()` would use ashpd's process-wide
    // shared connection, and if this thread happened to create it, zbus would run that
    // connection's I/O on this thread's runtime: stopping the barrier would then break the
    // shared connection with "i/o error" for every other portal user (ScreenCast capture).
    let bus = ashpd::zbus::Connection::session()
        .await
        .context("Failed to connect to the D-Bus session bus")?;
    let portal = InputCapture::with_connection(bus)
        .await
        .context("Failed to connect to org.freedesktop.portal.InputCapture")?;

    let caps = Capabilities::KEYBOARD | Capabilities::POINTER;
    let session = match portal
        .create_session2(CreateSession2Options::default())
        .await
    {
        Ok(sess) => {
            portal
                .start(&sess, None, StartOptions::default().set_capabilities(caps))
                .await
                .context("InputCapture Start failed")?
                .response()
                .context("InputCapture permission denied or cancelled")?;
            sess
        }
        Err(ashpd::Error::RequiresVersion(_, _)) => {
            let (sess, _) = portal
                .create_session(None, CreateSessionOptions::default().set_capabilities(caps))
                .await
                .context("InputCapture v1 CreateSession failed")?;
            sess
        }
        Err(e) => return Err(e.into()),
    };

    let zones = portal
        .zones(&session, GetZonesOptions::default())
        .await
        .context("GetZones failed")?
        .response()
        .context("GetZones response")?;
    let (barriers, mut barrier_edges) = build_edge_barriers(&zones, edge);
    if barriers.is_empty() {
        let _ = session.close().await;
        return Err(anyhow::anyhow!(
            "Failed to generate edge pointer barriers from desktop zones"
        ));
    }

    let barrier_resp = portal
        .set_pointer_barriers(
            &session,
            &barriers,
            zones.zone_set(),
            SetPointerBarriersOptions::default(),
        )
        .await
        .context("SetPointerBarriers failed")?
        .response()?;
    if !barrier_resp.failed_barriers().is_empty() {
        warn!(failed = ?barrier_resp.failed_barriers(), "{}", crate::i18n::tr("some InputCapture pointer barriers failed", "部分 InputCapture 指针屏障创建失败"));
    }

    // Connect to KWin EIS (Emulated Input Server) socket
    let eis_fd = portal
        .connect_to_eis(&session, ConnectToEISOptions::default())
        .await
        .context("ConnectToEIS failed")?;
    let unix_stream = UnixStream::from(eis_fd);
    unix_stream.set_nonblocking(true)?;
    let ei_ctx = ei::Context::new(unix_stream).context("init reis ei::Context")?;
    let (_ei_conn, mut ei_stream) = ei_ctx
        .handshake_tokio("pico-connect-linux", ei::handshake::ContextType::Receiver)
        .await
        .map_err(|e| anyhow::anyhow!("EIS handshake failed: {e:?}"))?;

    // Arm the edge barrier!
    portal
        .enable(&session, EnableOptions::default())
        .await
        .context("InputCapture Enable failed")?;

    let mut activated_stream = portal.receive_activated().await?;
    let mut deactivated_stream = portal.receive_deactivated().await?;
    let mut disabled_stream = portal.receive_disabled().await?;
    let mut zones_changed_stream = portal.receive_zones_changed().await?;

    let _ = cmd_tx.send(TrackingControlCmd::SetPchEnabled(true));
    set_portal_status(
        &status,
        format!(
            "Armed: {} (move back onto PC window or press Ctrl+Alt+Esc to return)",
            edge.label_en()
        ),
    );
    push_runtime_log(
        &Some(Arc::clone(&status)),
        format!("Wayland InputCapture PCH armed ({})", edge.label_en()),
    );

    let mut cmd_rx = cmd_tx.subscribe();
    let mut captured = false;
    let mut activation_id: Option<u32> = None;
    let mut last_release_at: Option<Instant> = None;
    let mut safe_return_pos: Option<(f64, f64)> = None;
    let mut move_acc_x: f32 = 0.0;
    let mut move_acc_y: f32 = 0.0;
    let mut scroll_acc_x: f32 = 0.0;
    let mut scroll_acc_y: f32 = 0.0;
    let mut left_ctrl_down = false;
    let mut right_ctrl_down = false;
    let mut left_alt_down = false;
    let mut right_alt_down = false;
    let mut pressed_keys: HashSet<u32> = HashSet::new();
    let mut pressed_buttons: HashSet<i32> = HashSet::new();

    const REENTRY_COOLDOWN: Duration = Duration::from_millis(350);

    let release_held_inputs = |pch_tx: &broadcast::Sender<InputDeviceEvent>,
                               keys: &mut HashSet<u32>,
                               buttons: &mut HashSet<i32>| {
        for btn in buttons.drain() {
            let _ = pch_tx.send(InputDeviceEvent {
                r#type: InputDeviceType::KInputDeviceMouse as i32,
                keycode: btn,
                down: false,
                relative: None,
                absolute: None,
            });
        }
        for key in keys.drain() {
            let _ = pch_tx.send(InputDeviceEvent {
                r#type: InputDeviceType::KInputDeviceKeyboardUInput as i32,
                keycode: key as i32,
                down: false,
                relative: None,
                absolute: None,
            });
        }
    };

    loop {
        tokio::select! {
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            Ok(TrackingControlCmd::ReleasePchCapture { cursor_pos }) = cmd_rx.recv() => {
                if captured {
                    release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                    left_ctrl_down = false;
                    right_ctrl_down = false;
                    left_alt_down = false;
                    right_alt_down = false;
                    let mut ropts = ReleaseOptions::default();
                    if let Some(aid) = activation_id {
                        ropts = ropts.set_activation_id(aid);
                    }
                    if let Some(pos) = cursor_pos.or(safe_return_pos) {
                        ropts = ropts.set_cursor_position(pos);
                    }
                    if let Err(err) = portal.release(&session, ropts).await {
                        warn!(%err, "{}", crate::i18n::tr("PCH capture release failed; withholding headset keyboard replay", "释放 PCH 输入捕获失败，暂不回放头显键盘事件"));
                        continue;
                    }
                    captured = false;
                    last_release_at = Some(Instant::now());
                    set_portal_status(&status, format!("Armed: {}", edge.label_en()));
                    info!(?cursor_pos, "{}", crate::i18n::tr("HMD returned cursor focus -> released Wayland InputCapture back to Linux desktop", "头显交还光标焦点 -> 已释放 Wayland InputCapture 回 Linux 桌面"));
                    // Acknowledge the completed release before replaying headset IME input.
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                }
            }
            Some(()) = release_rx.recv() => {
                if captured {
                    release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                    left_ctrl_down = false;
                    right_ctrl_down = false;
                    left_alt_down = false;
                    right_alt_down = false;
                    let mut ropts = ReleaseOptions::default();
                    if let Some(aid) = activation_id {
                        ropts = ropts.set_activation_id(aid);
                    }
                    if let Some(pos) = safe_return_pos {
                        ropts = ropts.set_cursor_position(pos);
                    }
                    let _ = portal.release(&session, ropts).await;
                    captured = false;
                    last_release_at = Some(Instant::now());
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                    set_portal_status(&status, format!("Armed: {}", edge.label_en()));
                }
            }
            Some(act) = activated_stream.next() => {
                activation_id = act.activation_id();
                // Do not trap the user's cursor on the Linux desktop if no HMD is actively connected,
                // if a KDE/Wayland portal dialog (e.g. virtual display authorization) is open,
                // or during the brief post-release cooldown window (prevents immediate edge bounce-back).
                let (hmd_connected, portal_dialog_active) = status
                    .read()
                    .map(|s| (s.connected_peer.as_ref().is_some_and(|p| p.supports_pch()), s.portal_dialog_active))
                    .unwrap_or((false, false));
                let in_cooldown = last_release_at.is_some_and(|t| t.elapsed() < REENTRY_COOLDOWN);
                if !hmd_connected || portal_dialog_active || in_cooldown {
                    let mut ropts = ReleaseOptions::default();
                    if let Some(aid) = activation_id {
                        ropts = ropts.set_activation_id(aid);
                    }
                    if (in_cooldown || portal_dialog_active)
                        && let Some(pos) = safe_return_pos {
                            ropts = ropts.set_cursor_position(pos);
                        }
                    let _ = portal.release(&session, ropts).await;
                    continue;
                }

                captured = true;
                move_acc_x = 0.0;
                move_acc_y = 0.0;
                scroll_acc_x = 0.0;
                scroll_acc_y = 0.0;
                left_ctrl_down = false;
                right_ctrl_down = false;
                left_alt_down = false;
                right_alt_down = false;
                pressed_keys.clear();
                pressed_buttons.clear();
                let active_edge = act
                    .barrier_id()
                    .and_then(|ab| match ab {
                        ashpd::desktop::input_capture::ActivatedBarrier::Barrier(id) => {
                            barrier_edges.get(&id.get()).copied()
                        }
                        _ => None,
                    })
                    .unwrap_or(if edge == PchEdge::All { PchEdge::Right } else { edge });

                // Map cursor exit position `(cx, cy)` to the exact PICO `display_id` and normalized
                // edge coordinate `(0.0..=1.0)` so `PCHRequestEvent` spawns the HMD cursor right
                // where the mouse left the monitor.
                let mut exit_display_id: u64 = 1;
                let mut exit_x: f32 = match active_edge {
                    PchEdge::Left => 0.0,
                    PchEdge::Right | PchEdge::All => 1.0,
                    _ => 0.5,
                };
                let mut exit_y: f32 = match active_edge {
                    PchEdge::Top => 0.0,
                    PchEdge::Bottom => 1.0,
                    _ => 0.5,
                };
                if let Some((cx, cy)) = act.cursor_position() {
                    let logical_rects = detect_logical_rects();
                    let displays = status
                        .read()
                        .map(|s| s.displays.clone())
                        .unwrap_or_default();
                    let mut best_dist = f64::MAX;
                    for d in &displays {
                        if let Some(lr) = logical_rects.get(&d.display_name) {
                            let dx = if (cx as f64) < lr.x as f64 {
                                lr.x as f64 - cx as f64
                            } else if (cx as f64) > (lr.x + lr.width) as f64 {
                                cx as f64 - (lr.x + lr.width) as f64
                            } else {
                                0.0
                            };
                            let dy = if (cy as f64) < lr.y as f64 {
                                lr.y as f64 - cy as f64
                            } else if (cy as f64) > (lr.y + lr.height) as f64 {
                                cy as f64 - (lr.y + lr.height) as f64
                            } else {
                                0.0
                            };
                            let dist = dx * dx + dy * dy;
                            if dist < best_dist {
                                best_dist = dist;
                                if let Ok(id_num) = d.display_id.parse::<u64>() {
                                    exit_display_id = id_num;
                                }
                                exit_x = (((cx as f64 - lr.x as f64) / lr.width.max(1) as f64)
                                    .clamp(0.0, 1.0)) as f32;
                                exit_y = (((cy as f64 - lr.y as f64) / lr.height.max(1) as f64)
                                    .clamp(0.0, 1.0)) as f32;
                                // Compute a safe interior coordinate (32px inset from all edges of this monitor)
                                // for Ctrl+Alt+Esc or fallback cursor return so KWin won't re-trigger the barrier.
                                let inset_x = (32.0_f64).min((lr.width as f64) * 0.25);
                                let inset_y = (32.0_f64).min((lr.height as f64) * 0.25);
                                let sx = (cx as f64).clamp(
                                    lr.x as f64 + inset_x,
                                    (lr.x + lr.width) as f64 - inset_x,
                                );
                                let sy = (cy as f64).clamp(
                                    lr.y as f64 + inset_y,
                                    (lr.y + lr.height) as f64 - inset_y,
                                );
                                safe_return_pos = Some((sx, sy));
                            }
                        }
                    }
                }

                let _ = cmd_tx.send(TrackingControlCmd::SetPchRequest {
                    active: true,
                    display_id: exit_display_id,
                    pos_x: exit_x,
                    pos_y: exit_y,
                });
                set_portal_status(&status, "Active: cursor inside PICO HMD (move back onto PC window or press Ctrl+Alt+Esc to return)");
                info!(aid = ?activation_id, edge = ?active_edge, display_id = exit_display_id, exit_x, exit_y, pos = ?act.cursor_position(), "{}", crate::i18n::tr("PCH edge barrier triggered -> cursor entered HMD", "触发 PCH 边缘屏障 -> 光标已进入头显"));
            }
            Some(_deact) = deactivated_stream.next() => {
                if captured {
                    release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                    captured = false;
                    left_ctrl_down = false;
                    right_ctrl_down = false;
                    left_alt_down = false;
                    right_alt_down = false;
                    last_release_at = Some(Instant::now());
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                    set_portal_status(&status, format!("Armed: {}", edge.label_en()));
                }
            }
            Some(_dis) = disabled_stream.next() => {
                if captured {
                    release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                    captured = false;
                    left_ctrl_down = false;
                    right_ctrl_down = false;
                    left_alt_down = false;
                    right_alt_down = false;
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                }
                warn!("{}", crate::i18n::tr("Wayland InputCapture session was disabled by compositor; attempting to re-enable", "Wayland InputCapture 会话被合成器禁用；正在尝试重新启用"));
                if let Err(e) = portal.enable(&session, EnableOptions::default()).await {
                    warn!(err = %e, "{}", crate::i18n::tr("failed to re-enable InputCapture after Disabled signal", "收到 Disabled 信号后重新启用 InputCapture 失败"));
                    set_portal_status(&status, format!("Disabled by compositor: {e}"));
                    break;
                }
                set_portal_status(&status, format!("Armed: {}", edge.label_en()));
                info!("{}", crate::i18n::tr("re-enabled Wayland InputCapture barriers after Disabled signal", "收到 Disabled 信号后已重新启用 Wayland InputCapture 屏障"));
            }
            Some(_zc) = zones_changed_stream.next() => {
                if captured {
                    release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                    captured = false;
                    left_ctrl_down = false;
                    right_ctrl_down = false;
                    left_alt_down = false;
                    right_alt_down = false;
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                }
                if let Ok(req) = portal.zones(&session, GetZonesOptions::default()).await
                    && let Ok(new_zones) = req.response() {
                        let (new_barriers, new_edges) = build_edge_barriers(&new_zones, edge);
                        if !new_barriers.is_empty() {
                            barrier_edges = new_edges;
                            match portal
                                .set_pointer_barriers(
                                    &session,
                                    &new_barriers,
                                    new_zones.zone_set(),
                                    SetPointerBarriersOptions::default(),
                                )
                                .await
                            {
                                Ok(req) => {
                                    if let Ok(resp) = req.response()
                                        && !resp.failed_barriers().is_empty() {
                                            warn!(failed = ?resp.failed_barriers(), "{}", crate::i18n::tr("some updated InputCapture barriers failed", "部分更新后的 InputCapture 屏障创建失败"));
                                        }
                                    if let Err(e) = portal.enable(&session, EnableOptions::default()).await {
                                        warn!(err = %e, "{}", crate::i18n::tr("failed to re-enable InputCapture after ZonesChanged", "ZonesChanged 后重新启用 InputCapture 失败"));
                                        set_portal_status(&status, format!("Failed to re-arm barriers: {e}"));
                                        break;
                                    } else {
                                        set_portal_status(&status, format!("Armed: {}", edge.label_en()));
                                        debug!("{}", crate::i18n::tr("updated and re-enabled InputCapture pointer barriers after monitor layout change", "显示器布局变化后已更新并重新启用 InputCapture 指针屏障"));
                                    }
                                }
                                Err(e) => warn!(err = %e, "{}", crate::i18n::tr("SetPointerBarriers after ZonesChanged failed", "ZonesChanged 后调用 SetPointerBarriers 失败")),
                            }
                        }
                    }
            }
            Some(item) = ei_stream.next() => {
                match item {
                    Ok(EiEvent::SeatAdded(ev)) => {
                        ev.seat.bind_capabilities(
                            DeviceCapability::Pointer
                                | DeviceCapability::PointerAbsolute
                                | DeviceCapability::Button
                                | DeviceCapability::Scroll
                                | DeviceCapability::Keyboard,
                        );
                        let _ = ei_ctx.flush();
                    }
                    Ok(EiEvent::PointerMotion(m)) if captured => {
                        // Official PICO ReverseControlProcessor: keycode 100 = relative mouse move.
                        // HMD casts float delta to int (truncating fractions), so accumulate subpixels here.
                        move_acc_x += m.dx;
                        move_acc_y += m.dy;
                        let ix = move_acc_x.trunc();
                        let iy = move_acc_y.trunc();
                        if ix != 0.0 || iy != 0.0 {
                            move_acc_x -= ix;
                            move_acc_y -= iy;
                            let _ = pch_input_tx.send(InputDeviceEvent {
                                r#type: InputDeviceType::KInputDeviceMouse as i32,
                                keycode: 100,
                                down: false,
                                relative: Some(Vector { x: ix, y: iy, z: 0.0 }),
                                absolute: None,
                            });
                        }
                    }
                    Ok(EiEvent::Button(b)) if captured => {
                        let down = b.state == ei::button::ButtonState::Press;
                        // Official PICO ReverseControlProcessor mouse button keycodes:
                        // 0=BTN_LEFT(272), 1=BTN_RIGHT(273), 2=BTN_MIDDLE(274), 3=BTN_BACK(278/side 275), 4=BTN_FORWARD(277/extra 276)
                        let pico_btn = match b.button {
                            272 => Some(0),
                            273 => Some(1),
                            274 => Some(2),
                            275 => Some(3),
                            276 => Some(4),
                            _ => None,
                        };
                        debug!(
                            button = b.button,
                            state = ?b.state,
                            down,
                            pico_btn = ?pico_btn,
                            "{}", crate::i18n::tr("PCH mouse button -> HMD", "向头显发送 PCH 鼠标按键事件")
                        );
                        if let Some(keycode) = pico_btn {
                            if down {
                                pressed_buttons.insert(keycode);
                            } else {
                                pressed_buttons.remove(&keycode);
                            }
                            let _ = pch_input_tx.send(InputDeviceEvent {
                                r#type: InputDeviceType::KInputDeviceMouse as i32,
                                keycode,
                                down,
                                relative: None,
                                absolute: None,
                            });
                        }
                    }
                    Ok(EiEvent::ScrollDelta(s)) if captured => {
                        // Official PICO ReverseControlProcessor: keycode 101 = wheel (relative.x=hwheel, relative.y=vwheel)
                        scroll_acc_x += s.dx / 15.0;
                        scroll_acc_y += -s.dy / 15.0;
                        let ix = scroll_acc_x.trunc();
                        let iy = scroll_acc_y.trunc();
                        if ix != 0.0 || iy != 0.0 {
                            scroll_acc_x -= ix;
                            scroll_acc_y -= iy;
                            let _ = pch_input_tx.send(InputDeviceEvent {
                                r#type: InputDeviceType::KInputDeviceMouse as i32,
                                keycode: 101,
                                down: false,
                                relative: Some(Vector { x: ix, y: iy, z: 0.0 }),
                                absolute: None,
                            });
                        }
                    }
                    Ok(EiEvent::ScrollDiscrete(s)) if captured => {
                        let ix = (s.discrete_dx as f32 / 120.0).round();
                        let iy = -(s.discrete_dy as f32 / 120.0).round();
                        if ix != 0.0 || iy != 0.0 {
                            let _ = pch_input_tx.send(InputDeviceEvent {
                                r#type: InputDeviceType::KInputDeviceMouse as i32,
                                keycode: 101,
                                down: false,
                                relative: Some(Vector { x: ix, y: iy, z: 0.0 }),
                                absolute: None,
                            });
                        }
                    }
                    Ok(EiEvent::KeyboardKey(k)) if captured => {
                        let down = k.state == ei::keyboard::KeyState::Press;
                        // Track Ctrl (evdev 29/97) and Alt (evdev 56/100) for Ctrl+Alt+Esc emergency release!
                        match k.key {
                            29 => left_ctrl_down = down,
                            97 => right_ctrl_down = down,
                            56 => left_alt_down = down,
                            100 => right_alt_down = down,
                            _ => {}
                        }
                        if down
                            && k.key == 1 // KEY_ESC
                            && (left_ctrl_down || right_ctrl_down)
                            && (left_alt_down || right_alt_down)
                        {
                            release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                            left_ctrl_down = false;
                            right_ctrl_down = false;
                            left_alt_down = false;
                            right_alt_down = false;
                            let mut ropts = ReleaseOptions::default();
                            if let Some(aid) = activation_id {
                                ropts = ropts.set_activation_id(aid);
                            }
                            if let Some(pos) = safe_return_pos {
                                ropts = ropts.set_cursor_position(pos);
                            }
                            let _ = portal.release(&session, ropts).await;
                            captured = false;
                            last_release_at = Some(Instant::now());
                            let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                            set_portal_status(&status, format!("Armed: {}", edge.label_en()));
                            info!("{}", crate::i18n::tr("Ctrl+Alt+Esc emergency release pressed -> cursor returned to Linux desktop", "按下 Ctrl+Alt+Esc 紧急释放快捷键 -> 光标已返回 Linux 桌面"));
                            continue;
                        }
                        if down {
                            pressed_keys.insert(k.key);
                        } else {
                            pressed_keys.remove(&k.key);
                        }
                        let _ = pch_input_tx.send(InputDeviceEvent {
                            r#type: InputDeviceType::KInputDeviceKeyboardUInput as i32,
                            keycode: k.key as i32,
                            down,
                            relative: None,
                            absolute: None,
                        });
                    }
                    Ok(EiEvent::Disconnected(_)) => break,
                    Err(e) => {
                        debug!("{}", crate::tr_fmt!("EIS stream error: {e:?}", "EIS 流错误：{e:?}"));
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    if captured {
        let mut ropts = ReleaseOptions::default();
        if let Some(aid) = activation_id {
            ropts = ropts.set_activation_id(aid);
        }
        let _ = portal.release(&session, ropts).await;
    }
    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
        active: false,
        show_cursor: false,
    });
    let _ = session.close().await;
    Ok(())
}
