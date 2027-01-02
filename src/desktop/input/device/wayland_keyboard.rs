//! Niri 26.12+ handles virtual keyboard events through the normal input
//! pipeline. Older implementations can advertise v1 but bypass shortcuts.
use std::{fs::File, os::fd::AsFd, time::Instant};

use anyhow::{Context, Result, ensure};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat::WlSeat},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 as Manager,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1 as Keyboard,
};

use super::super::uinput::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_KEY, InputEvent};

struct State {
    seat: u32,
    removed: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        s: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            s.removed |= name == s.seat;
        }
    }
}
delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore Manager);
delegate_noop!(State: ignore Keyboard);

pub(in crate::desktop::input) struct NativeKeyboard {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    keyboard: Keyboard,
    start: Instant,
    held: Vec<u16>,
}

fn supported(version: &str) -> bool {
    let mut fields = version.trim_start_matches('v').split(['.', ' ', '-']);
    let mut numbers = fields.by_ref().map(|v| v.parse::<u32>().ok());
    matches!((numbers.next().flatten(), numbers.next().flatten()),
        (Some(year), Some(month)) if (year, month) >= (26, 12))
}

fn keyboard_event(e: &InputEvent) -> bool {
    e.type_ == EV_KEY && !matches!(e.code, BTN_LEFT | BTN_RIGHT | BTN_MIDDLE)
}

// Wayland clients implement key repeat; never turn EV_KEY 2 into another press.
fn transition(held: &mut Vec<u16>, code: u16, value: i32) -> Option<u32> {
    match value {
        1 if !held.contains(&code) => {
            held.push(code);
            Some(1)
        }
        0 => {
            let pos = held.iter().position(|&k| k == code)?;
            held.remove(pos);
            Some(0)
        }
        _ => None,
    }
}

impl NativeKeyboard {
    pub(super) fn open() -> Result<Self> {
        let version = crate::desktop::niri::compositor_version()?;
        ensure!(supported(&version), "requires niri 26.12 or later");
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let manager = globals.bind::<Manager, _, _>(&qh, 1..=1, ())?;
        let seats: Vec<_> = globals
            .contents()
            .clone_list()
            .into_iter()
            .filter(|g| g.interface == "wl_seat")
            .collect();
        ensure!(seats.len() == 1, "expected one Wayland seat");
        let mut state = State {
            seat: seats[0].name,
            removed: false,
        };
        let seat = globals
            .registry()
            .bind::<WlSeat, _, _>(state.seat, 1, &qh, ());
        let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
        // NO_KEYMAP uses niri's active seat layout and XKB modifier state.
        // Sending absolute modifier masks would overwrite physical keyboard state.
        let empty = File::open("/dev/null").context("opening empty keymap fd")?;
        keyboard.keymap(0, empty.as_fd(), 0);
        queue.roundtrip(&mut state)?;
        ensure!(!state.removed, "Wayland seat disappeared");
        Ok(Self {
            conn,
            queue,
            state,
            keyboard,
            start: Instant::now(),
            held: Vec::new(),
        })
    }

    /// Preserve a shortcut across a backend change, without retyping text.
    pub(super) fn restore_modifiers(&self, report: &mut Vec<InputEvent>) {
        for &code in self.held.iter().rev() {
            if super::super::joystick::is_modifier(code)
                && !report
                    .iter()
                    .any(|e| e.type_ == EV_KEY && e.code == code && e.value != 2)
            {
                report.insert(0, InputEvent::new(EV_KEY, code, 1));
            }
        }
    }

    pub(super) fn submit(&mut self, report: &mut Vec<InputEvent>) -> Result<()> {
        if !report.iter().any(keyboard_event) {
            return Ok(());
        }
        // Drain errors and seat removal without a synchronous roundtrip per key.
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => (),
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    ()
                }
                Err(err) => return Err(err.into()),
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        ensure!(!self.state.removed, "Wayland seat disappeared");
        let time = self.start.elapsed().as_millis() as u32;
        for e in report.iter().filter(|e| keyboard_event(e)) {
            if let Some(value) = transition(&mut self.held, e.code, e.value) {
                self.keyboard.key(time, e.code.into(), value);
            }
        }
        self.conn.flush()?;
        report.retain(|e| !keyboard_event(e));
        Ok(())
    }
}
impl Drop for NativeKeyboard {
    fn drop(&mut self) {
        let time = self.start.elapsed().as_millis() as u32;
        for code in self.held.drain(..).rev() {
            self.keyboard.key(time, code.into(), 0);
        }
        self.keyboard.destroy();
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn version_and_routing() {
        for v in ["26.12 (v26.12)", "v27.1.0"] {
            assert!(supported(v));
        }
        for v in ["26.4", "25.12", "unknown", ""] {
            assert!(!supported(v));
        }
        assert!(keyboard_event(&InputEvent::new(EV_KEY, 30, 1)));
        for code in [BTN_LEFT, BTN_MIDDLE, BTN_RIGHT] {
            assert!(!keyboard_event(&InputEvent::new(EV_KEY, code, 1)));
        }
        assert!(!keyboard_event(&InputEvent::new(2, 0, 1)));
    }
    #[test]
    fn repeat_and_release_are_not_duplicate_presses() {
        let mut keys = vec![];
        assert_eq!(transition(&mut keys, 29, 1), Some(1));
        assert_eq!(transition(&mut keys, 30, 1), Some(1));
        assert_eq!(transition(&mut keys, 30, 2), None);
        assert_eq!(transition(&mut keys, 30, 1), None);
        assert_eq!(transition(&mut keys, 30, 0), Some(0));
        assert_eq!(transition(&mut keys, 30, 0), None);
        assert_eq!(keys, [29]);
    }
}

#[cfg(test)]
#[test]
#[ignore = "only run against a private headless nested niri with Ctrl+F6/F6 marker bindings"]
fn isolated_niri_keyboard() -> Result<()> {
    use std::path::PathBuf;
    let root = PathBuf::from(std::env::var("PICO_TEST_NESTED_NIRI")?);
    ensure!(root.is_absolute() && root.join("host").exists());
    ensure!(PathBuf::from(std::env::var("WAYLAND_DISPLAY")?) == root.join("wayland-1"));
    ensure!(std::env::var_os("WAYLAND_SOCKET").is_none());
    ensure!(PathBuf::from(std::env::var("NIRI_SOCKET")?).parent() == Some(root.as_path()));
    let wait = |name: &str| -> Result<()> {
        let start = Instant::now();
        while !root.join(name).exists() {
            ensure!(start.elapsed().as_secs() < 2, "missing {name}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Ok(())
    };
    ensure!(!root.join("plain").exists() && !root.join("chord").exists());
    use crate::desktop::input::{decode_reports, emulated_input};
    use std::io::Read;
    let (mut device, mut rx) = emulated_input();
    device.keyboard = Some(NativeKeyboard::open()?);
    device.emit(EV_KEY, 29, 1);
    device.emit(EV_KEY, 64, 1);
    device.emit(EV_KEY, 64, 0);
    device.sync();
    wait("chord")?;
    ensure!(!root.join("plain").exists());
    device.keyboard.take(); // Leave Ctrl down; teardown must release it.
    device.keyboard = Some(NativeKeyboard::open()?);
    device.emit(EV_KEY, 64, 1);
    device.emit(EV_KEY, 64, 0);
    device.sync();
    wait("plain")?;

    // Simulate seat removal in the middle of a shortcut. Only the fallback
    // report should reach the mock uinput socket.
    device.emit(EV_KEY, 29, 1);
    device.sync();
    device.keyboard.as_mut().unwrap().state.removed = true;
    device.emit(EV_KEY, 30, 1);
    device.sync();
    assert!(device.keyboard.is_none());
    rx.set_read_timeout(Some(std::time::Duration::from_secs(1)))?;
    let mut buf = [0; 3 * std::mem::size_of::<InputEvent>()];
    rx.read_exact(&mut buf)?;
    assert_eq!(
        decode_reports(&buf).collect::<Vec<_>>(),
        [(EV_KEY, 29, 1), (EV_KEY, 30, 1), (0, 0, 0)]
    );
    Ok(())
}
