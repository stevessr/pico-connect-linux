//! Send absolute motion and button changes over one ordered XTEST connection.
//! Xorg/libinput can expose a mixed REL/ABS uinput mouse as relative-only.
use super::input::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, InputEvent};
use super::pointer::PointerBackend;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, MOTION_NOTIFY_EVENT};
use x11rb::protocol::xtest::ConnectionExt;
use x11rb::rust_connection::RustConnection;

pub(super) struct X11Pointer {
    conn: RustConnection,
    root: u32,
    size: (u16, u16),
    held: u8,
    remainder: [f64; 2],
}

impl X11Pointer {
    pub(super) fn open() -> anyhow::Result<Self> {
        let (conn, index) = x11rb::connect(None)?;
        conn.xtest_get_version(2, 2)?.reply()?;
        let screen = &conn.setup().roots[index];
        Ok(Self {
            root: screen.root,
            size: (screen.width_in_pixels, screen.height_in_pixels),
            conn,
            held: 0,
            remainder: [0.; 2],
        })
    }

    fn send(&self, kind: u8, detail: u8, x: i16, y: i16) {
        if let Err(e) = self
            .conn
            .xtest_fake_input(kind, detail, 0, self.root, x, y, 0)
        {
            tracing::warn!("XTEST pointer input failed: {e}");
        }
    }

    fn set_button(&mut self, button: u8, down: bool) {
        let bit = 1 << button;
        if (self.held & bit != 0) == down {
            return;
        }
        self.held ^= bit;
        let kind = if down {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        self.send(kind, button, 0, 0);
    }
}

impl PointerBackend for X11Pointer {
    // Use the monitor layout and passive hover path shared with uinput.
    fn native(&self) -> bool {
        false
    }

    fn absolute_norm(&mut self, _: &mut Vec<InputEvent>, x: f32, y: f32) {
        if x.is_finite() && y.is_finite() {
            let px = |v: f32, size: u16| {
                (v.clamp(0., 1.) * f32::from(size.saturating_sub(1))).round() as i16
            };
            self.send(
                MOTION_NOTIFY_EVENT,
                0,
                px(x, self.size.0),
                px(y, self.size.1),
            );
        }
    }

    fn absolute(&mut self, _: &mut Vec<InputEvent>, x: u32, y: u32, _: u32, _: u32) {
        let px = |v: u32| v.min(i16::MAX as u32) as i16;
        self.send(MOTION_NOTIFY_EVENT, 0, px(x), px(y));
    }

    fn relative(&mut self, _: &mut Vec<InputEvent>, dx: f64, dy: f64) {
        self.send(MOTION_NOTIFY_EVENT, 1, dx.round() as i16, dy.round() as i16);
    }

    fn button(&mut self, _: &mut Vec<InputEvent>, code: u16, down: bool) {
        let id = match code {
            BTN_LEFT => 1,
            BTN_MIDDLE => 2,
            BTN_RIGHT => 3,
            _ => return,
        };
        self.set_button(id, down);
    }

    fn reset_scroll(&mut self) {
        self.remainder = [0.; 2];
    }

    fn scroll(&mut self, _: &mut Vec<InputEvent>, horizontal: bool, ticks: f64, _: bool) {
        if !ticks.is_finite() {
            return;
        }
        let rem = &mut self.remainder[usize::from(horizontal)];
        *rem += ticks;
        let steps = rem.trunc().clamp(-120., 120.) as i32;
        *rem = rem.fract();
        let button = match (horizontal, steps > 0) {
            (false, true) => 4,
            (false, false) => 5,
            (true, true) => 7,
            (true, false) => 6,
        };
        for _ in 0..steps.unsigned_abs() {
            self.send(BUTTON_PRESS_EVENT, button, 0, 0);
            self.send(BUTTON_RELEASE_EVENT, button, 0, 0);
        }
    }

    fn frame(&mut self) {
        if let Err(e) = self.conn.flush() {
            tracing::warn!("XTEST flush failed: {e}");
        }
    }
}

impl Drop for X11Pointer {
    fn drop(&mut self) {
        // Closing immediately after a drag can discard queued releases. Wait for
        // this connection's requests to be processed before dropping the socket.
        use x11rb::protocol::xproto::ConnectionExt as _;
        for id in 1..=3 {
            self.set_button(id, false);
        }
        if let Ok(cookie) = self.conn.get_input_focus() {
            let _ = cookie.reply();
        }
    }
}
