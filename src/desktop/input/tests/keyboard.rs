use std::collections::HashMap;

use super::super::device::LONG_PRESS_MIN;
use super::super::joystick::JoystickScroller;
use super::super::keymap::map_basic_keycode;
use super::super::seam::NativeControllerSeam;
use super::super::uinput::{EV_KEY, EV_SYN, SYN_REPORT, UinputPointer};
use super::super::{
    CursorPolicy, DEFAULT_BACK_BUTTON_KEYCODE, TouchConfig, VirtualInputDevice,
    XR_SHELL_BUTTON_BACK, is_input_reset, parse_back_button_key,
};
use super::{decode_reports, emulated_input, key_event};
use crate::proto::ps_rpc::pico_connect::{
    InputDeviceEvent, InputDeviceType, XrShellInputButtonEvent,
};

#[cfg(test)]
/// Return the evdev reports as `(type, code, value)` triples, grouped by SYN_REPORT.
fn emulate_events(events: &[InputDeviceEvent]) -> Vec<Vec<(u16, u16, i32)>> {
    use std::io::Read;

    let (mut dev, mut rx) = emulated_input();
    for ev in events {
        dev.handle_input_device(ev);
    }
    // Dropping the device closes the writer so `read_to_end` terminates.
    drop(dev);
    let mut buf = Vec::new();
    rx.read_to_end(&mut buf).unwrap();
    let events: Vec<(u16, u16, i32)> = decode_reports(&buf).collect();
    let mut reports = Vec::new();
    let mut current = Vec::new();
    for e in events {
        current.push(e);
        if e.0 == EV_SYN {
            reports.push(std::mem::take(&mut current));
        }
    }
    reports
}

#[cfg(test)]
#[test]
fn headset_windows_keyboard_keys_are_fully_translated() {
    use crate::proto::ps_rpc::pico_connect::InputDeviceType as T;
    // Spot-check the keycodes PicoIME emits for keys that were previously dropped.
    let cases = [
        (0x41, 30, "A"),
        (0x5A, 44, "Z"),
        (0x30, 11, "0"),
        (0x39, 10, "9"),
        (0x70, 59, "F1"),
        (0x7B, 88, "F12"),
        (0xA0, 42, "Left Shift"),
        (0xA3, 97, "Right Ctrl"),
        (0xA5, 100, "Right Alt"),
        (0x5B, 125, "Left Win"),
        (0x2E, 111, "Delete"),
        (0x2D, 110, "Insert"),
        (0x21, 104, "Page Up"),
        (0x23, 107, "End"),
        (0x2C, 99, "Print Screen"),
        (0xBD, 12, "Minus"),
        (0xC0, 41, "Grave"),
        (0xDB, 26, "Left Bracket"),
        (0xDC, 43, "Backslash"),
        (0xDE, 40, "Quote"),
    ];
    for (kc, key, name) in cases {
        assert_eq!(
            map_basic_keycode(T::KInputDeviceKeyboardWindows, kc),
            Some(key),
            "Windows VK {kc:#x} ({name})"
        );
    }
}

#[cfg(test)]
#[test]
fn headset_apple_keyboard_keys_are_fully_translated() {
    use crate::proto::ps_rpc::pico_connect::InputDeviceType as T;
    let cases = [
        (0x00, 30, "A"),
        (0x0C, 16, "Q"),
        (0x12, 2, "1"),
        (0x1D, 11, "0"),
        (0x24, 28, "Return"),
        (0x33, 111, "Forward Delete"),
        (0x35, 1, "Escape"),
        (0x7A, 59, "F1"),
        (0x6F, 88, "F12"),
        (0x38, 42, "Left Shift"),
        (0x3B, 29, "Control"),
        (0x3A, 56, "Left Option"),
        (0x3D, 100, "Right Option"),
        (0x37, 125, "Left Command"),
        (0x7B, 105, "Left Arrow"),
        (0x7E, 103, "Up Arrow"),
    ];
    for (kc, key, name) in cases {
        assert_eq!(
            map_basic_keycode(T::KInputDeviceKeyboardApple, kc),
            Some(key),
            "macOS kVK {kc:#x} ({name})"
        );
    }
    // Fn has no evdev code within this uinput device's keybits and must be ignored.
    assert_eq!(map_basic_keycode(T::KInputDeviceKeyboardApple, 0x3F), None);
}

#[cfg(test)]
#[test]
fn every_key_the_headset_ime_can_send_maps_to_a_registered_uinput_key() {
    use crate::proto::ps_rpc::pico_connect::InputDeviceType as T;
    // Headset keyboard translations stay in the basic range; extended keys are controller-only.
    for kind in [T::KInputDeviceKeyboardWindows, T::KInputDeviceKeyboardApple] {
        for kc in 0..256 {
            if let Some(key) = map_basic_keycode(kind, kc) {
                assert!(
                    (1..=248).contains(&key),
                    "{kind:?} keycode {kc:#x} -> {key} is outside the uinput keybit range"
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn keyboard_event_is_emitted_as_evdev_key_press_and_release() {
    use crate::proto::ps_rpc::pico_connect::InputDeviceType as T;
    // Windows VK_A (0x41) -> KEY_A (30), macOS kVK_ANSI_Return (0x24) -> KEY_ENTER (28).
    let reports = emulate_events(&[
        key_event(T::KInputDeviceKeyboardWindows, 0x41, true),
        key_event(T::KInputDeviceKeyboardWindows, 0x41, false),
        key_event(T::KInputDeviceKeyboardApple, 0x24, true),
    ]);
    assert_eq!(
        reports,
        vec![
            vec![(EV_KEY, 30, 1), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 30, 0), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 28, 1), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 28, 0), (EV_SYN, SYN_REPORT, 0)],
        ]
    );
}

#[test]
fn parse_back_button_key_supports_names_codes_and_disable() {
    assert_eq!(parse_back_button_key("esc"), Ok(Some(1)));
    assert_eq!(parse_back_button_key("Escape"), Ok(Some(1)));
    assert_eq!(parse_back_button_key("KEY_ESC"), Ok(Some(1)));
    assert_eq!(parse_back_button_key("back"), Ok(Some(158)));
    assert_eq!(parse_back_button_key("KEY_BACK"), Ok(Some(158)));
    assert_eq!(parse_back_button_key("backspace"), Ok(Some(14)));
    assert_eq!(parse_back_button_key("f12"), Ok(Some(88)));
    for n in 13..=24 {
        assert_eq!(parse_back_button_key(&format!("KEY_F{n}")), Ok(Some(170 + n)));
        assert_eq!(parse_back_button_key(&format!("f{n}")), Ok(Some(170 + n)));
    }
    assert!(parse_back_button_key("f25").is_err());
    assert_eq!(parse_back_button_key("KEY_0"), Ok(Some(11)));
    assert_eq!(parse_back_button_key("158"), Ok(Some(158)));
    assert_eq!(parse_back_button_key("none"), Ok(None));
    assert_eq!(parse_back_button_key("off"), Ok(None));
    assert!(parse_back_button_key("").is_err());
    assert!(parse_back_button_key("0").is_err());
    assert!(parse_back_button_key("249").is_err());
    assert!(parse_back_button_key("unknown_key").is_err());
}

#[test]
fn xr_shell_back_button_tracks_press_release_and_ignores_other_buttons() {
    let mut dev = VirtualInputDevice {
        keyboard: None,
        file: None,
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::new(),
        rects: HashMap::new(),
        bounds: None,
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
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        pending: Vec::new(),
    };

    // Synthetic inDisplayRegion event (source_type = 99) or other button_ids are ignored.
    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 1,
        source_type: 99,
        button_id: XR_SHELL_BUTTON_BACK,
        active: true,
    });
    assert!(!dev.back_button_down);

    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 2,
        source_type: 4,
        button_id: 10004,
        active: true,
    });
    assert!(!dev.back_button_down);

    // Controller back button press/release updates state; release_buttons resets held state.
    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 3,
        source_type: 4,
        button_id: XR_SHELL_BUTTON_BACK,
        active: true,
    });
    assert!(dev.back_button_down);

    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 4,
        source_type: 4,
        button_id: XR_SHELL_BUTTON_BACK,
        active: false,
    });
    assert!(!dev.back_button_down);

    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 5,
        source_type: 2,
        button_id: XR_SHELL_BUTTON_BACK,
        active: true,
    });
    assert!(dev.back_button_down);
    dev.release_buttons();
    assert!(!dev.back_button_down);

    // Disabled mapping does not latch back_button_down.
    dev.set_back_button_key(None);
    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 6,
        source_type: 4,
        button_id: XR_SHELL_BUTTON_BACK,
        active: true,
    });
    assert!(!dev.back_button_down);
}

#[cfg(test)]
#[test]
fn android_physical_keyboard_extended_keys() {
    let kind = InputDeviceType::KInputDeviceKeyboardAndroid;
    for (android, linux) in [(19, 103), (59, 42), (113, 29), (114, 97), (124, 110), (131, 59), (142, 88), (160, 96)] {
        assert_eq!(map_basic_keycode(kind, android), Some(linux));
    }
}

#[cfg(test)]
#[test]
fn bluetooth_keyboard_and_pico_ime_share_keys_without_phantom_repeats_or_early_ups() {
    use InputDeviceType::{
        KInputDeviceKeyboardUInput as Physical, KInputDeviceKeyboardWindows as Ime,
    };
    let reports = emulate_events(&[
        key_event(Physical, 54, true),
        key_event(Ime, 0xa1, true),
        key_event(Physical, 54, false),
        key_event(Physical, 54, false),
        key_event(Ime, 0xa1, false),
        key_event(Physical, 30, true),
        key_event(Physical, 30, true),
        key_event(Ime, 0x41, true),
        key_event(Physical, -1, false),
        key_event(Physical, 0, true),
        key_event(Physical, 249, true),
    ]);
    assert_eq!(
        reports,
        vec![
            vec![(EV_KEY, 54, 1), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 54, 0), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 30, 1), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 30, 2), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 30, 0), (EV_SYN, SYN_REPORT, 0)],
        ]
    );
}

#[cfg(test)]
#[test]
fn headset_keyboard_reset_and_repeat_are_protocol_events() {
    use InputDeviceType as T;
    let reports = emulate_events(&[
        key_event(T::KInputDeviceKeyboardWindows, 0xA2, true),
        key_event(T::KInputDeviceKeyboardWindows, 0xA2, true),
        key_event(T::KInputDeviceKeyboardWindows, -1, false),
        key_event(T::KInputDeviceKeyboardApple, 0, true),
        key_event(T::KInputDeviceKeyboardApple, -1, false),
    ]);
    assert_eq!(reports, vec![
        vec![(EV_KEY, 29, 1), (EV_SYN, SYN_REPORT, 0)],
        vec![(EV_KEY, 29, 2), (EV_SYN, SYN_REPORT, 0)],
        vec![(EV_KEY, 29, 0), (EV_SYN, SYN_REPORT, 0)],
        vec![(EV_KEY, 30, 1), (EV_SYN, SYN_REPORT, 0)],
        vec![(EV_KEY, 30, 0), (EV_SYN, SYN_REPORT, 0)],
    ]);
}

#[cfg(test)]
#[test]
fn unknown_input_device_is_not_a_reset() {
    let ev = InputDeviceEvent { r#type: 999, keycode: -1, ..Default::default() };
    assert!(!is_input_reset(&ev));
    assert!(is_input_reset(&InputDeviceEvent::default()));
}
