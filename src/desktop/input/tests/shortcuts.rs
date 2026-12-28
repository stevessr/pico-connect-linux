use std::fs::File;

use super::super::joystick::valid_button_binding;
use super::super::uinput::{
    ABS_MAX, ABS_X, ABS_Y, EV_ABS, EV_KEY, EV_SYN, SYN_REPORT, UinputPointer,
};
use super::super::{
    BTN_LEFT, CONTROLLER_BUTTON_MASKS, CursorPolicy, DesktopInputTuning, InputEvent,
    VirtualInputDevice, XR_SHELL_BUTTON_BACK,
};
use super::{PointerOp, decode_reports, key_event, niri_test_device};
use crate::desktop::pointer::{LayoutBounds, PointerBackend};
use crate::proto::ps_rpc::{ControllerButtonEvent, SideType};
use crate::proto::ps_rpc::pico_connect::{InputDeviceType, MotionEvent, XrShellInputButtonEvent};

#[cfg(test)]
#[test]
fn controller_maps_are_independent_and_shared_key_releases_once() {
    use std::io::Read;
    use std::os::fd::{FromRawFd,IntoRawFd};
    let (mut dev,_)=niri_test_device();
    let (tx,mut rx)=std::os::unix::net::UnixStream::pair().unwrap();
    dev.file=Some(unsafe {File::from_raw_fd(tx.into_raw_fd())});
    let mut tuning=DesktopInputTuning::default();
    tuning.left_buttons[0]=30; // X -> A key
    tuning.right_buttons[0]=48; // A -> B key
    tuning.left_buttons[1]=57; // Y -> space
    tuning.right_buttons[1]=57; // B -> same space
    tuning.right_buttons[3]=0; // disabled trigger
    dev.apply_input_tuning(&tuning);
    let ev=|hand:SideType,state:u32,active:bool| ControllerButtonEvent {
        hand_side:hand as i32,state,active,..Default::default()
    };
    dev.handle_controller_button(&ev(SideType::KSideLeft,1|4,true),false);
    dev.handle_controller_button(&ev(SideType::KSideRight,1|4|64,true),false);
    assert_eq!(dev.controller_held[0][0],[30]);
    assert_eq!(dev.controller_held[1][0],[48]);
    assert_eq!(dev.controller_held[1][3],Vec::<u16>::new());
    dev.handle_controller_button(&ev(SideType::KSideLeft,0,false),false);
    assert_eq!(dev.controller_held[1][1],[57]);
    dev.release_buttons();
    assert!(dev.controller_held.iter().flatten().all(Vec::is_empty));
    drop(dev.file.take());
    let mut bytes=Vec::new();rx.read_to_end(&mut bytes).unwrap();
    let reports:Vec<_>=decode_reports(&bytes).filter(|(ty,code,_)|*ty==EV_KEY && [30,48,57].contains(code)).collect();
    for code in [30,48,57] {
        let actual:Vec<_>=reports.iter().filter(|(_,c,_)|*c==code).map(|(_,_,v)|*v).collect();
        assert_eq!(actual,vec![1,0]);
    }
}

#[cfg(test)]
#[test]
fn shared_keyboard_owner_survives_controller_back_and_headset_release() {
    use std::io::Read;
    use std::os::fd::{FromRawFd,IntoRawFd};
    let (mut dev,_)=niri_test_device();
    let (tx,mut rx)=std::os::unix::net::UnixStream::pair().unwrap();
    dev.file=Some(unsafe{File::from_raw_fd(tx.into_raw_fd())});
    let mut t=DesktopInputTuning::default();t.left_buttons[0]=1;dev.apply_input_tuning(&t);
    dev.set_back_button_key(Some(1));
    dev.headset_key(InputDeviceType::KInputDeviceKeyboardUInput, 1, true);
    dev.handle_controller_button(&ControllerButtonEvent{hand_side:SideType::KSideLeft as i32,state:1,active:true,..Default::default()},false);
    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent{timestamp_ms:1,source_type:4,button_id:XR_SHELL_BUTTON_BACK,active:true});
    dev.release_headset_keys();assert!(dev.keyboard_owned(1));
    dev.handle_controller_button(&ControllerButtonEvent{hand_side:SideType::KSideLeft as i32,active:false,..Default::default()},false);
    assert!(dev.keyboard_owned(1));dev.set_back_button_key(None);assert!(!dev.keyboard_owned(1));
    drop(dev.file.take());let mut buf=Vec::new();rx.read_to_end(&mut buf).unwrap();
    let v:Vec<_>=decode_reports(&buf).filter(|(ty,c,_)|*ty==EV_KEY && *c==1).map(|(_,_,v)|v).collect();
    assert_eq!(v,vec![1,0]);
}

#[cfg(test)]
#[test]
fn system_shortcuts_round_trip_and_emit_full_evdev_codes() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    let (mut dev, _) = niri_test_device();
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    dev.file = Some(File::from(OwnedFd::from(tx)));
    let mut expected = Vec::new();
    for code in [224, 225, 244, 245, 227, 228, 229, 230, 152, 142, 140, 217,
                 0x24b, 0x24c, 0x24d, 0x212] {
        let mut tuning = DesktopInputTuning::default();
        tuning.set_binding(0, 0, &[code]);
        let json = serde_json::to_string(&tuning).unwrap();
        let saved: DesktopInputTuning = serde_json::from_str(&json).unwrap();
        assert_eq!(saved.binding(0, 0), [code]);
        dev.apply_input_tuning(&saved);
        for active in [true, false] {
            dev.handle_controller_button(&ControllerButtonEvent {
                hand_side: SideType::KSideLeft as i32, state: 1, active, ..Default::default()
            }, false);
            expected.push((code, i32::from(active)));
        }
    }
    drop(dev.file.take());
    let mut bytes = Vec::new();
    rx.read_to_end(&mut bytes).unwrap();
    let events: Vec<_> = decode_reports(&bytes).filter(|(ty, _, _)| *ty == EV_KEY)
        .map(|(_, code, value)| (code, value)).collect();
    assert_eq!(events, expected);
    assert!(!valid_button_binding(0x24e));
}

#[cfg(test)]
#[test]
fn controller_chord_orders_and_shares_keyboard_and_mouse_actions() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    let (mut dev, _) = niri_test_device();
    dev.pointer = Box::new(UinputPointer::default());
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    dev.file = Some(File::from(OwnedFd::from(tx)));
    let mut t = DesktopInputTuning::default();
    t.set_binding(0, 0, &[BTN_LEFT, 46, 29, 29, BTN_LEFT]);
    t.set_binding(1, 0, &[29, BTN_LEFT]);
    let t: DesktopInputTuning = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
    dev.apply_input_tuning(&t);
    let mut send = |hand: SideType, active: bool| {
        dev.handle_controller_button(&ControllerButtonEvent {
            hand_side: hand as i32, state: 1, active, ..Default::default()
        }, false);
    };
    send(SideType::KSideLeft, true);
    send(SideType::KSideLeft, true);
    send(SideType::KSideRight, true);
    send(SideType::KSideLeft, false);
    send(SideType::KSideRight, false);
    drop(dev.file.take());
    let mut bytes = Vec::new();
    rx.read_to_end(&mut bytes).unwrap();
    let keys: Vec<_> = decode_reports(&bytes).filter(|(ty, _, _)| *ty == EV_KEY)
        .map(|(_, code, value)| (code, value)).collect();
    assert_eq!(keys, [(29,1), (46,1), (BTN_LEFT,1), (46,0), (BTN_LEFT,0), (29,0)]);
}

#[cfg(test)]
#[test]
fn controller_shortcuts_back_and_flicks_aim_once_at_latest_hover() {
    let (mut dev, ops) = niri_test_device();
    let mut tuning = DesktopInputTuning { stick_flick: [true; 2], ..Default::default() };
    tuning.set_binding(0, 0, &[29, 46, BTN_LEFT]);
    tuning.set_binding(1, 0, &[46]);
    dev.apply_input_tuning(&tuning);
    for id in ["1", "2"] {
        dev.handle_motion(&MotionEvent {
            display_id: id.into(), action_event: 7, normalized_x: 0.25,
            normalized_y: 0.5, ..Default::default()
        });
    }
    let (x, y, w, h) = dev.mapped_aim("2", 0.25, 0.5).unwrap();
    let movement = PointerOp::Absolute(x, y, w, h);
    assert!(ops.lock().unwrap().is_empty());
    use SideType::{KSideLeft as L, KSideRight as R};
    for (hand, active) in [(L, true), (L, true), (R, true), (L, false), (R, false)] {
        dev.handle_controller_button(&ControllerButtonEvent {
            hand_side: hand as i32, state: 1, active, ..Default::default()
        }, false);
    }
    assert_eq!(*ops.lock().unwrap(), [movement.clone()]);
    for active in [true, true, false] {
        dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
            source_type: 4, button_id: XR_SHELL_BUTTON_BACK, active, ..Default::default()
        });
    }
    assert_eq!(ops.lock().unwrap().len(), 2);
    for hand in [L, R] {
        for (timestamp_ms, joystick_x) in [(1, 0.), (80, 0.99), (160, 0.)] {
            dev.handle_controller_button(&ControllerButtonEvent {
                hand_side: hand as i32, active: true, timestamp_ms, joystick_x,
                ..Default::default()
            }, true);
        }
    }
    assert_eq!(*ops.lock().unwrap(), vec![movement; 4]);
}

#[cfg(test)]
#[test]
fn keyboard_commits_pointer_before_key_not_repeat_modifier_release_or_retired_output() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    let (mut dev, _) = niri_test_device();
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    dev.file = Some(File::from(OwnedFd::from(tx)));
    dev.pointer = Box::new(UinputPointer::default());
    dev.handle_motion(&MotionEvent {
        display_id: "2".into(), action_event: 7, normalized_x: 0.5,
        normalized_y: 0.25, ..Default::default()
    });
    let key = |code, down| key_event(InputDeviceType::KInputDeviceKeyboardWindows, code, down);
    for ev in [key(0xA0, true), key(65, true), key(65, true), key(65, false), key(0xA0, false)] {
        dev.handle_input_device(&ev);
    }
    dev.outputs.remove("2");
    dev.handle_input_device(&key(66, true));
    dev.handle_input_device(&key(66, false));
    drop(dev);
    let mut bytes = vec![];
    rx.read_to_end(&mut bytes).unwrap();
    let reports: Vec<_> = decode_reports(&bytes).collect();
    let events: Vec<_> = reports.iter().filter(|e| e.0 != EV_SYN).copied().collect();
    assert_eq!(events[0], (EV_KEY, 42, 1));
    assert_eq!((events[1].0, events[2].0), (EV_ABS, EV_ABS));
    assert_eq!(reports[4], (EV_SYN, SYN_REPORT, 0));
    assert_eq!(&events[3..], &[
        (EV_KEY, 30, 1), (EV_KEY, 30, 2), (EV_KEY, 30, 0), (EV_KEY, 42, 0),
        (EV_KEY, 48, 1), (EV_KEY, 48, 0),
    ]);
}

#[cfg(test)]
#[test]
fn mixed_shortcut_orders_modifier_pointer_letter_and_button_on_both_backends() {
    use std::io::{ErrorKind, Read};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    let syn = (EV_SYN, SYN_REPORT, 0);
    for native in [false, true] {
        let (mut dev, _) = niri_test_device();
        let (tx, mut rx) = UnixStream::pair().unwrap();
        dev.file = Some(File::from(OwnedFd::from(tx)));
        let (x, y, w, h) = dev.mapped_aim("2", 0.5, 0.75).unwrap();
        if native {
            // Observe the keyboard socket at the actual native frame and
            // button callbacks, rather than only checking final event counts.
            struct Probe {
                reader: UnixStream,
                moved: bool,
                framed: bool,
                target: (u32, u32, u32, u32),
            }
            impl Probe {
                fn expect_report(&mut self, code: u16) {
                    let mut buf = [0; 2 * std::mem::size_of::<InputEvent>()];
                    self.reader.read_exact(&mut buf).unwrap();
                    assert_eq!(decode_reports(&buf).collect::<Vec<_>>(), [
                        (EV_KEY, code, 1), (EV_SYN, SYN_REPORT, 0),
                    ]);
                }
            }
            impl PointerBackend for Probe {
                fn native(&self) -> bool { true }
                fn absolute_norm(&mut self, _: &mut Vec<InputEvent>, _: f32, _: f32) { unreachable!() }
                fn relative(&mut self, _: &mut Vec<InputEvent>, _: f64, _: f64) { unreachable!() }
                fn scroll(&mut self, _: &mut Vec<InputEvent>, _: bool, _: f64, _: bool) { unreachable!() }
                fn absolute(&mut self, _: &mut Vec<InputEvent>, x: u32, y: u32, w: u32, h: u32) {
                    assert_eq!((x, y, w, h), self.target);
                    assert!(!self.moved);
                    self.expect_report(29);
                    self.moved = true;
                }
                fn frame(&mut self) {
                    if self.moved && !self.framed {
                        assert_eq!(self.reader.read(&mut [0]).unwrap_err().kind(), ErrorKind::WouldBlock);
                        self.framed = true;
                    }
                }
                fn button(&mut self, _: &mut Vec<InputEvent>, code: u16, down: bool) {
                    assert!(self.framed);
                    assert_eq!((code, down), (BTN_LEFT, true));
                    self.expect_report(46);
                }
            }
            rx.set_nonblocking(true).unwrap();
            dev.pointer = Box::new(Probe {
                reader: rx.try_clone().unwrap(), target: (x, y, w, h), moved: false, framed: false,
            });
        } else {
            dev.pointer = Box::new(UinputPointer::default());
        }
        let mut tuning = DesktopInputTuning::default();
        tuning.set_binding(0, 0, &[BTN_LEFT, 46, 29]);
        dev.apply_input_tuning(&tuning);
        dev.handle_motion(&MotionEvent {
            display_id: "2".into(), action_event: 7, normalized_x: 0.5,
            normalized_y: 0.75, ..Default::default()
        });
        dev.handle_controller_button(&ControllerButtonEvent {
            hand_side: SideType::KSideLeft as i32, active: true, state: CONTROLLER_BUTTON_MASKS[0],
            ..Default::default()
        }, false);
        assert_eq!(dev.pointer_buttons, 1);
        drop(dev);
        let mut buf = Vec::new();
        rx.read_to_end(&mut buf).unwrap();
        if native {
            assert!(buf.is_empty(), "expected exactly the reports read by the probe");
        } else {
            let norm = |p: u32, extent: u32| (p as f32 / extent as f32 * ABS_MAX as f32) as i32;
            assert_eq!(decode_reports(&buf).collect::<Vec<_>>(), [
                (EV_KEY, 29, 1), syn,
                (EV_ABS, ABS_X, norm(x, w)), (EV_ABS, ABS_Y, norm(y, h)), syn,
                (EV_KEY, 46, 1), syn, (EV_KEY, BTN_LEFT, 1), syn,
            ]);
        }
    }
}

#[cfg(test)]
#[test]
fn keyboard_respects_mouse_drag_and_forgets_cancelled_or_rescaled_rays() {
    let (mut dev, ops) = niri_test_device();
    let hover = MotionEvent {
        display_id: "1".into(), action_event: 7, normalized_x: 0.25,
        normalized_y: 0.6, ..Default::default()
    };
    let tap = |dev: &mut VirtualInputDevice| {
        for down in [true, false] {
            dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceKeyboardUInput, 30, down));
            assert_eq!(dev.keyboard_owned(30), down);
        }
    };
    dev.handle_motion(&hover);
    for (btn, down) in [(1, true), (2, true), (1, false), (2, false)] {
        dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceMouse, btn, down));
        tap(&mut dev);
        assert_eq!(ops.lock().unwrap().len(), usize::from(btn == 2 && !down));
    }
    dev.set_controller_binding(0, 0, true); // native X maps to right button
    ops.lock().unwrap().clear();
    tap(&mut dev);
    assert!(ops.lock().unwrap().is_empty());
    dev.release_buttons();
    tap(&mut dev);
    assert!(ops.lock().unwrap().is_empty());
    dev.handle_motion(&hover);
    dev.set_display_stream_x_scale("1", 1200, 16);
    tap(&mut dev);
    assert!(ops.lock().unwrap().is_empty());
    dev.handle_motion(&hover);
    dev.rects.get_mut("DP-1").unwrap().x = -250;
    dev.bounds = LayoutBounds::from_rects(&dev.rects);
    let (x, y, w, h) = dev.mapped_aim("1", dev.unpad_x("1", 0.25), 0.6).unwrap();
    tap(&mut dev);
    assert_eq!(*ops.lock().unwrap(), [PointerOp::Absolute(x, y, w, h)]);
    dev.set_cursor_policy(CursorPolicy::Always);
    tap(&mut dev);
    assert_eq!(ops.lock().unwrap().len(), 1);
}
