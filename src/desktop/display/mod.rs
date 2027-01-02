//! Linux monitor detection and layout synchronization.
//!
//! The public entry points dispatch through the session's [`crate::desktop::backend`] chain (niri IPC on
//! niri; KScreen → XRandR → DRM elsewhere). This file holds the KScreen / XRandR / DRM
//! implementations those backends use.

mod geometry;
mod kscreen;
mod xrandr_drm;
#[cfg(test)]
mod tests;

use std::process::Command;
use std::sync::{OnceLock, RwLock};

use anyhow::Result;

use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};

pub use geometry::{
    LogicalMonitorRect, cached_logical_rects, cached_logical_rects_gen,
    cached_logical_rects_if_newer, detect_logical_rects, detect_logical_rects_bounded,
    fill_missing_display_rects, register_virtual_output, request_logical_rects_refresh,
    virtual_output_rects,
};
pub use kscreen::{
    arrange_virtual_outputs, detect_kscreen_logical_rects, detect_virtual_output_rects,
    isolate_virtual_output, kscreen_output_transform, set_pico_hmd_outputs_enabled,
};
pub(super) use kscreen::{apply_layout_kscreen, detect_via_kscreen};
pub use xrandr_drm::pico_hmd_connector_needs_enable;
pub(super) use xrandr_drm::{apply_layout_xrandr, detect_via_drm, detect_via_xrandr};

static PRIMARY_DISPLAY: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn primary_lock() -> &'static RwLock<Option<String>> {
    PRIMARY_DISPLAY.get_or_init(|| RwLock::new(None))
}

/// Set the user-configured primary display output name (e.g. from `--primary-display`).
pub fn set_primary_display(name: Option<String>) {
    let cleaned = name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Ok(mut g) = primary_lock().write() {
        *g = cleaned;
    }
}

/// Return the user-configured primary display output name, if any.
pub fn primary_display() -> Option<String> {
    primary_lock().read().ok().and_then(|g| g.clone())
}

fn apply_primary_override(displays: &mut [DisplayInfo], target: &str) {
    let Some(idx) = displays
        .iter()
        .position(|d| d.display_name.eq_ignore_ascii_case(target))
    else {
        return;
    };
    let (ax, ay) = (displays[idx].origin_x, displays[idx].origin_y);
    for (i, d) in displays.iter_mut().enumerate() {
        d.main_display = i == idx;
        d.origin_x -= ax;
        d.origin_y -= ay;
    }
}

pub fn detect_displays() -> Vec<DisplayInfo> {
    let override_name = primary_display();
    for backend in crate::desktop::backend::chain() {
        if let Some(mut displays) = backend.detect_displays()
            && !displays.is_empty()
        {
            if backend.name() != "niri"
                && let Some(ref target) = override_name
            {
                apply_primary_override(&mut displays, target);
            }
            return displays;
        }
    }
    vec![default_display()]
}

/// Apply display `origin_x`/`origin_y` coordinates back to the Linux desktop.
pub async fn apply_os_display_layout_async(displays: Vec<DisplayInfo>) -> Result<String> {
    if crate::desktop::wayfire::is_wayfire() {
        return crate::desktop::wayfire::apply_layout(&displays).await;
    }
    if crate::desktop::hyprland::active() {
        return tokio::task::spawn_blocking(move || crate::desktop::hyprland::apply_layout(&displays)).await?;
    }
    tokio::task::spawn_blocking(move || apply_os_display_layout(&displays)).await?
}

pub fn apply_os_display_layout(displays: &[DisplayInfo]) -> Result<String> {
    let on_niri = crate::desktop::niri::active();
    let physical: Vec<&DisplayInfo> = displays
        .iter()
        .filter(|d| {
            d.connected
                && (d.display_type != DisplayType::KDisplayTypePicoVirtual as i32
                    || (on_niri && d.display_name.starts_with("Virtual-")))
        })
        .collect();
    if physical.is_empty() {
        return Ok(crate::i18n::tr(
            "No physical displays available to apply layout",
            "没有可用于应用布局的物理显示器",
        ).to_string());
    }
    for backend in crate::desktop::backend::chain() {
        if let Some(res) = backend.apply_layout(&physical) {
            return res;
        }
    }
    Err(anyhow::anyhow!(
        "{}",
        crate::i18n::tr(
            "Neither kscreen-doctor nor xrandr found; cannot apply OS display layout",
            "未找到 kscreen-doctor 或 xrandr，无法应用系统显示布局",
        )
    ))
}

/// Change a display output's resolution on the active desktop compositor/display server.
pub fn set_os_display_resolution(
    output_name: &str,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<()> {
    if crate::desktop::niri::active() {
        return crate::desktop::niri::set_output_resolution(output_name, width, height, fps);
    }
    if let Ok(out) = Command::new("kscreen-doctor")
        .arg(format!("output.{output_name}.mode.{width}x{height}"))
        .output()
        && out.status.success()
    {
        return Ok(());
    }
    if let Ok(out) = Command::new("xrandr")
        .args(["--output", output_name, "--mode", &format!("{width}x{height}")])
        .output()
        && out.status.success()
    {
        return Ok(());
    }
    Err(anyhow::anyhow!(
        "{}",
        crate::tr_fmt!(
            "Cannot change resolution of output {output_name} to {width}x{height} on this desktop",
            "无法在当前桌面将输出 {output_name} 的分辨率修改为 {width}x{height}"
        )
    ))
}

fn default_display() -> DisplayInfo {
    DisplayInfo {
        display_id: "1".to_string(),
        display_type: DisplayType::KDisplayTypePhysical as i32,
        display_name: "Linux Primary Display".to_string(),
        refresh_rate_khz: 60_000,
        main_display: true,
        connected: true,
        capturable: Some(true),
        origin_x: 0.0,
        origin_y: 0.0,
        current_resolution: Some(Resolution {
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
        }),
        resolution_list: standard_resolutions(1920.0, 1080.0),
        rotation_clockwise_degree: 0,
    }
}

pub(super) fn standard_resolutions(cur_w: f32, cur_h: f32) -> Vec<Resolution> {
    let mut res = vec![
        Resolution {
            width: cur_w,
            height: cur_h,
            scale: 1.0,
        },
        Resolution {
            width: 2560.0,
            height: 1440.0,
            scale: 1.0,
        },
        Resolution {
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
        },
        Resolution {
            width: 1280.0,
            height: 720.0,
            scale: 1.0,
        },
    ];
    res.dedup_by(|a, b| (a.width - b.width).abs() < 1.0 && (a.height - b.height).abs() < 1.0);
    res
}

pub(super) fn virtual_display_resolutions(cur_w: f32, cur_h: f32) -> Vec<Resolution> {
    let candidates = [
        (cur_w, cur_h),
        (3840.0, 1600.0),
        (3440.0, 1440.0),
        (2560.0, 1080.0),
        (2560.0, 1440.0),
        (1920.0, 1080.0),
        (1280.0, 720.0),
    ];
    let mut res: Vec<Resolution> = Vec::with_capacity(candidates.len());
    for (width, height) in candidates {
        if !res
            .iter()
            .any(|r| (r.width - width).abs() < 1.0 && (r.height - height).abs() < 1.0)
        {
            res.push(Resolution {
                width,
                height,
                scale: 1.0,
            });
        }
    }
    res
}
