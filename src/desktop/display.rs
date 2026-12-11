//! Linux monitor detection and layout synchronization.
//!
//! The public entry points dispatch through the session's [`super::backend`] chain (niri IPC on
//! niri; KScreen → XRandR → DRM elsewhere). This file holds the KScreen / XRandR / DRM
//! implementations those backends use.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{OnceLock, RwLock};

use anyhow::{Context, Result};
use tracing::info;

use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};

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

/// Exact logical geometry of a physical monitor in the Wayland compositor coordinate space
/// (matching KDE `kscreen-doctor -j` `pos` and `size / scale`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalMonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Query KDE Plasma 6 logical monitor rectangles keyed by output `name` (e.g. `"HDMI-A-1"`, `"DP-4"`).
/// Used to match `xdg-desktop-portal-kde` stream positions and to crop individual monitors
/// out of a combined workspace ScreenCast stream.
/// KWin's transform of output `name` in the names `panel_position` takes (`Normal`, `90`,
/// `180`, `270`), from `kscreen-doctor -j` `rotation` (1 none, 2 left, 4 inverted, 8 right).
pub fn kscreen_output_transform(name: &str) -> Option<String> {
    let output = Command::new("kscreen-doctor").arg("-j").output().ok()?;
    let root: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let o = root
        .get("outputs")?
        .as_array()?
        .iter()
        .find(|o| o.get("name").and_then(|v| v.as_str()) == Some(name))?;
    kscreen_rotation_transform(o.get("rotation")?.as_u64()?).map(str::to_string)
}

fn kscreen_rotation_transform(rotation: u64) -> Option<&'static str> {
    Some(match rotation {
        1 => "Normal",
        2 => "90",
        4 => "180",
        8 => "270",
        _ => return None,
    })
}

pub fn detect_kscreen_logical_rects() -> HashMap<String, LogicalMonitorRect> {
    let mut rects = HashMap::new();
    let Ok(output) = Command::new("kscreen-doctor").arg("-j").output() else {
        return rects;
    };
    if !output.status.success() {
        return rects;
    }
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return rects;
    };
    let Some(outputs) = root.get("outputs").and_then(|v| v.as_array()) else {
        return rects;
    };
    for o in outputs {
        let connected = o
            .get("connected")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let enabled = o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        if !connected || !enabled {
            continue;
        }
        let Some(name) = o.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let x = o
            .get("pos")
            .and_then(|p| p.get("x"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .round() as i32;
        let y = o
            .get("pos")
            .and_then(|p| p.get("y"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .round() as i32;
        let phys_w = o
            .get("size")
            .and_then(|s| s.get("width"))
            .and_then(|v| v.as_f64())
            .unwrap_or(1920.0);
        let phys_h = o
            .get("size")
            .and_then(|s| s.get("height"))
            .and_then(|v| v.as_f64())
            .unwrap_or(1080.0);
        let scale = o
            .get("scale")
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0)
            .max(0.25);
        rects.insert(
            name.to_string(),
            LogicalMonitorRect {
                x,
                y,
                width: (phys_w / scale).round().max(1.0) as i32,
                height: (phys_h / scale).round().max(1.0) as i32,
            },
        );
    }
    rects
}

/// Compositor-native logical coordinates (portal stream matching and input mapping).
pub fn detect_logical_rects() -> HashMap<String, LogicalMonitorRect> {
    super::backend::primary().logical_rects()
}

/// Last layout a [`detect_logical_rects`] query returned, and a counter bumped on every update.
fn layout_cache() -> &'static std::sync::Mutex<HashMap<String, LogicalMonitorRect>> {
    static LAST: std::sync::OnceLock<std::sync::Mutex<HashMap<String, LogicalMonitorRect>>> =
        std::sync::OnceLock::new();
    LAST.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}
static LAYOUT_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAYOUT_REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn store_layout(rects: &HashMap<String, LogicalMonitorRect>) {
    if let Ok(mut g) = layout_cache().lock() {
        *g = rects.clone();
    }
    LAYOUT_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

/// The cached layout and its generation (see [`request_logical_rects_refresh`]).
pub fn cached_logical_rects() -> (u64, HashMap<String, LogicalMonitorRect>) {
    let gen_ = LAYOUT_GEN.load(std::sync::atomic::Ordering::Acquire);
    let rects = layout_cache().lock().map(|g| g.clone()).unwrap_or_default();
    (gen_, rects)
}

/// Query the layout in the background (at most one query at a time); the result lands in the
/// cache and bumps its generation.
pub fn request_logical_rects_refresh() {
    use std::sync::atomic::Ordering;
    if LAYOUT_REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(|| {
        store_layout(&detect_logical_rects());
        LAYOUT_REFRESHING.store(false, Ordering::Release);
    });
}

/// [`detect_logical_rects`] for latency-sensitive callers (the session event loop): give up
/// after `timeout` and return the last known layout. `kscreen-doctor` can block for seconds
/// while a DP hotplug (e.g. the HMD switching modes) is in progress; a query that times out
/// still updates the cache when it finishes.
pub fn detect_logical_rects_bounded(
    timeout: std::time::Duration,
) -> HashMap<String, LogicalMonitorRect> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rects = detect_logical_rects();
        store_layout(&rects);
        let _ = tx.send(rects);
    });
    match rx.recv_timeout(timeout) {
        Ok(rects) => rects,
        Err(_) => {
            tracing::warn!(
                ?timeout,
                "{}",
                crate::i18n::tr(
                    "logical monitor layout query timed out; using the last known layout",
                    "逻辑显示器布局查询超时；继续使用上次已知布局",
                )
            );
            cached_logical_rects().1
        }
    }
}

pub fn detect_displays() -> Vec<DisplayInfo> {
    let override_name = primary_display();
    for backend in super::backend::chain() {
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

/// Apply display `origin_x`/`origin_y` coordinates back to the Linux desktop (niri IPC,
/// `kscreen-doctor` on KDE Plasma, `xrandr` on X11 — first backend that can).
pub fn apply_os_display_layout(displays: &[DisplayInfo]) -> Result<String> {
    let on_niri = super::niri::active();
    let physical: Vec<&DisplayInfo> = displays
        .iter()
        .filter(|d| {
            d.connected
                && (d.display_type != DisplayType::KDisplayTypePicoVirtual as i32
                    || (on_niri && d.display_name.starts_with("Virtual-")))
        })
        .collect();
    if physical.is_empty() {
        return Ok("No physical displays available to apply layout".to_string());
    }
    for backend in super::backend::chain() {
        if let Some(res) = backend.apply_layout(&physical) {
            return res;
        }
    }
    Err(anyhow::anyhow!(
        "Neither kscreen-doctor nor xrandr found; cannot apply OS display layout"
    ))
}

/// Change a display output's resolution on the active desktop compositor/display server.
pub fn set_os_display_resolution(
    output_name: &str,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<()> {
    if super::niri::active() {
        return super::niri::set_output_resolution(output_name, width, height, fps);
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
        "Cannot change resolution of output {output_name} to {width}x{height} on this desktop"
    ))
}

/// KDE Plasma 6: apply logical positions with `kscreen-doctor` (`None` if it is unavailable).
pub(super) fn apply_layout_kscreen(physical: &[&DisplayInfo]) -> Option<Result<String>> {
    // Try KDE Plasma 6 `kscreen-doctor` first
    if let Ok(json_out) = Command::new("kscreen-doctor").arg("-j").output()
        && json_out.status.success()
    {
        // Read current per-output scale factors so physical `origin_x/y` converts cleanly
        // back to KDE's logical coordinate space (normalized so min_x == 0, min_y == 0).
        let mut ref_scale = 1.0_f64;
        if let Ok(root) = serde_json::from_slice::<serde_json::Value>(&json_out.stdout)
            && let Some(outputs) = root.get("outputs").and_then(|v| v.as_array())
        {
            let main_name = physical
                .iter()
                .find(|d| d.main_display)
                .map(|d| d.display_name.as_str());
            for o in outputs {
                if o.get("name").and_then(|v| v.as_str()) == main_name {
                    if let Some(s) = o.get("scale").and_then(|v| v.as_f64()) {
                        ref_scale = s.max(0.25);
                    }
                    break;
                }
            }
        }
        let logical_positions: Vec<(&str, i32, i32)> = physical
            .iter()
            .map(|d| {
                let output_name = d
                    .display_id
                    .strip_prefix("kscreen-")
                    .or_else(|| d.display_id.strip_prefix("x11-"))
                    .unwrap_or(&d.display_name);
                let lx = (d.origin_x as f64 / ref_scale).round() as i32;
                let ly = (d.origin_y as f64 / ref_scale).round() as i32;
                (output_name, lx, ly)
            })
            .collect();
        let min_x = logical_positions
            .iter()
            .map(|(_, x, _)| *x)
            .min()
            .unwrap_or(0);
        let min_y = logical_positions
            .iter()
            .map(|(_, _, y)| *y)
            .min()
            .unwrap_or(0);
        let mut args: Vec<String> = Vec::new();
        for (output_name, lx, ly) in logical_positions {
            args.push(format!(
                "output.{output_name}.position.{},{}",
                lx - min_x,
                ly - min_y
            ));
        }
        let out = match Command::new("kscreen-doctor")
            .args(&args)
            .output()
            .context("running kscreen-doctor")
        {
            Ok(o) => o,
            Err(e) => return Some(Err(e)),
        };
        if out.status.success() {
            info!(args = ?args, "{}", crate::i18n::tr("applied display layout via kscreen-doctor", "已通过 kscreen-doctor 应用显示器布局"));
            return Some(Ok(format!(
                "Synced {} display(s) via kscreen-doctor",
                physical.len()
            )));
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            return Some(Err(anyhow::anyhow!("kscreen-doctor failed: {err}")));
        }
    }

    None
}

/// X11: apply positions with `xrandr` (`None` if it is unavailable).
pub(super) fn apply_layout_xrandr(physical: &[&DisplayInfo]) -> Option<Result<String>> {
    // Fallback to X11 `xrandr`
    if Command::new("xrandr").arg("--version").output().is_ok() {
        let mut args: Vec<String> = Vec::new();
        for d in physical {
            let output_name = d
                .display_id
                .strip_prefix("x11-")
                .or_else(|| d.display_id.strip_prefix("kscreen-"))
                .unwrap_or(&d.display_name);
            args.push("--output".to_string());
            args.push(output_name.to_string());
            args.push("--pos".to_string());
            args.push(format!(
                "{}x{}",
                d.origin_x.round() as i32,
                d.origin_y.round() as i32
            ));
        }
        let out = match Command::new("xrandr")
            .args(&args)
            .output()
            .context("running xrandr")
        {
            Ok(o) => o,
            Err(e) => return Some(Err(e)),
        };
        if out.status.success() {
            info!(args = ?args, "{}", crate::i18n::tr("applied display layout via xrandr", "已通过 xrandr 应用显示器布局"));
            return Some(Ok(format!(
                "Synced {} display(s) via xrandr",
                physical.len()
            )));
        }
        let err = String::from_utf8_lossy(&out.stderr);
        return Some(Err(anyhow::anyhow!("xrandr failed: {err}")));
    }

    None
}

/// Return true if DRM connector `name` has PICO HMD EDID manufacturer ID "PIR" (`0x41 0x32`).
/// A dual-mode DP headset should never be exposed as a desktop monitor to stream back into itself.
fn is_pico_hmd_connector(name: &str) -> bool {
    let suffix = format!("-{name}");
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return false;
    };
    for ent in entries.flatten() {
        let fname = ent.file_name();
        let Some(s) = fname.to_str() else { continue };
        if !s.starts_with("card") || !s.ends_with(&suffix) {
            continue;
        }
        if let Ok(edid) = std::fs::read(ent.path().join("edid"))
            && edid.len() >= 10
            && edid[8] == 0x41
            && edid[9] == 0x32
        {
            return true;
        }
    }
    false
}

/// True if a PICO (`PIR` EDID) DRM connector is physically connected but not driven
/// (sysfs `enabled == disabled`), i.e. KWin keeps it off and the HMD's DP desktop cannot come up.
pub fn pico_hmd_connector_needs_enable() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return false;
    };
    for ent in entries.flatten() {
        let path = ent.path();
        let read = |f: &str| std::fs::read_to_string(path.join(f)).unwrap_or_default();
        if read("status").trim() != "connected" || read("enabled").trim() != "disabled" {
            continue;
        }
        if let Ok(edid) = std::fs::read(path.join("edid"))
            && edid.len() >= 10
            && edid[8] == 0x41
            && edid[9] == 0x32
        {
            return true;
        }
    }
    false
}

/// Enable or disable every connected KDE output whose DRM connector carries the PICO `PIR` EDID.
///
/// Disabling hands the DP input over to the SteamVR driver: the patched KWin only offers a
/// dual-mode HMD connector through `wp_drm_lease_v1` while it is disabled, and the HMD only
/// accepts a DP-VR session once the driver drives it with the 5176x2804 DP-VR timing (the
/// official service does the same via `ApplyLocalDpModeToDirectMode`). Enabling returns the
/// connector to DP desktop mode. `cancel` is checked right before switching (the JSON query can
/// take a while), and nothing changes if it returns true. Returns the output names that changed.
pub fn set_pico_hmd_outputs_enabled(
    enable: bool,
    cancel: impl Fn() -> bool,
) -> Result<Vec<String>> {
    let out = Command::new("kscreen-doctor")
        .arg("-j")
        .output()
        .context("running kscreen-doctor -j")?;
    if !out.status.success() {
        return Err(anyhow::anyhow!(
            "kscreen-doctor -j failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let root: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("parsing kscreen-doctor -j")?;
    let mut changed = Vec::new();
    let mut args = Vec::new();
    for o in root
        .get("outputs")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or_default()
    {
        let Some(name) = o.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let connected = o
            .get("connected")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let enabled = o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        if !connected || enabled == enable || !is_pico_hmd_connector(name) {
            continue;
        }
        let action = if enable { "enable" } else { "disable" };
        args.push(format!("output.{name}.{action}"));
        changed.push(name.to_string());
    }
    if args.is_empty() || cancel() {
        return Ok(Vec::new());
    }
    let res = Command::new("kscreen-doctor")
        .args(&args)
        .output()
        .context("running kscreen-doctor")?;
    if !res.status.success() {
        return Err(anyhow::anyhow!(
            "kscreen-doctor {args:?} failed: {}",
            String::from_utf8_lossy(&res.stderr)
        ));
    }
    info!(args = ?args, "{}", crate::i18n::tr("switched PICO HMD DP output(s) via kscreen-doctor", "已通过 kscreen-doctor 切换 PICO 头显 DP 输出"));
    Ok(changed)
}

pub(super) fn detect_via_kscreen() -> Option<Vec<DisplayInfo>> {
    let output = Command::new("kscreen-doctor").arg("-j").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let root: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let outputs = root.get("outputs")?.as_array()?;

    let mut out = Vec::new();
    let mut output_scales: Vec<f64> = Vec::new();
    let mut has_primary = false;
    for (idx, o) in outputs.iter().enumerate() {
        let connected = o
            .get("connected")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let enabled = o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        if !connected || !enabled {
            continue;
        }
        let numeric_id = o
            .get("id")
            .and_then(|v| v.as_u64())
            .unwrap_or((idx + 1) as u64);
        let name = o.get("name").and_then(|v| v.as_str())?.to_string();
        if is_pico_hmd_connector(&name) {
            continue;
        }
        let pos_x = o
            .get("pos")
            .and_then(|p| p.get("x"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0) as f32;
        let pos_y = o
            .get("pos")
            .and_then(|p| p.get("y"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0) as f32;
        let width = o
            .get("size")
            .and_then(|s| s.get("width"))
            .and_then(|v| v.as_f64())
            .unwrap_or(1920.0) as f32;
        let height = o
            .get("size")
            .and_then(|s| s.get("height"))
            .and_then(|v| v.as_f64())
            .unwrap_or(1080.0) as f32;
        let scale = o
            .get("scale")
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0)
            .max(0.25);
        let priority = o.get("priority").and_then(|v| v.as_i64()).unwrap_or(99);
        let cur_mode_id = o
            .get("currentModeId")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let mut refresh_hz = 60.0f64;
        if let Some(modes) = o.get("modes").and_then(|m| m.as_array()) {
            for m in modes {
                if m.get("id").and_then(|v| v.as_str()) == Some(cur_mode_id) {
                    if let Some(rr) = m.get("refreshRate").and_then(|v| v.as_f64()) {
                        refresh_hz = rr;
                    }
                    break;
                }
            }
        }

        let is_primary = priority == 1 && !has_primary;
        if is_primary {
            has_primary = true;
        }

        output_scales.push(scale);
        out.push(DisplayInfo {
            // Official PICO Connect requires numeric string IDs (e.g. "1", "2") because HMD
            // parses `display_id` as an integer (`cursor_screen_object_id: uint64`).
            display_id: numeric_id.to_string(),
            display_type: DisplayType::KDisplayTypePhysical as i32,
            display_name: name,
            refresh_rate_khz: (refresh_hz * 1000.0).round() as i32,
            main_display: is_primary,
            connected: true,
            capturable: Some(true),
            origin_x: pos_x,
            origin_y: pos_y,
            current_resolution: Some(Resolution {
                width,
                height,
                // PICO headset multiplies `width/height * scale` to compute `capture_resolution`
                // and display footprint! Since `width/height` are already physical pixels
                // (matching Windows `DEVMODE`), advertise `scale = 1.0` so 4K is not doubled to 8K.
                scale: 1.0,
            }),
            resolution_list: standard_resolutions(width, height),
            rotation_clockwise_degree: 0,
        });
    }
    if !has_primary && let Some(first) = out.first_mut() {
        first.main_display = true;
    }

    // KDE `kscreen-doctor -j` reports `pos` in LOGICAL pixels (divided by `scale`) while `size`
    // is in PHYSICAL pixels. Official PICO Connect (Windows `DEVMODE.dmPosition`) expects
    // non-overlapping PHYSICAL pixel coordinates anchored with `main_display` at `(0, 0)`.
    if let Some((main_idx, main)) = out.iter().enumerate().find(|(_, d)| d.main_display) {
        let ref_x = main.origin_x as f64;
        let ref_y = main.origin_y as f64;
        let ref_scale = output_scales.get(main_idx).copied().unwrap_or(1.0);
        for d in &mut out {
            d.origin_x = (((d.origin_x as f64) - ref_x) * ref_scale).round() as f32;
            d.origin_y = (((d.origin_y as f64) - ref_y) * ref_scale).round() as f32;
        }
    }

    // Order left-to-right (ascending origin_x, then origin_y) and assign sequential numeric IDs
    out.sort_by(|a, b| {
        a.origin_x
            .total_cmp(&b.origin_x)
            .then_with(|| a.origin_y.total_cmp(&b.origin_y))
    });
    for (idx, d) in out.iter_mut().enumerate() {
        d.display_id = (idx + 1).to_string();
    }

    if let Some(edp_idx) = out
        .iter()
        .position(|d| d.display_name.to_ascii_lowercase().contains("edp"))
    {
        let (ax, ay) = (out[edp_idx].origin_x, out[edp_idx].origin_y);
        for (i, d) in out.iter_mut().enumerate() {
            d.main_display = i == edp_idx;
            d.origin_x -= ax;
            d.origin_y -= ay;
        }
    }

    Some(out)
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

pub(super) fn detect_via_drm() -> Option<Vec<DisplayInfo>> {
    let drm = Path::new("/sys/class/drm");
    let entries = fs::read_dir(drm).ok()?;
    let mut out = Vec::new();
    let mut origin_x = 0.0f32;

    let mut connectors: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("card") && name.contains('-') {
                Some((name, e.path()))
            } else {
                None
            }
        })
        .collect();
    connectors.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in connectors {
        let status = fs::read_to_string(path.join("status")).unwrap_or_default();
        if status.trim() != "connected" {
            continue;
        }
        let modes = fs::read_to_string(path.join("modes")).unwrap_or_default();
        let (w, h) = modes
            .lines()
            .next()
            .and_then(|line| {
                let line = line.trim().trim_end_matches('i').trim_end_matches('p');
                let (ws, hs) = line.split_once('x')?;
                Some((ws.parse::<f32>().ok()?, hs.parse::<f32>().ok()?))
            })
            .unwrap_or((1920.0, 1080.0));

        let idx = out.len();
        out.push(DisplayInfo {
            display_id: (idx + 1).to_string(),
            display_type: DisplayType::KDisplayTypePhysical as i32,
            display_name: format!("Monitor {} ({})", idx + 1, name),
            refresh_rate_khz: 60_000,
            main_display: idx == 0,
            connected: true,
            capturable: Some(true),
            origin_x,
            origin_y: 0.0,
            current_resolution: Some(Resolution {
                width: w,
                height: h,
                scale: 1.0,
            }),
            resolution_list: standard_resolutions(w, h),
            rotation_clockwise_degree: 0,
        });
        origin_x += w;
    }

    if let Some(edp_idx) = out
        .iter()
        .position(|d| d.display_name.to_ascii_lowercase().contains("edp"))
    {
        let (ax, ay) = (out[edp_idx].origin_x, out[edp_idx].origin_y);
        for (i, d) in out.iter_mut().enumerate() {
            d.main_display = i == edp_idx;
            d.origin_x -= ax;
            d.origin_y -= ay;
        }
    }

    Some(out)
}

pub(super) fn detect_via_xrandr() -> Option<Vec<DisplayInfo>> {
    let output = Command::new("xrandr").arg("--current").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut out = Vec::new();
    for line in text.lines() {
        if line.contains(" connected") {
            let name = line.split_whitespace().next()?.to_string();
            let main_display = line.contains(" primary ");
            let (mut w, mut h, mut x, mut y) = (1920.0f32, 1080.0f32, 0.0f32, 0.0f32);
            for tok in line.split_whitespace() {
                if let Some((dim, off)) = tok.split_once('+')
                    && let (Some((ws, hs)), Some((xs, ys))) =
                        (dim.split_once('x'), off.split_once('+'))
                    && let (Ok(wv), Ok(hv), Ok(xv), Ok(yv)) = (
                        ws.parse::<f32>(),
                        hs.parse::<f32>(),
                        xs.parse::<f32>(),
                        ys.parse::<f32>(),
                    )
                {
                    w = wv;
                    h = hv;
                    x = xv;
                    y = yv;
                    break;
                }
            }
            let idx = out.len();
            out.push(DisplayInfo {
                display_id: (idx + 1).to_string(),
                display_type: DisplayType::KDisplayTypePhysical as i32,
                display_name: name,
                refresh_rate_khz: 60_000,
                main_display: main_display || out.is_empty(),
                connected: true,
                capturable: Some(true),
                origin_x: x,
                origin_y: y,
                current_resolution: Some(Resolution {
                    width: w,
                    height: h,
                    scale: 1.0,
                }),
                resolution_list: standard_resolutions(w, h),
                rotation_clockwise_degree: 0,
            });
        }
    }
    out.sort_by(|a, b| {
        a.origin_x
            .total_cmp(&b.origin_x)
            .then_with(|| a.origin_y.total_cmp(&b.origin_y))
    });
    for (idx, d) in out.iter_mut().enumerate() {
        d.display_id = (idx + 1).to_string();
    }
    if let Some(edp_idx) = out
        .iter()
        .position(|d| d.display_name.to_ascii_lowercase().contains("edp"))
    {
        let (ax, ay) = (out[edp_idx].origin_x, out[edp_idx].origin_y);
        for (i, d) in out.iter_mut().enumerate() {
            d.main_display = i == edp_idx;
            d.origin_x -= ax;
            d.origin_y -= ay;
        }
    }

    Some(out)
}
