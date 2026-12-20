//! Run with scripts/test-desktop.sh in a fresh 4K Xvfb instance.
use pico_connect_linux::desktop::{display::detect_displays, input::VirtualInputDevice};
use pico_connect_linux::proto::ps_rpc::pico_connect::MotionEvent;
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, KeyButMask};

#[test]
#[ignore = "moves and clicks the pointer, requires a disposable 4K Xvfb display"]
fn x11_controller_motion_and_tap() -> anyhow::Result<()> {
    let (conn, root) = isolated_display()?;
    let displays = detect_displays();
    assert_eq!(displays.len(), 1);
    let mut input = VirtualInputDevice::try_open();
    input.set_layout(&displays);
    let send = |dev: &mut VirtualInputDevice, action, x, y| {
        dev.handle_motion(&MotionEvent {
            display_id: displays[0].display_id.clone(),
            action_event: action,
            normalized_x: x,
            normalized_y: y,
            ..Default::default()
        });
    };
    let check = |x, y, down| -> anyhow::Result<()> {
        for _ in 0..50 {
            let p = conn.query_pointer(root)?.reply()?;
            let pressed = p.mask.contains(KeyButMask::BUTTON1);
            if (p.root_x, p.root_y, pressed) == (x, y, down) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        anyhow::bail!("expected pointer ({x},{y}) button1={down}");
    };
    for (x, y) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
        send(&mut input, 7, x as f32, y as f32);
        check(x * 3839, y * 2159, false)?;
    }
    for (down, up) in [(0, 1), (11, 12)] {
        send(&mut input, down, 0.75, 0.75);
        send(&mut input, up, 0.75, 0.75);
        check(2879, 1619, true)?;
        std::thread::sleep(Duration::from_millis(100));
        input.tick_click_release();
        check(2879, 1619, false)?;
    }
    Ok(())
}

#[path = "x11/input.rs"]
mod input;
#[path = "x11/video.rs"]
mod video;

fn isolated_display() -> anyhow::Result<(x11rb::rust_connection::RustConnection, u32)> {
    let display = std::env::var("PICO_TEST_XVFB")?;
    assert_eq!(std::env::var("DISPLAY")?, display);
    assert_ne!(display, ":0");
    let (conn, index) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[index];
    assert_eq!(
        (screen.width_in_pixels, screen.height_in_pixels),
        (3840, 2160)
    );
    let root = screen.root;
    Ok((conn, root))
}
#[path = "x11/session.rs"]
mod session;
