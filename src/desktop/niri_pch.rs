//! Experimental `niri` PC-to-HMD reverse keyboard & mouse sharing (PCH).
//!
//! Strategy:
//! 1. **Plan A (Wayland native)**: uses `zwlr_layer_shell_v1` (1px outer-edge trigger strips
//!    that expand to a fullscreen transparent `Overlay` surface on entry) +
//!    `zwp_pointer_constraints_v1` (`lock_pointer`) + `zwp_relative_pointer_manager_v1` +
//!    `zwp_keyboard_shortcuts_inhibit_manager_v1` + `wp_viewporter` + `zwlr_virtual_pointer_v1`.
//! 2. **Plan B (`evdev` fallback)**: if Plan A cannot initialize or the compositor refuses
//!    `zwp_locked_pointer_v1` on the layer-shell surface, automatically falls back to
//!    `evdev_pch::run_evdev_pch_loop` (`EVIOCGRAB` toggled by `Ctrl+Alt+P`).

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::unix::AsyncFd;
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
    zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
    zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::desktop::display::{LogicalMonitorRect, detect_logical_rects};
use crate::desktop::evdev_pch::run_evdev_pch_loop;
use crate::desktop::pch_portal::{PchEdge, PchPortalHandle, set_portal_status};
use crate::desktop::pointer::LayoutBounds;
use crate::proto::ps_rpc::Vector;
use crate::proto::ps_rpc::pico_connect::{InputDeviceEvent, InputDeviceType};
use crate::runtime::{RuntimeState, TrackingControlCmd, push_runtime_log};

struct AliveGuard(Arc<AtomicBool>);
impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Spawn experimental `niri` PCH capture: tries Plan A (Wayland native) first, then falls
/// back to Plan B (`evdev` `EVIOCGRAB`) if Plan A is unavailable or pointer lock fails.
pub fn spawn_experimental_niri_pch(
    edge: PchEdge,
    cmd_tx: broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    status: Arc<RwLock<RuntimeState>>,
) -> PchPortalHandle {
    let (stop_tx, stop_rx) = watch::channel(false);
    let (release_tx, mut release_rx) = tokio::sync::mpsc::channel::<()>(8);
    let alive = Arc::new(AtomicBool::new(true));
    let alive_thread = Arc::clone(&alive);

    let spawn_res = std::thread::Builder::new()
        .name("pico-niri-pch".into())
        .spawn(move || {
            let _guard = AliveGuard(alive_thread);
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                set_portal_status(&status, "Failed to initialize experimental niri PCH runtime");
                return;
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                set_portal_status(
                    &status,
                    "Starting experimental niri PCH (Plan A: Wayland native)...",
                );
                let plan_a_res = run_wayland_niri_pch(
                    edge,
                    cmd_tx.clone(),
                    pch_input_tx.clone(),
                    Arc::clone(&status),
                    stop_rx.clone(),
                    &mut release_rx,
                )
                .await;

                if *stop_rx.borrow() {
                    set_portal_status(&status, "Stopped");
                    return;
                }

                if let Err(e) = plan_a_res {
                    warn!(
                        err = %e,
                        "{}",
                        crate::i18n::tr(
                            "Experimental niri Wayland PCH (Plan A) unavailable/failed -> falling back to evdev (Plan B)",
                            "实验性 niri Wayland PCH（方案 A）不可用或失败 -> 正在退化为 evdev（方案 B）"
                        )
                    );
                    push_runtime_log(
                        &Some(Arc::clone(&status)),
                        crate::tr_fmt!(
                            "niri PCH Plan A failed ({e}); falling back to evdev (Plan B)",
                            "niri PCH 方案 A 失败（{e}）；正在退化为 evdev（方案 B）"
                        ),
                    );
                    if let Err(eb) = run_evdev_pch_loop(
                        cmd_tx,
                        pch_input_tx,
                        Arc::clone(&status),
                        stop_rx,
                        release_rx,
                    )
                    .await
                    {
                        warn!(
                            err = %eb,
                            "{}",
                            crate::i18n::tr(
                                "Evdev PCH fallback (Plan B) stopped",
                                "Evdev PCH 退化方案（方案 B）已停止"
                            )
                        );
                        set_portal_status(&status, format!("Inactive: {eb}"));
                    } else {
                        set_portal_status(&status, "Stopped");
                    }
                } else {
                    set_portal_status(&status, "Stopped");
                }
            });
        });

    if spawn_res.is_err() {
        alive.store(false, Ordering::Release);
    }

    PchPortalHandle::from_parts(stop_tx, release_tx, alive)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StripEdge {
    Right,
    Left,
    Top,
    Bottom,
}

impl StripEdge {
    fn anchor(self) -> Anchor {
        match self {
            StripEdge::Right => Anchor::Top | Anchor::Bottom | Anchor::Right,
            StripEdge::Left => Anchor::Top | Anchor::Bottom | Anchor::Left,
            StripEdge::Top => Anchor::Left | Anchor::Right | Anchor::Top,
            StripEdge::Bottom => Anchor::Left | Anchor::Right | Anchor::Bottom,
        }
    }

    fn armed_size(self) -> (u32, u32) {
        match self {
            StripEdge::Right | StripEdge::Left => (1, 0),
            StripEdge::Top | StripEdge::Bottom => (0, 1),
        }
    }
}

struct EdgeStrip {
    surface: wl_surface::WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    viewport: Option<WpViewport>,
    output_name: String,
    edge: StripEdge,
    configured_w: u32,
    configured_h: u32,
}

enum WaylandAction {
    PointerEnter {
        surface_id: wayland_client::backend::ObjectId,
        serial: u32,
        x: f64,
        y: f64,
    },
    PointerMotionRel {
        dx: f64,
        dy: f64,
    },
    PointerButton {
        button: u32,
        down: bool,
    },
    PointerAxis {
        horizontal: bool,
        value: f64,
    },
    KeyboardKey {
        key: u32,
        down: bool,
    },
    Locked,
    Unlocked,
}

struct OutputEntry {
    output: wl_output::WlOutput,
    name: Option<String>,
}

struct WaylandState {
    outputs: Vec<OutputEntry>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    buffer: Option<wl_buffer::WlBuffer>,
    strips: Vec<EdgeStrip>,
    captured_idx: Option<usize>,
    actions: Vec<WaylandAction>,
}

impl WaylandState {
    fn new() -> Self {
        Self {
            outputs: Vec::new(),
            pointer: None,
            keyboard: None,
            buffer: None,
            strips: Vec::new(),
            captured_idx: None,
            actions: Vec::new(),
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(WaylandState: ignore wl_compositor::WlCompositor);
delegate_noop!(WaylandState: ignore wl_shm::WlShm);
delegate_noop!(WaylandState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(WaylandState: ignore wl_buffer::WlBuffer);
delegate_noop!(WaylandState: ignore wl_surface::WlSurface);
delegate_noop!(WaylandState: ignore WpViewporter);
delegate_noop!(WaylandState: ignore WpViewport);
delegate_noop!(WaylandState: ignore ZwlrLayerShellV1);
delegate_noop!(WaylandState: ignore ZwpPointerConstraintsV1);
delegate_noop!(WaylandState: ignore ZwpRelativePointerManagerV1);
delegate_noop!(WaylandState: ignore ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(WaylandState: ignore ZwpKeyboardShortcutsInhibitorV1);
delegate_noop!(WaylandState: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(WaylandState: ignore ZwlrVirtualPointerV1);

impl Dispatch<wl_output::WlOutput, usize> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(entry) = state.outputs.get_mut(*idx)
        {
            entry.name = Some(name);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                state.actions.push(WaylandAction::PointerEnter {
                    surface_id: surface.id(),
                    serial,
                    x: surface_x,
                    y: surface_y,
                });
            }
            wl_pointer::Event::Button { button, state: s, .. } => {
                if let WEnum::Value(bs) = s {
                    state.actions.push(WaylandAction::PointerButton {
                        button,
                        down: bs == wl_pointer::ButtonState::Pressed,
                    });
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if let WEnum::Value(ax) = axis {
                    state.actions.push(WaylandAction::PointerAxis {
                        horizontal: ax == wl_pointer::Axis::HorizontalScroll,
                        value,
                    });
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key { key, state: s, .. } = event
            && let WEnum::Value(ks) = s
        {
            state.actions.push(WaylandAction::KeyboardKey {
                key,
                down: ks == wl_keyboard::KeyState::Pressed,
            });
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, usize> for WaylandState {
    fn event(
        state: &mut Self,
        layer_surface: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            layer_surface.ack_configure(serial);
            if let Some(strip) = state.strips.get_mut(*idx) {
                strip.configured_w = width.max(1);
                strip.configured_h = height.max(1);
                if let Some(vp) = &strip.viewport {
                    vp.set_destination(strip.configured_w as i32, strip.configured_h as i32);
                }
                if let Some(buf) = &state.buffer {
                    strip.surface.attach(Some(buf), 0, 0);
                }
                strip.surface.commit();
            }
        }
    }
}

impl Dispatch<ZwpLockedPointerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => state.actions.push(WaylandAction::Locked),
            zwp_locked_pointer_v1::Event::Unlocked => state.actions.push(WaylandAction::Unlocked),
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            dx_unaccel,
            dy_unaccel,
            ..
        } = event
        {
            state.actions.push(WaylandAction::PointerMotionRel {
                dx: dx_unaccel,
                dy: dy_unaccel,
            });
        }
    }
}

fn create_transparent_1x1_memfd() -> Result<OwnedFd> {
    let raw = unsafe { libc::memfd_create(c"pico-pch-shm".as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error()).context("memfd_create");
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    if unsafe { libc::ftruncate(raw, 4) } < 0 {
        return Err(std::io::Error::last_os_error()).context("ftruncate memfd");
    }
    Ok(fd)
}

fn outer_edges_for_rect(
    name: &str,
    rect: &LogicalMonitorRect,
    all: &HashMap<String, LogicalMonitorRect>,
    pref: PchEdge,
) -> Vec<StripEdge> {
    let overlaps_y = |a: &LogicalMonitorRect, b: &LogicalMonitorRect| {
        a.y < b.y + b.height && b.y < a.y + a.height
    };
    let overlaps_x = |a: &LogicalMonitorRect, b: &LogicalMonitorRect| {
        a.x < b.x + b.width && b.x < a.x + a.width
    };
    let mut out = Vec::new();
    let want = |e: StripEdge| {
        matches!(
            (pref, e),
            (PchEdge::All, _)
                | (PchEdge::Right, StripEdge::Right)
                | (PchEdge::Left, StripEdge::Left)
                | (PchEdge::Top, StripEdge::Top)
                | (PchEdge::Bottom, StripEdge::Bottom)
        )
    };
    if want(StripEdge::Right)
        && !all
            .iter()
            .any(|(n, o)| n != name && overlaps_y(rect, o) && o.x >= rect.x + rect.width)
    {
        out.push(StripEdge::Right);
    }
    if want(StripEdge::Left)
        && !all
            .iter()
            .any(|(n, o)| n != name && overlaps_y(rect, o) && o.x + o.width <= rect.x)
    {
        out.push(StripEdge::Left);
    }
    if want(StripEdge::Top)
        && !all
            .iter()
            .any(|(n, o)| n != name && overlaps_x(rect, o) && o.y + o.height <= rect.y)
    {
        out.push(StripEdge::Top);
    }
    if want(StripEdge::Bottom)
        && !all
            .iter()
            .any(|(n, o)| n != name && overlaps_x(rect, o) && o.y >= rect.y + rect.height)
    {
        out.push(StripEdge::Bottom);
    }
    out
}

// The compositor only needs a watchdog between requesting and obtaining
// a pointer lock. Idle/locked states should not wake every 50 ms.
async fn wait_for_pointer_lock_timeout(captured: bool, locked: bool, deadline: Option<Instant>) {
    if let Some(at) = deadline.filter(|_| captured && !locked) {
        tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn run_wayland_niri_pch(
    edge: PchEdge,
    cmd_tx: broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    status: Arc<RwLock<RuntimeState>>,
    mut stop_rx: watch::Receiver<bool>,
    release_rx: &mut tokio::sync::mpsc::Receiver<()>,
) -> Result<()> {
    let conn = Connection::connect_to_env().context("connecting to Wayland display")?;
    let (globals, mut queue) =
        registry_queue_init::<WaylandState>(&conn).context("initializing Wayland registry")?;
    let qh = queue.handle();

    let compositor: wl_compositor::WlCompositor = globals
        .bind(&qh, 4..=6, ())
        .context("binding wl_compositor")?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=2, ()).context("binding wl_shm")?;
    let seat: wl_seat::WlSeat = globals.bind(&qh, 5..=9, ()).context("binding wl_seat")?;
    let layer_shell: ZwlrLayerShellV1 = globals
        .bind(&qh, 1..=5, ())
        .context("binding zwlr_layer_shell_v1")?;
    let pointer_constraints: ZwpPointerConstraintsV1 = globals
        .bind(&qh, 1..=1, ())
        .context("binding zwp_pointer_constraints_v1")?;
    let relative_pointer_mgr: ZwpRelativePointerManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .context("binding zwp_relative_pointer_manager_v1")?;
    let viewporter: WpViewporter = globals
        .bind(&qh, 1..=1, ())
        .context("binding wp_viewporter")?;
    let shortcuts_inhibit_mgr: Option<ZwpKeyboardShortcutsInhibitManagerV1> =
        globals.bind(&qh, 1..=1, ()).ok();
    let virtual_pointer_mgr: Option<ZwlrVirtualPointerManagerV1> =
        globals.bind(&qh, 1..=2, ()).ok();

    let mut state = WaylandState::new();

    // Bind all wl_output globals so we can match output names.
    globals.contents().with_list(|list| {
        for g in list {
            if g.interface == "wl_output" {
                let idx = state.outputs.len();
                let out: wl_output::WlOutput =
                    globals.registry().bind(g.name, g.version.min(4), &qh, idx);
                state.outputs.push(OutputEntry {
                    output: out,
                    name: None,
                });
            }
        }
    });

    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    let pointer = state
        .pointer
        .clone()
        .ok_or_else(|| anyhow!("wl_seat has no pointer capability"))?;
    let _keyboard = state
        .keyboard
        .clone()
        .ok_or_else(|| anyhow!("wl_seat has no keyboard capability"))?;

    let vpointer: Option<ZwlrVirtualPointerV1> =
        virtual_pointer_mgr.map(|mgr| mgr.create_virtual_pointer(None, &qh, ()));

    let memfd = create_transparent_1x1_memfd()?;
    let pool = shm.create_pool(memfd.as_fd(), 4, &qh, ());
    let buffer = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &qh, ());
    pool.destroy();
    state.buffer = Some(buffer);

    let logical_rects = detect_logical_rects();
    let layout_bounds = LayoutBounds::from_rects(&logical_rects);

    // Build 1px outer-edge layer-shell strips.
    for entry in &state.outputs {
        let out_name = entry.name.clone().unwrap_or_default();
        let edges = if let Some(rect) = logical_rects.get(&out_name) {
            outer_edges_for_rect(&out_name, rect, &logical_rects, edge)
        } else {
            match edge {
                PchEdge::All => vec![StripEdge::Right, StripEdge::Left],
                PchEdge::Right => vec![StripEdge::Right],
                PchEdge::Left => vec![StripEdge::Left],
                PchEdge::Top => vec![StripEdge::Top],
                PchEdge::Bottom => vec![StripEdge::Bottom],
            }
        };
        for se in edges {
            let idx = state.strips.len();
            let surface = compositor.create_surface(&qh, ());
            let viewport = Some(viewporter.get_viewport(&surface, &qh, ()));
            let layer_surface = layer_shell.get_layer_surface(
                &surface,
                Some(&entry.output),
                Layer::Overlay,
                "pico-pch-barrier".to_string(),
                &qh,
                idx,
            );
            layer_surface.set_anchor(se.anchor());
            let (w, h) = se.armed_size();
            layer_surface.set_size(w, h);
            layer_surface.set_exclusive_zone(-1);
            layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
            surface.commit();
            state.strips.push(EdgeStrip {
                surface,
                layer_surface,
                viewport,
                output_name: out_name.clone(),
                edge: se,
                configured_w: w.max(1),
                configured_h: h.max(1),
            });
        }
    }

    if state.strips.is_empty() {
        bail!("no Wayland outputs/edges available for niri PCH barriers");
    }

    queue.roundtrip(&mut state)?;

    let armed_msg = format!(
        "Experimental niri Wayland PCH armed ({}) — Ctrl+Alt+Esc to release",
        edge.label_en()
    );
    set_portal_status(&status, armed_msg.clone());
    info!(
        edge = ?edge,
        strips = state.strips.len(),
        "{}",
        crate::i18n::tr(
            "Experimental niri Wayland PCH (Plan A) armed",
            "实验性 niri Wayland PCH（方案 A）已就绪"
        )
    );
    push_runtime_log(
        &Some(Arc::clone(&status)),
        crate::tr_fmt!(
            "Experimental niri Wayland PCH armed ({})",
            "实验性 niri Wayland PCH 已就绪（{}）",
            edge.label_zh()
        ),
    );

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
                if let Some(rg) = read_guard {
                    match rg.read() {
                        Ok(_) => {}
                        Err(wayland_client::backend::WaylandError::Io(ref e))
                            if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(e) => return Err(e).context("reading Wayland socket"),
                    }
                }
                guard.clear_ready();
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

#[cfg(test)]
mod lock_watchdog_tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test]
    async fn lock_watchdog_is_pending_when_inactive_or_locked() {
        let past = Instant::now() - Duration::from_millis(10);
        assert!(wait_for_pointer_lock_timeout(false, false, Some(past)).now_or_never().is_none());
        assert!(wait_for_pointer_lock_timeout(true, true, Some(past)).now_or_never().is_none());
        assert!(wait_for_pointer_lock_timeout(true, false, None).now_or_never().is_none());
        tokio::time::timeout(Duration::from_secs(1), wait_for_pointer_lock_timeout(true, false, Some(past))).await.unwrap();
        let future = Instant::now() + Duration::from_secs(5);
        assert!(wait_for_pointer_lock_timeout(true, false, Some(future)).now_or_never().is_none());
    }
}
