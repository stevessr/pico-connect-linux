//! Linux `/dev/uinput` virtual mouse & keyboard input injector.
//!
//! Translates PICO Connect desktop input events (`MotionEvent`, `MultiMotionEvent`,
//! `MultipleTouchEvent`, `InputDeviceEvent`) into Linux kernel evdev events so pointer
//! clicks, scrolling, and keyboard typing work on both Wayland (KDE Plasma) and X11!

mod device;
mod handlers;
mod joystick;
mod keymap;
mod seam;
mod uinput;

pub use device::{CursorPolicy, TouchConfig, VirtualInputDevice};
pub use joystick::{
    BUTTON_NATIVE, CONTROLLER_BUTTON_MASKS, DesktopInputTuning, FLICK_MAX_MS, FLICK_MIN_MS,
    FlickCalibration, KEY_CAMERA_ACCESS_DISABLE, KEY_CAMERA_ACCESS_ENABLE,
    KEY_CAMERA_ACCESS_TOGGLE, KEY_TOUCHPAD_TOGGLE, STICK_FIRST, StickProfile, sort_binding,
    stick_response,
};
pub use keymap::{
    DEFAULT_BACK_BUTTON_KEYCODE, EXTENDED_FUNCTION_KEYS, XR_SHELL_BUTTON_BACK,
    parse_back_button_key,
};
pub(crate) use keymap::{is_headset_keyboard, is_input_reset};
pub(super) use uinput::{ABS_MAX, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, InputEvent};

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{decode_reports, emulated_input};

use std::time::Instant;

/// Clock used for the press gesture. Tests replace it to drive time deterministically.
#[cfg(not(test))]
pub(super) fn input_now() -> Instant {
    Instant::now()
}

#[cfg(test)]
pub(super) fn input_now() -> Instant {
    TEST_NOW.with(|c| c.get())
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_NOW: std::cell::Cell<Instant> = std::cell::Cell::new(Instant::now());
}

#[cfg(test)]
#[test]
fn controller_seam_is_enabled_by_default_only_for_native_pointer() {
    use std::time::Duration;
    use crate::proto::ps_rpc::SideType;
    use tests::{
        NativeDragOp, RecordingPointer, controller_seam_drag, controller_seam_motion,
        controller_seam_sample, native_drag_trace, niri_test_device, trace_native_drag,
    };
    const SETTING: &str = "PICO_NIRI_CONTROLLER_SEAM_HOLD";
    const CHILD: &str = "PICO_TEST_EXPECT_NATIVE_SEAM";
    let expected = match std::env::var(CHILD).as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => {
            // Exercise real startup settings without mutating the process env
            // shared with other tests (including under the standard harness).
            for (override_value, expected) in [(None, "1"), (Some("0"), "0"), (Some("1"), "1")] {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child.args(["--exact", "desktop::input::controller_seam_is_enabled_by_default_only_for_native_pointer"])
                    .env(CHILD, expected);
                if let Some(value) = override_value {
                    child.env(SETTING, value);
                } else {
                    child.env_remove(SETTING);
                }
                let output = child.output().unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(output.status.success() && stdout.contains("1 passed"),
                    "setting {override_value:?}: {stdout}\n{}", String::from_utf8_lossy(&output.stderr));
            }
            return;
        }
    };
    assert!(!VirtualInputDevice::inactive().native_seam.enabled);
    let (fixture, ops) = niri_test_device();
    let mut dev = VirtualInputDevice::with_backend(None, Box::new(RecordingPointer(ops)), TouchConfig::default(), false);
    dev.outputs = fixture.outputs.clone();
    dev.rects = fixture.rects.clone();
    dev.bounds = fixture.bounds;
    assert_eq!(dev.native_seam.enabled, expected);

    let trace = trace_native_drag(&mut dev);
    let start = input_now();
    controller_seam_drag(&mut dev, start, Some(Duration::from_millis(35)));
    dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.95));
    assert_eq!(dev.pointer_release_pending(), expected);
    assert_eq!(dev.pointer_buttons, u8::from(expected));
    if expected {
        dev.handle_motion(&controller_seam_motion(0, "2", 0, 0.5));
        assert!(!dev.pointer_release_pending());
        assert_eq!(dev.pointer_buttons, 1);
        controller_seam_sample(&mut dev, SideType::KSideLeft, 1300, true, false);
    }
    assert_eq!(dev.pointer_buttons, 0);
    assert_eq!(native_drag_trace(&trace).into_iter().filter_map(|op| match op {
        NativeDragOp::Key(BTN_LEFT, down) => Some(down),
        _ => None,
    }).collect::<Vec<_>>(), [true, false]);
}
