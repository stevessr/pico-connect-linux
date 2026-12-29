use std::collections::HashSet;
use std::os::fd::AsFd;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::io::unix::AsyncFd;
use tokio::sync::{broadcast, watch};
use tracing::{debug, info};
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

pub(super) async fn run_wayland_niri_pch(
    edge: PchEdge,
    cmd_tx: broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    status: Arc<RwLock<RuntimeState>>,
    mut stop_rx: watch::Receiver<bool>,
    release_rx: &mut tokio::sync::mpsc::Receiver<()>,
) -> Result<()> {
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
    } = setup_wayland_session(edge, &status)?;

    #[allow(deprecated)]
    let async_fd = AsyncFd::new(conn.as_fd().try_clone_to_owned()?)?;
    let mut cmd_rx = cmd_tx.subscribe();

    let mut locked_pointer: Option<ZwpLockedPointerV1> = None;
    let mut relative_pointer: Option<ZwpRelativePointerV1> = None;
    let mut shortcuts_inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1> = None;

    let mut captured = false;
    let mut pointer_locked = false;
    let mut lock_deadline: Option<Instant> = None;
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
    const LOCK_VERIFY_TIMEOUT: Duration = Duration::from_millis(600);
    let start_time = Instant::now();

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
                          lock_deadline: &mut Option<Instant>,
                          last_release_at: &mut Option<Instant>,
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
        *lock_deadline = None;
        *last_release_at = Some(Instant::now());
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

                    // Expand strip to fullscreen Overlay surface & lock pointer.
                    strip
                        .layer_surface
                        .set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
                    strip.layer_surface.set_size(0, 0);
                    strip
                        .layer_surface
                        .set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
                    strip.surface.commit();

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
                    let _ = conn.flush();

                    state.captured_idx = Some(idx);
                    captured = true;
                    pointer_locked = false;
                    lock_deadline = Some(Instant::now() + LOCK_VERIFY_TIMEOUT);

                    let _ = cmd_tx.send(TrackingControlCmd::SetPchRequest {
                        active: true,
                        display_id: exit_display_id,
                        pos_x: exit_x,
                        pos_y: exit_y,
                    });
                    set_portal_status(
                        &status,
                        "Active (niri Wayland): cursor inside PICO HMD (Ctrl+Alt+Esc to return)",
                    );
                    info!(
                        output = %strip.output_name,
                        edge = ?strip.edge,
                        display_id = exit_display_id,
                        "{}",
                        crate::i18n::tr(
                            "niri Wayland PCH edge triggered -> cursor entered HMD",
                            "触发 niri Wayland PCH 边缘 -> 光标已进入头显"
                        )
                    );
                }
                WaylandAction::Locked => {
                    pointer_locked = true;
                    lock_deadline = None;
                    debug!("{}", crate::i18n::tr("niri zwp_locked_pointer_v1 locked", "Niri 已锁定指针（zwp_locked_pointer_v1）"));
                }
                WaylandAction::Unlocked => {
                    if captured {
                        release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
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
                            &mut lock_deadline,
                            &mut last_release_at,
                            safe_return_pos,
                        );
                        let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
                            active: false,
                            show_cursor: false,
                        });
                        set_portal_status(&status, armed_msg.clone());
                    }
                }
                WaylandAction::PointerMotionRel { dx, dy } if captured => {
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
                WaylandAction::PointerButton { button, down } if captured => {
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
                WaylandAction::PointerAxis { horizontal, value } if captured => {
                    if horizontal {
                        scroll_acc_x += (value as f32) / 15.0;
                    } else {
                        scroll_acc_y += -(value as f32) / 15.0;
                    }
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
                WaylandAction::KeyboardKey { key, down } if captured => {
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
                        release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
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
                            &mut lock_deadline,
                            &mut last_release_at,
                            safe_return_pos,
                        );
                        let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
                            active: false,
                            show_cursor: false,
                        });
                        set_portal_status(&status, armed_msg.clone());
                        info!(
                            "{}",
                            crate::i18n::tr(
                                "Ctrl+Alt+Esc emergency release pressed -> cursor returned to Linux desktop",
                                "按下 Ctrl+Alt+Esc 紧急释放快捷键 -> 光标已返回 Linux 桌面"
                            )
                        );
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

        let read_guard = conn.prepare_read();
        tokio::select! {
            res = stop_rx.changed() => {
                drop(read_guard);
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            Ok(TrackingControlCmd::ReleasePchCapture { cursor_pos }) = cmd_rx.recv() => {
                drop(read_guard);
                if captured {
                    release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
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
                        &mut lock_deadline,
                        &mut last_release_at,
                        cursor_pos.or(safe_return_pos),
                    );
                    set_portal_status(&status, armed_msg.clone());
                    // Synchronize the layer surface's keyboard interactivity change with
                    // the compositor before the session injects queued headset keys.
                    queue.roundtrip(&mut state)?;
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                }
            }
            Some(()) = release_rx.recv() => {
                drop(read_guard);
                if captured {
                    release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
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
                        &mut lock_deadline,
                        &mut last_release_at,
                        safe_return_pos,
                    );
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
                        active: false,
                        show_cursor: false,
                    });
                    set_portal_status(&status, armed_msg.clone());
                }
            }
            _ = wait_for_pointer_lock_timeout(captured, pointer_locked, lock_deadline) => {
                drop(read_guard);
                if captured
                    && !pointer_locked
                    && lock_deadline.is_some_and(|d| Instant::now() >= d)
                {
                    release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
                    disarm_capture(
                        &mut state,
                        &mut locked_pointer,
                        &mut relative_pointer,
                        &mut shortcuts_inhibitor,
                        &mut captured,
                        &mut pointer_locked,
                        &mut lock_deadline,
                        &mut last_release_at,
                        safe_return_pos,
                    );
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
                        active: false,
                        show_cursor: false,
                    });
                    bail!("compositor did not grant zwp_locked_pointer_v1 on layer-shell surface");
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
        release_held_inputs(&pch_input_tx, &mut pressed_keys, &mut pressed_buttons);
        disarm_capture(
            &mut state,
            &mut locked_pointer,
            &mut relative_pointer,
            &mut shortcuts_inhibitor,
            &mut captured,
            &mut pointer_locked,
            &mut lock_deadline,
            &mut last_release_at,
            safe_return_pos,
        );
    }
    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
        active: false,
        show_cursor: false,
    });
    for strip in state.strips.drain(..) {
        strip.layer_surface.destroy();
        strip.surface.destroy();
    }
    if let Some(vp) = vpointer {
        vp.destroy();
    }
    let _ = conn.flush();
    Ok(())
}
