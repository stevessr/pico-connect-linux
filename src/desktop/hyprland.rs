//! Hyprland IPC backend (`hyprctl`) and headless virtual output management.
//!
//! `xdg-desktop-portal-hyprland` does not create a new compositor output when a client requests
//! `SourceType::VIRTUAL` via `org.freedesktop.portal.ScreenCast` — it simply opens the regular
//! share picker for existing monitors. To provide real, independent virtual displays on Hyprland,
//! we create and configure a headless output via `hyprctl output create headless <name>` before
//! opening the ScreenCast portal, and remove it via `hyprctl output remove <name>` when closed.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::display::LogicalMonitorRect;
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};

pub(super) const VIRTUAL_PREFIX: &str = "pico-v";

/// Desired Hyprland monitor configuration for a PICO-owned headless virtual output (`pico-v1`, ...),
/// kept so it can be re-applied whenever Hyprland reloads its config (e.g. theme switches).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct HeadlessOutputSpec {
    pub name: String,
    pub mode: String,
    pub position: String,
    pub scale: f64,
    pub transform: i32,
}

fn layout_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn headless_spec_overrides() -> &'static Mutex<HashMap<String, HeadlessOutputSpec>> {
    static OVERRIDES: OnceLock<Mutex<HashMap<String, HeadlessOutputSpec>>> = OnceLock::new();
    OVERRIDES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_headless_override(spec: HeadlessOutputSpec) {
    if let Ok(mut map) = headless_spec_overrides().lock() {
        map.insert(spec.name.clone(), spec);
    }
}

fn clear_headless_override(name: &str) {
    if let Ok(mut map) = headless_spec_overrides().lock() {
        map.remove(name);
    }
}

pub(super) fn override_for_output(name: &str) -> Option<HeadlessOutputSpec> {
    headless_spec_overrides()
        .lock()
        .ok()
        .and_then(|map| map.get(name).cloned())
}

pub(super) fn virtual_output_sort_key(name: &str) -> (u64, &str) {
    let slot = name
        .strip_prefix(VIRTUAL_PREFIX)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(u64::MAX);
    (slot, name)
}

fn event_socket_path_from(xdg_runtime_dir: Option<&str>, sig: Option<&str>) -> Option<PathBuf> {
    let sig = sig.map(str::trim).filter(|s| !s.is_empty())?;
    let base = xdg_runtime_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    Some(base.join("hypr").join(sig).join(".socket2.sock"))
}

pub(super) fn event_socket_path() -> Option<PathBuf> {
    let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
    event_socket_path_from(xdg.as_deref(), sig.as_deref())
}

pub(super) fn is_config_reloaded_event(line: &str) -> bool {
    line.starts_with("configreloaded>>")
}

/// Watch Hyprland's IPC event socket (`.socket2.sock`) and invoke `on_reload` whenever
/// `configreloaded>>` arrives (reconnecting on socket drops and stopping cleanly on `stop_rx`).
pub(super) async fn watch_config_reloaded_socket<F, Fut>(
    path: PathBuf,
    mut stop_rx: watch::Receiver<bool>,
    mut on_reload: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    let mut backoff = Duration::from_millis(500);
    while !*stop_rx.borrow() {
        let connect = tokio::select! {
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
                continue;
            }
            res = UnixStream::connect(&path) => res,
        };
        let stream = match connect {
            Ok(s) => s,
            Err(e) => {
                debug!(path = %path.display(), "Hyprland event socket connect failed: {e}");
                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(2));
                continue;
            }
        };
        backoff = Duration::from_millis(500);
        // Re-apply on every connection (including the first) in case a reload happened while the
        // event socket was unavailable before connecting or during a reconnect.
        on_reload().await;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            let read = tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        return;
                    }
                    continue;
                }
                res = reader.read_line(&mut line) => res,
            };
            match read {
                Ok(0) => {
                    debug!(path = %path.display(), "Hyprland event socket closed; reconnecting");
                    break;
                }
                Ok(_) => {
                    if is_config_reloaded_event(&line) {
                        on_reload().await;
                    }
                }
                Err(e) => {
                    debug!(path = %path.display(), "Hyprland event socket read failed: {e}");
                    break;
                }
            }
        }
        tokio::select! {
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(backoff) => {}
        }
    }
}

/// Re-apply saved mode/position/scale rules for active PICO headless outputs after a Hyprland
/// config reload (which wipes runtime `hl.monitor(...)` overrides and falls back to `monitors.lua`).
pub(super) fn reapply_headless_outputs(specs: &[HeadlessOutputSpec]) -> usize {
    if specs.is_empty() {
        return 0;
    }
    let _layout_guard = layout_lock().lock().unwrap_or_else(|e| e.into_inner());
    let existing = match query_monitors() {
        Ok(m) => m,
        Err(e) => {
            warn!("failed to query Hyprland monitors after config reload: {e:#}");
            return 0;
        }
    };
    let mut applied = 0usize;
    for base in specs {
        let spec = override_for_output(&base.name).unwrap_or_else(|| base.clone());
        if !existing.iter().any(|m| m.name == spec.name) {
            continue;
        }
        match configure_monitor(
            &spec.name,
            &spec.mode,
            &spec.position,
            spec.scale,
            spec.transform,
        ) {
            Ok(()) => {
                applied += 1;
            }
            Err(e) => {
                warn!(
                    output = %spec.name,
                    mode = %spec.mode,
                    pos = %spec.position,
                    scale = spec.scale,
                    "failed to restore Hyprland virtual output after config reload: {e:#}"
                );
            }
        }
    }
    if applied > 0 {
        info!(
            applied,
            "restored Hyprland virtual display config after configreloaded"
        );
    }
    applied
}

/// Piecewise logical-to-physical (or physical-to-logical) axis mapping.
/// Keeps mixed-scale and HiDPI monitors contiguous and non-overlapping in PICO's
/// physical pixel coordinate space (matching `niri.rs` and Windows `DEVMODE`).
struct Axis {
    points: Vec<(f64, f64)>,
    fallback_slope: f64,
}

impl Axis {
    fn new(spans: Vec<(f64, f64, f64)>, fallback_slope: f64) -> Self {
        let mut edges: Vec<f64> = spans.iter().flat_map(|&(a, b, _)| [a, b]).collect();
        edges.sort_by(f64::total_cmp);
        edges.dedup();
        let fallback_slope = if fallback_slope.is_finite() && fallback_slope > 0.0 {
            fallback_slope
        } else {
            1.0
        };
        let mut mapped = 0.0;
        let mut points = Vec::with_capacity(edges.len());
        for (i, &edge) in edges.iter().enumerate() {
            if i > 0 {
                let prev = edges[i - 1];
                let slope = spans
                    .iter()
                    .filter(|&&(a, b, _)| a <= prev && edge <= b)
                    .map(|s| s.2)
                    .max_by(f64::total_cmp)
                    .unwrap_or(fallback_slope);
                mapped += (edge - prev) * slope;
            }
            points.push((edge, mapped));
        }
        Self {
            points,
            fallback_slope,
        }
    }

    fn map(&self, value: f64) -> f64 {
        let mut prev: Option<(f64, f64)> = None;
        for &(x, y) in &self.points {
            if value <= x {
                return match prev {
                    Some((px, py)) => py + (value - px) * (y - py) / (x - px),
                    None => y + (value - x) * self.fallback_slope,
                };
            }
            prev = Some((x, y));
        }
        prev.map_or(value * self.fallback_slope, |(x, y)| {
            y + (value - x) * self.fallback_slope
        })
    }
}

/// Convert every enabled monitor's Hyprland logical `(x, y)` into non-overlapping physical
/// pixel coordinates anchored with the main display at `(0, 0)`.
pub(super) fn physical_origins(monitors: &[Monitor]) -> HashMap<String, (f32, f32)> {
    let enabled: Vec<&Monitor> = monitors.iter().filter(|m| !m.disabled).collect();
    if enabled.is_empty() {
        return HashMap::new();
    }
    let physical: Vec<&Monitor> = enabled
        .iter()
        .copied()
        .filter(|m| !m.name.starts_with(VIRTUAL_PREFIX))
        .collect();
    let main = physical
        .iter()
        .copied()
        .find(|m| m.focused)
        .or_else(|| physical.first().copied())
        .or_else(|| enabled.first().copied())
        .unwrap();
    let default_scale = if main.scale > 0.0 { main.scale } else { 1.0 };

    let build_axis = |horizontal: bool| {
        let spans = enabled
            .iter()
            .filter_map(|m| {
                let rect = m.logical_rect();
                let (pw, ph) = m.upright_size();
                let (start, len, pixels) = if horizontal {
                    (rect.x, rect.width, pw)
                } else {
                    (rect.y, rect.height, ph)
                };
                (len > 0 && pixels > 0).then(|| {
                    (
                        f64::from(start),
                        f64::from(start) + f64::from(len),
                        f64::from(pixels) / f64::from(len),
                    )
                })
            })
            .collect();
        Axis::new(spans, default_scale)
    };

    let axis_x = build_axis(true);
    let axis_y = build_axis(false);
    let anchor_x = axis_x.map(f64::from(main.x));
    let anchor_y = axis_y.map(f64::from(main.y));

    enabled
        .iter()
        .map(|m| {
            let ox = (axis_x.map(f64::from(m.x)) - anchor_x).round() as f32;
            let oy = (axis_y.map(f64::from(m.y)) - anchor_y).round() as f32;
            (m.name.clone(), (ox, oy))
        })
        .collect()
}

/// Convert target physical pixel `(origin_x, origin_y)` values back into Hyprland logical `(x, y)`
/// positions anchored to the main display's current Hyprland position.
fn logical_targets_from_physical(
    monitors: &[Monitor],
    displays: &[DisplayInfo],
) -> HashMap<String, (i32, i32)> {
    let by_name: HashMap<&str, &Monitor> = monitors
        .iter()
        .filter(|m| !m.disabled)
        .map(|m| (m.name.as_str(), m))
        .collect();
    let matched: Vec<(&DisplayInfo, &Monitor)> = displays
        .iter()
        .filter(|d| d.connected)
        .filter_map(|d| Some((d, *by_name.get(d.display_name.as_str())?)))
        .collect();
    if matched.is_empty() {
        return HashMap::new();
    }
    let (anchor_d, anchor_m) = matched
        .iter()
        .copied()
        .find(|(d, _)| d.main_display)
        .unwrap_or(matched[0]);
    let default_inv_scale = if anchor_m.scale > 0.0 {
        1.0 / anchor_m.scale
    } else {
        1.0
    };

    let build_inv_axis = |horizontal: bool| {
        let spans = matched
            .iter()
            .filter_map(|(d, m)| {
                let rect = m.logical_rect();
                let (pw, ph) = m.upright_size();
                let (start, phys_len, logical_len) = if horizontal {
                    (f64::from(d.origin_x), f64::from(pw), f64::from(rect.width))
                } else {
                    (f64::from(d.origin_y), f64::from(ph), f64::from(rect.height))
                };
                (phys_len > 0.0 && logical_len > 0.0 && start.is_finite())
                    .then(|| (start, start + phys_len, logical_len / phys_len))
            })
            .collect();
        Axis::new(spans, default_inv_scale)
    };

    // The two axis maps are not exact inverses once mixed-scale monitors share a row or column,
    // so an axis the caller left alone keeps its live position instead of a recomputed one.
    let current = physical_origins(monitors);
    let anchor_now = current.get(&anchor_m.name).copied().unwrap_or_default();
    let unmoved = |d: &DisplayInfo| {
        let (x, y) = current.get(&d.display_name).copied().unwrap_or_default();
        let same = |new: f32, new_anchor: f32, now: f32, now_anchor: f32| {
            ((new - new_anchor) - (now - now_anchor)).abs() <= 1.0
        };
        (
            same(d.origin_x, anchor_d.origin_x, x, anchor_now.0),
            same(d.origin_y, anchor_d.origin_y, y, anchor_now.1),
        )
    };

    let inv_x = build_inv_axis(true);
    let inv_y = build_inv_axis(false);
    let base_x = inv_x.map(f64::from(anchor_d.origin_x));
    let base_y = inv_y.map(f64::from(anchor_d.origin_y));

    matched
        .iter()
        .map(|(d, m)| {
            let (keep_x, keep_y) = unmoved(d);
            let lx = (f64::from(anchor_m.x) + inv_x.map(f64::from(d.origin_x)) - base_x).round()
                as i32;
            let ly = (f64::from(anchor_m.y) + inv_y.map(f64::from(d.origin_y)) - base_y).round()
                as i32;
            (
                d.display_name.clone(),
                (if keep_x { m.x } else { lx }, if keep_y { m.y } else { ly }),
            )
        })
        .collect()
}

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
    let origins = physical_origins(&monitors);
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
        let (ox, oy) = origins
            .get(&m.name)
            .copied()
            .unwrap_or((m.x as f32, m.y as f32));
        displays.push(DisplayInfo {
            display_id: (idx + 1).to_string(),
            display_type: DisplayType::KDisplayTypePhysical as i32,
            display_name: m.name.clone(),
            refresh_rate_khz: hz,
            main_display: idx == main_idx,
            connected: true,
            capturable: Some(true),
            origin_x: ox,
            origin_y: oy,
            current_resolution: Some(res),
            resolution_list: vec![res],
            // The captured stream is already rotated upright.
            rotation_clockwise_degree: 0,
        });
    }
    if displays.is_empty() {
        return None;
    }
    // Order left-to-right (ascending origin_x, then origin_y) and assign sequential numeric IDs,
    // matching kscreen and xrandr.
    displays.sort_by(|a, b| {
        a.origin_x
            .total_cmp(&b.origin_x)
            .then_with(|| a.origin_y.total_cmp(&b.origin_y))
    });
    for (idx, d) in displays.iter_mut().enumerate() {
        d.display_id = (idx + 1).to_string();
    }
    Some(displays)
}

/// Refresh every display's non-overlapping physical pixel `(origin_x, origin_y)` and upright size
/// from one live `hyprctl -j monitors` snapshot, and order them left-to-right.
pub(super) fn refresh_displays_layout(displays: &mut [DisplayInfo]) {
    let Ok(monitors) = query_monitors() else {
        return;
    };
    apply_monitor_snapshot(&monitors, displays);
}

fn apply_monitor_snapshot(monitors: &[Monitor], displays: &mut [DisplayInfo]) {
    let origins = physical_origins(monitors);
    let by_name: HashMap<&str, &Monitor> = monitors
        .iter()
        .filter(|m| !m.disabled)
        .map(|m| (m.name.as_str(), m))
        .collect();
    for d in displays.iter_mut() {
        if let Some(&(ox, oy)) = origins.get(&d.display_name) {
            d.origin_x = ox;
            d.origin_y = oy;
        }
        if let Some(m) = by_name.get(d.display_name.as_str()) {
            let (w, h) = m.upright_size();
            if w >= 320 && h >= 240 {
                let res = Resolution {
                    width: w as f32,
                    height: h as f32,
                    scale: 1.0,
                };
                d.current_resolution = Some(res);
                if d.resolution_list.is_empty() {
                    d.resolution_list.push(res);
                } else {
                    d.resolution_list[0] = res;
                }
            }
        }
    }
    displays.sort_by(|a, b| {
        a.origin_x
            .total_cmp(&b.origin_x)
            .then_with(|| a.origin_y.total_cmp(&b.origin_y))
            .then_with(|| {
                let na = a.display_id.parse::<u64>().unwrap_or(u64::MAX);
                let nb = b.display_id.parse::<u64>().unwrap_or(u64::MAX);
                na.cmp(&nb).then_with(|| a.display_id.cmp(&b.display_id))
            })
    });
}

fn configure_monitor(
    name: &str,
    mode: &str,
    position: &str,
    scale: f64,
    transform: i32,
) -> Result<()> {
    let lua = if transform != 0 {
        format!(
            "hl.monitor({{ output = \"{name}\", mode = \"{mode}\", position = \"{position}\", scale = {scale}, transform = {transform} }})"
        )
    } else {
        format!(
            "hl.monitor({{ output = \"{name}\", mode = \"{mode}\", position = \"{position}\", scale = {scale} }})"
        )
    };
    let eval_ok = Command::new("hyprctl")
        .args(["eval", &lua])
        .output()
        .is_ok_and(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .eq_ignore_ascii_case("ok")
        });
    if eval_ok {
        return Ok(());
    }

    let mut rule = format!("{name},{mode},{position},{scale}");
    if transform != 0 {
        rule.push_str(&format!(",transform,{transform}"));
    }
    let kw_out = Command::new("hyprctl")
        .args(["keyword", "monitor", &rule])
        .output()
        .context("running `hyprctl keyword monitor`")?;
    let stdout = String::from_utf8_lossy(&kw_out.stdout);
    ensure!(
        kw_out.status.success() && stdout.trim().eq_ignore_ascii_case("ok"),
        "failed to configure Hyprland monitor {name} ({rule}): {} {}",
        stdout.trim(),
        String::from_utf8_lossy(&kw_out.stderr).trim()
    );
    Ok(())
}

/// Apply display `origin_x`/`origin_y` coordinates back to Hyprland (both physical and headless
/// virtual outputs). No-op when Hyprland's current positions already match.
pub(super) fn apply_layout(displays: &[DisplayInfo]) -> Result<String> {
    let _layout_guard = layout_lock().lock().unwrap_or_else(|e| e.into_inner());
    let monitors = query_monitors()?;
    let targets = logical_targets_from_physical(&monitors, displays);
    if targets.is_empty() {
        return Ok("No matching Hyprland outputs to reposition".to_string());
    }
    let enabled: Vec<&Monitor> = monitors.iter().filter(|m| !m.disabled).collect();
    let any_changed = enabled
        .iter()
        .any(|m| targets.get(&m.name).is_some_and(|&(tx, ty)| (tx, ty) != (m.x, m.y)));
    if !any_changed {
        return Ok("Hyprland display layout already matches".to_string());
    }
    // Pin every matched monitor to its explicit logical position in the same pass: leaving a
    // monitor on `position = "auto"` (common in monitors.lua) makes Hyprland push it to the
    // right of any explicitly positioned monitor.
    let mut configured = 0usize;
    for m in enabled {
        let Some(&(tx, ty)) = targets.get(&m.name) else {
            continue;
        };
        let hz = if m.refresh_rate > 1.0 {
            m.refresh_rate
        } else {
            60.0
        };
        let mode = if (hz - hz.round()).abs() < 0.05 {
            format!("{}x{}@{}", m.width, m.height, hz.round() as u32)
        } else {
            format!("{}x{}@{hz:.2}", m.width, m.height)
        };
        let pos = format!("{tx}x{ty}");
        let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
        configure_monitor(&m.name, &mode, &pos, scale, m.transform)?;
        if m.name.starts_with(VIRTUAL_PREFIX) {
            record_headless_override(HeadlessOutputSpec {
                name: m.name.clone(),
                mode,
                position: pos,
                scale,
                transform: m.transform,
            });
        }
        configured += 1;
    }
    info!(configured, "synced display layout via Hyprland");
    Ok(format!("Synced {configured} display(s) via Hyprland"))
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

/// Choose where Hyprland should place the next headless virtual output, returning `(position, left)`.
/// - 1st virtual screen goes to the Left of the main display (matching PICO Space Pro's
///   `slot=1, orientation=Left`), 2nd to the Right, alternating.
/// - When the anchor sits on Hyprland's default `y = 0` row (`min_x <= 0` when placing left),
///   use `"auto-left"` / `"auto-right"` so `position = "auto"` physical monitors stay stationary.
/// - When the anchor has a non-zero offset (e.g. `eDP-1` at `192x720` in `monitors.lua`),
///   Hyprland's `"auto-left"`/`"auto-right"` detaches the virtual monitor at `y = 0` (and starts
///   from `x = 0`, leaving a gap). Compute exact flush coordinates on the anchor's row instead.
fn next_headless_position(existing: &[Monitor], name: &str, logical_width: i32) -> (String, bool) {
    let others: Vec<&Monitor> = existing
        .iter()
        .filter(|m| !m.disabled && m.name != name)
        .collect();
    let Some(anchor) = internal_monitor(existing).filter(|m| m.name != name) else {
        return ("auto-left".into(), true);
    };
    let mut left_count = 0usize;
    let mut right_count = 0usize;
    for m in others.iter().filter(|m| m.name.starts_with(VIRTUAL_PREFIX)) {
        if m.x < anchor.x {
            left_count += 1;
        } else {
            right_count += 1;
        }
    }
    let place_left = left_count <= right_count;

    let anchor_rect = anchor.logical_rect();
    let min_x = others.iter().map(|m| m.x).min().unwrap_or(anchor_rect.x);
    if anchor_rect.y == 0 && (!place_left || min_x <= 0) {
        let pos = if place_left {
            "auto-left"
        } else {
            "auto-right"
        };
        return (pos.into(), place_left);
    }

    let row_rects: Vec<LogicalMonitorRect> = others
        .iter()
        .map(|m| m.logical_rect())
        .filter(|r| r.y < anchor_rect.y + anchor_rect.height && r.y + r.height > anchor_rect.y)
        .collect();
    let row_min_x = row_rects.iter().map(|r| r.x).min().unwrap_or(anchor_rect.x);
    let row_max_x = row_rects
        .iter()
        .map(|r| r.x + r.width)
        .max()
        .unwrap_or(anchor_rect.x + anchor_rect.width);
    if place_left {
        (
            format!("{}x{}", row_min_x - logical_width.max(1), anchor_rect.y),
            true,
        )
    } else {
        let has_auto_row_zero = others
            .iter()
            .any(|m| !m.name.starts_with(VIRTUAL_PREFIX) && m.y == 0);
        if has_auto_row_zero {
            ("auto-right".into(), false)
        } else {
            (format!("{}x{}", row_max_x, anchor_rect.y), false)
        }
    }
}

/// Max physical dimensions for Hyprland headless virtual outputs so PICO Space Pro's post-spawn
/// container resize stays within its initial `2560x1440` placement box (`placementOffset = 64`)
/// and never expands into the neighboring window. For a 4K@2x monitor (16:9) this yields
/// `2560x1440@1.333333` (160/120, exact `1920x1080` logical); for a 3072x1920@2x panel (16:10)
/// this yields `2304x1440@1.5` (180/120, exact `1536x960` logical).
const MAX_HEADLESS_WIDTH: u32 = 2560;
const MAX_HEADLESS_HEIGHT: u32 = 1440;

fn headless_mode_for_monitor(m: &Monitor) -> (u32, u32, f64) {
    let raw_w = (m.width.max(320) as u32) & !1;
    let raw_h = (m.height.max(240) as u32) & !1;
    let raw_s = if m.scale > 0.0 { m.scale } else { 1.0 };
    let cap_w = std::env::var("PICO_HYPRLAND_VIRTUAL_MAX_WIDTH")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(MAX_HEADLESS_WIDTH);
    let cap_h = std::env::var("PICO_HYPRLAND_VIRTUAL_MAX_HEIGHT")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(MAX_HEADLESS_HEIGHT);
    let ratio_w = if cap_w > 0 && raw_w > cap_w {
        f64::from(cap_w) / f64::from(raw_w)
    } else {
        1.0
    };
    let ratio_h = if cap_h > 0 && raw_h > cap_h {
        f64::from(cap_h) / f64::from(raw_h)
    } else {
        1.0
    };
    let ratio = ratio_w.min(ratio_h);
    if ratio >= 1.0 {
        return (raw_w, raw_h, raw_s);
    }
    let w = (((f64::from(raw_w) * ratio).round() as u32) & !1).max(320);
    let h = (((f64::from(raw_h) * ratio).round() as u32) & !1).max(240);
    // Snap to 1/120 increments (Wayland wp_fractional_scale_v1 native grid, e.g. 4/3 = 160/120, 3/2 = 180/120).
    let s = ((raw_s * ratio * 120.0).round() / 120.0).max(1.0);
    let s = (s * 1_000_000.0).round() / 1_000_000.0;
    (w, h, s)
}

/// Create and configure a Hyprland headless virtual output named `name`, matching the internal
/// display's logical size (capped to `MAX_HEADLESS_WIDTH` so Space Pro's `0.85x` resize stays
/// within its `2560x1440` initial placement box). Returns the created monitor and its physical
/// pixel origin `(origin_x, origin_y)` on the settled Hyprland layout.
pub(super) fn create_headless_output(
    name: &str,
    default_width: u32,
    default_height: u32,
    fps: u32,
) -> Result<(Option<Monitor>, (f32, f32), HeadlessOutputSpec)> {
    let _layout_guard = layout_lock().lock().unwrap_or_else(|e| e.into_inner());
    let fps = fps.max(60);
    clear_headless_override(name);
    let mut existing = query_monitors().unwrap_or_default();
    let (width, height, scale) = match internal_monitor(&existing) {
        Some(m) => headless_mode_for_monitor(m),
        None => (default_width, default_height, 1.0),
    };

    // A previous run that crashed may have left this output behind; creating it again fails.
    if existing.iter().any(|m| m.name == name) {
        remove_headless_output_locked(name);
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(30));
            if let Ok(list) = query_monitors() {
                existing = list;
                if !existing.iter().any(|m| m.name == name) {
                    break;
                }
            }
        }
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

    // Place the 1st virtual display flush to the left of the main display to match PICO Space
    // Pro's `slot=1, orientation=Left`, and the 2nd to the right, using `auto-left`/`auto-right`
    // for `(0, 0)` auto monitors and exact flush coordinates when the anchor has a custom offset.
    let mode = format!("{width}x{height}@{fps}");
    let logical_width = (f64::from(width) / scale).round().max(1.0) as i32;
    let (target_pos, placed_left) = next_headless_position(&existing, name, logical_width);
    if let Err(e) = configure_monitor(name, &mode, &target_pos, scale, 0) {
        warn!(output = name, pos = %target_pos, "{e:#}");
    }

    // Poll until Hyprland exposes the new output with the requested mode and scale (avoid reading
    // transient default 1920x1080 before the monitor rule finishes applying).
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut settled_list = Vec::new();
    let mut mon: Option<Monitor> = None;
    loop {
        std::thread::sleep(Duration::from_millis(50));
        if let Ok(list) = query_monitors() {
            let found = list.iter().find(|m| m.name == name).cloned();
            let ready = found.as_ref().is_some_and(|m| {
                m.width == width as i32
                    && m.height == height as i32
                    && (m.scale - scale).abs() < 0.05
            });
            settled_list = list;
            mon = found;
            if ready || Instant::now() >= deadline {
                break;
            }
        } else if Instant::now() >= deadline {
            break;
        }
    }

    let origins = physical_origins(&settled_list);
    let phys_origin = origins.get(name).copied().unwrap_or_else(|| {
        let fallback_x = if placed_left {
            -(width as f32)
        } else {
            width as f32
        };
        (fallback_x, 0.0)
    });
    let spec = HeadlessOutputSpec {
        name: name.to_string(),
        mode,
        position: target_pos,
        scale,
        transform: 0,
    };
    info!(
        output = name,
        target_pos = %spec.position,
        geometry = ?mon.as_ref().map(|m| (m.x, m.y, m.width, m.height, m.scale)),
        physical_origin = ?phys_origin,
        "created Hyprland headless virtual output"
    );
    Ok((mon, phys_origin, spec))
}

/// Remove a previously created Hyprland headless virtual output.
pub(super) fn remove_headless_output(name: &str) {
    let _layout_guard = layout_lock().lock().unwrap_or_else(|e| e.into_inner());
    remove_headless_output_locked(name);
}

fn remove_headless_output_locked(name: &str) {
    clear_headless_override(name);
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

    fn mon(name: &str, x: i32, y: i32, width: i32, height: i32, scale: f64, focused: bool) -> Monitor {
        Monitor {
            name: name.into(),
            width,
            height,
            refresh_rate: 60.0,
            x,
            y,
            scale,
            transform: 0,
            disabled: false,
            focused,
        }
    }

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

    #[test]
    fn hidpi_2x_physical_and_headless_monitors_do_not_overlap() {
        let monitors = vec![
            mon("HDMI-A-1", 0, 0, 3840, 2160, 2.0, true),
            mon("pico-v1", -1920, 0, 3840, 2160, 2.0, false),
            mon("pico-v2", 1920, 0, 3840, 2160, 2.0, false),
        ];
        let origins = physical_origins(&monitors);
        assert_eq!(origins["pico-v1"], (-3840.0, 0.0));
        assert_eq!(origins["HDMI-A-1"], (0.0, 0.0));
        assert_eq!(origins["pico-v2"], (3840.0, 0.0));
        assert_eq!(
            next_headless_position(&monitors[..1], "pico-v1", 1920),
            ("auto-left".into(), true)
        );
        assert_eq!(
            next_headless_position(&monitors[..2], "pico-v2", 1920),
            ("auto-right".into(), false)
        );
        assert_eq!(
            next_headless_position(&monitors, "pico-v3", 1920),
            ("auto-left".into(), true)
        );
        assert_eq!(
            headless_mode_for_monitor(&monitors[0]),
            (2560, 1440, 1.333333)
        );

        // Anchor with explicit offset (e.g. eDP-1 at 192x720) aligns flush on anchor's row.
        let edp = vec![mon("eDP-1", 192, 720, 3072, 1920, 2.0, true)];
        assert_eq!(headless_mode_for_monitor(&edp[0]), (2304, 1440, 1.5));
        assert_eq!(
            next_headless_position(&edp, "pico-v1", 1536),
            ("-1344x720".into(), true)
        );
        let edp_plus_v1 = vec![
            mon("eDP-1", 192, 720, 3072, 1920, 2.0, true),
            mon("pico-v1", -1344, 720, 2304, 1440, 1.5, false),
        ];
        assert_eq!(
            next_headless_position(&edp_plus_v1, "pico-v2", 1536),
            ("1728x720".into(), false)
        );
        let edp_origins = physical_origins(&edp_plus_v1);
        assert_eq!(edp_origins["pico-v1"], (-2304.0, 0.0));
        assert_eq!(edp_origins["eDP-1"], (0.0, 0.0));
    }

    #[test]
    fn mixed_scale_and_reordered_displays_roundtrip_and_sort_left_to_right() {
        let monitors = vec![
            mon("HDMI-A-1", 0, 0, 3840, 2160, 2.0, true),
            mon("pico-v4", -1920, 0, 3840, 2160, 2.0, false),
            mon("pico-v3", 1920, 0, 3840, 2160, 2.0, false),
        ];
        let mut displays = vec![
            DisplayInfo {
                display_id: "1".into(),
                display_name: "HDMI-A-1".into(),
                main_display: true,
                connected: true,
                ..Default::default()
            },
            DisplayInfo {
                display_id: "1003".into(),
                display_name: "pico-v3".into(),
                connected: true,
                ..Default::default()
            },
            DisplayInfo {
                display_id: "1004".into(),
                display_name: "pico-v4".into(),
                connected: true,
                ..Default::default()
            },
        ];
        apply_monitor_snapshot(&monitors, &mut displays);
        let ordered: Vec<(&str, f32)> = displays
            .iter()
            .map(|d| (d.display_name.as_str(), d.origin_x))
            .collect();
        assert_eq!(
            ordered,
            vec![
                ("pico-v4", -3840.0),
                ("HDMI-A-1", 0.0),
                ("pico-v3", 3840.0),
            ]
        );

        // Moving pico-v3 to the left of HDMI-A-1 maps back to logical -1920.
        displays[0].origin_x = 3840.0; // pico-v4 -> right
        displays[2].origin_x = -3840.0; // pico-v3 -> left
        let targets = logical_targets_from_physical(&monitors, &displays);
        assert_eq!(targets["HDMI-A-1"], (0, 0));
        assert_eq!(targets["pico-v3"], (-1920, 0));
        assert_eq!(targets["pico-v4"], (1920, 0));
    }

    #[test]
    fn unchanged_mixed_scale_layout_moves_no_monitor() {
        // 4K@2x above a laptop panel, with a 4/3-scaled virtual display on the left: creating or
        // closing a virtual display sends this layout back unedited.
        let monitors = vec![
            mon("HDMI-A-1", 0, 0, 3840, 2160, 2.0, true),
            mon("eDP-1", 192, 1080, 3072, 1920, 2.0, false),
            mon("pico-v1", -1920, 0, 2560, 1440, 1.333333, false),
        ];
        let mut displays: Vec<DisplayInfo> = monitors
            .iter()
            .map(|m| DisplayInfo {
                display_id: m.name.clone(),
                display_name: m.name.clone(),
                main_display: m.focused,
                connected: true,
                ..Default::default()
            })
            .collect();
        apply_monitor_snapshot(&monitors, &mut displays);
        let targets = logical_targets_from_physical(&monitors, &displays);
        for m in &monitors {
            assert_eq!(targets[&m.name], (m.x, m.y), "{}", m.name);
        }

        // Dragging only the virtual display leaves the physical monitors where they are.
        let v = displays.iter_mut().find(|d| d.display_name == "pico-v1").unwrap();
        v.origin_x = 3840.0;
        let targets = logical_targets_from_physical(&monitors, &displays);
        assert_eq!(targets["HDMI-A-1"], (0, 0));
        assert_eq!(targets["eDP-1"], (192, 1080));
        assert_eq!(targets["pico-v1"], (1920, 0));
    }

    #[test]
    fn config_reloaded_event_and_socket_helpers() {
        assert!(is_config_reloaded_event("configreloaded>>\n"));
        assert!(is_config_reloaded_event("configreloaded>>"));
        assert!(!is_config_reloaded_event("monitoradded>>HDMI-A-1\n"));
        assert!(!is_config_reloaded_event("configreloaded"));
        assert!(!is_config_reloaded_event(""));

        assert_eq!(
            event_socket_path_from(Some("/run/user/1000"), Some("abc_123")),
            Some(PathBuf::from("/run/user/1000/hypr/abc_123/.socket2.sock"))
        );
        assert_eq!(
            event_socket_path_from(None, Some("abc_123")),
            Some(PathBuf::from("/tmp/hypr/abc_123/.socket2.sock"))
        );
        assert_eq!(event_socket_path_from(Some("/run/user/1000"), Some("")), None);

        let mut names = vec!["pico-v10", "pico-v2", "pico-v1"];
        names.sort_by_key(|n| virtual_output_sort_key(n));
        assert_eq!(names, vec!["pico-v1", "pico-v2", "pico-v10"]);
    }

    #[test]
    fn headless_spec_override_records_and_clears() {
        let name = "pico-v999-test";
        clear_headless_override(name);
        assert_eq!(override_for_output(name), None);
        let spec = HeadlessOutputSpec {
            name: name.to_string(),
            mode: "2560x1440@60".to_string(),
            position: "-1920x0".to_string(),
            scale: 1.333333,
            transform: 0,
        };
        record_headless_override(spec.clone());
        assert_eq!(override_for_output(name), Some(spec));
        clear_headless_override(name);
        assert_eq!(override_for_output(name), None);
    }

    #[tokio::test]
    async fn watch_config_reloaded_socket_handles_events_reconnect_and_stop() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        use tokio::net::UnixListener;

        let path = std::env::temp_dir().join(format!(
            "pico-hypr-socket2-test-{}.sock",
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();

        let reloads = Arc::new(AtomicUsize::new(0));
        let notify = Arc::new(tokio::sync::Notify::new());
        let (stop_tx, stop_rx) = watch::channel(false);

        let watcher = tokio::spawn({
            let path = path.clone();
            let reloads = Arc::clone(&reloads);
            let notify = Arc::clone(&notify);
            async move {
                watch_config_reloaded_socket(path, stop_rx, move || {
                    let reloads = Arc::clone(&reloads);
                    let notify = Arc::clone(&notify);
                    async move {
                        reloads.fetch_add(1, Ordering::SeqCst);
                        notify.notify_one();
                    }
                })
                .await;
            }
        });

        // 1st connection: initial connect re-applies in case a reload happened before connect,
        // then unrelated events are ignored and configreloaded>> triggers another re-apply.
        let (mut conn1, _) = listener.accept().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 1);

        conn1
            .write_all(b"workspace>>2\nmonitoradded>>pico-v1\n")
            .await
            .unwrap();
        conn1.write_all(b"configreloaded>>\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 2);

        // Drop connection and verify reconnect re-applies once.
        drop(conn1);
        let (mut conn2, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 3);

        conn2.write_all(b"configreloaded>>\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .unwrap();
        assert_eq!(reloads.load(Ordering::SeqCst), 4);

        let _ = stop_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), watcher)
            .await
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
