//! niri's virtual pointer accepts absolute positions within the bounding box
//! of the *logical* output layout. PICO sends positions local to a display.
use std::{collections::HashMap, time::Instant};

use anyhow::{Context, Result};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_pointer, wl_registry},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use super::display::LogicalMonitorRect;
use super::input::{ABS_MAX, InputEvent};

/// Where the desktop pointer goes: a uinput absolute device (KDE / X11) or the compositor's
/// virtual-pointer protocol (niri). `batch` collects uinput events of the shared virtual
/// keyboard+mouse device and is flushed once per report; native pointers ignore it.
pub(super) trait PointerBackend: Send + Sync {
    /// Compositor-native pointer (absolute positions are in the compositor's logical layout).
    fn native(&self) -> bool;
    /// Absolute position as a fraction `0..=1` of the whole pointer space.
    fn absolute_norm(&mut self, batch: &mut Vec<InputEvent>, x: f32, y: f32);
    /// Absolute position `x`/`y` inside a `w`×`h` box spanning the whole logical layout.
    fn absolute(&mut self, batch: &mut Vec<InputEvent>, x: u32, y: u32, w: u32, h: u32);
    fn relative(&mut self, batch: &mut Vec<InputEvent>, dx: f64, dy: f64);
    fn button(&mut self, batch: &mut Vec<InputEvent>, code: u16, down: bool);
    /// Scroll by `ticks` wheel notches (fractional = smooth/hi-res; `continuous` = kinetic).
    fn scroll(&mut self, batch: &mut Vec<InputEvent>, horizontal: bool, ticks: f64, continuous: bool);
    fn stop_smooth_scroll(&mut self) {}
    /// Forget fractional scroll carried between reports.
    fn reset_scroll(&mut self) {}
    /// End of one input report.
    fn frame(&mut self) {}
}

struct State;
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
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
delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ignore ZwlrVirtualPointerV1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LayoutBounds {
    pub min_x: i64,
    pub span_x: i64,
    pub min_y: i64,
    pub span_y: i64,
}

impl LayoutBounds {
    pub fn from_rects(rects: &HashMap<String, LogicalMonitorRect>) -> Option<Self> {
        let min_x = rects.values().map(|r| i64::from(r.x)).min()?;
        let max_x = rects
            .values()
            .map(|r| i64::from(r.x) + i64::from(r.width))
            .max()?;
        let min_y = rects.values().map(|r| i64::from(r.y)).min()?;
        let max_y = rects
            .values()
            .map(|r| i64::from(r.y) + i64::from(r.height))
            .max()?;
        let span_x = max_x - min_x;
        let span_y = max_y - min_y;
        if span_x <= 0 || span_y <= 0 {
            return None;
        }
        Some(Self {
            min_x,
            span_x,
            min_y,
            span_y,
        })
    }
}

pub(super) struct Pointer {
    connection: Connection,
    device: ZwlrVirtualPointerV1,
    start: Instant,
    held: u8,
    dirty: bool,
    smooth_axes: u8,
}

impl Pointer {
    pub fn open() -> Result<Self> {
        let connection = Connection::connect_to_env()?;
        let (globals, queue) = registry_queue_init::<State>(&connection)?;
        let manager: ZwlrVirtualPointerManagerV1 = globals
            .bind(&queue.handle(), 1..=2, ())
            .context("binding wlr virtual pointer")?;
        let device = manager.create_virtual_pointer(None, &queue.handle(), ());
        manager.destroy();
        connection.roundtrip()?;
        Ok(Self {
            connection,
            device,
            start: Instant::now(),
            held: 0,
            dirty: false,
            smooth_axes: 0,
        })
    }

    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    pub fn absolute(&mut self, x: u32, y: u32, w: u32, h: u32) {
        self.device.motion_absolute(self.time(), x, y, w, h);
        self.dirty = true;
    }
    pub fn relative(&mut self, x: f64, y: f64) {
        self.device.motion(self.time(), x, y);
        self.dirty = true;
    }
    pub fn button(&mut self, code: u16, down: bool) {
        let bit = 1 << (code - 0x110);
        if (self.held & bit != 0) == down {
            return;
        }
        if down {
            self.held |= bit
        } else {
            self.held &= !bit
        }
        self.device.button(
            self.time(),
            code.into(),
            if down {
                wl_pointer::ButtonState::Pressed
            } else {
                wl_pointer::ButtonState::Released
            },
        );
        self.dirty = true;
    }
    pub fn scroll_axis(&mut self, horizontal: bool, steps: i32) {
        let (axis, steps) = if horizontal {
            (wl_pointer::Axis::HorizontalScroll, steps)
        } else {
            (wl_pointer::Axis::VerticalScroll, steps.saturating_neg())
        };
        self.device.axis_source(wl_pointer::AxisSource::Wheel);
        self.device.axis_discrete(
            self.time(),
            axis,
            15. * f64::from(steps),
            steps,
        );
        self.dirty = true;
    }
    pub fn scroll_smooth(&mut self, horizontal: bool, px: f64) {
        if !px.is_finite() || px.abs() < 1e-4 {
            return;
        }
        let (axis, val, bit) = if horizontal {
            (wl_pointer::Axis::HorizontalScroll, px, 1 << 1)
        } else {
            (wl_pointer::Axis::VerticalScroll, -px, 1 << 0)
        };
        self.device.axis_source(wl_pointer::AxisSource::Continuous);
        self.device.axis(self.time(), axis, val);
        self.smooth_axes |= bit;
        self.dirty = true;
    }
    pub fn stop_smooth_scroll(&mut self) {
        if self.smooth_axes == 0 {
            return;
        }
        let t = self.time();
        if self.smooth_axes & (1 << 0) != 0 {
            self.device.axis_stop(t, wl_pointer::Axis::VerticalScroll);
        }
        if self.smooth_axes & (1 << 1) != 0 {
            self.device.axis_stop(t, wl_pointer::Axis::HorizontalScroll);
        }
        self.smooth_axes = 0;
        self.dirty = true;
    }
    pub fn frame(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        self.device.frame();
        if let Err(e) = self.connection.flush() {
            tracing::debug!("{}", crate::tr_fmt!("Wayland pointer flush: {e}", "刷新 Wayland 指针失败：{e}"));
        }
    }
    pub fn release(&mut self) {
        self.stop_smooth_scroll();
        for code in 0x110..=0x112 {
            self.button(code, false);
        }
        self.frame();
    }
}

impl PointerBackend for Pointer {
    fn native(&self) -> bool {
        true
    }
    fn absolute_norm(&mut self, _batch: &mut Vec<InputEvent>, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        Pointer::absolute(
            self,
            (x.clamp(0., 1.) * ABS_MAX as f32) as u32,
            (y.clamp(0., 1.) * ABS_MAX as f32) as u32,
            ABS_MAX as u32 + 1,
            ABS_MAX as u32 + 1,
        );
    }
    fn absolute(&mut self, _batch: &mut Vec<InputEvent>, x: u32, y: u32, w: u32, h: u32) {
        Pointer::absolute(self, x, y, w, h);
    }
    fn relative(&mut self, _batch: &mut Vec<InputEvent>, dx: f64, dy: f64) {
        if dx.is_finite() && dy.is_finite() && (dx != 0. || dy != 0.) {
            Pointer::relative(self, dx, dy);
        }
    }
    fn button(&mut self, _batch: &mut Vec<InputEvent>, code: u16, down: bool) {
        Pointer::button(self, code, down);
    }
    fn scroll(&mut self, _batch: &mut Vec<InputEvent>, horizontal: bool, ticks: f64, continuous: bool) {
        if continuous || ticks.fract().abs() > 1e-3 {
            self.scroll_smooth(horizontal, ticks * 15.0);
        } else {
            Pointer::stop_smooth_scroll(self);
            self.scroll_axis(horizontal, (ticks.round() as i32).clamp(-120, 120));
        }
    }
    fn stop_smooth_scroll(&mut self) {
        Pointer::stop_smooth_scroll(self);
    }
    fn frame(&mut self) {
        Pointer::frame(self);
    }
}

impl Drop for Pointer {
    fn drop(&mut self) {
        self.release();
        self.device.destroy();
        let _ = self.connection.flush();
    }
}

pub(super) fn point_with_bounds(
    rects: &HashMap<String, LogicalMonitorRect>,
    bounds: Option<LayoutBounds>,
    output: &str,
    x: f32,
    y: f32,
) -> Option<(u32, u32, u32, u32)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let b = bounds?;
    let r = rects.get(output)?;
    let axis = |v: f32, origin: i64, size: i64, lo: i64, span: i64| -> Option<(u32, u32)> {
        if size <= 0 {
            return None;
        }
        let offset = (f64::from(v.clamp(0., 1.)) * (size - 1) as f64).round() as i64;
        Some((
            u32::try_from(origin - lo + offset).ok()?,
            u32::try_from(span).ok()?,
        ))
    };
    let (px, w) = axis(x, i64::from(r.x), i64::from(r.width), b.min_x, b.span_x)?;
    let (py, h) = axis(y, i64::from(r.y), i64::from(r.height), b.min_y, b.span_y)?;
    Some((px, py, w, h))
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn point(
    rects: &HashMap<String, LogicalMonitorRect>,
    output: &str,
    x: f32,
    y: f32,
) -> Option<(u32, u32, u32, u32)> {
    point_with_bounds(rects, LayoutBounds::from_rects(rects), output, x, y)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rect(x: i32, y: i32, width: i32, height: i32) -> LogicalMonitorRect {
        LogicalMonitorRect {
            x,
            y,
            width,
            height,
        }
    }
    #[test]
    fn portrait_left_of_two_landscape_outputs_never_crosses_right_edge() {
        let r = HashMap::from([
            ("DP-1".into(), rect(-1200, -1600, 1200, 1920)),
            ("HDMI-A-1".into(), rect(0, -1600, 2560, 1600)),
            ("eDP-1".into(), rect(0, 0, 2560, 1600)),
        ]);
        for y in [0., 0.25, 0.5, 0.75, 1.] {
            for x in [0., 0.5, 0.9999, 1., 1.02] {
                let (px, py, w, h) = point(&r, "DP-1", x, y).unwrap();
                assert!(px < 1200 && py < 1920);
                assert_eq!((w, h), (3760, 3200));
            }
        }
        assert_eq!(point(&r, "HDMI-A-1", 0., 0.), Some((1200, 0, 3760, 3200)));
        assert_eq!(point(&r, "eDP-1", 0., 0.), Some((1200, 1600, 3760, 3200)));
    }
    #[test]
    fn scaled_rotated_outputs_and_negative_origins() {
        let r = HashMap::from([
            ("portrait".into(), rect(-1200, 0, 1200, 1920)),
            ("external".into(), rect(0, -1066, 1706, 1066)),
            ("internal".into(), rect(0, 1, 1706, 1066)),
        ]);
        assert_eq!(
            point(&r, "external", 1., 1.),
            Some((2905, 1065, 2906, 2986))
        );
        assert_eq!(point(&r, "portrait", 0., 0.), Some((0, 1066, 2906, 2986)));
        assert_eq!(
            point(&r, "internal", 0., 0.),
            Some((1200, 1067, 2906, 2986))
        );
        assert_eq!(point(&r, "unknown", 0., 0.), None);
        assert_eq!(point(&r, "internal", f32::NAN, 0.), None);
    }
}
