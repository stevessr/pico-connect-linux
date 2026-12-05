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

pub(super) struct Pointer {
    connection: Connection,
    device: ZwlrVirtualPointerV1,
    start: Instant,
    held: u8,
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
        })
    }

    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    pub fn absolute(&self, x: u32, y: u32, w: u32, h: u32) {
        self.device.motion_absolute(self.time(), x, y, w, h);
    }
    pub fn relative(&self, x: f64, y: f64) {
        self.device.motion(self.time(), x, y);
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
    }
    pub fn scroll(&self, steps: i32) {
        self.device.axis_source(wl_pointer::AxisSource::Wheel);
        self.device.axis_discrete(
            self.time(),
            wl_pointer::Axis::VerticalScroll,
            -15. * f64::from(steps),
            steps.saturating_neg(),
        );
    }
    pub fn frame(&self) {
        self.device.frame();
        if let Err(e) = self.connection.flush() {
            tracing::debug!("Wayland pointer flush: {e}");
        }
    }
    pub fn release(&mut self) {
        for code in 0x110..=0x112 {
            self.button(code, false);
        }
        self.frame();
    }
}

impl Drop for Pointer {
    fn drop(&mut self) {
        self.release();
        self.device.destroy();
        let _ = self.connection.flush();
    }
}

pub(super) fn point(
    rects: &HashMap<String, LogicalMonitorRect>,
    output: &str,
    x: f32,
    y: f32,
) -> Option<(u32, u32, u32, u32)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let r = rects.get(output)?;
    let axis = |v: f32, horizontal: bool| {
        let span = |r: &LogicalMonitorRect| {
            if horizontal {
                (i64::from(r.x), i64::from(r.width))
            } else {
                (i64::from(r.y), i64::from(r.height))
            }
        };
        let (origin, size) = span(r);
        if size <= 0 {
            return None;
        }
        let lo = rects.values().map(|r| span(r).0).min()?;
        let hi = rects
            .values()
            .map(|r| {
                let (o, s) = span(r);
                o + s
            })
            .max()?;
        let offset = (f64::from(v.clamp(0., 1.)) * (size - 1) as f64).round() as i64;
        Some((
            u32::try_from(origin - lo + offset).ok()?,
            u32::try_from(hi - lo).ok()?,
        ))
    };
    let (x, w) = axis(x, true)?;
    let (y, h) = axis(y, false)?;
    Some((x, y, w, h))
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
