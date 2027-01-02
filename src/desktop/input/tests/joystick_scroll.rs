use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::super::device::LONG_PRESS_MIN;
use super::super::handlers::{motion_scroll_ticks, scroll_motion};
use super::super::joystick::{
    JOYSTICK_ACCEL_DELAY_SECS, JOYSTICK_ACCEL_MAX_DEFAULT, JOYSTICK_ACCEL_RAMP_SECS,
    JOYSTICK_MAX_RATE_TICKS_PER_SEC, JoystickScroller, joystick_accel_multiplier,
    joystick_scroll_velocity, joystick_scroll_velocity_with_norm, map_joystick_axes,
    parse_joystick_invert,
};
use super::super::seam::NativeControllerSeam;
use super::super::uinput::{EV_KEY, REL_HWHEEL, REL_WHEEL, UinputPointer};
use super::super::{
    BTN_LEFT, CursorPolicy, DEFAULT_BACK_BUTTON_KEYCODE, DesktopInputTuning, StickProfile,
    TouchConfig, VirtualInputDevice, stick_response,
};
use super::{PointerOp, niri_test_device};
use crate::desktop::pointer::point_with_bounds;
use crate::proto::ps_rpc::{ControllerButtonEvent, SideType};
use crate::proto::ps_rpc::pico_connect::{
    InputDeviceEvent, InputDeviceType, MotionEvent, MultiMotionEvent, MultipleTouchEvent,
    TouchEventType,
};

#[cfg(test)]
#[test]
fn desktop_input_tuning_bounds_and_defaults() {
    let defaults = DesktopInputTuning::default();
    assert_eq!(defaults.shared.scroll_speed, 1.0);
    assert_eq!(defaults.shared.swap_axes, None);
    assert_eq!(defaults.long_press_ms, 450);
    let tuning = DesktopInputTuning {
        shared: StickProfile { scroll_speed: f64::NAN, scroll_acceleration: 99.0, ..Default::default() },
        long_press_ms: 0,
        ..defaults.clone()
    }.normalized();
    assert_eq!(tuning.shared.scroll_speed, defaults.shared.scroll_speed);
    assert_eq!(tuning.shared.scroll_acceleration, 10.0);
    assert_eq!(tuning.long_press_ms, 100);
}

#[cfg(test)]
#[test]
fn desktop_scroll_accepts_axis_only_motion() {
    assert_eq!(scroll_motion(8, 0, -1), Some((REL_WHEEL, -1)));
    assert_eq!(scroll_motion(7, 10, 1), Some((REL_HWHEEL, 1)));
    assert_eq!(scroll_motion(2, 9, 3), Some((REL_WHEEL, 3)));
    assert_eq!(scroll_motion(2, 0, 3), None);
    assert_eq!(scroll_motion(8, 9, 0), None);
}

#[cfg(test)]
#[test]
fn motion_scroll_normalizes_wheel_delta_and_detents() {
    assert_eq!(motion_scroll_ticks(-1), -1.0);
    assert_eq!(motion_scroll_ticks(3), 3.0);
    assert_eq!(motion_scroll_ticks(120), 1.0);
    assert_eq!(motion_scroll_ticks(-120), -1.0);
    assert!((motion_scroll_ticks(60) - 0.5).abs() < 1e-6);
}

#[cfg(test)]
#[test]
fn joystick_scroll_velocity_respects_deadzone_dominance_speed_and_invert() {
    // Inside deadzone -> zero
    assert_eq!(
        joystick_scroll_velocity(0.15, -0.19, 1.0, false),
        (0.0, 0.0)
    );
    // Strong vertical push suppresses minor horizontal wobble
    let (vx, vy) = joystick_scroll_velocity(0.25, 1.0, 1.0, false);
    assert_eq!(vx, 0.0);
    assert!((vy - 18.0).abs() < 1e-6);
    // Inverted vertical + 2x speed
    let (vx_inv, vy_inv) = joystick_scroll_velocity(0.0, 1.0, 2.0, true);
    assert_eq!(vx_inv, 0.0);
    assert!((vy_inv + 36.0).abs() < 1e-6);
    // Strong diagonal preserves both axes
    let (dx, dy) = joystick_scroll_velocity(0.6, -0.6, 1.0, false);
    assert!(dx > 0.0 && dy < 0.0);
}

#[cfg(test)]
#[test]
fn joystick_scroller_respects_native_suppression_and_staleness() {
    let mut scroller = JoystickScroller {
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
    };
    let t0 = Instant::now();
    scroller.update_hand(SideType::KSideRight, true, 0.0, -0.8, t0);
    assert!(scroller.is_active_at(t0));
    let (_, vy) = scroller.pick_velocity(t0);
    assert!(vy < 0.0);

    // Native scroll suppresses joystick scrolling for 500ms
    scroller.note_native_scroll(t0);
    assert_eq!(
        scroller.pick_velocity(t0 + Duration::from_millis(100)),
        (0.0, 0.0)
    );
    assert!((scroller.pick_velocity(t0 + Duration::from_millis(600))).1 == 0.0); // > 300ms stale too!

    // Fresh update after native suppression expires resumes
    let t1 = t0 + Duration::from_millis(600);
    scroller.update_hand(SideType::KSideRight, true, 0.0, 1.0, t1);
    assert!(scroller.pick_velocity(t1).1 > 0.0);
    assert_eq!(
        scroller.pick_velocity(t1 + Duration::from_millis(350)),
        (0.0, 0.0)
    );
}

#[cfg(test)]
#[test]
fn joystick_accel_multiplier_ramps_smoothly_and_respects_gentle_tilt() {
    // Initial precision window stays at 1.0x
    assert_eq!(joystick_accel_multiplier(0.0, 1.0, 5.0), 1.0);
    assert_eq!(
        joystick_accel_multiplier(JOYSTICK_ACCEL_DELAY_SECS, 1.0, 5.0),
        1.0
    );
    // Gentle tilt stays at 1.0x even after holding for a long time
    assert_eq!(joystick_accel_multiplier(5.0, 0.25, 5.0), 1.0);
    // Disabled acceleration (accel_max = 1.0) stays at 1.0x
    assert_eq!(joystick_accel_multiplier(5.0, 1.0, 1.0), 1.0);
    // Midpoint of ramp at full deflection -> 3.0x
    let mid_t = JOYSTICK_ACCEL_DELAY_SECS + JOYSTICK_ACCEL_RAMP_SECS * 0.5;
    assert!((joystick_accel_multiplier(mid_t, 1.0, 5.0) - 3.0).abs() < 1e-6);
    // Full ramp -> 5.0x
    let full_t = JOYSTICK_ACCEL_DELAY_SECS + JOYSTICK_ACCEL_RAMP_SECS;
    assert!((joystick_accel_multiplier(full_t, 1.0, 5.0) - 5.0).abs() < 1e-6);
    assert!((joystick_accel_multiplier(full_t + 2.0, 1.0, 5.0) - 5.0).abs() < 1e-6);
}

#[cfg(test)]
#[test]
fn joystick_scroller_accelerates_on_hold_and_resets_on_reversal_or_release() {
    let mut scroller = JoystickScroller {
        enabled: true,
        profiles: std::array::from_fn(|_| StickProfile { scroll_acceleration: 5.0, invert_scroll_y: false, ..Default::default() }),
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
    };
    let t0 = Instant::now();
    scroller.update_hand(SideType::KSideRight, true, 0.0, 1.0, t0);
    let (_, v0) = scroller.tick_velocity(t0);
    assert!((v0 - 18.0).abs() < 1e-6);

    // Keep feeding fresh stick updates while holding down for 1.5s -> ramps to 5x (90 ticks/s)
    let mut t = t0;
    for _ in 0..6 {
        t += Duration::from_millis(250);
        scroller.update_hand(SideType::KSideRight, true, 0.0, 1.0, t);
        scroller.tick_velocity(t);
    }
    let (_, v_held) = scroller.tick_velocity(t);
    assert!((v_held - 90.0).abs() < 1e-6);

    // Reversing direction immediately resets acceleration back to 1.0x
    let t_rev = t + Duration::from_millis(16);
    scroller.update_hand(SideType::KSideRight, true, 0.0, -1.0, t_rev);
    let (_, v_rev) = scroller.tick_velocity(t_rev);
    assert!((v_rev + 18.0).abs() < 1e-6);

    // Ramp up again, then switch to horizontal axis -> resets back to 1.0x
    let mut t2 = t_rev;
    for _ in 0..6 {
        t2 += Duration::from_millis(250);
        scroller.update_hand(SideType::KSideRight, true, 0.0, -1.0, t2);
        scroller.tick_velocity(t2);
    }
    assert!((scroller.tick_velocity(t2).1 + 90.0).abs() < 1e-6);

    let t_horiz = t2 + Duration::from_millis(16);
    scroller.update_hand(SideType::KSideRight, true, 1.0, 0.0, t_horiz);
    let (vx_horiz, vy_horiz) = scroller.tick_velocity(t_horiz);
    assert!((vx_horiz - 18.0).abs() < 1e-6);
    assert_eq!(vy_horiz, 0.0);

    // Release stick -> resets accel so next push starts at 1.0x
    let t_rel = t_horiz + Duration::from_millis(16);
    scroller.update_hand(SideType::KSideRight, false, 0.0, 0.0, t_rel);
    assert_eq!(scroller.tick_velocity(t_rel), (0.0, 0.0));
    assert!(scroller.accel_started.is_none());
}

#[cfg(test)]
#[test]
fn input_device_wheel_keycode_101_does_not_click_left_button() {
    use crate::proto::ps_rpc::Vector;
    let mut dev = VirtualInputDevice {
        keyboard: None,
        file: None,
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
    let ev = InputDeviceEvent {
        r#type: InputDeviceType::KInputDeviceMouse as i32,
        keycode: 101,
        down: true,
        relative: Some(Vector {
            x: 0.0,
            y: -2.0,
            z: 0.0,
        }),
        absolute: None,
    };
    dev.handle_input_device(&ev);
    assert!(dev.joystick.last_native_scroll.is_some());
    assert!(
        !dev.pending
            .iter()
            .any(|e| e.type_ == EV_KEY && e.code == BTN_LEFT)
    );
}

#[cfg(test)]
#[test]
fn legacy_joystick_axes_map_up_down_left_right() {
    // Non-legacy stays identity
    assert_eq!(map_joystick_axes(0.5, -0.25, false), (0.5, -0.25));

    // Legacy 10.6.6 (PICO 4 Ultra):
    // Up (jx=-1, jy=0) -> scroll UP (vx=0, vy=+18)
    let (hx, vy) = map_joystick_axes(-1.0, 0.0, true);
    assert_eq!((hx, vy), (0.0, 1.0));
    let (svx, svy) = joystick_scroll_velocity(hx, vy, 1.0, false);
    assert_eq!(svx, 0.0);
    assert!((svy - 18.0).abs() < 1e-6);

    // Down (jx=+1, jy=0) -> scroll DOWN (vx=0, vy=-18)
    let (hx, vy) = map_joystick_axes(1.0, 0.0, true);
    assert_eq!((hx, vy), (0.0, -1.0));
    let (svx, svy) = joystick_scroll_velocity(hx, vy, 1.0, false);
    assert_eq!(svx, 0.0);
    assert!((svy + 18.0).abs() < 1e-6);

    // Left (jx=0, jy=+1) -> scroll LEFT (vx=-18, vy=0)
    let (hx, vy) = map_joystick_axes(0.0, 1.0, true);
    assert_eq!((hx, vy), (-1.0, 0.0));
    let (svx, svy) = joystick_scroll_velocity(hx, vy, 1.0, false);
    assert!((svx + 18.0).abs() < 1e-6);
    assert_eq!(svy, 0.0);

    // Right (jx=0, jy=-1) -> scroll RIGHT (vx=+18, vy=0)
    let (hx, vy) = map_joystick_axes(0.0, -1.0, true);
    assert_eq!((hx, vy), (1.0, 0.0));
    let (svx, svy) = joystick_scroll_velocity(hx, vy, 1.0, false);
    assert!((svx - 18.0).abs() < 1e-6);
    assert_eq!(svy, 0.0);
}

#[cfg(test)]
#[test]
fn joystick_scroll_invert_defaults_to_true() {
    assert!(parse_joystick_invert(None));
    assert!(parse_joystick_invert(Some("1")));
    assert!(!parse_joystick_invert(Some("0")));
}

#[cfg(test)]
#[test]
fn joystick_scroll_tracks_latest_hover_after_click_and_while_scrolling() {
    let (mut dev, ops) = niri_test_device();

    // 1. Click on display "1" (0.2, 0.2) -> sets last_aim via aim().
    for action in [0, 1] {
        dev.handle_motion(&MotionEvent {
            display_id: "1".to_string(),
            action_event: action,
            normalized_x: 0.2,
            normalized_y: 0.2,
            ..Default::default()
        });
    }
    let click_aim = point_with_bounds(&dev.rects, dev.bounds, "DP-1", 0.2, 0.2).unwrap();
    assert!(ops.lock().unwrap().iter().any(|op| {
        *op == PointerOp::Absolute(click_aim.0, click_aim.1, click_aim.2, click_aim.3)
    }));
    ops.lock().unwrap().clear();

    // 2. Hover on display "2" (0.5, 0.5) with OnInput -> zero pointer moves emitted.
    for action in [9, 7] {
        dev.handle_motion(&MotionEvent {
            display_id: "2".to_string(),
            action_event: action,
            normalized_x: 0.5,
            normalized_y: 0.5,
            ..Default::default()
        });
    }
    assert!(
        ops.lock().unwrap().is_empty(),
        "OnInput must not move the cursor on hover alone"
    );

    // 3. Deflect thumbstick and tick -> cursor moves to display "2" (0.5, 0.5) and scrolls.
    dev.handle_controller_button(
        &ControllerButtonEvent {
            hand_side: SideType::KSideRight as i32,
            active: true,
            joystick_y: -0.8,
            ..Default::default()
        },
        false,
    );
    dev.tick_joystick_scroll();
    let aim_d2_a = point_with_bounds(&dev.rects, dev.bounds, "HDMI-A-1", 0.5, 0.5).unwrap();
    {
        let log = ops.lock().unwrap();
        assert_eq!(
            log[0],
            PointerOp::Absolute(aim_d2_a.0, aim_d2_a.1, aim_d2_a.2, aim_d2_a.3)
        );
        assert!(log.iter().any(|op| matches!(
            op,
            PointerOp::Scroll {
                horizontal: false,
                continuous: true
            }
        )));
    }
    ops.lock().unwrap().clear();

    // 4. Move hover while scrolling -> subsequent ticks follow the new ray positions across displays.
    dev.handle_motion(&MotionEvent {
        display_id: "2".to_string(),
        action_event: 7,
        normalized_x: 0.8,
        normalized_y: 0.3,
        ..Default::default()
    });
    assert!(ops.lock().unwrap().is_empty());
    dev.tick_joystick_scroll();
    let aim_d2_b = point_with_bounds(&dev.rects, dev.bounds, "HDMI-A-1", 0.8, 0.3).unwrap();
    assert_eq!(
        ops.lock().unwrap()[0],
        PointerOp::Absolute(aim_d2_b.0, aim_d2_b.1, aim_d2_b.2, aim_d2_b.3)
    );
    ops.lock().unwrap().clear();

    dev.handle_motion(&MotionEvent {
        display_id: "1".to_string(),
        action_event: 7,
        normalized_x: 0.6,
        normalized_y: 0.7,
        ..Default::default()
    });
    dev.tick_joystick_scroll();
    let aim_d1 = point_with_bounds(&dev.rects, dev.bounds, "DP-1", 0.6, 0.7).unwrap();
    assert_eq!(
        ops.lock().unwrap()[0],
        PointerOp::Absolute(aim_d1.0, aim_d1.1, aim_d1.2, aim_d1.3)
    );
}

#[cfg(test)]
#[test]
fn joystick_scroll_keeps_aim_after_hover_exit() {
    let (mut dev, ops) = niri_test_device();
    dev.handle_motion(&MotionEvent {
        display_id: "2".to_string(),
        action_event: 7,
        normalized_x: 0.4,
        normalized_y: 0.6,
        ..Default::default()
    });
    dev.handle_motion(&MotionEvent {
        display_id: "2".to_string(),
        action_event: 10,
        normalized_x: 0.4,
        normalized_y: 0.6,
        ..Default::default()
    });
    assert!(ops.lock().unwrap().is_empty());

    dev.handle_controller_button(
        &ControllerButtonEvent {
            hand_side: SideType::KSideRight as i32,
            active: true,
            joystick_y: -0.8,
            ..Default::default()
        },
        false,
    );
    dev.tick_joystick_scroll();
    let expected = point_with_bounds(&dev.rects, dev.bounds, "HDMI-A-1", 0.4, 0.6).unwrap();
    let log = ops.lock().unwrap();
    assert_eq!(
        log[0],
        PointerOp::Absolute(expected.0, expected.1, expected.2, expected.3)
    );
    assert!(log.iter().any(|op| matches!(
        op,
        PointerOp::Scroll {
            horizontal: false,
            continuous: true
        }
    )));
}

#[cfg(test)]
#[test]
fn axis_only_motion_scroll_uses_latest_hover() {
    let (mut dev, ops) = niri_test_device();
    for action in [0, 1] {
        dev.handle_motion(&MotionEvent {
            display_id: "1".to_string(),
            action_event: action,
            normalized_x: 0.2,
            normalized_y: 0.2,
            ..Default::default()
        });
    }
    dev.handle_motion(&MotionEvent {
        display_id: "2".to_string(),
        action_event: 7,
        normalized_x: 0.5,
        normalized_y: 0.5,
        ..Default::default()
    });
    ops.lock().unwrap().clear();

    dev.handle_motion(&MotionEvent {
        display_id: "2".to_string(),
        action_event: 8,
        axis_type: 9,
        axis_value: -1,
        normalized_x: 0.0,
        normalized_y: 0.0,
        ..Default::default()
    });
    let expected = point_with_bounds(&dev.rects, dev.bounds, "HDMI-A-1", 0.5, 0.5).unwrap();
    let log = ops.lock().unwrap();
    assert_eq!(
        log[0],
        PointerOp::Absolute(expected.0, expected.1, expected.2, expected.3)
    );
    assert!(log.iter().any(|op| matches!(
        op,
        PointerOp::Scroll {
            horizontal: false,
            continuous: false
        }
    )));
}

#[cfg(test)]
#[test]
fn multi_motion_and_touch_hover_update_scroll_aim() {
    use crate::proto::ps_rpc::pico_connect::{MultiMotionPointer, TouchEvent};

    let (mut dev, ops) = niri_test_device();
    dev.handle_multi_motion(&MultiMotionEvent {
        display_id: "2".to_string(),
        action_masked: 7,
        action_index: 0,
        pointer_count: 1,
        pointers: vec![MultiMotionPointer {
            pointer_id: 0,
            x_norm: 0.25,
            y_norm: 0.75,
            ..Default::default()
        }],
        ..Default::default()
    });
    assert!(ops.lock().unwrap().is_empty());

    dev.handle_controller_button(
        &ControllerButtonEvent {
            hand_side: SideType::KSideRight as i32,
            active: true,
            joystick_y: -0.8,
            ..Default::default()
        },
        false,
    );
    dev.tick_joystick_scroll();
    let expected_mm = point_with_bounds(&dev.rects, dev.bounds, "HDMI-A-1", 0.25, 0.75).unwrap();
    assert_eq!(
        ops.lock().unwrap()[0],
        PointerOp::Absolute(expected_mm.0, expected_mm.1, expected_mm.2, expected_mm.3)
    );
    ops.lock().unwrap().clear();

    dev.handle_touch(&MultipleTouchEvent {
        display_id: "1".to_string(),
        events: vec![TouchEvent {
            timestamp: 1,
            event_type: TouchEventType::KTouchEventTypeHover as i32,
            pos_x: 0.7,
            pos_y: 0.4,
        }],
    });
    assert!(ops.lock().unwrap().is_empty());

    dev.tick_joystick_scroll();
    let expected_touch = point_with_bounds(&dev.rects, dev.bounds, "DP-1", 0.7, 0.4).unwrap();
    assert_eq!(
        ops.lock().unwrap()[0],
        PointerOp::Absolute(
            expected_touch.0,
            expected_touch.1,
            expected_touch.2,
            expected_touch.3
        )
    );
}

#[cfg(test)]
#[test]
fn stick_scrolls_whole_wheel_notches_starting_at_once() {
    let mut acc = 0.0;
    // 10 notches/s, ticked every 16 ms: the first tick already scrolls one notch...
    assert_eq!(JoystickScroller::take_notches(&mut acc, 10.0, 0.016), 1.0);
    // ...then one notch per 100 ms.
    let total: f64 = (0..30)
        .map(|_| JoystickScroller::take_notches(&mut acc, 10.0, 0.016))
        .sum();
    assert!((4.0..=5.0).contains(&total), "{total}");
    // Reversing scrolls the other way immediately; releasing forgets the remainder.
    assert_eq!(JoystickScroller::take_notches(&mut acc, -10.0, 0.016), -1.0);
    assert_eq!(JoystickScroller::take_notches(&mut acc, 0.0, 0.016), 0.0);
    assert_eq!(acc, 0.0);
}

#[cfg(test)]
#[test]
fn joystick_custom_curve_deadzone_and_hand_enable_are_effective() {
    let mut scroller=JoystickScroller::from_env();
    scroller.enabled=true;scroller.profiles[1].invert_scroll_y=false;scroller.profiles[1].scroll_speed=1.0;
    scroller.left_enabled=false;scroller.right_enabled=true;
    scroller.profiles[1].stick_deadzone=0.4;scroller.profiles[1].stick_curve=1.0;
    let now=Instant::now();
    scroller.update_hand(SideType::KSideLeft,true,1.0,0.0,now);
    scroller.update_hand(SideType::KSideRight,true,0.3,0.0,now);
    assert_eq!(scroller.pick_velocity(now),(0.0,0.0));
    scroller.update_hand(SideType::KSideRight,true,0.7,0.0,now);
    let (vx,vy)=scroller.pick_velocity(now);
    assert!((vx-JOYSTICK_MAX_RATE_TICKS_PER_SEC*0.5).abs()<1e-5);
    assert_eq!(vy,0.0);
}

#[cfg(test)]
#[test]
fn custom_stick_points_drive_scroll_after_deadzone() {
    let t = DesktopInputTuning {
        shared: StickProfile { stick_points: vec![[0.75, 2.0], [0.5, 0.25], [0.5, 0.1], [0., 1.], [1., 0.], [f64::NAN, 0.]], ..Default::default() },
        ..Default::default()
    }.normalized();
    assert_eq!(t.shared.stick_points, [[0.5, 0.25], [0.75, 1.0]]);
    assert!((0.0..0.125).contains(&stick_response(0.25, 1.6, &t.shared.stick_points)));
    let (vx, vy, _) = joystick_scroll_velocity_with_norm(-0.625, 0.1, 1., false, 0.25, 1.6, &t.shared.stick_points);
    assert_eq!(vx, -0.25 * JOYSTICK_MAX_RATE_TICKS_PER_SEC);
    assert_eq!(vy, 0.);
}

#[cfg(test)]
#[test]
fn smooth_curve_passes_knots_without_overshoot_or_corners() {
    let knots = [[0.1, 0.02], [0.5, 0.8], [0.65, 0.4], [0.8, 0.4]];
    let f = |x| stick_response(x, 1.6, &knots);
    let mut prev = [0., 0.];
    for [x,y] in knots.into_iter().chain([[1.,1.]]) {
        assert!((f(x) - y).abs() < 1e-9);
        if x < 1. {
            let h = 1e-6;
            assert!(((f(x+h) - 2.*y + f(x-h))/h).abs() < 0.001);
        }
        for step in 0..=100 {
            let value = f(prev[0] + (x-prev[0])*step as f64/100.);
            assert!(value >= y.min(prev[1])-1e-9 && value <= y.max(prev[1])+1e-9);
        }
        prev = [x,y];
    }
}

#[test]
fn independent_profiles_preserve_legacy_and_arbitrate_after_deadzone() {
    let mut t: DesktopInputTuning = serde_json::from_str(r#"{"scroll_speed":2.5,"scroll_enabled":false}"#).unwrap();
    assert_eq!(t.profile(1).scroll_speed, 2.5);
    t.toggle_scroll(1);
    assert!(!t.left_stick_enabled && t.right_stick_enabled);
    t.split_sticks = true;
    t.profile_mut(0).stick_deadzone = 0.8;
    t.profile_mut(1).stick_points = vec![[0.5, 0.3]];
    t.profile_mut(1).scroll_speed = 4.;
    let mut t: DesktopInputTuning = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
    assert!(t.profile(0).stick_points.is_empty());
    let mut j = JoystickScroller::from_env();
    j.enabled = true;
    j.profiles = std::array::from_fn(|i| t.profile(i).clone());
    let now = Instant::now();
    j.update_hand(SideType::KSideLeft, true, 0.7, 0., now);
    j.update_hand(SideType::KSideRight, true, 0.6, 0., now);
    assert_eq!(j.pick_velocity_with_norm(now).unwrap().0, 1);
    t.split_sticks = false;
    assert_eq!(t.profile(1).scroll_speed, 2.5);
    t.split_sticks = true;
    assert_eq!(t.profile(1).scroll_speed, 4.);
}
