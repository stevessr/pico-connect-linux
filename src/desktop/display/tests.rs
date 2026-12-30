use std::collections::HashMap;

use crate::proto::ps_rpc::pico_connect::{DisplayInfo, Resolution};

use super::geometry::{
    LogicalMonitorRect, cached_logical_rects_gen, cached_logical_rects_if_newer,
    fill_missing_display_rects, register_virtual_output, update_virtual_output_rects,
};

fn display(id: &str, name: &str, x: f32, y: f32, w: f32, h: f32) -> DisplayInfo {
    DisplayInfo {
        display_id: id.into(),
        display_name: name.into(),
        origin_x: x,
        origin_y: y,
        current_resolution: Some(Resolution {
            width: w,
            height: h,
            scale: 1.0,
        }),
        ..Default::default()
    }
}

fn rect(x: i32, y: i32, width: i32, height: i32) -> LogicalMonitorRect {
    LogicalMonitorRect {
        x,
        y,
        width,
        height,
    }
}

#[test]
fn virtual_display_takes_the_compositor_output_of_its_size() {
    // KDE: the portal's virtual monitor is `Virtual-…`, placed right of the 4K@2x monitor.
    let mut rects = HashMap::from([
        ("HDMI-A-1".to_string(), rect(0, 0, 1920, 1080)),
        (
            "Virtual-virtual-xdp-kde-org.kde.konsole".to_string(),
            rect(1920, 0, 3840, 2160),
        ),
    ]);
    let displays = [
        display("1", "HDMI-A-1", 0., 0., 3840., 2160.),
        // The portal reported no position: `create_virtual_display` guessed (1920, 0) - off.
        display("1002", "PICO Virtual (PW#146)", 0., 0., 3840., 2160.),
    ];
    fill_missing_display_rects(&mut rects, &displays);
    assert_eq!(rects["PICO Virtual (PW#146)"], rect(1920, 0, 3840, 2160));
    assert_eq!(rects["HDMI-A-1"], rect(0, 0, 1920, 1080));
}

#[test]
fn virtual_displays_take_the_outputs_recorded_at_creation() {
    // Live KDE layout with two virtual displays: sizes differ from what the portal reported
    // (aligned to 2176 / 1088 rows) and the portal gave no position.
    // KScreen lists the virtual outputs as disabled: only the real monitor is in `rects`.
    let mut rects = HashMap::from([("HDMI-A-1".to_string(), rect(0, 0, 1920, 1080))]);
    register_virtual_output(
        "PICO Virtual (PW#120)",
        Some(("Virtual-a".into(), rect(1920, 0, 3840, 2176))),
    );
    register_virtual_output(
        "PICO Virtual (PW#145)",
        Some(("Virtual-a-1".into(), rect(5760, 0, 100, 100))),
    );
    // A later layout query sees where KWin has the outputs now.
    update_virtual_output_rects(&HashMap::from([(
        "Virtual-a-1".to_string(),
        rect(5760, 0, 1920, 1088),
    )]));
    let displays = [
        display("1", "HDMI-A-1", 0., 0., 3840., 2160.),
        display("1001", "PICO Virtual (PW#120)", 1920., 0., 3840., 2160.),
        display("1002", "PICO Virtual (PW#145)", 1920., 0., 1920., 1080.),
    ];
    fill_missing_display_rects(&mut rects, &displays);
    register_virtual_output("PICO Virtual (PW#120)", None);
    register_virtual_output("PICO Virtual (PW#145)", None);
    assert_eq!(rects["PICO Virtual (PW#120)"], rect(1920, 0, 3840, 2176));
    assert_eq!(rects["PICO Virtual (PW#145)"], rect(5760, 0, 1920, 1088));
}

#[test]
fn a_lone_scaled_virtual_output_is_still_claimed() {
    let mut rects = HashMap::from([
        ("DP-1".to_string(), rect(0, 0, 2560, 1440)),
        ("Virtual-x".to_string(), rect(2560, 0, 1920, 1080)),
    ]);
    let displays = [
        display("1", "DP-1", 0., 0., 2560., 1440.),
        display("1001", "PICO Virtual (PW#9)", 1920., 0., 3840., 2160.),
    ];
    fill_missing_display_rects(&mut rects, &displays);
    assert_eq!(rects["PICO Virtual (PW#9)"], rect(2560, 0, 1920, 1080));
}

#[test]
fn unknown_display_falls_back_to_its_own_geometry() {
    let mut rects = HashMap::from([("DP-1".to_string(), rect(0, 0, 2560, 1440))]);
    let displays = [
        display("1", "DP-1", 0., 0., 2560., 1440.),
        display("1001", "PICO Virtual (PW#9)", 2560., 0., 1920., 1080.),
    ];
    fill_missing_display_rects(&mut rects, &displays);
    assert_eq!(rects["PICO Virtual (PW#9)"], rect(2560, 0, 1920, 1080));
}

#[test]
fn cached_logical_rects_if_newer_skips_unchanged_generation() {
    let current = cached_logical_rects_gen();
    assert!(cached_logical_rects_if_newer(current).is_none());
    let (gen_, _) = cached_logical_rects_if_newer(current.wrapping_sub(1))
        .expect("older generation should return cached layout");
    assert!(gen_ >= current);
}

#[test]
fn virtual_display_resolutions_include_ultrawide_without_duplicates() {
    let list = super::virtual_display_resolutions(1920.0, 1080.0);
    assert_eq!((list[0].width, list[0].height), (1920.0, 1080.0));
    let pairs: Vec<(u32, u32)> = list.iter().map(|r| (r.width as u32, r.height as u32)).collect();
    assert_eq!(
        pairs,
        vec![
            (1920, 1080),
            (3840, 1600),
            (3440, 1440),
            (2560, 1080),
            (2560, 1440),
            (1280, 720),
        ]
    );
    let ultrawide = DisplayInfo {
        connected: true,
        current_resolution: Some(Resolution {
            width: 3440.0,
            height: 1440.0,
            scale: 1.0,
        }),
        resolution_list: super::virtual_display_resolutions(3440.0, 1440.0),
        ..Default::default()
    };
    assert_eq!(
        crate::desktop::dynamic_resolution::ladder(&ultrawide, (3440, 1440)),
        vec![(2560, 1080), (3440, 1440)]
    );
    let qhd = DisplayInfo {
        connected: true,
        current_resolution: Some(Resolution {
            width: 2560.0,
            height: 1440.0,
            scale: 1.0,
        }),
        resolution_list: super::virtual_display_resolutions(2560.0, 1440.0),
        ..Default::default()
    };
    assert_eq!(
        crate::desktop::dynamic_resolution::ladder(&qhd, (2560, 1440)),
        vec![(1280, 720), (1920, 1080), (2560, 1440)]
    );
}
