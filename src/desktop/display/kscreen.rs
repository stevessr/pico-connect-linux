use std::collections::HashMap;
use std::process::Command;

use anyhow::{Context, Result};
use tracing::info;

use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};

use super::geometry::{
    LogicalMonitorRect, register_virtual_output, update_virtual_output_rects, virtual_outputs,
};
use super::standard_resolutions;
use super::xrandr_drm::is_pico_hmd_connector;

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
    let mut virtual_rects = HashMap::new();
    for o in kscreen_outputs() {
        if o.enabled {
            rects.insert(o.name, o.rect);
        } else if o.name.starts_with("Virtual-") {
            virtual_rects.insert(o.name, o.rect);
        }
    }
    update_virtual_output_rects(&virtual_rects);
    rects
}

/// The ScreenCast portal's virtual monitors in the layout, by output name. KScreen lists them
/// as connected but disabled, so [`detect_kscreen_logical_rects`] leaves them out. Empty on
/// other backends.
pub fn detect_virtual_output_rects() -> HashMap<String, LogicalMonitorRect> {
    if crate::desktop::backend::primary().name() != "kscreen" {
        return HashMap::new();
    }
    kscreen_outputs()
        .into_iter()
        .filter(|o| o.name.starts_with("Virtual-"))
        .map(|o| (o.name, o.rect))
        .collect()
}

/// Gap between virtual outputs and the rest, so none touches another output.
const VIRTUAL_OUTPUT_GAP: i32 = 64;

/// Record `output` as `register_as`'s compositor output and lay out every virtual display's
/// output in a row right of the other outputs, a gap between each. A barrier on a screen edge
/// that touches another screen is refused by xdg-desktop-portal-kde, and the cursor would cross
/// into the neighbour along the desktop layout, which does not match how the screens float in
/// the headset. Apart, each virtual display gets barriers on all four edges: the cursor only
/// gets there through the headset. All of them each time: when an output appears, KWin puts
/// the others back where its config store last had them for this set of outputs. Returns the
/// output's rect (`None`: not on KDE, or the output is unknown).
pub fn isolate_virtual_output(output: &str, register_as: &str) -> Option<LogicalMonitorRect> {
    if crate::desktop::backend::primary().name() != "kscreen" {
        return None;
    }
    let current = kscreen_outputs()
        .into_iter()
        .find(|o| o.name == output)?
        .rect;
    register_virtual_output(register_as, Some((output.to_string(), current)));
    arrange_virtual_outputs();
    virtual_outputs()
        .lock()
        .unwrap()
        .get(register_as)
        .map(|(_, r)| *r)
}

/// Lay the registered virtual outputs out again (see [`isolate_virtual_output`]), e.g. after
/// KWin resized one to its stream's size. Only moves outputs that are out of place.
pub fn arrange_virtual_outputs() {
    if crate::desktop::backend::primary().name() != "kscreen"
        || virtual_outputs().lock().unwrap().is_empty()
    {
        return;
    }
    let outputs = kscreen_outputs();
    let mut registry = virtual_outputs().lock().unwrap();
    let ours: std::collections::HashSet<String> =
        registry.values().map(|(name, _)| name.clone()).collect();
    let mut x = outputs
        .iter()
        .filter(|o| !ours.contains(&o.name))
        .map(|o| o.rect.x + o.rect.width)
        .max()
        .unwrap_or(0)
        + VIRTUAL_OUTPUT_GAP;
    let mut virt: Vec<&KscreenOutput> = outputs.iter().filter(|o| ours.contains(&o.name)).collect();
    virt.sort_by_key(|o| (o.rect.x, o.rect.y));
    let mut args = Vec::new();
    for o in virt {
        let rect = LogicalMonitorRect { x, y: 0, ..o.rect };
        x += rect.width + VIRTUAL_OUTPUT_GAP;
        if rect != o.rect {
            // By id: output names contain dots, which kscreen-doctor's syntax splits on.
            args.push(format!("output.{}.position.{},{}", o.id, rect.x, rect.y));
        }
        // Recorded before the move: the InputCapture zones change as soon as KWin applies
        // it, and the barriers rebuilt then must already know the new rects.
        for (name, r) in registry.values_mut() {
            if *name == o.name {
                *r = rect;
            }
        }
    }
    drop(registry);
    if !args.is_empty() {
        match Command::new("kscreen-doctor").args(&args).output() {
            Ok(out) if out.status.success() => info!(?args, "laid virtual outputs out apart"),
            res => tracing::warn!(?args, ?res, "could not move virtual outputs"),
        }
    }
}

struct KscreenOutput {
    id: String,
    name: String,
    enabled: bool,
    rect: LogicalMonitorRect,
}

/// Every connected output in KScreen's layout.
fn kscreen_outputs() -> Vec<KscreenOutput> {
    let mut rects = Vec::new();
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
        if !connected {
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
        rects.push(KscreenOutput {
            id: o.get("id").map(|v| v.to_string()).unwrap_or_default(),
            name: name.to_string(),
            enabled,
            rect: LogicalMonitorRect {
                x,
                y,
                width: (phys_w / scale).round().max(1.0) as i32,
                height: (phys_h / scale).round().max(1.0) as i32,
            },
        });
    }
    rects
}

/// KDE Plasma 6: apply logical positions with `kscreen-doctor` (`None` if it is unavailable).
pub(in crate::desktop) fn apply_layout_kscreen(physical: &[&DisplayInfo]) -> Option<Result<String>> {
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
            return Some(Ok(crate::tr_fmt!(
                "Synced {} display(s) via kscreen-doctor",
                "已通过 kscreen-doctor 同步 {} 台显示器",
                physical.len()
            )));
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            return Some(Err(anyhow::anyhow!(
                "{}",
                crate::tr_fmt!("kscreen-doctor failed: {err}", "kscreen-doctor 执行失败: {err}")
            )));
        }
    }

    None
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

pub(in crate::desktop) fn detect_via_kscreen() -> Option<Vec<DisplayInfo>> {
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
