use std::collections::HashMap;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result, anyhow, bail};
use tracing::info;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
    zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
    zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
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
use crate::desktop::pch_portal::{PchEdge, set_portal_status};
use crate::desktop::pointer::LayoutBounds;
use crate::runtime::{RuntimeState, push_runtime_log};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StripEdge {
    Right,
    Left,
    Top,
    Bottom,
}

impl StripEdge {
    pub(super) fn anchor(self) -> Anchor {
        match self {
            StripEdge::Right => Anchor::Top | Anchor::Bottom | Anchor::Right,
            StripEdge::Left => Anchor::Top | Anchor::Bottom | Anchor::Left,
            StripEdge::Top => Anchor::Left | Anchor::Right | Anchor::Top,
            StripEdge::Bottom => Anchor::Left | Anchor::Right | Anchor::Bottom,
        }
    }

    pub(super) fn armed_size(self) -> (u32, u32) {
        match self {
            StripEdge::Right | StripEdge::Left => (1, 0),
            StripEdge::Top | StripEdge::Bottom => (0, 1),
        }
    }
}

pub(super) struct EdgeStrip {
    pub(super) surface: wl_surface::WlSurface,
    pub(super) layer_surface: ZwlrLayerSurfaceV1,
    pub(super) viewport: Option<WpViewport>,
    pub(super) output_name: String,
    pub(super) edge: StripEdge,
    pub(super) configured_w: u32,
    pub(super) configured_h: u32,
}

pub(super) enum WaylandAction {
    PointerEnter {
        surface_id: wayland_client::backend::ObjectId,
        serial: u32,
        x: f64,
        y: f64,
    },
    PointerLeave {
        surface_id: wayland_client::backend::ObjectId,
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
    PointerAxisValue120 {
        horizontal: bool,
        value120: i32,
    },
    PointerFrame,
    KeyboardEnter {
        keys: Vec<u32>,
    },
    KeyboardKey {
        key: u32,
        down: bool,
    },
    StripClosed {
        idx: usize,
    },
    Locked,
    Unlocked,
}

pub(super) struct OutputEntry {
    pub(super) output: wl_output::WlOutput,
    pub(super) name: Option<String>,
}

pub(super) struct WaylandState {
    pub(super) outputs: Vec<OutputEntry>,
    pub(super) pointer: Option<wl_pointer::WlPointer>,
    pub(super) keyboard: Option<wl_keyboard::WlKeyboard>,
    pub(super) buffer: Option<wl_buffer::WlBuffer>,
    pub(super) strips: Vec<EdgeStrip>,
    pub(super) captured_idx: Option<usize>,
    pub(super) actions: Vec<WaylandAction>,
}

impl WaylandState {
    pub(super) fn new() -> Self {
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
            wl_pointer::Event::Leave { surface, .. } => {
                state.actions.push(WaylandAction::PointerLeave {
                    surface_id: surface.id(),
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
            wl_pointer::Event::AxisValue120 { axis, value120 } => {
                if let WEnum::Value(ax) = axis {
                    state.actions.push(WaylandAction::PointerAxisValue120 {
                        horizontal: ax == wl_pointer::Axis::HorizontalScroll,
                        value120,
                    });
                }
            }
            wl_pointer::Event::Frame => {
                state.actions.push(WaylandAction::PointerFrame);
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
        match event {
            wl_keyboard::Event::Enter { keys, .. } => {
                let decoded = keys
                    .chunks_exact(4)
                    .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                    .collect();
                state.actions.push(WaylandAction::KeyboardEnter { keys: decoded });
            }
            wl_keyboard::Event::Key { key, state: s, .. } => {
                if let WEnum::Value(ks) = s {
                    state.actions.push(WaylandAction::KeyboardKey {
                        key,
                        down: ks == wl_keyboard::KeyState::Pressed,
                    });
                }
            }
            _ => {}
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
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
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
            zwlr_layer_surface_v1::Event::Closed => {
                state.actions.push(WaylandAction::StripClosed { idx: *idx });
            }
            _ => {}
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

pub(super) struct WaylandSession {
    pub(super) conn: Connection,
    pub(super) queue: EventQueue<WaylandState>,
    pub(super) qh: QueueHandle<WaylandState>,
    pub(super) seat: wl_seat::WlSeat,
    pub(super) pointer: wl_pointer::WlPointer,
    pub(super) _keyboard: wl_keyboard::WlKeyboard,
    pub(super) pointer_constraints: ZwpPointerConstraintsV1,
    pub(super) relative_pointer_mgr: ZwpRelativePointerManagerV1,
    pub(super) shortcuts_inhibit_mgr: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    pub(super) vpointer: Option<ZwlrVirtualPointerV1>,
    pub(super) state: WaylandState,
    pub(super) logical_rects: HashMap<String, LogicalMonitorRect>,
    pub(super) layout_bounds: Option<LayoutBounds>,
    pub(super) armed_msg: String,
}

pub(super) fn setup_wayland_session(
    edge: PchEdge,
    status: &Arc<RwLock<RuntimeState>>,
    log_armed: bool,
) -> Result<WaylandSession> {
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
        "Experimental niri Wayland PCH armed ({}, {} edges) — Ctrl+Alt+Esc to release",
        edge.label_en(),
        state.strips.len(),
    );
    set_portal_status(status, armed_msg.clone());
    if log_armed {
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
            &Some(Arc::clone(status)),
            crate::tr_fmt!(
                "Experimental niri Wayland PCH armed ({}, {} edges)",
                "实验性 niri Wayland PCH 已就绪（{}，{} 条边缘）",
                edge.label_zh(),
                state.strips.len()
            ),
        );
    }

    Ok(WaylandSession {
        conn,
        queue,
        qh,
        seat,
        pointer,
        _keyboard,
        pointer_constraints,
        relative_pointer_mgr,
        shortcuts_inhibit_mgr,
        vpointer,
        state,
        logical_rects,
        layout_bounds,
        armed_msg,
    })
}
