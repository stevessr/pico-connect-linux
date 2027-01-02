use std::collections::HashMap;
use std::fs::File;
use std::time::{Duration, Instant};

use super::super::device::{CLICK_HOLD, LONG_PRESS_MIN};
use super::super::joystick::JoystickScroller;
use super::super::seam::NativeControllerSeam;
use super::super::uinput::{
    ABS_MAX, ABS_X, ABS_Y, EV_ABS, EV_KEY, EV_SYN, SYN_REPORT, UinputPointer, encode_report,
};
use super::super::{
    BTN_LEFT, BTN_RIGHT, CursorPolicy, DEFAULT_BACK_BUTTON_KEYCODE, InputEvent, TEST_NOW,
    TouchConfig, VirtualInputDevice,
};
use super::{decode_reports, key_event};
use crate::desktop::display::{LogicalMonitorRect, fill_missing_display_rects};
use crate::desktop::pointer::{LayoutBounds, point_with_bounds};
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, InputDeviceType, MotionEvent};

fn event(type_: u16, code: u16, value: i32) -> InputEvent {
    InputEvent {
        tv_sec: 0,
        tv_usec: 0,
        type_,
        code,
        value,
    }
}

#[test]
fn one_report_is_serialized_as_one_contiguous_write() {
    let events = [event(EV_KEY, BTN_LEFT, 1), event(EV_SYN, SYN_REPORT, 0)];
    let bytes = encode_report(&events);
    assert_eq!(bytes.len(), std::mem::size_of::<InputEvent>() * 2);
    let second = &bytes[std::mem::size_of::<InputEvent>()..];
    assert_eq!(&second[16..18], &EV_SYN.to_ne_bytes());
    assert_eq!(&second[18..20], &SYN_REPORT.to_ne_bytes());
}

/// Drive `MotionEvent`s (down=0, move=2, up=1) through a device with a single mapped
/// display and return the evdev button reports it wrote as `(code, value)`.
#[cfg(test)]
fn emulate_taps(steps: &[(Duration, i32, f32, f32)]) -> Vec<Vec<(u16, i32)>> {
    emulate_frames(steps)
        .into_iter()
        .map(|f| {
            f.into_iter()
                .filter(|e| e.0 == EV_KEY)
                .map(|e| (e.1, e.2))
                .collect::<Vec<_>>()
        })
        .filter(|r: &Vec<_>| !r.is_empty())
        .collect()
}

/// Feed `steps` (time, action, x, y) as MotionEvents and return every uinput frame
/// (type, code, value) written, including the delayed release of a click.
#[cfg(test)]
fn emulate_frames(steps: &[(Duration, i32, f32, f32)]) -> Vec<Vec<(u16, u16, i32)>> {
    use crate::proto::ps_rpc::pico_connect::DisplayType;
    use std::os::fd::{FromRawFd, IntoRawFd};

    let t0 = Instant::now();
    TEST_NOW.with(|c| c.set(t0));
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut dev = VirtualInputDevice {
        keyboard: None,
        file: Some(unsafe { File::from_raw_fd(tx.into_raw_fd()) }),
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::from([("1".to_string(), "DP-1".to_string())]),
        rects: HashMap::from([(
            "DP-1".to_string(),
            LogicalMonitorRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        )]),
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        bounds: LayoutBounds::from_rects(&HashMap::from([(
            "DP-1".to_string(),
            LogicalMonitorRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        )])),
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
    dev.set_layout(&[DisplayInfo {
        display_id: "1".to_string(),
        display_type: DisplayType::KDisplayTypePhysical as i32,
        display_name: "DP-1".to_string(),
        current_resolution: Some(crate::proto::ps_rpc::pico_connect::Resolution {
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
        }),
        ..Default::default()
    }]);
    for (at, action, x, y) in steps {
        TEST_NOW.with(|c| c.set(t0 + *at));
        dev.handle_motion(&MotionEvent {
            display_id: "1".to_string(),
            action_event: *action,
            normalized_x: *x,
            normalized_y: *y,
            ..Default::default()
        });
    }
    // The session tick releases a synthesized click's button once it has been held.
    let last = steps.last().map_or(Duration::ZERO, |s| s.0);
    TEST_NOW.with(|c| c.set(t0 + last + CLICK_HOLD));
    dev.tick_click_release();
    drop(dev);
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut rx, &mut buf).unwrap();
    let mut reports = Vec::new();
    let mut current = Vec::new();
    for (type_, code, value) in decode_reports(&buf) {
        if type_ == EV_SYN {
            reports.push(std::mem::take(&mut current));
        } else {
            current.push((type_, code, value));
        }
    }
    reports.into_iter().filter(|r| !r.is_empty()).collect()
}

#[cfg(test)]
#[test]
fn quick_tap_is_a_left_click() {
    // Down then up 50ms later: left press and release, never the right button.
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(50), 1, 0.5, 0.5),
    ]);
    assert_eq!(r, vec![vec![(BTN_LEFT, 1)], vec![(BTN_LEFT, 0)]]);
}

#[cfg(test)]
#[test]
fn long_press_then_release_is_a_right_click() {
    // Held still for 600ms (>= 450ms threshold) without moving, then released.
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(600), 1, 0.5, 0.5),
    ]);
    assert_eq!(r, vec![vec![(BTN_RIGHT, 1)], vec![(BTN_RIGHT, 0)]]);
    assert!(
        !r.iter().flatten().any(|(c, _)| *c == BTN_LEFT),
        "a long press must not also click the left button"
    );
}

#[cfg(test)]
#[test]
fn press_that_moves_becomes_a_left_drag_not_a_right_click() {
    // Held long, but dragged beyond the slop distance: it is a drag, so left button.
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(100), 2, 0.6, 0.5),
        (Duration::from_millis(700), 1, 0.6, 0.5),
    ]);
    assert_eq!(r, vec![vec![(BTN_LEFT, 1)], vec![(BTN_LEFT, 0)]]);
}

#[cfg(test)]
#[test]
fn stationary_move_events_do_not_turn_a_press_into_a_drag() {
    // Tiny in-place jitter (well inside the slop distance) must not be treated as a drag:
    // the press stays pending and is still delivered as one clean click.
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(100), 2, 0.501, 0.5),
        (Duration::from_millis(200), 2, 0.5, 0.501),
        (Duration::from_millis(260), 1, 0.5, 0.5),
    ]);
    assert_eq!(r, vec![vec![(BTN_LEFT, 1)], vec![(BTN_LEFT, 0)]]);
}

#[cfg(test)]
#[test]
fn stationary_long_press_with_jitter_is_still_a_right_click() {
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(200), 2, 0.503, 0.5),
        (Duration::from_millis(400), 2, 0.5, 0.504),
        (Duration::from_millis(600), 1, 0.5, 0.5),
    ]);
    assert_eq!(r, vec![vec![(BTN_RIGHT, 1)], vec![(BTN_RIGHT, 0)]]);
}

#[cfg(test)]
#[test]
fn cancelling_a_press_does_not_click() {
    // ACTION_CANCEL (3) discards the press. The host only ever sees button *releases*
    // (the existing safety behaviour of `release_buttons`), never a press.
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(600), 3, 0.5, 0.5),
    ]);
    let pressed: Vec<_> = r.iter().flatten().filter(|(_, v)| *v == 1).collect();
    assert!(pressed.is_empty(), "cancel must not press a button: {r:?}");
}

#[cfg(test)]
#[test]
fn kde_uinput_path_carries_pointer_and_keyboard_together() {
    use crate::proto::ps_rpc::pico_connect::{DisplayType, Resolution};
    use std::os::fd::{FromRawFd, IntoRawFd};

    // KDE / X11: no Wayland virtual pointer, so mouse *and* keyboard share one uinput device.
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut dev = VirtualInputDevice {
        keyboard: None,
        file: Some(unsafe { File::from_raw_fd(tx.into_raw_fd()) }),
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::new(),
        rects: HashMap::new(),
        bounds: None,
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        cursor_policy: Some(CursorPolicy::Always),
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
    dev.set_layout(&[DisplayInfo {
        display_id: "1".to_string(),
        display_type: DisplayType::KDisplayTypePhysical as i32,
        display_name: "DP-1".to_string(),
        current_resolution: Some(Resolution {
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
        }),
        ..Default::default()
    }]);
    // Hover with an unknown display id must still move the pointer (unmapped uinput aim).
    dev.handle_motion(&MotionEvent {
        display_id: String::new(),
        action_event: 7,
        normalized_x: 0.25,
        normalized_y: 0.75,
        ..Default::default()
    });
    // A keyboard key must reach the same device.
    dev.handle_input_device(&key_event(
        InputDeviceType::KInputDeviceKeyboardWindows,
        0x41,
        true,
    ));
    drop(dev);
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut rx, &mut buf).unwrap();
    let evs: Vec<(u16, u16, i32)> = decode_reports(&buf).collect();
    assert!(
        evs.contains(&(EV_ABS, ABS_X, (0.25 * ABS_MAX as f32) as i32)),
        "pointer must move over uinput on KDE: {evs:?}"
    );
    assert!(
        evs.contains(&(EV_ABS, ABS_Y, (0.75 * ABS_MAX as f32) as i32)),
        "pointer must move over uinput on KDE: {evs:?}"
    );
    assert!(
        evs.contains(&(EV_KEY, 30, 1)),
        "keyboard must reach the same uinput device on KDE: {evs:?}"
    );
}

#[cfg(test)]
#[test]
fn kde_virtual_display_and_unmapped_uinput_aim_succeed() {
    use crate::proto::ps_rpc::pico_connect::{DisplayType, Resolution};

    let mut rects = HashMap::from([(
        "DP-1".to_string(),
        LogicalMonitorRect {
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        },
    )]);
    let displays = vec![
        DisplayInfo {
            display_id: "1".to_string(),
            display_type: DisplayType::KDisplayTypePhysical as i32,
            display_name: "DP-1".to_string(),
            origin_x: 100.0,
            origin_y: 100.0,
            current_resolution: Some(Resolution {
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
            }),
            ..Default::default()
        },
        DisplayInfo {
            display_id: "2".to_string(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            display_name: "PICO Virtual (PW#42)".to_string(),
            origin_x: 2560.0,
            origin_y: 0.0,
            current_resolution: Some(Resolution {
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
            }),
            ..Default::default()
        },
    ];
    fill_missing_display_rects(&mut rects, &displays);
    assert_eq!(rects["DP-1"].x, 0);
    assert_eq!(rects["DP-1"].width, 2560);
    assert_eq!(rects["PICO Virtual (PW#42)"].x, 2560);
    assert_eq!(rects["PICO Virtual (PW#42)"].width, 1920);
    let bounds = LayoutBounds::from_rects(&rects);
    assert_eq!(
        point_with_bounds(&rects, bounds, "PICO Virtual (PW#42)", 0.5, 0.5),
        Some((2560 + 960, 540, 4480, 1440))
    );

    let mut uinput_dev = VirtualInputDevice {
        keyboard: None,
        file: None,
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::new(),
        rects,
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        bounds,
        cursor_policy: Some(CursorPolicy::Always),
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
    assert!(uinput_dev.aim("", 0.5, 0.5));
    assert!(uinput_dev.aim("unknown", 0.25, 0.75));
}

#[cfg(test)]
#[test]
fn trigger_jitter_neither_moves_nor_cancels_a_quick_click() {
    // Measured: a 130 ms trigger pull jerked the ray by 0.04 of the panel. It is still a
    // click, at the position where the trigger went down.
    let frames = emulate_frames(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(60), 2, 0.52, 0.53),
        (Duration::from_millis(130), 1, 0.54, 0.54),
    ]);
    let keys: Vec<_> = frames
        .iter()
        .flatten()
        .filter(|e| e.0 == EV_KEY)
        .map(|e| (e.1, e.2))
        .collect();
    assert_eq!(keys, vec![(BTN_LEFT, 1), (BTN_LEFT, 0)]);
    let down = frames
        .iter()
        .position(|f| f.iter().any(|e| e.0 == EV_KEY))
        .unwrap();
    assert!(
        frames[down..].iter().flatten().all(|e| e.0 != EV_ABS),
        "the pointer must not move between press and release: {frames:?}"
    );
}

#[cfg(test)]
#[test]
fn a_drag_starts_where_the_press_went_down() {
    let frames = emulate_frames(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(300), 2, 0.6, 0.5),
        (Duration::from_millis(400), 1, 0.6, 0.5),
    ]);
    let down = frames
        .iter()
        .position(|f| f.contains(&(EV_KEY, BTN_LEFT, 1)))
        .expect("left button pressed");
    assert!(
        frames[down].iter().all(|e| e.0 != EV_ABS),
        "press before moving: {frames:?}"
    );
    assert!(
        frames[down + 1..].iter().flatten().any(|e| e.0 == EV_ABS),
        "then the drag moves"
    );
}
