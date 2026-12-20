//! Hyprland IPC backend (`hyprctl`) and headless virtual output management.
//!
//! `xdg-desktop-portal-hyprland` does not create a new compositor output when a client requests
//! `SourceType::VIRTUAL` via `org.freedesktop.portal.ScreenCast` — it simply opens the regular
//! share picker for existing monitors. To provide real, independent virtual displays on Hyprland,
//! we create and configure a headless output via `hyprctl output create headless <name>` before
//! opening the ScreenCast portal, and remove it via `hyprctl output remove <name>` when closed.

use std::collections::HashMap;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tracing::{info, warn};

use super::display::LogicalMonitorRect;
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};

pub(super) const VIRTUAL_PREFIX: &str = "pico-v";

pub(super) fn active() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|s| !s.is_empty())
        || std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|s| s.split(':').any(|d| d.eq_ignore_ascii_case("Hyprland")))
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Monitor {
    pub name: String,
    pub width: i32,
    pub height: i32,
    #[serde(rename = "refreshRate", default)]
    pub refresh_rate: f64,
    pub x: i32,
    pub y: i32,
    #[serde(default = "default_scale")]
    pub scale: f64,
    #[serde(default)]
    pub transform: i32,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub focused: bool,
}

fn default_scale() -> f64 {
    1.0
}

impl Monitor {
    pub fn logical_rect(&self) -> LogicalMonitorRect {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        let (pw, ph) = if self.transform % 2 != 0 {
            (self.height as f64, self.width as f64)
        } else {
            (self.width as f64, self.height as f64)
        };
        LogicalMonitorRect {
            x: self.x,
            y: self.y,
            width: (pw / scale).round().max(1.0) as i32,
            height: (ph / scale).round().max(1.0) as i32,
        }
    }

    /// Mode size after the output transform, i.e. the size of the upright captured stream
    /// (capture rotates via [`output_transform`]).
    pub fn upright_size(&self) -> (i32, i32) {
        if self.transform % 2 != 0 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    pub fn transform_name(&self) -> &'static str {
        match self.transform {
            1 => "90",
            2 => "180",
            3 => "270",
            4 => "Flipped",
            5 => "Flipped90",
            6 => "Flipped180",
            7 => "Flipped270",
            _ => "Normal",
        }
    }
}

pub(super) fn output_transform(output: &str) -> Option<String> {
    query_monitors()
        .ok()?
        .into_iter()
        .find(|m| m.name == output)
        .map(|m| m.transform_name().to_string())
}

pub(super) fn query_monitors() -> Result<Vec<Monitor>> {
    let out = Command::new("hyprctl")
        .args(["-j", "monitors"])
        .output()
        .context("running `hyprctl -j monitors`")?;
    if !out.status.success() {
        bail!(
            "`hyprctl -j monitors` failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    serde_json::from_slice(&out.stdout).context("parsing `hyprctl -j monitors` JSON")
}

pub(super) fn detect_displays() -> Option<Vec<DisplayInfo>> {
    let monitors = match query_monitors() {
        Ok(m) => m,
        Err(e) => {
            warn!("Hyprland display detection failed: {e:#}; falling back to DRM");
            return None;
        }
    };
    let physical: Vec<Monitor> = monitors
        .into_iter()
        .filter(|m| !m.disabled && !m.name.starts_with(VIRTUAL_PREFIX))
        .collect();
    // Exactly one main display: the focused monitor, else the first one.
    let main_idx = physical.iter().position(|m| m.focused).unwrap_or(0);
    let mut displays = Vec::new();
    for (idx, m) in physical.into_iter().enumerate() {
        let (w, h) = m.upright_size();
        // Sizes are already physical pixels and the headset multiplies them by `scale`,
        // so advertise 1.0 like the other backends (a 2x HiDPI monitor would otherwise double).
        let res = Resolution {
            width: w.max(1) as f32,
            height: h.max(1) as f32,
            scale: 1.0,
        };
        let hz = if m.refresh_rate > 1.0 {
            (m.refresh_rate * 1000.0).round() as i32
        } else {
            60_000
        };
        displays.push(DisplayInfo {
            display_id: (idx + 1).to_string(),
            display_type: DisplayType::KDisplayTypePhysical as i32,
            display_name: m.name.clone(),
            refresh_rate_khz: hz,
            main_display: idx == main_idx,
            connected: true,
            capturable: Some(true),
            origin_x: m.x as f32,
            origin_y: m.y as f32,
            current_resolution: Some(res),
            resolution_list: vec![res],
            // The captured stream is already rotated upright.
            rotation_clockwise_degree: 0,
        });
    }
    if displays.is_empty() {
        None
    } else {
        Some(displays)
    }
}

pub(super) fn logical_rects() -> HashMap<String, LogicalMonitorRect> {
    query_monitors()
        .unwrap_or_default()
        .into_iter()
        .filter(|m| !m.disabled)
        .map(|m| (m.name.clone(), m.logical_rect()))
        .collect()
}

/// Pick the internal display (`eDP-*`, `LVDS-*`, `DSI-*`) to mirror resolution and scale from,
/// falling back to the focused or first enabled physical monitor.
fn internal_monitor(monitors: &[Monitor]) -> Option<&Monitor> {
    let is_physical = |m: &&Monitor| !m.disabled && !m.name.starts_with(VIRTUAL_PREFIX);
    let is_internal_name = |name: &str| {
        let up = name.to_ascii_uppercase();
        up.starts_with("EDP") || up.starts_with("LVDS") || up.starts_with("DSI")
    };
    monitors
        .iter()
        .filter(is_physical)
        .find(|m| is_internal_name(&m.name))
        .or_else(|| monitors.iter().filter(is_physical).find(|m| m.focused))
        .or_else(|| monitors.iter().find(is_physical))
}

/// Create and configure a Hyprland headless virtual output named `name`, matching the internal
/// display's resolution and scale when available.
pub(super) fn create_headless_output(
    name: &str,
    default_width: u32,
    default_height: u32,
    fps: u32,
) -> Result<Option<Monitor>> {
    let fps = fps.max(60);
    let existing = query_monitors().unwrap_or_default();
    let (width, height, scale) = match internal_monitor(&existing) {
        Some(m) => {
            let w = (m.width.max(320) as u32) & !1;
            let h = (m.height.max(240) as u32) & !1;
            let s = if m.scale > 0.0 { m.scale } else { 1.0 };
            (w, h, s)
        }
        None => (default_width, default_height, 1.0),
    };

    // A previous run that crashed may have left this output behind; creating it again fails.
    if existing.iter().any(|m| m.name == name) {
        remove_headless_output(name);
    }

    let out = Command::new("hyprctl")
        .args(["output", "create", "headless", name])
        .output()
        .context("running `hyprctl output create headless`")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !stdout.trim().eq_ignore_ascii_case("ok") {
        bail!(
            "`hyprctl output create headless {name}` failed: {} {}",
            stdout.trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    // Configure resolution, refresh rate, and scale to match the internal display.
    // Hyprland 0.57+ with Lua config accepts `hyprctl eval 'hl.monitor(...)'`;
    // older / hyprlang configs use `hyprctl keyword monitor ...`.
    let lua = format!(
        "hl.monitor({{ output = \"{name}\", mode = \"{width}x{height}@{fps}\", position = \"auto\", scale = {scale} }})"
    );
    let eval_ok = Command::new("hyprctl")
        .args(["eval", &lua])
        .output()
        .is_ok_and(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .eq_ignore_ascii_case("ok")
        });

    if !eval_ok {
        let rule = format!("{name},{width}x{height}@{fps},auto,{scale}");
        let kw_out = Command::new("hyprctl")
            .args(["keyword", "monitor", &rule])
            .output();
        if let Ok(o) = kw_out {
            let s = String::from_utf8_lossy(&o.stdout);
            if !o.status.success() || !s.trim().eq_ignore_ascii_case("ok") {
                warn!(
                    output = name,
                    "failed to set Hyprland headless monitor mode via eval or keyword: {}",
                    s.trim()
                );
            }
        }
    }

    // Give Hyprland a moment to apply the mode & layout before querying geometry.
    std::thread::sleep(std::time::Duration::from_millis(150));

    let mon = query_monitors()
        .ok()
        .and_then(|list| list.into_iter().find(|m| m.name == name));
    info!(
        output = name,
        geometry = ?mon.as_ref().map(|m| (m.x, m.y, m.width, m.height, m.scale)),
        "created Hyprland headless virtual output"
    );
    Ok(mon)
}

/// Remove a previously created Hyprland headless virtual output.
pub(super) fn remove_headless_output(name: &str) {
    match Command::new("hyprctl")
        .args(["output", "remove", name])
        .output()
    {
        Ok(o) if o.status.success() => {
            info!(output = name, "removed Hyprland headless virtual output");
        }
        Ok(o) => {
            warn!(
                output = name,
                "failed to remove Hyprland headless output: {}",
                String::from_utf8_lossy(&o.stdout).trim()
            );
        }
        Err(e) => {
            warn!(output = name, "failed to invoke hyprctl output remove: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hyprctl_monitors_and_rotates_size() {
        let json = r#"[
            {"name":"eDP-1","width":2560,"height":1600,"refreshRate":165.0,"x":0,"y":0,
             "scale":1.6,"transform":0,"disabled":false,"focused":false},
            {"name":"DP-2","width":2560,"height":1440,"refreshRate":59.951,"x":1600,"y":0,
             "scale":1.0,"transform":1,"disabled":false,"focused":true}
        ]"#;
        let m: Vec<Monitor> = serde_json::from_str(json).unwrap();
        assert_eq!(m[0].upright_size(), (2560, 1600));
        assert_eq!(m[1].upright_size(), (1440, 2560));
        assert_eq!(m[1].transform_name(), "90");
        let r = m[0].logical_rect();
        assert_eq!((r.width, r.height), (1600, 1000));
        assert_eq!(internal_monitor(&m).unwrap().name, "eDP-1");
    }
}
