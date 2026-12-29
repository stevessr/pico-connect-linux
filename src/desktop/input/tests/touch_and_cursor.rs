use std::collections::HashMap;
use std::fs::File;

use super::super::uinput::{Touchscreen, UinputPointer, panel_position};
use super::super::{CONTROLLER_BUTTON_MASKS, CursorPolicy, TouchConfig};
use super::{PointerOp, niri_test_device};
use crate::desktop::pointer::point_with_bounds;
use crate::proto::ps_rpc::{ControllerButtonEvent, SideType};
use crate::proto::ps_rpc::pico_connect::{
    DisplayInfo, MotionEvent, MultiMotionEvent, MultipleTouchEvent, TouchEventType,
};

#[cfg(test)]
#[test]
fn native_touch_undoes_output_rotation() {
    assert_eq!(panel_position("90", 0., 0.), Some((0., 1.)));
    assert_eq!(panel_position("180", 1., 0.), Some((0., 1.)));
    assert_eq!(panel_position("Flipped270", 1., 0.), Some((1., 0.)));
    assert_eq!(panel_position("Normal", f32::NAN, 0.), None);
}

#[cfg(test)]
#[test]
#[ignore = "requires write access to /dev/uinput; creates a virtual touchscreen but sends no taps"]
fn live_touchscreen_opens() {
    let _touch = Touchscreen::open().unwrap();
    assert!(
        std::fs::read_to_string("/proc/bus/input/devices")
            .unwrap()
            .contains("PICO Connect Touchscreen")
    );
}

#[cfg(test)]
#[test]
fn cursor_policy_controls_all_ray_hover_formats_and_preserves_the_last_valid_aim() {
    use crate::proto::ps_rpc::pico_connect::{MultiMotionPointer, TouchEvent};
    let (mut dev, ops) = niri_test_device();
    dev.set_display_stream_x_scale("1", 1200, 16);
    let hover = MotionEvent {
        display_id: "1".into(),
        action_event: 9,
        normalized_x: 600.0 / 1216.0,
        normalized_y: 0.25,
        ..Default::default()
    };
    let multi = MultiMotionEvent {
        display_id: "2".into(),
        action_masked: 7,
        pointer_count: 1,
        pointers: vec![MultiMotionPointer {
            x_norm: 0.2,
            y_norm: 0.3,
            ..Default::default()
        }],
        ..Default::default()
    };
    let touch = MultipleTouchEvent {
        display_id: "1".into(),
        events: vec![TouchEvent {
            event_type: TouchEventType::KTouchEventTypeHover as i32,
            pos_x: 600.0 / 1216.0,
            pos_y: 0.6,
            ..Default::default()
        }],
    };
    for (policy, moves) in [(CursorPolicy::Always, 3), (CursorPolicy::OnInput, 0)] {
        dev.set_cursor_policy(policy);
        dev.handle_motion(&hover);
        dev.handle_multi_motion(&multi);
        dev.handle_touch(&touch);
        dev.handle_motion(&MotionEvent { normalized_x: -1.0, ..hover.clone() });
        dev.handle_motion(&MotionEvent { normalized_y: f32::NAN, ..hover.clone() });
        assert_eq!(ops.lock().unwrap().len(), moves);
        assert_eq!(dev.last_aim, Some(("1".into(), 0.5, 0.6)));
        ops.lock().unwrap().clear();
    }

    // A coordinate-free mapped button starts at the most recent aim. While held,
    // the ray is a drag; on release a passive ray must stop taking the cursor.
    let mut button = ControllerButtonEvent {
        active: true,
        hand_side: SideType::KSideLeft as i32,
        state: CONTROLLER_BUTTON_MASKS[0],
        ..Default::default()
    };
    dev.handle_controller_button(&button, false);
    dev.handle_multi_motion(&multi);
    button.state = 0;
    dev.handle_controller_button(&button, false);
    dev.handle_motion(&hover);
    let op = |name, x, y| {
        let (x, y, w, h) = point_with_bounds(&dev.rects, dev.bounds, name, x, y).unwrap();
        PointerOp::Absolute(x, y, w, h)
    };
    assert_eq!(ops.lock().unwrap().as_slice(), &[op("DP-1", 0.5, 0.6), op("HDMI-A-1", 0.2, 0.3)]);
}

#[cfg(test)]
#[test]
fn cursor_policy_preserves_backend_defaults_and_explicit_choice_across_touch_changes() {
    let (mut dev, _) = niri_test_device();
    assert_eq!(dev.cursor_policy(), CursorPolicy::OnInput);
    dev.pointer = Box::new(UinputPointer::default());
    dev.cursor_policy = None;
    assert_eq!(dev.cursor_policy(), CursorPolicy::Always);
    dev.kde_touch = Some(HashMap::new());
    assert_eq!(dev.cursor_policy(), CursorPolicy::OnInput);
    dev.set_cursor_policy(CursorPolicy::Always);
    assert_eq!(dev.cursor_policy(), CursorPolicy::Always);
    dev.set_cursor_policy(CursorPolicy::OnInput);
    dev.set_touch_mode(false);
    assert_eq!(dev.cursor_policy(), CursorPolicy::OnInput);
}

#[cfg(test)]
#[test]
fn touch_config_resolution_and_overrides() {
    let displays = vec![
        DisplayInfo {
            display_id: "1".to_string(),
            display_name: "eDP-1".to_string(),
            main_display: true,
            ..Default::default()
        },
        DisplayInfo {
            display_id: "2".to_string(),
            display_name: "DP-1".to_string(),
            main_display: false,
            ..Default::default()
        },
    ];

    // Default is OFF even on compositor-native backends (mouse pointer mode). A stray
    // PICO_TOUCH_OUTPUT must not switch touch on by itself either.
    let def = TouchConfig::default();
    assert!(!def.should_enable(true, None));
    assert!(!def.should_enable(false, None));
    assert!(!def.should_enable(false, Some("   ")));
    assert!(!def.should_enable(false, Some("DP-1")));
    assert!(!def.should_enable(true, Some("DP-1")));
    // is_explicitly_requested only answers whether this config asks for touch at all;
    // the environment variable must never be the thing that requests it.
    assert!(!def.is_explicitly_requested(None));
    // With touch disabled nothing is resolved onto an output.
    assert_eq!(def.resolve_output(None, &displays), None);
    assert_eq!(def.resolve_output(Some("dp-1"), &displays), None);

    // A config that only names an output (no explicit enable) is treated as opt-in.
    let out_only = TouchConfig {
        enabled: None,
        output: Some("DP-1".to_string()),
    };
    assert!(out_only.should_enable(false, None));
    assert_eq!(
        out_only.resolve_output(None, &displays).as_deref(),
        Some("DP-1")
    );

    // Explicit --touch without --touch-output: falls back to PICO_TOUCH_OUTPUT or primary display.
    let cli_on = TouchConfig {
        enabled: Some(true),
        output: None,
    };
    assert!(cli_on.should_enable(false, None));
    assert!(cli_on.is_explicitly_requested(None));
    assert_eq!(
        cli_on.resolve_output(None, &displays).as_deref(),
        Some("eDP-1")
    );
    assert_eq!(
        cli_on.resolve_output(Some("DP-1"), &displays).as_deref(),
        Some("DP-1")
    );

    // Explicit --touch-output: overrides PICO_TOUCH_OUTPUT and primary display.
    let cli_out = TouchConfig {
        enabled: Some(true),
        output: Some("dp-1".to_string()),
    };
    assert!(cli_out.should_enable(false, None));
    assert_eq!(
        cli_out.resolve_output(Some("eDP-1"), &displays).as_deref(),
        Some("DP-1")
    );

    // Explicit --no-touch: disables touch even on niri and when PICO_TOUCH_OUTPUT is set.
    let adaptive = TouchConfig { enabled: Some(true), output: Some("auto".into()) };
    assert!(adaptive.adaptive(None));
    assert_eq!(adaptive.resolve_output(None, &displays), None);
    assert_eq!(adaptive.resolve_output(None, &displays[..1]), Some(displays[0].display_name.clone()));
    assert_eq!(adaptive.resolve_output(None, &[]), None);
    let cli_off = TouchConfig {
        enabled: Some(false),
        output: None,
    };
    assert!(!cli_off.should_enable(true, Some("DP-1")));
    assert!(!cli_off.is_explicitly_requested(Some("DP-1")));
    assert_eq!(cli_off.resolve_output(Some("DP-1"), &displays), None);
    let off_with_saved_output = TouchConfig { enabled: Some(false), output: Some("DP-1".into()) };
    assert!(!off_with_saved_output.should_enable(true, None));
    assert_eq!(off_with_saved_output.resolve_output(None, &displays), None);
}

#[test]
fn padded_stream_x_unpads_pointer_and_touch_coordinates() {
    let (mut dev, ops) = niri_test_device();
    dev.set_display_stream_x_scale("1", 1200, 16);

    // Center of 1200px desktop inside 1216px padded stream (600 / 1216) -> 0.5 on DP-1.
    let center_x = 600.0 / 1216.0;
    dev.handle_motion(&MotionEvent {
        timestamp_ms: 1,
        action_event: 0,
        normalized_x: center_x,
        normalized_y: 0.5,
        display_id: "1".into(),
        ..Default::default()
    });
    let expected_center = point_with_bounds(&dev.rects, dev.bounds, "DP-1", 0.5, 0.5).unwrap();
    assert_eq!(
        ops.lock().unwrap().as_slice(),
        &[PointerOp::Absolute(
            expected_center.0,
            expected_center.1,
            expected_center.2,
            expected_center.3,
        )]
    );

    // Right edge of 1200px desktop (1200 / 1216) and black padding (1.0) both clamp to 1.0.
    ops.lock().unwrap().clear();
    let right_edge_x = 1200.0 / 1216.0;
    for stream_x in [right_edge_x, 1.0] {
        dev.handle_multi_motion(&MultiMotionEvent {
            display_id: "1".into(),
            action_masked: 2,
            action_index: 0,
            pointers: vec![crate::proto::ps_rpc::pico_connect::MultiMotionPointer {
                pointer_id: 0,
                x_norm: stream_x,
                y_norm: 0.25,
                ..Default::default()
            }],
            ..Default::default()
        });
    }
    let expected_edge = point_with_bounds(&dev.rects, dev.bounds, "DP-1", 1.0, 0.25).unwrap();
    let expected_op = PointerOp::Absolute(
        expected_edge.0,
        expected_edge.1,
        expected_edge.2,
        expected_edge.3,
    );
    assert_eq!(ops.lock().unwrap().as_slice(), &[expected_op.clone(), expected_op]);

    // MultipleTouchEvent hover updates last_aim using unpadded coordinates.
    dev.handle_touch(&MultipleTouchEvent {
        display_id: "1".into(),
        events: vec![crate::proto::ps_rpc::pico_connect::TouchEvent {
            event_type: TouchEventType::KTouchEventTypeHover as i32,
            pos_x: center_x,
            pos_y: 0.4,
            ..Default::default()
        }],
    });
    let (_, aim_x, aim_y) = dev.last_aim.clone().unwrap();
    assert!((aim_x - 0.5).abs() < 1e-5);
    assert!((aim_y - 0.4).abs() < 1e-5);

    // Native touch panel_position receives unpadded x before rotation.
    let unpadded = dev.unpad_x("1", center_x);
    let (px, py) = panel_position("90", unpadded, 0.4).unwrap();
    assert!((px - 0.4).abs() < 1e-5);
    assert!((py - 0.5).abs() < 1e-5);

    // Out-of-range sentinel (e.g. -1.0) is preserved rather than clamped to 0.0.
    assert_eq!(dev.unpad_x("1", -1.0), -1.0);

    // The reverse-control handoff uses the inverse transform. Normal screens
    // remain unaffected and the last active column never maps into padding.
    for x in [0.0, 0.25, 0.5, 0.75, 1.0] {
        assert!((dev.unpad_x("1", dev.pad_x("1", x)) - x).abs() < 1e-6);
        assert_eq!(dev.pad_x("2", x), x);
        assert_eq!(dev.unpad_x("2", x), x);
    }
    assert!((dev.pad_x("1", 1.0) - 1200.0 / 1216.0).abs() < 1e-6);
    assert_eq!(dev.pad_x("1", -1.0), -1.0);
    // Clearing the scale restores 1:1 mapping and invalidates cached aim.
    dev.clear_display_stream_x_scale("1");
    assert!(dev.last_aim.is_none());
    assert_eq!(dev.unpad_x("1", center_x), center_x);
}

#[cfg(test)]
#[test]
fn kscreen_rotation_names_match_kwin_transforms() {
    // A portrait monitor turned left: a tap at the top-left of what the headset shows lands at
    // the panel's bottom-left before KWin's 90 degree transform.
    assert_eq!(panel_position("90", 0.0, 0.0), Some((0.0, 1.0)));
    assert_eq!(panel_position("Normal", 0.25, 0.75), Some((0.25, 0.75)));
}

#[cfg(test)]
#[test]
fn native_touch_hover_does_not_cancel_contact() {
    use crate::proto::ps_rpc::pico_connect::{MultiMotionPointer, TouchEvent};
    use std::os::fd::{FromRawFd, IntoRawFd};
    let (mut dev, _) = niri_test_device();
    let (tx, _rx) = std::os::unix::net::UnixStream::pair().unwrap();
    dev.touch = Some(Touchscreen {
        file: unsafe { File::from_raw_fd(tx.into_raw_fd()) },
        down: false,
        id: 0,
        events: Vec::new(),
    });
    dev.touch_target = Some(("DP-1".into(), "Normal".into()));
    dev.handle_multi_motion(&MultiMotionEvent {
        display_id: "1".into(),
        action_masked: 0,
        pointer_count: 1,
        pointers: vec![MultiMotionPointer {
            tool_type: 1,
            x_norm: 0.4,
            y_norm: 0.5,
            ..Default::default()
        }],
        ..Default::default()
    });
    assert!(dev.touch.as_ref().unwrap().down);
    for (event_type, expected_down) in [
        (TouchEventType::KTouchEventTypeHover as i32, true),
        (TouchEventType::KTouchEventTypeUp as i32, false),
    ] {
        dev.handle_touch(&MultipleTouchEvent {
            display_id: "1".into(),
            events: vec![TouchEvent {
                timestamp: 1,
                event_type,
                pos_x: 0.4,
                pos_y: 0.5,
            }],
        });
        assert_eq!(dev.touch.as_ref().unwrap().down, expected_down);
    }
}

#[cfg(test)]
#[test]
fn hover_aim_and_reaim_reuse_last_aim_string() {
    let (mut dev, ops) = niri_test_device();
    dev.hover("1", 0.25, 0.5);
    let ptr = dev.last_aim.as_ref().unwrap().0.as_ptr();
    dev.hover("1", 0.75, 0.25);
    assert_eq!(dev.last_aim.as_ref().unwrap().0.as_ptr(), ptr);
    assert!(dev.aim("1", 0.5, 0.5));
    assert_eq!(dev.last_aim.as_ref().unwrap().0.as_ptr(), ptr);
    assert!(dev.reaim_last_position());
    assert_eq!(dev.last_aim.as_ref().unwrap().0.as_ptr(), ptr);
    dev.sync();
    assert_eq!(ops.lock().unwrap().len(), 2);
}
