use std::collections::HashSet;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ashpd::desktop::input_capture::{
    Capabilities, ConnectToEISOptions, CreateSession2Options, CreateSessionOptions,
    EnableOptions, GetZonesOptions, InputCapture, ReleaseOptions, SetPointerBarriersOptions,
    StartOptions,
};
use futures_util::{Stream, StreamExt};
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};

use crate::desktop::display::arrange_virtual_outputs;
use crate::proto::ps_rpc::Vector;
use crate::proto::ps_rpc::pico_connect::{InputDeviceEvent, InputDeviceType};
use crate::runtime::{RuntimeState, TrackingControlCmd, push_runtime_log};

use super::barriers::{build_edge_barriers, resolve_activation_target};
use super::{PchEdge, set_portal_status};

pub(super) async fn next_eis_capture_event(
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

pub(super) async fn run_input_capture_loop(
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

                let (exit_display_id, exit_x, exit_y, new_safe_return_pos) =
                    resolve_activation_target(
                        active_edge,
                        active_barrier,
                        act.cursor_position(),
                        status,
                    );
                if let Some(pos) = new_safe_return_pos {
                    safe_return_pos = Some(pos);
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
