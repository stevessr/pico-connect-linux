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
use futures_util::{Stream, StreamExt};
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};

use crate::desktop::display::{
    LogicalMonitorRect, arrange_virtual_outputs, detect_logical_rects, fill_missing_display_rects,
    virtual_output_rects,
};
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
    pub fn label(self) -> &'static str {
        match self {
            PchEdge::All => crate::i18n::tr("All outer desktop edges -> HMD", "全部桌面外边缘 -> 头显"),
            PchEdge::Right => crate::i18n::tr("Right desktop edge -> HMD", "桌面右边缘 -> 头显"),
            PchEdge::Left => crate::i18n::tr("Left desktop edge -> HMD", "桌面左边缘 -> 头显"),
            PchEdge::Top => crate::i18n::tr("Top desktop edge -> HMD", "桌面上边缘 -> 头显"),
            PchEdge::Bottom => crate::i18n::tr("Bottom desktop edge -> HMD", "桌面下边缘 -> 头显"),
        }
    }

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

/// Wait before the first InputCapture reconnect; doubles with every further attempt.
const RECONNECT_BASE_DELAY: Duration = Duration::from_millis(350);
/// Reconnects in a row before the barrier gives up.
const MAX_RECONNECTS: u32 = 6;
/// A session that stayed up this long resets the reconnect count.
const RECONNECT_STABLE_AFTER: Duration = Duration::from_secs(30);

/// Delay before reconnect `attempt` (counted from 0), or `None` once the attempts are used up.
fn reconnect_delay(attempt: u32) -> Option<Duration> {
    (attempt < MAX_RECONNECTS).then(|| RECONNECT_BASE_DELAY * 2u32.pow(attempt))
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
                set_portal_status(
                    &status,
                    crate::i18n::tr(
                        "Failed to initialize InputCapture runtime",
                        "初始化 InputCapture 运行时失败",
                    ),
                );
                return;
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                set_portal_status(
                    &status,
                    crate::i18n::tr(
                        "Requesting Wayland InputCapture portal permission...",
                        "正在请求 Wayland InputCapture 门户权限…",
                    ),
                );
                let mut stop_rx = stop_rx;
                let mut release_rx = release_rx;
                // Reconnects since the last session that stayed up for a while.
                let mut attempt: u32 = 0;
                loop {
                    let started = Instant::now();
                    match run_input_capture_loop(
                        edge,
                        &cmd_tx,
                        &pch_input_tx,
                        &status,
                        &mut stop_rx,
                        &mut release_rx,
                    )
                    .await
                    {
                        Ok(true) => {
                            if started.elapsed() >= RECONNECT_STABLE_AFTER {
                                attempt = 0;
                            }
                        }
                        Ok(false) => break,
                        // The zones that made the old session fail may still be settling.
                        Err(e) if attempt > 0 => {
                            warn!(attempt, "re-opening Wayland InputCapture failed: {e:#}");
                        }
                        Err(e) => {
                            warn!("Wayland InputCapture PCH stopped: {e:#}");
                            set_portal_status(
                                &status,
                                crate::tr_fmt!("Inactive: {e}", "未激活: {e}"),
                            );
                            push_runtime_log(
                                &Some(Arc::clone(&status)),
                                crate::tr_fmt!(
                                    "PCH edge input capture ended: {e}",
                                    "PCH 边缘输入捕获已结束: {e}"
                                ),
                            );
                            return;
                        }
                    }
                    let Some(delay) = reconnect_delay(attempt) else {
                        warn!(
                            attempt,
                            "Wayland InputCapture kept failing to re-arm, giving up"
                        );
                        set_portal_status(
                            &status,
                            crate::i18n::tr(
                                "Inactive: InputCapture kept failing to re-arm",
                                "未激活: InputCapture 持续重新布防失败",
                            ),
                        );
                        push_runtime_log(
                            &Some(Arc::clone(&status)),
                            crate::i18n::tr(
                                "PCH edge input capture ended: re-arming kept failing",
                                "PCH 边缘输入捕获已结束: 持续重新布防失败",
                            ),
                        );
                        return;
                    };
                    attempt += 1;
                    set_portal_status(
                        &status,
                        crate::i18n::tr(
                            "Reconnecting Wayland InputCapture...",
                            "正在重新连接 Wayland InputCapture…",
                        ),
                    );
                    // Compositors may publish another zone set as the output is positioned.
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {},
                        _ = stop_rx.changed() => break,
                    }
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                set_portal_status(&status, crate::i18n::tr("Stopped", "已停止"));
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
        let next = msg.into();
        if guard.pch_portal_status != next {
            guard.pch_portal_status = next;
            guard.mark_changed();
        }
    }
}

/// A zone as (x, y, width, height), the shape of the portal's regions.
type ZoneRect = (i32, i32, u32, u32);

fn build_edge_barriers(
    zones: &Zones,
    edge: PchEdge,
) -> (Vec<Barrier>, HashMap<u32, (PchEdge, LogicalMonitorRect)>) {
    let regions: Vec<ZoneRect> = zones
        .regions()
        .iter()
        .map(|r| (r.x_offset(), r.y_offset(), r.width(), r.height()))
        .collect();
    edge_barriers(&regions, edge, &virtual_output_rects())
}

/// Barriers for `edge` on the zones' outer edges (the portal refuses an edge shared with
/// another zone). Virtual displays (`virtual_rects`) are reached only through the headset, so
/// they get all their free edges whatever `edge` is, and the desktop's outer edges for `edge`
/// are those of the other zones.
fn edge_barriers(
    regions: &[ZoneRect],
    edge: PchEdge,
    virtual_rects: &[LogicalMonitorRect],
) -> (Vec<Barrier>, HashMap<u32, (PchEdge, LogicalMonitorRect)>) {
    let rect_of = |&(x, y, w, h): &ZoneRect| LogicalMonitorRect {
        x,
        y,
        width: w as i32,
        height: h as i32,
    };
    let is_virtual = |r: &ZoneRect| virtual_rects.contains(&rect_of(r));
    let desktop: Vec<LogicalMonitorRect> = match regions
        .iter()
        .filter(|r| !is_virtual(r))
        .map(rect_of)
        .collect::<Vec<_>>()
    {
        d if d.is_empty() => regions.iter().map(rect_of).collect(),
        d => d,
    };
    let min_x = desktop.iter().map(|r| r.x).min().unwrap_or(0);
    let min_y = desktop.iter().map(|r| r.y).min().unwrap_or(0);
    let max_x = desktop.iter().map(|r| r.x + r.width).max().unwrap_or(1920);
    let max_y = desktop.iter().map(|r| r.y + r.height).max().unwrap_or(1080);

    let mut barriers = Vec::new();
    let mut barrier_edges = HashMap::new();
    let mut next_id = 1u32;

    for (i, region) in regions.iter().enumerate() {
        let rect = rect_of(region);
        let (rx0, ry0) = (rect.x, rect.y);
        let (rx1, ry1) = (rx0 + rect.width, ry0 + rect.height);
        let others = || {
            regions
                .iter()
                .enumerate()
                .filter(move |(j, _)| *j != i)
                .map(|(_, o)| rect_of(o))
        };
        let overlaps_y = |o: &LogicalMonitorRect| o.y < ry1 && o.y + o.height > ry0;
        let overlaps_x = |o: &LogicalMonitorRect| o.x < rx1 && o.x + o.width > rx0;
        let free = |side: PchEdge| match side {
            PchEdge::Left => !others().any(|o| o.x + o.width == rx0 && overlaps_y(&o)),
            PchEdge::Right => !others().any(|o| o.x == rx1 && overlaps_y(&o)),
            PchEdge::Top => !others().any(|o| o.y + o.height == ry0 && overlaps_x(&o)),
            PchEdge::Bottom => !others().any(|o| o.y == ry1 && overlaps_x(&o)),
            PchEdge::All => false,
        };
        let wanted = |side: PchEdge| {
            if is_virtual(region) || edge == PchEdge::All {
                return true;
            }
            side == edge
                && match side {
                    PchEdge::Left => rx0 == min_x,
                    PchEdge::Right => rx1 == max_x,
                    PchEdge::Top => ry0 == min_y,
                    PchEdge::Bottom => ry1 == max_y,
                    PchEdge::All => false,
                }
        };
        for side in [PchEdge::Left, PchEdge::Right, PchEdge::Top, PchEdge::Bottom] {
            if !wanted(side) || !free(side) {
                continue;
            }
            let position = match side {
                PchEdge::Left => BarrierPosition::new(rx0, ry0, rx0, ry1 - 1),
                PchEdge::Right => BarrierPosition::new(rx1, ry0, rx1, ry1 - 1),
                PchEdge::Top => BarrierPosition::new(rx0, ry0, rx1 - 1, ry0),
                _ => BarrierPosition::new(rx0, ry1, rx1 - 1, ry1),
            };
            if let Some(id) = NonZeroU32::new(next_id) {
                barriers.push(Barrier::new(id, position));
                barrier_edges.insert(next_id, (side, rect));
                next_id += 1;
            }
        }
    }

    (barriers, barrier_edges)
}

async fn next_eis_capture_event(
    events: &mut (impl Stream<Item = Result<EiEvent, reis::Error>> + Unpin),
) -> Result<EiEvent> {
    match events.next().await {
        Some(Ok(EiEvent::Disconnected(_))) => anyhow::bail!("EIS disconnected"),
        Some(Ok(event)) => Ok(event),
        Some(Err(error)) => Err(error).context("EIS stream failed"),
        // Some backends close the socket directly when they shut down.
        None => anyhow::bail!("EIS stream ended"),
    }
}

async fn run_input_capture_loop(
    edge: PchEdge,
    cmd_tx: &broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: &broadcast::Sender<InputDeviceEvent>,
    status: &Arc<RwLock<RuntimeState>>,
    stop_rx: &mut watch::Receiver<bool>,
    release_rx: &mut tokio::sync::mpsc::Receiver<()>,
) -> Result<bool> {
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

    let mut closed_stream = session.receive_closed().await?;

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
        status,
        crate::tr_fmt!(
            "Armed: {} (move back onto PC window or press Ctrl+Alt+Esc to return)",
            "已就绪: {}（移回电脑窗口或按 Ctrl+Alt+Esc 返回）",
            edge.label()
        ),
    );
    push_runtime_log(
        &Some(Arc::clone(status)),
        crate::tr_fmt!(
            "Wayland InputCapture PCH armed ({})",
            "Wayland InputCapture PCH 已就绪（{}）",
            edge.label()
        ),
    );

    info!(?edge, "Wayland InputCapture PCH armed");

    let mut cmd_rx = cmd_tx.subscribe();
    let mut captured = false;
    let mut reconnect = false;
    let mut session_closed = false;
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
            closed = closed_stream.next() => {
                session_closed = closed.is_some();
                warn!("Wayland InputCapture session closed, reopening");
                reconnect = true;
                break;
            }
            Ok(TrackingControlCmd::ReleasePchCapture { cursor_pos }) = cmd_rx.recv() => {
                if captured {
                    release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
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
                        if let Err(e) = portal.enable(&session, EnableOptions::default()).await {
                            warn!(err = %e, "failed to re-enable InputCapture after release, reopening");
                            captured = false;
                            reconnect = true;
                            break;
                        }
                    }
                    captured = false;
                    last_release_at = Some(Instant::now());
                    set_portal_status(status, crate::tr_fmt!("Armed: {}", "已就绪: {}", edge.label()));
                    info!(?cursor_pos, "{}", crate::i18n::tr("HMD returned cursor focus -> released Wayland InputCapture back to Linux desktop", "头显交还光标焦点 -> 已释放 Wayland InputCapture 回 Linux 桌面"));
                    // Acknowledge the completed release before replaying headset IME input.
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                }
            }
            Some(()) = release_rx.recv() => {
                if captured {
                    release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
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
                    set_portal_status(status, crate::tr_fmt!("Armed: {}", "已就绪: {}", edge.label()));
                }
            }
            Some(act) = activated_stream.next() => {
                activation_id = act.activation_id();
                // Do not trap the user's cursor on the Linux desktop if no HMD is actively connected,
                // if a KDE/Wayland portal dialog (e.g. virtual display authorization) is open,
                // or during the brief post-release cooldown window (prevents immediate edge bounce-back).
                // A headset without PCH (PICO Connect 10.6, or PCH off) leaves the cursor where it is.
                let (hmd_connected, pch_available, portal_dialog_active) = status
                    .read()
                    .map(|s| (s.desktop_peer().is_some_and(|p| p.supports_pch()), s.pch_available, s.portal_dialog_active()))
                    .unwrap_or((false, false, false));
                let in_cooldown = last_release_at.is_some_and(|t| t.elapsed() < REENTRY_COOLDOWN);
                if !hmd_connected || !pch_available || portal_dialog_active || in_cooldown {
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
                let active_barrier = act
                    .barrier_id()
                    .and_then(|ab| match ab {
                        ashpd::desktop::input_capture::ActivatedBarrier::Barrier(id) => {
                            barrier_edges.get(&id.get()).copied()
                        }
                        _ => None,
                    });
                let fallback_edge = if edge == PchEdge::All { PchEdge::Right } else { edge };
                let active_edge = active_barrier.map_or(fallback_edge, |(direction, _)| direction);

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
                    let mut logical_rects = detect_logical_rects();
                    let displays = status
                        .read()
                        .map(|s| s.displays.clone())
                        .unwrap_or_default();
                    // Virtual displays: their compositor output carries another name.
                    fill_missing_display_rects(&mut logical_rects, &displays);
                    let barrier_rect = active_barrier.map(|(_, rect)| rect);
                    let mut best_dist = f64::MAX;
                    let mut matched_rect = None;
                    // The barrier's own display first: displays are kept apart, but the cursor
                    // may stand past the edge, nearer to another one.
                    if let Some(rect) = barrier_rect
                        && let Some(d) = displays
                            .iter()
                            .find(|d| logical_rects.get(&d.display_name) == Some(&rect))
                        && let Ok(id_num) = d.display_id.parse::<u64>()
                    {
                        exit_display_id = id_num;
                        matched_rect = Some(rect);
                    }
                    let by_barrier = matched_rect.is_some();
                    for d in displays.iter().filter(|_| !by_barrier) {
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
                                matched_rect = Some(*lr);
                            }
                        }
                    }
                    // The portal supplies logical geometry even when the desktop backend
                    // cannot query it (for example on Wayfire).
                    if matched_rect.is_none()
                        && let Some(rect) = barrier_rect
                        && let Some(display) = displays.iter().filter(|display| display.connected).find(|display| {
                            display.origin_x == rect.x as f32 && display.origin_y == rect.y as f32
                        })
                        && let Ok(id) = display.display_id.parse()
                    {
                        exit_display_id = id;
                    }
                    if let Some(rect) = matched_rect.or(barrier_rect) {
                        let x = f64::from(rect.x);
                        let y = f64::from(rect.y);
                        let width = f64::from(rect.width.max(1));
                        let height = f64::from(rect.height.max(1));
                        exit_x = ((f64::from(cx) - x) / width).clamp(0.0, 1.0) as f32;
                        exit_y = ((f64::from(cy) - y) / height).clamp(0.0, 1.0) as f32;
                        // Return inside the monitor to avoid immediately re-triggering capture.
                        let inset_x = 32.0_f64.min(width * 0.25);
                        let inset_y = 32.0_f64.min(height * 0.25);
                        safe_return_pos = Some((
                            f64::from(cx).clamp(x + inset_x, x + width - inset_x),
                            f64::from(cy).clamp(y + inset_y, y + height - inset_y),
                        ));
                    }
                }

                let _ = cmd_tx.send(TrackingControlCmd::SetPchRequest {
                    active: true,
                    display_id: exit_display_id,
                    pos_x: exit_x,
                    pos_y: exit_y,
                });
                set_portal_status(
                    status,
                    crate::i18n::tr(
                        "Active: cursor inside PICO HMD (move back onto PC window or press Ctrl+Alt+Esc to return)",
                        "已激活: 光标在 PICO 头显内（移回电脑窗口或按 Ctrl+Alt+Esc 返回）",
                    ),
                );
                info!(aid = ?activation_id, edge = ?active_edge, display_id = exit_display_id, exit_x, exit_y, pos = ?act.cursor_position(), "{}", crate::i18n::tr("PCH edge barrier triggered -> cursor entered HMD", "触发 PCH 边缘屏障 -> 光标已进入头显"));
            }
            Some(_deact) = deactivated_stream.next() => {
                if captured {
                    release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                    captured = false;
                    left_ctrl_down = false;
                    right_ctrl_down = false;
                    left_alt_down = false;
                    right_alt_down = false;
                    last_release_at = Some(Instant::now());
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                    set_portal_status(status, crate::tr_fmt!("Armed: {}", "已就绪: {}", edge.label()));
                }
            }
            Some(_dis) = disabled_stream.next() => {
                if captured {
                    release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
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
                    reconnect = true;
                    break;
                }
                set_portal_status(status, crate::tr_fmt!("Armed: {}", "已就绪: {}", edge.label()));
                info!("{}", crate::i18n::tr("re-enabled Wayland InputCapture barriers after Disabled signal", "收到 Disabled 信号后已重新启用 Wayland InputCapture 屏障"));
            }
            Some(_zc) = zones_changed_stream.next() => {
                if captured {
                    release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                    captured = false;
                    left_ctrl_down = false;
                    right_ctrl_down = false;
                    left_alt_down = false;
                    right_alt_down = false;
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                }
                // A virtual output that grew to its stream's size may touch another again; if
                // this moves outputs, the zones change once more and the barriers follow.
                let _ = tokio::task::spawn_blocking(arrange_virtual_outputs).await;
                let rearm = async {
                    let new_zones = portal
                        .zones(&session, GetZonesOptions::default())
                        .await?
                        .response()?;
                    let (new_barriers, new_edges) = build_edge_barriers(&new_zones, edge);
                    if new_barriers.is_empty() {
                        return Ok(new_edges);
                    }
                    let resp = portal
                        .set_pointer_barriers(
                            &session,
                            &new_barriers,
                            new_zones.zone_set(),
                            SetPointerBarriersOptions::default(),
                        )
                        .await?
                        .response()?;
                    if resp.failed_barriers().len() == new_barriers.len() {
                        return Ok(Default::default());
                    }
                    if !resp.failed_barriers().is_empty() {
                        warn!(failed = ?resp.failed_barriers(), "some updated InputCapture barriers failed");
                    }
                    portal.enable(&session, EnableOptions::default()).await?;
                    Ok::<_, ashpd::Error>(new_edges)
                }
                .await;
                match rearm {
                    Ok(new_edges) if !new_edges.is_empty() => {
                        barrier_edges = new_edges;
                        set_portal_status(status, crate::tr_fmt!("Armed: {}", "已就绪: {}", edge.label()));
                        debug!("updated and re-enabled Wayland InputCapture pointer barriers after monitor layout change");
                    }
                    Ok(_) => {
                        reconnect = true;
                        break;
                    }
                    Err(e) => {
                        warn!("InputCapture re-arm after ZonesChanged failed, reopening session: {e}");
                        reconnect = true;
                        break;
                    }
                }
            }
            item = next_eis_capture_event(&mut ei_stream) => {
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
                            release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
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
                            set_portal_status(status, crate::tr_fmt!("Armed: {}", "已就绪: {}", edge.label()));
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
                    Err(error) => {
                        warn!("Wayland InputCapture {error:#}, reopening session");
                        reconnect = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
        active: false,
        show_cursor: false,
    });
    if !session_closed {
        let cleanup = async {
            if captured {
                let mut ropts = ReleaseOptions::default();
                if let Some(aid) = activation_id {
                    ropts = ropts.set_activation_id(aid);
                }
                let _ = portal.release(&session, ropts).await;
            }
            let _ = session.close().await;
        };
        if reconnect {
            // A vanished backend may never answer cleanup of the old session.
            if tokio::time::timeout(Duration::from_secs(1), cleanup)
                .await
                .is_err()
            {
                debug!("timed out cleaning up closed InputCapture transport");
            }
        } else {
            cleanup.await;
        }
    }
    Ok(reconnect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn eis_eof_keeps_the_capture_select_arm_enabled() {
        let mut events = futures_util::stream::empty();
        tokio::select! {
            item = next_eis_capture_event(&mut events) => {
                assert_eq!(item.unwrap_err().to_string(), "EIS stream ended");
            }
            else => panic!("EOF disabled the InputCapture event arm"),
        }
    }

    fn rect(x: i32, y: i32, width: i32, height: i32) -> LogicalMonitorRect {
        LogicalMonitorRect {
            x,
            y,
            width,
            height,
        }
    }

    fn sides(
        regions: &[ZoneRect],
        edge: PchEdge,
        virt: &[LogicalMonitorRect],
    ) -> Vec<(PchEdge, LogicalMonitorRect)> {
        let (barriers, edges) = edge_barriers(regions, edge, virt);
        assert_eq!(barriers.len(), edges.len());
        let mut v: Vec<_> = edges.into_iter().collect();
        v.sort_by_key(|(id, _)| *id);
        v.into_iter().map(|(_, e)| e).collect()
    }

    // The 4K@2x monitor and two virtual displays moved apart by `isolate_virtual_output`.
    const MONITOR: ZoneRect = (0, 0, 1920, 1080);
    const VIRT_A: ZoneRect = (1984, 0, 3840, 2176);
    const VIRT_B: ZoneRect = (5888, 0, 1920, 1088);

    fn virt() -> Vec<LogicalMonitorRect> {
        vec![rect(1984, 0, 3840, 2176), rect(5888, 0, 1920, 1088)]
    }

    #[test]
    fn virtual_displays_get_all_four_edges_in_single_edge_mode() {
        let got = sides(&[MONITOR, VIRT_A, VIRT_B], PchEdge::Right, &virt());
        // The monitor is the desktop's right edge although the virtual displays lie further right.
        assert_eq!(got[0], (PchEdge::Right, rect(0, 0, 1920, 1080)));
        let a: Vec<_> = got
            .iter()
            .filter(|(_, r)| r.x == 1984)
            .map(|(e, _)| *e)
            .collect();
        let b: Vec<_> = got
            .iter()
            .filter(|(_, r)| r.x == 5888)
            .map(|(e, _)| *e)
            .collect();
        let all = vec![PchEdge::Left, PchEdge::Right, PchEdge::Top, PchEdge::Bottom];
        assert_eq!((a, b), (all.clone(), all));
        assert_eq!(got.len(), 9);
    }

    #[test]
    fn reconnects_back_off_and_stop() {
        assert_eq!(reconnect_delay(0), Some(RECONNECT_BASE_DELAY));
        assert_eq!(reconnect_delay(1), Some(RECONNECT_BASE_DELAY * 2));
        assert_eq!(
            reconnect_delay(MAX_RECONNECTS - 1),
            Some(RECONNECT_BASE_DELAY * 32)
        );
        assert_eq!(reconnect_delay(MAX_RECONNECTS), None);
    }

    #[test]
    fn shared_edges_get_no_barrier() {
        // Two monitors side by side and a virtual display still touching the second one.
        let regions = [
            (0, 0, 1920, 1080),
            (1920, 0, 1920, 1080),
            (3840, 0, 1280, 720),
        ];
        let got = sides(&regions, PchEdge::All, &[rect(3840, 0, 1280, 720)]);
        assert!(!got.contains(&(PchEdge::Right, rect(0, 0, 1920, 1080))));
        assert!(!got.contains(&(PchEdge::Left, rect(1920, 0, 1920, 1080))));
        assert!(!got.contains(&(PchEdge::Right, rect(1920, 0, 1920, 1080))));
        assert!(!got.contains(&(PchEdge::Left, rect(3840, 0, 1280, 720))));
        assert_eq!(got.len(), 8);
    }
}
