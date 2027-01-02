use std::collections::HashMap;
use std::fs::File;
use std::time::{Duration, Instant};

use super::device::LONG_PRESS_MIN;
use super::joystick::{JOYSTICK_ACCEL_MAX_DEFAULT, JoystickScroller};
use super::seam::NativeControllerSeam;
use super::uinput::UinputPointer;
use super::{
    CONTROLLER_BUTTON_MASKS, CursorPolicy, DEFAULT_BACK_BUTTON_KEYCODE, InputEvent, StickProfile,
    TEST_NOW, TouchConfig, VirtualInputDevice,
};
use crate::desktop::display::LogicalMonitorRect;
use crate::desktop::pointer::{LayoutBounds, PointerBackend};
use crate::proto::ps_rpc::{ControllerButtonEvent, SideType};
use crate::proto::ps_rpc::pico_connect::{InputDeviceEvent, InputDeviceType, MotionEvent};

mod joystick_scroll;
mod keyboard;
mod native_drag_and_seam;
mod pointer_press;
mod shortcuts;
mod stick_flick;
mod touch_and_cursor;

#[cfg(test)]
/// Decode raw `input_event` bytes written to a uinput file into `(type, code, value)`.
pub(crate) fn decode_reports(buf: &[u8]) -> impl Iterator<Item = (u16, u16, i32)> + '_ {
    const SZ: usize = std::mem::size_of::<InputEvent>();
    let (chunks, _rest) = buf.as_chunks::<SZ>();
    chunks.iter().map(|c| {
        let e = unsafe { std::ptr::read_unaligned(c.as_ptr().cast::<InputEvent>()) };
        (e.type_, e.code, e.value)
    })
}

#[cfg(test)]
/// Substitute a socket for uinput so session tests never type on the real desktop.
pub(crate) fn emulated_input() -> (VirtualInputDevice, std::os::unix::net::UnixStream) {
    let (tx, rx) = std::os::unix::net::UnixStream::pair().unwrap();
    let dev = VirtualInputDevice {
        keyboard: None,
        file: Some(File::from(std::os::fd::OwnedFd::from(tx))),
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::new(),
        rects: HashMap::new(),
        bounds: None,
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        cursor_policy: Some(CursorPolicy::OnInput),
        last_aim: None,
        joystick: JoystickScroller::from_env(),
        last_scroll_log: None,
        touch_config: TouchConfig::default(),
        touch: None,
        touch_target: None,
        press: None,
        native_seam: NativeControllerSeam::default(),
        pointer_buttons: 0,
        click_release: None,
        ax_held: 0,
            controller_bindings: Default::default(),
            flick: Default::default(),
            controller_held: Default::default(),
        kde_touch: None,
        long_press_min: LONG_PRESS_MIN,
        back_button_key: Some(DEFAULT_BACK_BUTTON_KEYCODE),
        back_button_down: false,
        headset_keys: Default::default(),
        stream_x_scales: HashMap::new(),
        pending: Vec::new(),
    };
    (dev, rx)
}

#[cfg(test)]
fn key_event(kind: InputDeviceType, keycode: i32, down: bool) -> InputDeviceEvent {
    InputDeviceEvent {
        r#type: kind as i32,
        keycode,
        down,
        relative: None,
        absolute: None,
    }
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
pub(super) enum PointerOp {
    Absolute(u32, u32, u32, u32),
    Scroll { horizontal: bool, continuous: bool },
}

#[cfg(test)]
pub(super) struct RecordingPointer(pub(super) std::sync::Arc<std::sync::Mutex<Vec<PointerOp>>>);

#[cfg(test)]
impl PointerBackend for RecordingPointer {
    fn native(&self) -> bool {
        true
    }
    fn absolute_norm(&mut self, _batch: &mut Vec<InputEvent>, _x: f32, _y: f32) {}
    fn absolute(&mut self, _batch: &mut Vec<InputEvent>, x: u32, y: u32, w: u32, h: u32) {
        self.0
            .lock()
            .unwrap()
            .push(PointerOp::Absolute(x, y, w, h));
    }
    fn relative(&mut self, _batch: &mut Vec<InputEvent>, _dx: f64, _dy: f64) {}
    fn button(&mut self, _batch: &mut Vec<InputEvent>, _code: u16, _down: bool) {}
    fn scroll(
        &mut self,
        _batch: &mut Vec<InputEvent>,
        horizontal: bool,
        _ticks: f64,
        continuous: bool,
    ) {
        self.0.lock().unwrap().push(PointerOp::Scroll {
            horizontal,
            continuous,
        });
    }
}

#[cfg(test)]
pub(super) fn niri_test_device() -> (
    VirtualInputDevice,
    std::sync::Arc<std::sync::Mutex<Vec<PointerOp>>>,
) {
    let ops = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let rects = HashMap::from([
        (
            "DP-1".to_string(),
            LogicalMonitorRect {
                x: 0,
                y: 0,
                width: 1200,
                height: 1920,
            },
        ),
        (
            "HDMI-A-1".to_string(),
            LogicalMonitorRect {
                x: 1200,
                y: 0,
                width: 1706,
                height: 1066,
            },
        ),
    ]);
    let bounds = LayoutBounds::from_rects(&rects);
    let dev = VirtualInputDevice {
        keyboard: None,
        file: None,
        pointer: Box::new(RecordingPointer(ops.clone())),
        outputs: HashMap::from([
            ("1".to_string(), "DP-1".to_string()),
            ("2".to_string(), "HDMI-A-1".to_string()),
        ]),
        rects,
        bounds,
        cursor_policy: Some(CursorPolicy::OnInput),
        last_aim: None,
        joystick: JoystickScroller {
            enabled: true,
            profiles: std::array::from_fn(|_| StickProfile { scroll_acceleration: JOYSTICK_ACCEL_MAX_DEFAULT, invert_scroll_y: false, ..Default::default() }),
            active_hand: None,
            left_enabled: true, right_enabled: true,
            left: None,
            right: None,
            last_tick: None,
            accel_started: None,
            last_dir: None,
            last_native_scroll: None,
            scrolling: false,
            wheel_acc: (0.0, 0.0),
        },
        last_scroll_log: None,
        touch_config: TouchConfig::default(),
        touch: None,
        touch_target: None,
        press: None,
        native_seam: NativeControllerSeam::default(),
        pointer_buttons: 0,
        click_release: None,
        ax_held: 0,
            controller_bindings: Default::default(),
            flick: Default::default(),
            controller_held: Default::default(),
        kde_touch: None,
        long_press_min: LONG_PRESS_MIN,
        back_button_key: Some(DEFAULT_BACK_BUTTON_KEYCODE),
        back_button_down: false,
        headset_keys: Default::default(),
        stream_x_scales: HashMap::new(),
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        pending: Vec::new(),
    };
    (dev, ops)
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NativeDragOp {
    Aim(u32, u32, u32, u32),
    Key(u16, bool),
    Frame,
}

#[cfg(test)]
pub(super) fn trace_native_drag(dev: &mut VirtualInputDevice) -> std::sync::Arc<std::sync::Mutex<Vec<NativeDragOp>>> {
    struct Trace(std::sync::Arc<std::sync::Mutex<Vec<NativeDragOp>>>);
    impl PointerBackend for Trace {
        fn native(&self) -> bool { true }
        fn absolute_norm(&mut self, _: &mut Vec<InputEvent>, _: f32, _: f32) { unreachable!() }
        fn absolute(&mut self, _: &mut Vec<InputEvent>, x: u32, y: u32, w: u32, h: u32) {
            self.0.lock().unwrap().push(NativeDragOp::Aim(x, y, w, h));
        }
        fn relative(&mut self, _: &mut Vec<InputEvent>, _: f64, _: f64) { unreachable!() }
        fn button(&mut self, _: &mut Vec<InputEvent>, code: u16, down: bool) {
            self.0.lock().unwrap().push(NativeDragOp::Key(code, down));
        }
        fn scroll(&mut self, _: &mut Vec<InputEvent>, _: bool, _: f64, _: bool) { unreachable!() }
        fn frame(&mut self) { self.0.lock().unwrap().push(NativeDragOp::Frame); }
    }
    let ops = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    dev.pointer = Box::new(Trace(ops.clone()));
    ops
}

#[cfg(test)]
pub(super) fn native_drag_trace(ops: &std::sync::Mutex<Vec<NativeDragOp>>) -> Vec<NativeDragOp> {
    ops.lock().unwrap().clone()
}

#[cfg(test)]
pub(super) fn native_drag_motion(id: &str, action_event: i32, normalized_x: f32) -> MotionEvent {
    MotionEvent {
        display_id: id.into(),
        action_event,
        normalized_x,
        normalized_y: 0.5,
        ..Default::default()
    }
}

#[cfg(test)]
pub(super) fn controller_seam_motion(side: i32, id: &str, action: i32, x: f32) -> MotionEvent {
    MotionEvent {
        device_id: 100001 + side,
        ..native_drag_motion(id, action, x)
    }
}

#[cfg(test)]
pub(super) fn controller_seam_sample(
    dev: &mut VirtualInputDevice,
    side: SideType,
    timestamp_ms: i64,
    active: bool,
    held: bool,
) {
    dev.handle_controller_button(&ControllerButtonEvent {
        hand_side: side as i32,
        timestamp_ms,
        active,
        state: if held { CONTROLLER_BUTTON_MASKS[3] } else { 0 },
        ..Default::default()
    }, false);
}

#[cfg(test)]
pub(super) fn controller_seam_drag(
    dev: &mut VirtualInputDevice,
    now: Instant,
    sample: Option<Duration>,
) {
    TEST_NOW.with(|c| c.set(now));
    if sample.is_some() {
        controller_seam_sample(dev, SideType::KSideLeft, 100, true, true);
    }
    // Normally the physical report arrives just before the Android view DOWN.
    TEST_NOW.with(|c| c.set(now + sample.unwrap_or(Duration::from_millis(35))));
    dev.handle_motion(&controller_seam_motion(0, "1", 0, 0.5));
    TEST_NOW.with(|c| c.set(now + Duration::from_millis(1200)));
    dev.handle_motion(&controller_seam_motion(0, "1", 2, 0.95));
    assert_eq!(dev.pointer_buttons, 1);
}
