use std::time::Duration;

use super::super::device::{CLICK_HOLD, LONG_PRESS_MIN};
use super::super::seam::CONTROLLER_EDGE_WINDOW;
use super::super::uinput::EV_KEY;
use super::super::{BTN_LEFT, BTN_RIGHT, CursorPolicy, TEST_NOW, input_now};
use super::{
    NativeDragOp, PointerOp, controller_seam_drag, controller_seam_motion, controller_seam_sample,
    key_event, native_drag_motion, native_drag_trace, niri_test_device, trace_native_drag,
};
use crate::proto::ps_rpc::SideType;
use crate::proto::ps_rpc::pico_connect::{
    InputDeviceEvent, InputDeviceType, MotionEvent, MultiMotionEvent, MultipleTouchEvent,
    TouchEventType,
};

#[cfg(test)]
#[test]
fn niri_cross_output_drag_commits_even_at_same_normalized_point() {
    let (mut dev, ops) = niri_test_device();
    let event = |id: &str, action_event| MotionEvent {
        display_id: id.into(), action_event, normalized_x: 0.5,
        normalized_y: 0.5, ..Default::default()
    };
    let destination = dev.mapped_aim("2", 0.5, 0.5).unwrap();
    dev.handle_motion(&event("1", 0));
    dev.handle_motion(&event("retired", 2));
    assert_eq!(dev.pointer_buttons, 0);
    dev.handle_motion(&event("2", 2));
    assert_eq!(dev.pointer_buttons, 1);
    dev.handle_motion(&event("2", 7));
    assert_eq!(ops.lock().unwrap().last(),
        Some(&PointerOp::Absolute(destination.0, destination.1, destination.2, destination.3)));
    dev.handle_motion(&event("2", 1));
    assert_eq!(dev.pointer_buttons, 0);
    assert!(dev.click_release.is_none());
}

#[cfg(test)]
#[test]
fn niri_held_mouse_passive_hover_tracks_across_outputs_without_repress() {
    let (mut dev, ops) = niri_test_device();
    dev.emit(EV_KEY, BTN_LEFT, 1);
    let destination = dev.mapped_aim("2", 0.25, 0.75).unwrap();
    dev.handle_motion(&MotionEvent {
        display_id: "2".into(), action_event: 7, normalized_x: 0.25,
        normalized_y: 0.75, ..Default::default()
    });
    assert_eq!(*ops.lock().unwrap(),
        [PointerOp::Absolute(destination.0, destination.1, destination.2, destination.3)]);
    assert_eq!(dev.pointer_buttons, 1);
    dev.release_buttons();
    assert_eq!(dev.pointer_buttons, 0);
}

#[cfg(test)]
#[test]
fn native_drag_crossing_hover_keeps_origin_and_button_order_on_round_trip() {
    use NativeDragOp::*;
    use crate::proto::ps_rpc::pico_connect::{MultiMotionPointer, TouchEvent};

    for cursor in [CursorPolicy::OnInput, CursorPolicy::Always] {
        let (mut dev, _) = niri_test_device();
        let ops = trace_native_drag(&mut dev);
        dev.set_cursor_policy(cursor);
        // Different logical sizes (portrait and scaled landscape) plus stream padding.
        dev.set_display_stream_x_scale("1", 1200, 16);
        let from_x = dev.pad_x("1", 0.5);
        let aim = |id| {
            let (x, y, w, h) = dev.mapped_aim(id, 0.5, 0.5).unwrap();
            Aim(x, y, w, h)
        };
        let (from, to, back) = (aim("1"), aim("2"), aim("1"));
        dev.handle_motion(&native_drag_motion("1", 0, from_x));
        // Passive local jitter and a duplicate DOWN must not retarget the grab.
        dev.handle_motion(&native_drag_motion("1", 7, from_x + 0.001));
        dev.handle_motion(&native_drag_motion("2", 0, 0.5));
        dev.handle_motion(&native_drag_motion("2", 2, -1.0));
        dev.handle_motion(&native_drag_motion("2", 2, f32::NAN));
        dev.handle_motion(&native_drag_motion("retired", 2, 0.5));
        assert_eq!(native_drag_trace(&ops), [from.clone(), Frame]);
        // The next screen may start reporting hover, rather than a contact MOVE.
        dev.handle_multi_motion(&MultiMotionEvent {
            display_id: "2".into(),
            action_masked: 9,
            pointers: vec![MultiMotionPointer {
                x_norm: 0.5,
                y_norm: 0.5,
                ..Default::default()
            }],
            ..Default::default()
        });
        dev.handle_touch(&MultipleTouchEvent {
            display_id: "1".into(),
            events: vec![TouchEvent {
                event_type: TouchEventType::KTouchEventTypeHover as i32,
                pos_x: from_x,
                pos_y: 0.5,
                ..Default::default()
            }],
        });
        dev.handle_motion(&native_drag_motion("retired", 1, f32::NAN));
        assert_eq!(native_drag_trace(&ops), [
            from.clone(), Frame, from, Frame, Key(BTN_LEFT, true), Frame, to, Frame, back, Frame,
            Key(BTN_LEFT, false), Frame,
        ]);
        assert_eq!(dev.pointer_buttons, 0);
        assert!(dev.press.is_none() && !dev.click_release_pending());
    }
}

#[cfg(test)]
#[test]
fn native_drag_synthesized_right_click_does_not_mask_held_mouse_left() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    let ops = trace_native_drag(&mut dev);
    let now = input_now();
    dev.click(BTN_RIGHT, now);
    dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceMouse, 1, true));
    ops.lock().unwrap().clear();
    dev.handle_motion(&native_drag_motion("2", 7, 0.5));
    let (x, y, w, h) = dev.mapped_aim("2", 0.5, 0.5).unwrap();
    assert_eq!(native_drag_trace(&ops), [Aim(x, y, w, h), Frame]);
    dev.flush_click_release(Some(now + CLICK_HOLD));
    assert_eq!(dev.pointer_buttons, 1);
    dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceMouse, 1, false));
    assert_eq!(dev.pointer_buttons, 0);
}

#[cfg(test)]
#[test]
fn native_drag_pending_invalid_up_and_active_cancel_do_not_click() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    let ops = trace_native_drag(&mut dev);
    dev.handle_motion(&native_drag_motion("1", 0, 0.5));
    dev.handle_motion(&native_drag_motion("retired", 1, -1.0));
    assert!(dev.press.is_none() && !dev.click_release_pending());
    assert!(!native_drag_trace(&ops).iter().any(|op| matches!(op, Key(_, true))));

    dev.handle_motion(&native_drag_motion("1", 0, 0.5));
    dev.handle_motion(&native_drag_motion("2", 7, 0.5));
    assert_eq!(dev.pointer_buttons, 1);
    dev.handle_motion(&native_drag_motion("2", 3, 0.5));
    assert!(dev.press.is_none() && !dev.click_release_pending());
    assert_eq!(dev.pointer_buttons, 0);
    ops.lock().unwrap().clear();
    dev.handle_motion(&native_drag_motion("1", 7, 0.5));
    dev.handle_motion(&native_drag_motion("1", 1, 0.5));
    assert!(!native_drag_trace(&ops).iter().any(|op| matches!(op, Key(_, true))));
}

#[cfg(test)]
#[test]
fn controller_seam_keeps_unqualified_rays_on_the_ordinary_pointer_path() {
    // A controller without independent telemetry and bare-hand pinch both
    // release immediately, without hiding a later packet from either ray.
    for (device, telemetry) in [(100001, false), (100003, true)] {
        let (mut dev, _) = niri_test_device();
        dev.native_seam.enabled = true;
        let trace = trace_native_drag(&mut dev);
        let event = |id, action, x| MotionEvent { device_id: device, ..native_drag_motion(id, action, x) };
        if telemetry {
            controller_seam_sample(&mut dev, SideType::KSideLeft, 100, true, true);
        }
        dev.handle_motion(&event("1", 0, 0.5));
        dev.handle_motion(&event("1", 2, 0.95));
        assert_eq!(dev.pointer_buttons, 1);
        // Some input paths do not preserve the device tag on the final UP.
        dev.handle_motion(&native_drag_motion("1", 1, 0.95));
        assert_eq!(dev.pointer_buttons, 0);
        assert!(!dev.pointer_release_pending());
        let (x, y, w, h) = dev.mapped_aim("2", 0.5, 0.5).unwrap();
        dev.handle_motion(&event("2", 1, 0.5));
        assert!(native_drag_trace(&trace).ends_with(&[NativeDragOp::Aim(x, y, w, h), NativeDragOp::Frame]));
    }
}

#[cfg(test)]
#[test]
fn edge_only_controller_report_precedes_view_down_and_does_not_heartbeat() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    dev.native_seam.enabled = true;
    let trace = trace_native_drag(&mut dev);
    let start = input_now();
    controller_seam_drag(&mut dev, start, Some(Duration::from_millis(35)));
    let aim = |id| {
        let (x, y, w, h) = dev.mapped_aim(id, 0.5, 0.5).unwrap();
        Aim(x, y, w, h)
    };
    let (output2, output1) = (aim("2"), aim("1"));

    // XRShell clamps off-window, then the view forwards a plausible UP using
    // last good XY. A stationary held trigger emitted just one state report.
    dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.95));
    dev.handle_motion(&controller_seam_motion(0, "1", 10, 0.95));
    dev.handle_motion(&controller_seam_motion(0, "", 4, -1.0));
    dev.handle_motion(&controller_seam_motion(0, "retired", 2, f32::NAN));
    assert_eq!(dev.pointer_buttons, 1, "same-hand physical trigger never released");
    assert!(dev.pointer_release_pending());
    trace.lock().unwrap().clear();

    TEST_NOW.with(|c| c.set(start + Duration::from_millis(2220)));
    controller_seam_sample(&mut dev, SideType::KSideLeft, 99, true, false);
    controller_seam_sample(&mut dev, SideType::KSideRight, 2100, true, false);
    dev.handle_motion(&controller_seam_motion(1, "2", 1, 0.5));
    dev.handle_motion(&controller_seam_motion(1, "2", 7, 0.5));
    dev.handle_motion(&controller_seam_motion(1, "2", 3, 0.5));
    dev.tick_click_release();
    assert_eq!(dev.pointer_buttons, 1);
    assert!(native_drag_trace(&trace).is_empty());
    dev.handle_motion(&controller_seam_motion(0, "2", 0, 0.5)); // first valid re-entry
    assert!(!dev.pointer_release_pending());

    // Passing the earlier gap deadline after re-entry must not drop the
    // grab. A new gap has a new deadline and accepts either DOWN or MOVE.
    TEST_NOW.with(|c| c.set(start + Duration::from_millis(4000)));
    dev.tick_click_release();
    assert_eq!(dev.pointer_buttons, 1);
    dev.handle_motion(&controller_seam_motion(0, "2", 1, 0.5));
    dev.handle_motion(&controller_seam_motion(0, "1", 2, 0.5));
    assert_eq!(native_drag_trace(&trace), [output2, Frame, output1, Frame]);
    dev.handle_motion(&controller_seam_motion(0, "1", 10, 0.5));
    dev.handle_motion(&controller_seam_motion(0, "", 2, -1.0));
    controller_seam_sample(&mut dev, SideType::KSideLeft, 4100, true, false);
    assert_eq!(dev.pointer_buttons, 0);
    assert!(!dev.pointer_release_pending());
    assert!(dev.press.is_none());
    let ended = native_drag_trace(&trace);
    assert_eq!(&ended[ended.len() - 2..], [Key(BTN_LEFT, false), Frame]);
    // Physical release may precede Android's delayed UP; don't warp back.
    dev.handle_motion(&controller_seam_motion(0, "2", 1, 0.75));
    dev.tick_click_release();
    assert_eq!(native_drag_trace(&trace), ended);
}

#[cfg(test)]
#[test]
fn controller_seam_dropped_release_has_a_bounded_gap_not_renewed_by_hover_or_reports() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    dev.native_seam.enabled = true;
    let trace = trace_native_drag(&mut dev);
    let start = input_now();
    controller_seam_drag(&mut dev, start, Some(Duration::from_millis(35)));
    dev.handle_motion(&controller_seam_motion(0, "1", 10, 0.95));
    assert!(dev.pointer_release_pending());
    // New samples (even same-hand held) and stray passive hover are not
    // an active contact re-entry and must not extend the deadline.
    TEST_NOW.with(|c| c.set(start + Duration::from_millis(3199)));
    controller_seam_sample(&mut dev, SideType::KSideLeft, 3000, true, true);
    controller_seam_sample(&mut dev, SideType::KSideRight, 3000, true, true);
    dev.handle_motion(&controller_seam_motion(0, "2", 7, 0.5));
    dev.handle_motion(&controller_seam_motion(0, "", 4, -1.0));
    dev.tick_click_release();
    assert_eq!(dev.pointer_buttons, 1);
    trace.lock().unwrap().clear();
    TEST_NOW.with(|c| c.set(start + Duration::from_millis(3200)));
    dev.tick_click_release();
    controller_seam_sample(&mut dev, SideType::KSideLeft, 3001, true, true);
    dev.tick_click_release();
    assert_eq!(native_drag_trace(&trace), [Key(BTN_LEFT, false), Frame]);
    assert_eq!(dev.pointer_buttons, 0);
    assert!(!dev.pointer_release_pending());
}

#[cfg(test)]
#[test]
fn controller_seam_does_not_bind_old_or_unrelated_edges_or_delay_stationary_taps() {
    let quick = Duration::from_millis(35);
    let unrelated = CONTROLLER_EDGE_WINDOW + Duration::from_millis(1);
    for (enabled, sample) in [(false, Some(quick)), (true, None), (true, Some(unrelated))] {
        let (mut dev, _) = niri_test_device();
        dev.native_seam.enabled = enabled;
        let trace = trace_native_drag(&mut dev);
        let start = input_now();
        controller_seam_drag(&mut dev, start, sample);
        // A newer report whose trigger is still down is not a fresh edge
        // and cannot silently enroll a previous (already held) gesture.
        controller_seam_sample(&mut dev, SideType::KSideLeft, 2000, true, sample.is_some());
        controller_seam_sample(&mut dev, SideType::KSideRight, 2000, true, true);
        dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.95));
        assert_eq!(dev.pointer_buttons, 0);
        assert!(!dev.pointer_release_pending());
        assert!(native_drag_trace(&trace).contains(&NativeDragOp::Key(BTN_LEFT, false)));
    }

    let (mut dev, _) = niri_test_device();
    dev.native_seam.enabled = true;
    let trace = trace_native_drag(&mut dev);
    let start = input_now();
    dev.handle_motion(&controller_seam_motion(0, "1", 0, 0.5));
    controller_seam_sample(&mut dev, SideType::KSideLeft, 101, true, true);
    TEST_NOW.with(|c| c.set(start + LONG_PRESS_MIN));
    dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.5));
    TEST_NOW.with(|c| c.set(start + LONG_PRESS_MIN + CLICK_HOLD));
    dev.tick_click_release();
    let keys: Vec<_> = native_drag_trace(&trace).into_iter().filter(|op| matches!(op, NativeDragOp::Key(..))).collect();
    assert_eq!(keys, [NativeDragOp::Key(BTN_RIGHT, true), NativeDragOp::Key(BTN_RIGHT, false)]);
}

#[cfg(test)]
#[test]
fn controller_seam_accepts_a_nearby_edge_after_view_down_and_honors_a_known_release() {
    let (mut dev, _) = niri_test_device();
    dev.native_seam.enabled = true;
    let start = input_now();
    dev.handle_motion(&controller_seam_motion(0, "1", 0, 0.5));
    TEST_NOW.with(|c| c.set(start + Duration::from_millis(40)));
    controller_seam_sample(&mut dev, SideType::KSideLeft, 40, true, true);
    dev.handle_motion(&controller_seam_motion(0, "1", 2, 0.95));
    TEST_NOW.with(|c| c.set(start + Duration::from_millis(1200)));
    // Here physical UP is already known before the Android view UP. No
    // wait for the gap timer and no qualified physical hold remains.
    controller_seam_sample(&mut dev, SideType::KSideLeft, 1200, true, false);
    dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.95));
    assert_eq!(dev.pointer_buttons, 0);
    assert!(!dev.pointer_release_pending());
}

#[cfg(test)]
#[test]
fn controller_seam_cancel_disconnect_and_controller_loss_release_once_and_isolate_sessions() {
    use NativeDragOp::*;
    for end in 0..5 {
        let (mut dev, _) = niri_test_device();
        let (mut other, _) = niri_test_device();
        dev.native_seam.enabled = true;
        other.native_seam.enabled = true;
        let trace = trace_native_drag(&mut dev);
        let start = input_now();
        controller_seam_drag(&mut dev, start, Some(Duration::from_millis(35)));
        dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.95));
        assert!(dev.pointer_release_pending());
        trace.lock().unwrap().clear();
        controller_seam_sample(&mut other, SideType::KSideLeft, 801, true, false);
        other.release_buttons();
        assert!(native_drag_trace(&trace).is_empty());
        match end {
            0 => dev.handle_motion(&controller_seam_motion(0, "1", 3, 0.5)),
            1 => dev.handle_motion(&native_drag_motion("", 3, -1.0)),
            2 => dev.handle_input_device(&InputDeviceEvent::default()), // transport reset
            3 => controller_seam_sample(&mut dev, SideType::KSideLeft, 802, false, false),
            _ => dev.pause_desktop_pointer(),
        }
        assert_eq!(dev.pointer_buttons, 0);
        assert!(!dev.pointer_release_pending());
        dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.5));
        dev.tick_click_release();
        let left: Vec<_> = native_drag_trace(&trace).into_iter()
            .filter(|op| matches!(op, Key(BTN_LEFT, _))).collect();
        assert_eq!(left, [Key(BTN_LEFT, false)]);
    }
}

#[cfg(test)]
#[test]
fn controller_seam_diagnostic_filter_only_writes_opt_in_metadata() {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    struct Writer(Arc<Mutex<Vec<u8>>>);
    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    let bytes = Arc::new(Mutex::new(Vec::new()));
    let writer = bytes.clone();
    let subscriber = tracing_subscriber::fmt().without_time().with_ansi(false)
        .with_env_filter("off,pico_connect_linux::input_seam=info")
        .with_writer(move || Writer(writer.clone())).finish();
    tracing::subscriber::with_default(subscriber, || {
        let (mut dev, _) = niri_test_device();
        let panel = "private-label-not-for-diagnostics";
        dev.outputs.insert(panel.to_string(), "DP-1".to_string());
        let sample = controller_seam_motion(0, panel, 0, 0.731842);
        dev.trace_seam_controller_ingress(false, true);
        dev.handle_motion(&controller_seam_motion(0, panel, 10, 0.731842));
        assert!(bytes.lock().unwrap().is_empty());

        dev.native_seam.trace = true;
        dev.native_seam.enabled = true;
        dev.trace_seam_controller_ingress(false, true);
        controller_seam_sample(&mut dev, SideType::KSideLeft, 7777, true, true);
        dev.handle_motion(&sample);
        dev.handle_motion(&controller_seam_motion(0, panel, 2, 0.951240));
        dev.handle_motion(&controller_seam_motion(0, panel, 10, 0.951240));
        controller_seam_sample(&mut dev, SideType::KSideLeft, 7778, true, false);
    });
    let copy = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert!(copy.contains("controller_ingress") && copy.contains("gap_retained"));
    assert!(copy.contains("left_button") && copy.contains("down=false"));
    for private in ["private-label-", "0.731842", "0.95124", "100001", "7777", "DP-1"] {
        assert!(!copy.contains(private), "trace included a private test field");
    }
}

#[cfg(test)]
#[test]
fn native_drag_destination_up_can_complete_crossing_without_a_move() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    let ops = trace_native_drag(&mut dev);
    let (x, y, w, h) = dev.mapped_aim("1", 0.5, 0.5).unwrap();
    let (dx, dy, dw, dh) = dev.mapped_aim("2", 0.5, 0.5).unwrap();
    dev.handle_motion(&native_drag_motion("1", 0, 0.5));
    dev.handle_motion(&native_drag_motion("2", 1, 0.5));
    assert_eq!(native_drag_trace(&ops), [
        Aim(x, y, w, h), Frame, Key(BTN_LEFT, true), Frame,
        Aim(dx, dy, dw, dh), Frame, Key(BTN_LEFT, false), Frame,
    ]);
    assert_eq!(dev.pointer_buttons, 0);
    assert!(!dev.click_release_pending());
}

#[cfg(test)]
#[test]
fn native_drag_stationary_long_press_remains_right_click_at_origin() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    let ops = trace_native_drag(&mut dev);
    dev.set_cursor_policy(CursorPolicy::Always);
    let now = input_now();
    let (x, y, w, h) = dev.mapped_aim("1", 0.5, 0.5).unwrap();
    dev.handle_motion(&native_drag_motion("1", 0, 0.5));
    TEST_NOW.with(|c| c.set(now + LONG_PRESS_MIN));
    dev.handle_motion(&native_drag_motion("1", 7, 0.501));
    dev.handle_motion(&native_drag_motion("retired", 7, 0.5));
    dev.handle_motion(&native_drag_motion("1", 1, 0.5));
    TEST_NOW.with(|c| c.set(now + LONG_PRESS_MIN + CLICK_HOLD));
    dev.tick_click_release();
    let actions: Vec<_> = ops.lock().unwrap().iter().filter(|op| **op != Frame).cloned().collect();
    assert_eq!(actions, [
        Aim(x, y, w, h), Aim(x, y, w, h), Key(BTN_RIGHT, true), Key(BTN_RIGHT, false),
    ]);
    assert_eq!(dev.pointer_buttons, 0);
}

#[cfg(test)]
#[test]
fn native_drag_raw_mouse_down_finishes_same_button_click_before_taking_over() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    let ops = trace_native_drag(&mut dev);
    let now = input_now();
    for multi in [false, true] {
        dev.click(BTN_LEFT, now);
        if multi {
            dev.handle_multi_motion(&MultiMotionEvent {
                display_id: "1".into(),
                action_masked: 11,
                buttons: Some(1),
                pointers: vec![crate::proto::ps_rpc::pico_connect::MultiMotionPointer {
                    tool_type: 3,
                    x_norm: 0.5,
                    y_norm: 0.5,
                    ..Default::default()
                }],
                ..Default::default()
            });
        } else {
            dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceMouse, 1, true));
        }
        dev.flush_click_release(Some(now + CLICK_HOLD));
        assert_eq!(dev.pointer_buttons, 1);
        let (x, y, w, h) = dev.mapped_aim("2", 0.5, 0.5).unwrap();
        dev.handle_motion(&native_drag_motion("2", 7, 0.5));
        assert_eq!(native_drag_trace(&ops).last(), Some(&Frame));
        assert!(native_drag_trace(&ops).contains(&Aim(x, y, w, h)));
        dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceMouse, 1, false));
        let keys: Vec<_> = ops.lock().unwrap().iter().filter(|op| matches!(op, Key(..))).cloned().collect();
        assert_eq!(keys, [Key(BTN_LEFT, true), Key(BTN_LEFT, false), Key(BTN_LEFT, true), Key(BTN_LEFT, false)]);
        assert_eq!(dev.pointer_buttons, 0);
        ops.lock().unwrap().clear();
    }
}
