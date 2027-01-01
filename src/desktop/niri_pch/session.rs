use std::collections::HashSet;
use std::os::fd::AsFd;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::io::unix::AsyncFd;
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};
use wayland_client::Proxy;
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1;
use wayland_protocols::wp::pointer_constraints::zv1::client::zwp_locked_pointer_v1::ZwpLockedPointerV1;
use wayland_protocols::wp::pointer_constraints::zv1::client::zwp_pointer_constraints_v1::Lifetime;
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::ZwpRelativePointerV1;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    Anchor, KeyboardInteractivity,
};

use crate::desktop::pch_portal::{PchEdge, set_portal_status};
use crate::proto::ps_rpc::Vector;
use crate::proto::ps_rpc::pico_connect::{InputDeviceEvent, InputDeviceType};
use crate::runtime::{RuntimeState, TrackingControlCmd};

use super::wayland::{StripEdge, WaylandAction, WaylandSession, WaylandState, setup_wayland_session};

pub(super) const MAX_CONSECUTIVE_LOCK_FAILURES: u32 = 3;
const OUTPUT_RELOAD_DEBOUNCE: Duration = Duration::from_millis(200);

#[derive(Clone, Debug)]
struct PendingCapture {
    display_id: u64,
    exit_x: f32,
    exit_y: f32,
    output_name: String,
    edge: StripEdge,
}

#[derive(Default)]
pub(super) struct ScrollFrameState {
    pub(super) acc_x: f32,
    pub(super) acc_y: f32,
    pub(super) frame_axis_x: f64,
    pub(super) frame_axis_y: f64,
    pub(super) frame_v120_x: i32,
    pub(super) frame_v120_y: i32,
    pub(super) saw_v120_x: bool,
    pub(super) saw_v120_y: bool,
}

impl ScrollFrameState {
    pub(super) fn push_axis(&mut self, horizontal: bool, value: f64) {
        if horizontal {
            self.frame_axis_x += value;
        } else {
            self.frame_axis_y += value;
        }
    }

    pub(super) fn push_value120(&mut self, horizontal: bool, value120: i32) {
        if horizontal {
            self.saw_v120_x = true;
            self.frame_v120_x += value120;
        } else {
            self.saw_v120_y = true;
            self.frame_v120_y += value120;
        }
    }

    pub(super) fn flush(&mut self) -> Option<(f32, f32)> {
        if self.saw_v120_x {
            self.acc_x += self.frame_v120_x as f32 / 120.0;
        } else if self.frame_axis_x != 0.0 {
            self.acc_x += self.frame_axis_x as f32 / 15.0;
        }
        if self.saw_v120_y {
            self.acc_y += -(self.frame_v120_y as f32) / 120.0;
        } else if self.frame_axis_y != 0.0 {
            self.acc_y += -(self.frame_axis_y as f32) / 15.0;
        }
        self.frame_axis_x = 0.0;
        self.frame_axis_y = 0.0;
        self.frame_v120_x = 0;
        self.frame_v120_y = 0;
        self.saw_v120_x = false;
        self.saw_v120_y = false;

        let ix = self.acc_x.trunc();
        let iy = self.acc_y.trunc();
        if ix != 0.0 || iy != 0.0 {
            self.acc_x -= ix;
            self.acc_y -= iy;
            Some((ix, iy))
        } else {
            None
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

pub(super) fn sync_modifiers_from_keys(
    keys: &[u32],
    left_ctrl: &mut bool,
    right_ctrl: &mut bool,
    left_alt: &mut bool,
    right_alt: &mut bool,
) {
    *left_ctrl = keys.contains(&29);
    *right_ctrl = keys.contains(&97);
    *left_alt = keys.contains(&56);
    *right_alt = keys.contains(&100);
}

pub(super) fn should_fallback_on_lock_timeout(consecutive_failures: u32) -> bool {
    consecutive_failures >= MAX_CONSECUTIVE_LOCK_FAILURES
}

enum SessionOutcome {
    Stopped,
    Reload,
}

async fn wait_optional_deadline(deadline: Option<Instant>) {
    if let Some(at) = deadline {
        tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn recv_output_change(rx: &mut Option<tokio::sync::mpsc::Receiver<()>>) -> Option<()> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

// The compositor only needs a watchdog between requesting and obtaining
// a pointer lock. Idle/locked states should not wake every 50 ms.
pub(super) async fn wait_for_pointer_lock_timeout(
    captured: bool,
    locked: bool,
    deadline: Option<Instant>,
) {
    if let Some(at) = deadline.filter(|_| captured && !locked) {
        tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
    } else {
        std::future::pending::<()>().await;
    }
}

struct WatchStopGuard(watch::Sender<bool>);
impl Drop for WatchStopGuard {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

pub(super) async fn run_wayland_niri_pch(
    edge: PchEdge,
    cmd_tx: broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    status: Arc<RwLock<RuntimeState>>,
    mut stop_rx: watch::Receiver<bool>,
    release_rx: &mut tokio::sync::mpsc::Receiver<()>,
) -> Result<()> {
    let (watch_stop_tx, watch_stop_rx) = watch::channel(false);
    let _watch_guard = WatchStopGuard(watch_stop_tx);
    let mut outputs_rx = crate::desktop::niri::spawn_output_watch_rx(watch_stop_rx);
    let mut cmd_rx = cmd_tx.subscribe();
    let mut log_armed = true;

    loop {
        if *stop_rx.borrow() {
            return Ok(());
        }
        let outcome = run_wayland_niri_pch_once(
            edge,
            &cmd_tx,
            &mut cmd_rx,
            &pch_input_tx,
            &status,
            &mut stop_rx,
            release_rx,
            &mut outputs_rx,
            log_armed,
        )
        .await?;
        log_armed = false;
        match outcome {
            SessionOutcome::Stopped => return Ok(()),
            SessionOutcome::Reload => {
                debug!(
                    "{}",
                    crate::i18n::tr(
                        "output layout changed -> rebuilding niri Wayland PCH edge strips",
                        "输出布局已变化 -> 正在重建 niri Wayland PCH 边缘条"
                    )
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_wayland_niri_pch_once(
    edge: PchEdge,
    cmd_tx: &broadcast::Sender<TrackingControlCmd>,
    cmd_rx: &mut broadcast::Receiver<TrackingControlCmd>,
    pch_input_tx: &broadcast::Sender<InputDeviceEvent>,
    status: &Arc<RwLock<RuntimeState>>,
    stop_rx: &mut watch::Receiver<bool>,
    release_rx: &mut tokio::sync::mpsc::Receiver<()>,
    outputs_rx: &mut Option<tokio::sync::mpsc::Receiver<()>>,
    log_armed: bool,
) -> Result<SessionOutcome> {
    let WaylandSession {
        conn,
        mut queue,
        qh,
        seat,
        pointer,
        _keyboard,
        pointer_constraints,
        relative_pointer_mgr,
        shortcuts_inhibit_mgr,
        vpointer,
        mut state,
        logical_rects,
        layout_bounds,
        armed_msg,
    } = setup_wayland_session(edge, status, log_armed)?;

    #[allow(deprecated)]
    let async_fd = AsyncFd::new(conn.as_fd().try_clone_to_owned()?)?;

    let mut locked_pointer: Option<ZwpLockedPointerV1> = None;
    let mut relative_pointer: Option<ZwpRelativePointerV1> = None;
    let mut shortcuts_inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1> = None;

    let mut captured = false;
    let mut pointer_locked = false;
    let mut pending_capture: Option<PendingCapture> = None;
    let mut lock_deadline: Option<Instant> = None;
    let mut lock_failures: u32 = 0;
    let mut reload_pending = false;
    let mut reload_deadline: Option<Instant> = None;
    let mut last_release_at: Option<Instant> = None;
    let mut safe_return_pos: Option<(f64, f64)> = None;

    let mut move_acc_x: f32 = 0.0;
    let mut move_acc_y: f32 = 0.0;
    let mut scroll = ScrollFrameState::default();
    let mut left_ctrl_down = false;
    let mut right_ctrl_down = false;
    let mut left_alt_down = false;
    let mut right_alt_down = false;
    let mut pressed_keys: HashSet<u32> = HashSet::new();
    let mut pressed_buttons: HashSet<i32> = HashSet::new();

    const REENTRY_COOLDOWN: Duration = Duration::from_millis(350);
    const LOCK_VERIFY_TIMEOUT: Duration = Duration::from_millis(600);
    let start_time = Instant::now();
    let mut outcome = SessionOutcome::Stopped;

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

    let disarm_capture = |state: &mut WaylandState,
                          locked_pointer: &mut Option<ZwpLockedPointerV1>,
                          relative_pointer: &mut Option<ZwpRelativePointerV1>,
                          shortcuts_inhibitor: &mut Option<ZwpKeyboardShortcutsInhibitorV1>,
                          captured: &mut bool,
                          pointer_locked: &mut bool,
                          pending_capture: &mut Option<PendingCapture>,
                          lock_deadline: &mut Option<Instant>,
                          last_release_at: &mut Option<Instant>,
                          move_acc_x: &mut f32,
                          move_acc_y: &mut f32,
                          scroll: &mut ScrollFrameState,
                          return_pos: Option<(f64, f64)>| {
        if let Some(lp) = locked_pointer.take() {
            lp.destroy();
        }
        if let Some(rp) = relative_pointer.take() {
            rp.destroy();
        }
        if let Some(si) = shortcuts_inhibitor.take() {
            si.destroy();
        }
        if let Some(idx) = state.captured_idx.take()
            && let Some(strip) = state.strips.get(idx)
        {
            strip.layer_surface.set_anchor(strip.edge.anchor());
            let (w, h) = strip.edge.armed_size();
            strip.layer_surface.set_size(w, h);
            strip
                .layer_surface
                .set_keyboard_interactivity(KeyboardInteractivity::None);
            strip.surface.commit();
        }
        if let (Some(vp), Some(bounds), Some((rx, ry))) = (&vpointer, layout_bounds, return_pos) {
            let nx = ((rx - bounds.min_x as f64) / (bounds.span_x as f64)).clamp(0.0, 1.0);
            let ny = ((ry - bounds.min_y as f64) / (bounds.span_y as f64)).clamp(0.0, 1.0);
            let t = start_time.elapsed().as_millis() as u32;
            let extent = 10_000u32;
            vp.motion_absolute(
                t,
                (nx * extent as f64).round() as u32,
                (ny * extent as f64).round() as u32,
                extent,
                extent,
            );
            vp.frame();
        }
        let _ = conn.flush();
        *captured = false;
        *pointer_locked = false;
        *pending_capture = None;
        *lock_deadline = None;
        *last_release_at = Some(Instant::now());
        *move_acc_x = 0.0;
        *move_acc_y = 0.0;
        scroll.reset();
    };

    let mut pending_actions = Vec::with_capacity(32);
    loop {
        queue.dispatch_pending(&mut state)?;
        let _ = conn.flush();

        // Drain any Wayland actions produced by dispatch_pending, reusing capacity.
        pending_actions.clear();
        std::mem::swap(&mut pending_actions, &mut state.actions);
        for action in pending_actions.drain(..) {
            match action {
                WaylandAction::PointerEnter {
                    surface_id,
                    serial,
                    x,
                    y,
                } => {
                    if captured {
                        continue;
                    }
                    let Some(idx) = state.strips.iter().position(|s| s.surface.id() == surface_id)
                    else {
                        continue;
                    };
                    let (hmd_connected, portal_dialog_active) = status
                        .read()
                        .map(|s| (s.desktop_peer().is_some_and(|p| p.supports_pch()), s.portal_dialog_active()))
                        .unwrap_or((false, false));
                    let in_cooldown =
                        last_release_at.is_some_and(|t| t.elapsed() < REENTRY_COOLDOWN);
                    if !hmd_connected || portal_dialog_active || in_cooldown {
                        continue;
                    }

                    let strip = &state.strips[idx];
                    let (exit_x, exit_y) = match strip.edge {
                        StripEdge::Right => (
                            0.0_f32,
                            (y as f32 / strip.configured_h.max(1) as f32).clamp(0.0, 1.0),
                        ),
                        StripEdge::Left => (
                            1.0_f32,
                            (y as f32 / strip.configured_h.max(1) as f32).clamp(0.0, 1.0),
                        ),
                        StripEdge::Top => (
                            (x as f32 / strip.configured_w.max(1) as f32).clamp(0.0, 1.0),
                            1.0_f32,
                        ),
                        StripEdge::Bottom => (
                            (x as f32 / strip.configured_w.max(1) as f32).clamp(0.0, 1.0),
                            0.0_f32,
                        ),
                    };

                    if let Some(lr) = logical_rects.get(&strip.output_name) {
                        let inset_x = (24.0_f64).min((lr.width as f64) * 0.25);
                        let inset_y = (24.0_f64).min((lr.height as f64) * 0.25);
                        let raw_x = match strip.edge {
                            StripEdge::Right => lr.x as f64 + lr.width as f64 - inset_x,
                            StripEdge::Left => lr.x as f64 + inset_x,
                            _ => lr.x as f64 + x,
                        };
                        let raw_y = match strip.edge {
                            StripEdge::Bottom => lr.y as f64 + lr.height as f64 - inset_y,
                            StripEdge::Top => lr.y as f64 + inset_y,
                            _ => lr.y as f64 + y,
                        };
                        safe_return_pos = Some((
                            raw_x.clamp(lr.x as f64 + inset_x, (lr.x + lr.width) as f64 - inset_x),
                            raw_y.clamp(lr.y as f64 + inset_y, (lr.y + lr.height) as f64 - inset_y),
                        ));
                    }

                    let exit_display_id = status
                        .read()
                        .ok()
                        .and_then(|s| {
                            s.displays
                                .iter()
                                .find(|d| d.display_name == strip.output_name)
                                .or_else(|| s.displays.iter().find(|d| d.main_display))
                                .or_else(|| s.displays.first())
                                .and_then(|d| d.display_id.parse::<u64>().ok())
                        })
                        .unwrap_or(1);

                    // Expand strip to fullscreen Overlay surface, lock pointer, and commit so
                    // pointer-constraints / shortcuts-inhibit state is committed atomically.
                    strip
                        .layer_surface
                        .set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
                    strip.layer_surface.set_size(0, 0);
                    strip
                        .layer_surface
                        .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
                    pointer.set_cursor(serial, None, 0, 0);
                    locked_pointer = Some(pointer_constraints.lock_pointer(
                        &strip.surface,
                        &pointer,
                        None,
                        Lifetime::Persistent,
                        &qh,
                        (),
                    ));
                    relative_pointer = Some(relative_pointer_mgr.get_relative_pointer(&pointer, &qh, ()));
                    if let Some(mgr) = &shortcuts_inhibit_mgr {
                        shortcuts_inhibitor =
                            Some(mgr.inhibit_shortcuts(&strip.surface, &seat, &qh, ()));
                    }
                    strip.surface.commit();
                    let _ = conn.flush();

                    state.captured_idx = Some(idx);
                    captured = true;
                    pointer_locked = false;
                    pending_capture = Some(PendingCapture {
                        display_id: exit_display_id,
                        exit_x,
                        exit_y,
                        output_name: strip.output_name.clone(),
                        edge: strip.edge,
                    });
                    lock_deadline = Some(Instant::now() + LOCK_VERIFY_TIMEOUT);
                    debug!(
                        output = %strip.output_name,
                        edge = ?strip.edge,
                        "{}",
                        crate::i18n::tr(
                            "niri Wayland PCH edge triggered -> waiting for zwp_locked_pointer_v1 lock",
                            "触发 niri Wayland PCH 边缘 -> 等待 zwp_locked_pointer_v1 锁定确认"
                        )
                    );
                }
                WaylandAction::PointerLeave { surface_id } if captured && !pointer_locked => {
                    let matches_active = state
                        .captured_idx
                        .and_then(|idx| state.strips.get(idx))
                        .is_some_and(|s| s.surface.id() == surface_id);
                    if matches_active {
                        left_ctrl_down = false;
                        right_ctrl_down = false;
                        left_alt_down = false;
                        right_alt_down = false;
                        disarm_capture(
                            &mut state,
                            &mut locked_pointer,
                            &mut relative_pointer,
                            &mut shortcuts_inhibitor,
                            &mut captured,
                            &mut pointer_locked,
                            &mut pending_capture,
                            &mut lock_deadline,
                            &mut last_release_at,
                            &mut move_acc_x,
                            &mut move_acc_y,
                            &mut scroll,
                            None,
                        );
                        set_portal_status(status, armed_msg.clone());
                        debug!(
                            "{}",
                            crate::i18n::tr(
                                "pointer left PCH strip before lock -> cancelled attempt",
                                "指针在锁定完成前离开边缘条 -> 已取消本次捕获"
                            )
                        );
                        if reload_pending {
                            outcome = SessionOutcome::Reload;
                            break;
                        }
                    }
                }
                WaylandAction::Locked => {
                    lock_failures = 0;
                    if captured && !pointer_locked {
                        pointer_locked = true;
                        lock_deadline = None;
                        if let Some(pending) = pending_capture.take() {
                            let _ = cmd_tx.send(TrackingControlCmd::SetPchRequest {
                                active: true,
                                display_id: pending.display_id,
                                pos_x: pending.exit_x,
                                pos_y: pending.exit_y,
                            });
                            set_portal_status(
                                status,
                                "Active (niri Wayland): cursor inside PICO HMD (Ctrl+Alt+Esc to return)",
                            );
                            info!(
                                output = %pending.output_name,
                                edge = ?pending.edge,
                                display_id = pending.display_id,
                                "{}",
                                crate::i18n::tr(
                                    "niri Wayland PCH locked -> cursor entered HMD",
                                    "niri Wayland PCH 已锁定 -> 光标已进入头显"
                                )
                            );
                        }
                    } else {
                        debug!("{}", crate::i18n::tr("niri zwp_locked_pointer_v1 locked", "Niri 已锁定指针（zwp_locked_pointer_v1）"));
                    }
                }
                WaylandAction::Unlocked => {
                    if captured {
                        let was_locked = pointer_locked;
                        release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                        left_ctrl_down = false;
                        right_ctrl_down = false;
                        left_alt_down = false;
                        right_alt_down = false;
                        disarm_capture(
                            &mut state,
                            &mut locked_pointer,
                            &mut relative_pointer,
                            &mut shortcuts_inhibitor,
                            &mut captured,
                            &mut pointer_locked,
                            &mut pending_capture,
                            &mut lock_deadline,
                            &mut last_release_at,
                            &mut move_acc_x,
                            &mut move_acc_y,
                            &mut scroll,
                            was_locked.then_some(safe_return_pos).flatten(),
                        );
                        if was_locked {
                            let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
                                active: false,
                                show_cursor: false,
                            });
                        }
                        set_portal_status(status, armed_msg.clone());
                        if reload_pending {
                            outcome = SessionOutcome::Reload;
                            break;
                        }
                    }
                }
                WaylandAction::StripClosed { idx } => {
                    if captured && state.captured_idx == Some(idx) {
                        let was_locked = pointer_locked;
                        release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                        left_ctrl_down = false;
                        right_ctrl_down = false;
                        left_alt_down = false;
                        right_alt_down = false;
                        disarm_capture(
                            &mut state,
                            &mut locked_pointer,
                            &mut relative_pointer,
                            &mut shortcuts_inhibitor,
                            &mut captured,
                            &mut pointer_locked,
                            &mut pending_capture,
                            &mut lock_deadline,
                            &mut last_release_at,
                            &mut move_acc_x,
                            &mut move_acc_y,
                            &mut scroll,
                            None,
                        );
                        if was_locked {
                            let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
                                active: false,
                                show_cursor: false,
                            });
                        }
                        outcome = SessionOutcome::Reload;
                        break;
                    }
                    reload_pending = true;
                    if !captured {
                        reload_deadline = Some(Instant::now() + OUTPUT_RELOAD_DEBOUNCE);
                    }
                }
                WaylandAction::PointerMotionRel { dx, dy } if captured && pointer_locked => {
                    move_acc_x += dx as f32;
                    move_acc_y += dy as f32;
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
                WaylandAction::PointerButton { button, down } if captured && pointer_locked => {
                    let pico_btn = match button {
                        272 => Some(0),
                        273 => Some(1),
                        274 => Some(2),
                        275 => Some(3),
                        276 => Some(4),
                        _ => None,
                    };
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
                WaylandAction::PointerAxis { horizontal, value }
                    if captured && pointer_locked =>
                {
                    scroll.push_axis(horizontal, value);
                }
                WaylandAction::PointerAxisValue120 {
                    horizontal,
                    value120,
                } if captured && pointer_locked => {
                    scroll.push_value120(horizontal, value120);
                }
                WaylandAction::PointerFrame if captured && pointer_locked => {
                    if let Some((ix, iy)) = scroll.flush() {
                        let _ = pch_input_tx.send(InputDeviceEvent {
                            r#type: InputDeviceType::KInputDeviceMouse as i32,
                            keycode: 101,
                            down: false,
                            relative: Some(Vector { x: ix, y: iy, z: 0.0 }),
                            absolute: None,
                        });
                    }
                }
                WaylandAction::KeyboardEnter { keys } => {
                    sync_modifiers_from_keys(
                        &keys,
                        &mut left_ctrl_down,
                        &mut right_ctrl_down,
                        &mut left_alt_down,
                        &mut right_alt_down,
                    );
                }
                WaylandAction::KeyboardKey { key, down } if captured && pointer_locked => {
                    match key {
                        29 => left_ctrl_down = down,
                        97 => right_ctrl_down = down,
                        56 => left_alt_down = down,
                        100 => right_alt_down = down,
                        _ => {}
                    }
                    if down
                        && key == 1
                        && (left_ctrl_down || right_ctrl_down)
                        && (left_alt_down || right_alt_down)
                    {
                        release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                        left_ctrl_down = false;
                        right_ctrl_down = false;
                        left_alt_down = false;
                        right_alt_down = false;
                        disarm_capture(
                            &mut state,
                            &mut locked_pointer,
                            &mut relative_pointer,
                            &mut shortcuts_inhibitor,
                            &mut captured,
                            &mut pointer_locked,
                            &mut pending_capture,
                            &mut lock_deadline,
                            &mut last_release_at,
                            &mut move_acc_x,
                            &mut move_acc_y,
                            &mut scroll,
                            safe_return_pos,
                        );
                        let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
                            active: false,
                            show_cursor: false,
                        });
                        set_portal_status(status, armed_msg.clone());
                        info!(
                            "{}",
                            crate::i18n::tr(
                                "Ctrl+Alt+Esc emergency release pressed -> cursor returned to Linux desktop",
                                "按下 Ctrl+Alt+Esc 紧急释放快捷键 -> 光标已返回 Linux 桌面"
                            )
                        );
                        if reload_pending {
                            outcome = SessionOutcome::Reload;
                            break;
                        }
                        continue;
                    }
                    if down {
                        pressed_keys.insert(key);
                    } else {
                        pressed_keys.remove(&key);
                    }
                    let _ = pch_input_tx.send(InputDeviceEvent {
                        r#type: InputDeviceType::KInputDeviceKeyboardUInput as i32,
                        keycode: key as i32,
                        down,
                        relative: None,
                        absolute: None,
                    });
                }
                _ => {}
            }
        }

        if matches!(outcome, SessionOutcome::Reload) {
            break;
        }

        let read_guard = conn.prepare_read();
        tokio::select! {
            res = stop_rx.changed() => {
                drop(read_guard);
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            Some(()) = recv_output_change(outputs_rx) => {
                drop(read_guard);
                reload_pending = true;
                if !captured {
                    reload_deadline = Some(Instant::now() + OUTPUT_RELOAD_DEBOUNCE);
                }
            }
            _ = wait_optional_deadline(reload_deadline) => {
                drop(read_guard);
                reload_deadline = None;
                if reload_pending && !captured {
                    outcome = SessionOutcome::Reload;
                    break;
                }
            }
            Ok(TrackingControlCmd::ReleasePchCapture { cursor_pos }) = cmd_rx.recv() => {
                drop(read_guard);
                if captured {
                    let was_locked = pointer_locked;
                    release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                    left_ctrl_down = false;
                    right_ctrl_down = false;
                    left_alt_down = false;
                    right_alt_down = false;
                    disarm_capture(
                        &mut state,
                        &mut locked_pointer,
                        &mut relative_pointer,
                        &mut shortcuts_inhibitor,
                        &mut captured,
                        &mut pointer_locked,
                        &mut pending_capture,
                        &mut lock_deadline,
                        &mut last_release_at,
                        &mut move_acc_x,
                        &mut move_acc_y,
                        &mut scroll,
                        was_locked.then(|| cursor_pos.or(safe_return_pos)).flatten(),
                    );
                    set_portal_status(status, armed_msg.clone());
                    // Synchronize the layer surface's keyboard interactivity change with
                    // the compositor before the session injects queued headset keys.
                    queue.roundtrip(&mut state)?;
                    if was_locked {
                        let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                    }
                    if reload_pending {
                        outcome = SessionOutcome::Reload;
                        break;
                    }
                }
            }
            Some(()) = release_rx.recv() => {
                drop(read_guard);
                if captured {
                    let was_locked = pointer_locked;
                    release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                    left_ctrl_down = false;
                    right_ctrl_down = false;
                    left_alt_down = false;
                    right_alt_down = false;
                    disarm_capture(
                        &mut state,
                        &mut locked_pointer,
                        &mut relative_pointer,
                        &mut shortcuts_inhibitor,
                        &mut captured,
                        &mut pointer_locked,
                        &mut pending_capture,
                        &mut lock_deadline,
                        &mut last_release_at,
                        &mut move_acc_x,
                        &mut move_acc_y,
                        &mut scroll,
                        was_locked.then_some(safe_return_pos).flatten(),
                    );
                    if was_locked {
                        let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
                            active: false,
                            show_cursor: false,
                        });
                    }
                    set_portal_status(status, armed_msg.clone());
                    if reload_pending {
                        outcome = SessionOutcome::Reload;
                        break;
                    }
                }
            }
            _ = wait_for_pointer_lock_timeout(captured, pointer_locked, lock_deadline) => {
                drop(read_guard);
                if captured
                    && !pointer_locked
                    && lock_deadline.is_some_and(|d| Instant::now() >= d)
                {
                    lock_failures += 1;
                    left_ctrl_down = false;
                    right_ctrl_down = false;
                    left_alt_down = false;
                    right_alt_down = false;
                    disarm_capture(
                        &mut state,
                        &mut locked_pointer,
                        &mut relative_pointer,
                        &mut shortcuts_inhibitor,
                        &mut captured,
                        &mut pointer_locked,
                        &mut pending_capture,
                        &mut lock_deadline,
                        &mut last_release_at,
                        &mut move_acc_x,
                        &mut move_acc_y,
                        &mut scroll,
                        None,
                    );
                    if should_fallback_on_lock_timeout(lock_failures) {
                        bail!("compositor did not grant zwp_locked_pointer_v1 on layer-shell surface ({lock_failures} consecutive timeouts)");
                    }
                    warn!(
                        attempt = lock_failures,
                        max = MAX_CONSECUTIVE_LOCK_FAILURES,
                        "{}",
                        crate::i18n::tr(
                            "niri did not grant pointer lock in time; cancelling this capture attempt",
                            "niri 未及时授予指针锁定；已取消本次捕获，可再次移向边缘重试"
                        )
                    );
                    set_portal_status(
                        status,
                        format!(
                            "Lock timeout ({lock_failures}/{MAX_CONSECUTIVE_LOCK_FAILURES}) — {armed_msg}"
                        ),
                    );
                    if reload_pending {
                        outcome = SessionOutcome::Reload;
                        break;
                    }
                }
            }
            ready = async_fd.readable() => {
                let mut guard = ready?;
                let mut next_rg = read_guard;
                loop {
                    let Some(rg) = next_rg else {
                        // Buffered events are already queued for dispatch_pending() at loop top.
                        break;
                    };
                    match rg.read() {
                        Ok(0) => {
                            guard.clear_ready();
                            break;
                        }
                        Ok(_) => {
                            // Keep draining until WouldBlock so edge-triggered epoll cannot stall.
                            next_rg = conn.prepare_read();
                        }
                        Err(wayland_client::backend::WaylandError::Io(ref e))
                            if e.kind() == std::io::ErrorKind::WouldBlock =>
                        {
                            guard.clear_ready();
                            break;
                        }
                        Err(e) => return Err(e).context("reading Wayland socket"),
                    }
                }
            }
        }
    }

    if captured {
        let was_locked = pointer_locked;
        release_held_inputs(pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
        disarm_capture(
            &mut state,
            &mut locked_pointer,
            &mut relative_pointer,
            &mut shortcuts_inhibitor,
            &mut captured,
            &mut pointer_locked,
            &mut pending_capture,
            &mut lock_deadline,
            &mut last_release_at,
            &mut move_acc_x,
            &mut move_acc_y,
            &mut scroll,
            was_locked.then_some(safe_return_pos).flatten(),
        );
        if was_locked {
            let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
                active: false,
                show_cursor: false,
            });
        }
    }
    for strip in state.strips.drain(..) {
        strip.layer_surface.destroy();
        if let Some(vp) = strip.viewport {
            vp.destroy();
        }
        strip.surface.destroy();
    }
    if let Some(buf) = state.buffer.take() {
        buf.destroy();
    }
    if let Some(vp) = vpointer {
        vp.destroy();
    }
    let _ = conn.flush();
    Ok(outcome)
}
