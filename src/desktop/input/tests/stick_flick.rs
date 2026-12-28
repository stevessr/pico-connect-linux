use std::fs::File;
use std::time::{Duration, Instant};

use super::super::joystick::{
    FlickCalibration, FlickTime, JOYSTICK_STALE_TIMEOUT, STICK_CLICK, StickFlick,
};
use super::super::uinput::EV_KEY;
use super::super::{CONTROLLER_BUTTON_MASKS, DesktopInputTuning, STICK_FIRST};
use super::{decode_reports, emulated_input, niri_test_device};
use crate::proto::ps_rpc::{ControllerButtonEvent, SideType};

#[cfg(test)]
#[test]
fn stick_flick_taps_on_fast_return_only() {
    let base = Instant::now();
    let time = |ms| FlickTime { received: base + Duration::from_millis(ms), source_ms: 0 };
    for (dir, (x, y)) in [(0., 1.), (0., -1.), (-1., 0.), (1., 0.)].into_iter().enumerate() {
        let mut f = StickFlick { enabled: true, ..Default::default() };
        assert_eq!(f.sample(true, x, y, time(0)), None); // no neutral baseline
        assert_eq!(f.sample(true, 0., 0., time(10)), None);
        assert_eq!(f.sample(true, x * 0.40, y * 0.40, time(3000)), None);
        assert_eq!(f.sample(true, x, y, time(3060)), None);
        assert_eq!(f.sample(true, x * 0.40, y * 0.40, time(3100)), None);
        assert_eq!(f.sample(true, 0.1, 0.1, time(3150)), Some(STICK_FIRST + dir));
        assert_eq!(f.sample(true, -x, -y, time(3160)), None); // spring bounce
        assert_eq!(f.sample(true, 0., 0., time(3180)), None);
        assert_eq!(f.sample(true, x, y, time(3250)), None);
        assert_eq!(f.sample(true, 0., 0., time(3320)), Some(STICK_FIRST + dir));
    }
}

#[cfg(test)]
#[test]
fn stick_flick_rejects_slow_push_hold_jitter_and_invalid_paths() {
    let base = Instant::now();
    let time = |ms| FlickTime { received: base + Duration::from_millis(ms), source_ms: 0 };
    let mut f = StickFlick { enabled: true, ..Default::default() };
    for (delay, peak_x, peak_y, return_x, return_y, end_ms) in [
        (510, 1., 0., 0.6, 0., 550),  // slow outbound
        (40, 1., 0., 0.6, 0., 510),   // held
        (40, 0.89, 0., 0.6, 0., 115), // below threshold
        (40, 0.91, 0.9, 0.6, 0., 115), // diagonal
        (40, 1., 0., 0., 0.75, 115), // crossed into another direction
        (40, 1., 0., f32::NAN, 0., 115),
    ] {
        assert_eq!(f.sample(true, 0., 0., time(0)), None);
        assert_eq!(f.sample(true, 0.35, 0., time(10)), None);
        assert_eq!(f.sample(true, peak_x, peak_y, time(delay)), None);
        assert_eq!(f.sample(true, return_x, return_y, time(delay + 20)), None);
        assert_eq!(f.sample(true, 0., 0., time(end_ms)), None);
    }
    assert_eq!(f.sample(true, 1., 0., time(200)), None);
    assert_eq!(f.sample(false, 0., 0., time(210)), None);
    assert_eq!(f.sample(true, 0., 0., time(220)), None);
    let batch = |source_ms| FlickTime { received: base, source_ms };
    assert_eq!(f.sample(true, 0.4, 0., batch(1000)), None);
    assert_eq!(f.sample(true, 1., 0., batch(1300)), None);
    assert_eq!(f.sample(true, 0., 0., batch(1530)), None);
}

#[cfg(test)]
#[test]
fn stick_flicks_are_independent_taps_and_never_hold_a_key() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    let (mut dev, _) = niri_test_device();
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    dev.file = Some(File::from(OwnedFd::from(tx)));
    let mut t: DesktopInputTuning = serde_json::from_str(r#"{"scroll_speed":2.0}"#).unwrap();
    assert_eq!(t.stick_flick, [false; 2]);
    for (dir, code) in [103, 108, 105, 106].into_iter().enumerate() {
        assert_eq!(t.binding(0, STICK_FIRST + dir), [code]);
    }
    t.stick_flick = [true, true];
    t.set_binding(1, STICK_FIRST + 3, &[46, 29]);
    t.set_binding(1, STICK_FIRST + 1, &[0]);
    t.set_binding(0, STICK_CLICK, &[29]);
    let saved: DesktopInputTuning = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
    dev.apply_input_tuning(&saved);
    let ev = |hand: SideType, x, y, state| ControllerButtonEvent {
        hand_side: hand as i32, joystick_x: x, joystick_y: y, state, active: true, ..Default::default()
    };
    for hand in [SideType::KSideLeft, SideType::KSideRight] {
        dev.handle_controller_button(&ev(hand, 0., 0., 0), false);
    }
    let up = ev(SideType::KSideLeft, 0., 1., 1 << 5);
    dev.handle_controller_button(&up, true); // legacy scroll does not affect +Y up, click holds Ctrl
    dev.handle_controller_button(&up, true);
    dev.handle_controller_button(&ev(SideType::KSideRight, 1., 0., 0), false);
    dev.handle_controller_button(&ev(SideType::KSideLeft, 0., 0., 1 << 5), true);
    dev.handle_controller_button(&ev(SideType::KSideRight, 0., 0., 0), false);
    dev.handle_controller_button(&ev(SideType::KSideRight, 0., -1., 0), false);
    assert_eq!(dev.joystick.pick_velocity(Instant::now()), (0., 0.));
    assert!(dev.controller_held.iter().all(|hand| hand[STICK_FIRST..].iter().all(Vec::is_empty)));
    assert!(dev.joystick_scroll_active()); // click watchdog runs without scrolling
    dev.expire_stick_clicks(Instant::now() + JOYSTICK_STALE_TIMEOUT);
    dev.handle_controller_button(&up, true); // stale held click must not fire twice
    assert!(!dev.joystick_scroll_active());
    dev.handle_controller_button(&ev(SideType::KSideLeft, 0., 0., 0), false);
    dev.handle_controller_button(&ev(SideType::KSideLeft, 0., 0., 1 << 5), false);
    dev.reset_joystick_scroll(); // desktop -> VR
    assert!(dev.controller_held.iter().flatten().all(Vec::is_empty));
    drop(dev.file.take());
    let mut bytes = Vec::new();
    rx.read_to_end(&mut bytes).unwrap();
    let keys: Vec<_> = decode_reports(&bytes).filter(|(ty, _, _)| *ty == EV_KEY)
        .map(|(_, code, value)| (code, value)).collect();
    assert_eq!(keys, [(29,1), (103,1), (103,0), (46,1), (46,0), (29,0), (29,1), (29,0)]);
}

#[cfg(test)]
#[test]
fn stick_flick_preserves_other_hand_scrolling_and_releases_click_on_rebind() {
    let (mut dev, _) = niri_test_device();
    let mut tuning = DesktopInputTuning { stick_flick: [true, false], ..Default::default() };
    tuning.set_binding(0, STICK_CLICK, &[57]);
    dev.apply_input_tuning(&tuning);
    let mut ev = ControllerButtonEvent {
        hand_side: SideType::KSideLeft as i32, joystick_x: 1., active: true, state: 1 << 5,
        ..Default::default()
    };
    dev.handle_controller_button(&ev, false);
    assert_eq!(dev.joystick.pick_velocity(Instant::now()), (0., 0.));
    assert!(dev.keyboard_owned(57));
    ev.hand_side = SideType::KSideRight as i32;
    ev.state = 0;
    dev.handle_controller_button(&ev, false);
    assert!(dev.joystick.pick_velocity(Instant::now()).0 > 0.);
    dev.apply_input_tuning(&DesktopInputTuning::default());
    assert!(!dev.keyboard_owned(57));
}

#[cfg(test)]
#[test]
fn stick_flick_stage_limits_and_source_order() {
    let base = Instant::now();
    let trace = |limit, stamps: [i64; 4]| {
        let mut f = StickFlick { enabled: true, limits: limit, ..Default::default() };
        let mut result = None;
        for (source_ms, x) in stamps.into_iter().zip([0., 0.90, 0.5, 0.]) {
            result = f.sample(true, x, 0., FlickTime { received: base, source_ms });
        }
        result
    };
    assert_eq!(DesktopInputTuning::default().stick_flick_limits_ms, [220, 280]);
    assert_eq!(trace(None, [10, 230, 450, 510]), Some(STICK_FIRST + 3));
    assert_eq!(trace(None, [10, 30, 450, 511]), None);
    assert_eq!(trace(Some([20, 630]), [10, 30, 450, 660]), Some(STICK_FIRST + 3));
    assert_eq!(trace(Some([20, 180]), [10, 30, 50, 211]), None);
    for stamps in [[10, 30, 70, 60], [10, 2100, 2150, 2200], [10; 4], [10, 50, 60, -1],
                   [i64::MAX - 3, i64::MAX - 2, i64::MAX, i64::MIN]] {
        assert_eq!(trace(None, stamps), None);
    }
}

#[cfg(test)]
#[test]
fn stick_flick_axes_both_hands_independent_of_scroll_protocol() {
    use std::io::Read;
    for hand in [SideType::KSideLeft, SideType::KSideRight] {
        for (raw, legacy, key) in [
            ((1., 0.), (0., -1.), 106), ((-1., 0.), (0., 1.), 105),
            ((0., 1.), (-1., 0.), 103), ((0., -1.), (1., 0.), 108),
        ] {
            for (old_axes, (x, y)) in [(false, raw), (true, legacy)] {
                let (mut dev, mut capture) = emulated_input();
                dev.apply_input_tuning(&DesktopInputTuning {
                    stick_flick: [true; 2], stick_flick_legacy_axes: old_axes, ..Default::default()
                });
                for (timestamp_ms, scale) in [(1, 0.), (210, 0.99), (490, 0.), (500, 0.)] {
                    dev.handle_controller_button(&ControllerButtonEvent {
                        hand_side: hand as i32, active: true, joystick_x: x * scale,
                        joystick_y: y * scale, timestamp_ms, ..Default::default()
                    }, true);
                }
                drop(dev);
                let mut buf = Vec::new();
                capture.read_to_end(&mut buf).unwrap();
                let keys: Vec<_> = decode_reports(&buf).filter(|e| e.0 == EV_KEY).collect();
                assert_eq!(keys, [(EV_KEY, key, 1), (EV_KEY, key, 0)]);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn stick_flick_migrates_single_window_once() {
    for (total, expected) in [(100, [44, 56]), (500, [220, 280]), (801, [352, 449])] {
        let old = serde_json::json!({"stick_flick_ms":total,"stick_flick":[true,false]});
        let tuning: DesktopInputTuning = serde_json::from_value(old).unwrap();
        assert_eq!(tuning.stick_flick_limits_ms, expected);
        let saved = serde_json::to_value(&tuning).unwrap();
        assert!(saved.get("stick_flick_ms").is_none());
        assert_eq!(serde_json::from_value::<DesktopInputTuning>(saved).unwrap(), tuning);
    }
}

#[cfg(test)]
#[test]
fn stick_flick_timeout_restores_live_scroll_until_neutral_for_either_stage() {
    use std::io::Read;
    for hand in [SideType::KSideLeft, SideType::KSideRight] {
        for (peak, late) in [(221, 222), (100, 381)] {
            let (mut dev, mut capture) = emulated_input();
            let tuning = DesktopInputTuning { stick_flick: [true; 2], ..Default::default() };
            dev.apply_input_tuning(&tuning);
            for (ms, joystick_x, scroll) in [
                (0, 0., false), (50, 0.6, false), (peak, 1., peak > 220),
                (late, 1., true), (late + 5, 0.75, true), (late + 10, 0., false),
                (late + 100, 1., false), (late + 190, 0., false),
            ] {
                dev.handle_controller_button(&ControllerButtonEvent {
                    hand_side: hand as i32, active: true, joystick_x,
                    timestamp_ms: ms + 1, ..Default::default()
                }, false);
                assert_eq!(dev.joystick.pick_velocity(Instant::now()).0 > 0., scroll, "at {ms} ms");
                dev.tick_joystick_scroll();
            }
            drop(dev);
            let mut buf = Vec::new();
            capture.read_to_end(&mut buf).unwrap();
            let keys: Vec<_> = decode_reports(&buf).filter(|e| e.0 == EV_KEY).collect();
            // Only the second, successful gesture emits a key.
            assert_eq!(keys, [(EV_KEY, 106, 1), (EV_KEY, 106, 0)]);
        }
    }
}

#[cfg(test)]
#[test]
fn stick_flick_calibration_measures_both_stages_without_taps_or_scroll() {
    use std::io::Read;
    for (side, hand) in [SideType::KSideLeft, SideType::KSideRight].into_iter().enumerate() {
        let (mut dev, mut capture) = emulated_input();
        let tuning = DesktopInputTuning { stick_flick: [true; 2], ..Default::default() };
        let cal = FlickCalibration::new(side);
        dev.configure_desktop_input(Some(&tuning), None, Some(cal.clone()));
        for (timestamp_ms, joystick_x) in [(1, 0.), (401, 0.91), (600, 1.), (951, 0.)] {
            dev.handle_controller_button(&ControllerButtonEvent {
                hand_side: hand as i32, active: true, joystick_x, timestamp_ms, ..Default::default()
            }, false);
            assert_eq!(dev.joystick.pick_velocity(Instant::now()), (0., 0.));
        }
        assert_eq!(cal.measured_ms(), Some([400, 550]));
        assert_eq!(cal.suggested_ms(), Some([425, 575]));
        drop(dev);
        let mut buf = Vec::new();
        capture.read_to_end(&mut buf).unwrap();
        assert!(!decode_reports(&buf).any(|e| e.0 == EV_KEY));
    }
}

#[cfg(test)]
#[test]
fn hot_edit_preserves_other_hand_flick_and_click_until_report_timeout() {
    use std::io::Read;
    for (side, hand) in [SideType::KSideLeft, SideType::KSideRight].into_iter().enumerate() {
        let (mut dev, mut capture) = emulated_input();
        let mut t = DesktopInputTuning { split_sticks: true, stick_flick: [true; 2], ..Default::default() };
        t.set_binding(side, STICK_CLICK, &[29]);
        dev.configure_desktop_input(Some(&t), None, None);
        let report = |timestamp_ms, joystick_x| ControllerButtonEvent {
            hand_side: hand as i32, active: true, state: CONTROLLER_BUTTON_MASKS[STICK_CLICK],
            joystick_x, timestamp_ms, ..Default::default()
        };
        dev.handle_controller_button(&report(1, 0.), false);
        dev.handle_controller_button(&report(75, 1.), false);
        let sample = [dev.joystick.left, dev.joystick.right][side];
        assert!(sample.is_some());
        t.profile_mut(1-side).scroll_speed = 3.;
        t.stick_flick[1-side] = false;
        dev.configure_desktop_input(Some(&t), None, None);
        dev.tick_joystick_scroll();
        assert_eq!([dev.joystick.left, dev.joystick.right][side], sample);
        assert_eq!(dev.controller_held[side][STICK_CLICK], [29]);
        dev.handle_controller_button(&report(160, 0.), false);
        t.profile_mut(side).scroll_speed = 4.;
        dev.configure_desktop_input(Some(&t), None, None);
        dev.tick_joystick_scroll();
        assert_eq!(dev.controller_held[side][STICK_CLICK], [29]);
        dev.expire_stick_clicks(Instant::now() + JOYSTICK_STALE_TIMEOUT);
        drop(dev);
        let mut bytes = Vec::new();
        capture.read_to_end(&mut bytes).unwrap();
        let keys: Vec<_> = decode_reports(&bytes).filter(|(ty, _, _)| *ty == EV_KEY)
            .map(|(_, code, value)| (code, value)).collect();
        assert_eq!(keys, [(29,1), (106,1), (106,0), (29,0)]);
    }
}
