//! Observe events at the X server, including order, count and coordinates.
use super::*;
use pico_connect_linux::proto::ps_rpc::{ControllerButtonEvent, Vector, pico_connect::*};
use x11rb::protocol::{
    Event,
    xproto::{ChangeWindowAttributesAux, EventMask},
};
use x11rb::rust_connection::RustConnection;

struct Desktop {
    conn: RustConnection,
    root: u32,
    input: VirtualInputDevice,
}

impl Desktop {
    fn open() -> anyhow::Result<Self> {
        let (conn, root) = isolated_display()?;
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE;
        conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(mask))?
            .check()?;
        let mut input = VirtualInputDevice::try_open();
        input.set_layout(&detect_displays());
        let mut d = Self { conn, root, input };
        d.motion(7, 0.5, 0.5);
        d.at(1920, 1080);
        Ok(d)
    }

    fn at(&self, x: i16, y: i16) {
        for _ in 0..100 {
            let p = self.conn.query_pointer(self.root).unwrap().reply().unwrap();
            if (p.root_x, p.root_y) == (x, y) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let p = self.conn.query_pointer(self.root).unwrap().reply().unwrap();
        assert_eq!((p.root_x, p.root_y), (x, y));
    }

    fn motion(&mut self, action: i32, x: f32, y: f32) {
        self.input.handle_motion(&MotionEvent {
            display_id: "1".into(),
            action_event: action,
            normalized_x: x,
            normalized_y: y,
            ..Default::default()
        });
    }

    fn mouse(&mut self, code: i32, down: bool, rel: Option<Vector>) {
        self.input.handle_input_device(&InputDeviceEvent {
            r#type: InputDeviceType::KInputDeviceMouse as i32,
            keycode: code,
            down,
            relative: rel,
            ..Default::default()
        });
    }

    fn controller(&mut self, hand: i32, active: bool, state: u32, x: f32) {
        self.input.handle_controller_button(&ControllerButtonEvent {
            hand_side: hand,
            active,
            state,
            joystick_x: x,
            ..Default::default()
        }, false);
    }

    fn buttons(&mut self, expected: &[i16]) {
        // A distinct trailing motion fences preceding XTEST requests on the same connection.
        let before = self.conn.query_pointer(self.root).unwrap().reply().unwrap();
        let target = if before.root_x == 0 { 1.0 } else { 0.0 };
        self.motion(7, target, 0.0);
        self.at((target * 3839.) as i16, 0);
        let mut actual = Vec::new();
        while let Some(ev) = self.conn.poll_for_event().unwrap() {
            match ev {
                Event::ButtonPress(p) => actual.push(i16::from(p.detail)),
                Event::ButtonRelease(p) => actual.push(-i16::from(p.detail)),
                _ => {}
            }
        }
        assert_eq!(actual, expected);
    }
}

macro_rules! scenario {
    ($name:ident, $d:ident, $body:block) => {
        #[test]
        #[ignore = "disposable Xvfb only"]
        fn $name() -> anyhow::Result<()> {
            let mut $d = Desktop::open()?;
            $body
            Ok(())
        }
    };
}

scenario!(grid_81_points, d, {
    for i in 0..=8 {
        for j in 0..=8 {
            let (x, y) = (i as f32 / 8., j as f32 / 8.);
            d.motion(7, x, y);
            d.at((3839. * x).round() as i16, (2159. * y).round() as i16);
        }
    }
    d.buttons(&[]);
});
scenario!(two_outputs_negative_origin, d, {
    let outputs = [("left", -1920.), ("right", 0.)].map(|(id, x)| DisplayInfo {
        display_id: id.into(),
        display_name: id.into(),
        origin_x: x,
        current_resolution: Some(Resolution {
            width: 1920.,
            height: 2160.,
            scale: 1.,
        }),
        ..Default::default()
    });
    d.input.set_layout(&outputs);
    for (id, x, px) in [("left", 1., 1919), ("right", 0., 1920), ("right", 1., 3839)] {
        d.input.handle_motion(&MotionEvent {
            display_id: id.into(),
            action_event: 9,
            normalized_x: x,
            normalized_y: 1.,
            ..Default::default()
        });
        d.at(px, 2159);
    }
});
scenario!(edge_clamp_and_bad_coordinates, d, {
    d.motion(9, -2., 5.);
    d.at(0, 2159);
    for f in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        d.motion(7, f, 0.1);
        d.motion(0, 0.1, f);
        d.motion(1, 0.1, f);
    }
    d.motion(99, 1., 1.);
    d.motion(10, 1., 1.);
    d.at(0, 2159);
    d.buttons(&[]);
});
scenario!(hover_burst_2000, d, {
    for i in 0..2000 {
        d.motion(7, (i % 100) as f32 / 100., 0.25);
    }
    d.at(3801, 540);
    d.buttons(&[]);
});
scenario!(trigger_double_click_and_jitter, d, {
    for _ in 0..2 {
        d.motion(0, 0.25, 0.25);
        d.motion(2, 0.28, 0.26);
        d.motion(1, 0.28, 0.26);
    }
    d.at(960, 540);
    d.input.release_buttons();
    d.buttons(&[1, -1, 1, -1]);
});
scenario!(trigger_long_press_context_menu, d, {
    d.motion(0, 0.5, 0.5);
    std::thread::sleep(Duration::from_millis(480));
    d.motion(1, 0.5, 0.5);
    d.input.release_buttons();
    d.buttons(&[3, -3]);
});
scenario!(drag_across_desktop, d, {
    d.motion(0, 0., 0.);
    d.motion(2, 1., 1.);
    d.at(3839, 2159);
    assert!(
        d.conn
            .query_pointer(d.root)?
            .reply()?
            .mask
            .contains(KeyButMask::BUTTON1)
    );
    d.motion(1, 1., 1.);
    d.buttons(&[1, -1]);
});
scenario!(cancel_before_and_during_drag, d, {
    for drag in [false, true] {
        d.motion(0, 0., 0.);
        if drag {
            d.motion(2, 1., 1.);
        }
        d.motion(3, 1., 1.);
        d.motion(1, 1., 1.);
        d.buttons(if drag { &[1, -1] } else { &[] });
    }
});
scenario!(duplicate_down_and_stray_up, d, {
    for action in [1, 0, 0, 1, 1] {
        d.motion(action, 0.3, 0.3);
    }
    d.input.release_buttons();
    d.buttons(&[1, -1]);
});
scenario!(both_controllers_share_right_button, d, {
    d.controller(1, true, 1, 0.);
    d.controller(2, true, 1, 0.);
    d.motion(0, 0.3, 0.3);
    d.motion(1, 0.3, 0.3);
    d.controller(1, false, 0, 0.);
    d.controller(2, false, 0, 0.);
    d.buttons(&[3, -3]);
});
scenario!(joystick_deadzone_scroll_then_neutral, d, {
    d.controller(2, true, 0, 0.1);
    d.input.tick_joystick_scroll();
    d.buttons(&[]);
    d.controller(2, true, 0, 1.);
    d.input.tick_joystick_scroll();
    d.controller(2, true, 0, 0.);
    assert!(!d.input.joystick_scroll_active());
    d.buttons(&[4, -4]);
});
scenario!(vertical_horizontal_and_fractional_scroll, d, {
    for (axis, value) in [(9, 120), (9, -120), (10, 1), (10, -1), (9, 60), (9, 60)] {
        d.input.handle_motion(&MotionEvent {
            action_event: 8,
            axis_type: axis,
            axis_value: value,
            ..Default::default()
        });
    }
    d.buttons(&[4, -4, 5, -5, 7, -7, 6, -6, 4, -4]);
});
scenario!(mouse_three_buttons_and_duplicates, d, {
    for (code, btn) in [(1, 1), (2, 3), (3, 2), (272, 1), (273, 3), (274, 2)] {
        for down in [true, true, false, false] {
            d.mouse(code, down, None);
        }
        d.buttons(&[btn, -btn]);
    }
});
scenario!(relative_mouse_and_wheel_101, d, {
    d.mouse(
        0,
        false,
        Some(Vector {
            x: 80.,
            y: -40.,
            z: 0.,
        }),
    );
    d.at(2000, 1040);
    d.mouse(
        101,
        true,
        Some(Vector {
            x: 1.,
            y: 0.,
            z: -1.,
        }),
    );
    d.buttons(&[7, -7, 5, -5]);
});
scenario!(multi_pointer_second_contact_and_empty_release, d, {
    for (mask, btn) in [(1, 1), (2, 3), (4, 2)] {
        d.input.handle_multi_motion(&MultiMotionEvent {
            display_id: "1".into(),
            action_masked: 11,
            buttons: Some(mask),
            action_index: 1,
            pointer_count: 2,
            pointers: vec![
                MultiMotionPointer::default(),
                MultiMotionPointer {
                    x_norm: 0.75,
                    y_norm: 0.75,
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        d.at(2879, 1619);
        d.input.handle_multi_motion(&MultiMotionEvent {
            action_masked: 12,
            ..Default::default()
        });
        d.buttons(&[btn, -btn]);
    }
});
scenario!(touch_hover_and_tap, d, {
    d.input.handle_touch(&MultipleTouchEvent {
        display_id: "1".into(),
        events: [3, 0, 1]
            .map(|event_type| TouchEvent {
                event_type,
                pos_x: 1.,
                pos_y: 0.,
                ..Default::default()
            })
            .to_vec(),
    });
    d.at(3839, 0);
    d.input.release_buttons();
    d.buttons(&[1, -1]);
});
scenario!(session_drop_releases_held_buttons, d, {
    d.mouse(1, true, None);
    d.mouse(2, true, None);
    d.motion(7, 1., 0.);
    d.at(3839, 0);
    drop(d.input);
    let mut releases = Vec::new();
    for _ in 0..100 {
        while let Some(e) = d.conn.poll_for_event()? {
            if let Event::ButtonRelease(p) = e {
                releases.push(p.detail);
            }
        }
        if releases.len() == 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(releases, [1, 3]);
});

scenario!(gtk_checkbox_context_click_and_document_scroll, d, {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    // scripts/test-desktop.sh picks a python3 that has the GTK 3 bindings.
    let python = std::env::var_os("PICO_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let mut child = Command::new(python)
        .args(["-u", "-c", include_str!("widgets.py")])
        .env("GDK_BACKEND", "x11")
        .env("GDK_SCALE", "1")
        .env("NO_AT_BRIDGE", "1")
        .stdout(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut expect = |event: &str| -> anyhow::Result<()> {
        let actual = lines
            .next()
            .ok_or_else(|| anyhow::anyhow!("GTK exited waiting for {event}"))??;
        assert_eq!(actual, event);
        Ok(())
    };
    expect("ready")?;
    for event in ["on", "off"] {
        for action in [7, 0, 1] {
            d.motion(action, 200. / 3839., 150. / 2159.);
        }
        std::thread::sleep(Duration::from_millis(60));
        d.input.tick_click_release();
        expect(event)?;
    }
    d.controller(2, true, 1, 0.);
    d.controller(2, true, 0, 0.);
    expect("menu")?;
    d.motion(7, 250. / 3839., 400. / 2159.);
    d.at(250, 400);
    d.input.handle_motion(&MotionEvent {
        action_event: 8,
        axis_type: 9,
        axis_value: -120,
        ..Default::default()
    });
    expect("scrolled")?;
    assert!(child.wait()?.success());
});
