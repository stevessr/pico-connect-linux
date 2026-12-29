use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use tracing::info;

use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};

use super::standard_resolutions;

/// X11: apply positions with `xrandr` (`None` if it is unavailable).
pub(in crate::desktop) fn apply_layout_xrandr(physical: &[&DisplayInfo]) -> Option<Result<String>> {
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
            return Some(Ok(crate::tr_fmt!(
                "Synced {} display(s) via xrandr",
                "已通过 xrandr 同步 {} 台显示器",
                physical.len()
            )));
        }
        let err = String::from_utf8_lossy(&out.stderr);
        return Some(Err(anyhow::anyhow!(
            "{}",
            crate::tr_fmt!("xrandr failed: {err}", "xrandr 执行失败: {err}")
        )));
    }

    None
}

/// Return true if DRM connector `name` has PICO HMD EDID manufacturer ID "PIR" (`0x41 0x32`).
/// A dual-mode DP headset should never be exposed as a desktop monitor to stream back into itself.
pub(super) fn is_pico_hmd_connector(name: &str) -> bool {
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

fn is_drm_connector_dir_name(name: &str) -> bool {
    name.starts_with("card") && name.contains('-')
}

fn pico_hmd_connector_needs_enable_in(drm_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(drm_dir) else {
        return false;
    };
    for ent in entries.flatten() {
        let fname = ent.file_name();
        let Some(name) = fname.to_str() else { continue };
        if !is_drm_connector_dir_name(name) {
            continue;
        }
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

/// True if a PICO (`PIR` EDID) DRM connector is physically connected but not driven
/// (sysfs `enabled == disabled`), i.e. KWin keeps it off and the HMD's DP desktop cannot come up.
pub fn pico_hmd_connector_needs_enable() -> bool {
    pico_hmd_connector_needs_enable_in(Path::new("/sys/class/drm"))
}

pub(in crate::desktop) fn detect_via_drm() -> Option<Vec<DisplayInfo>> {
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

pub(in crate::desktop) fn detect_via_xrandr() -> Option<Vec<DisplayInfo>> {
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
    if crate::desktop::wayfire::is_wayfire() {
        // Moving a headless output across the main screen must not change the
        // physical display IDs used by the existing ScreenCast session.
        out.sort_by(|a, b| {
            a.display_name
                .starts_with("HEADLESS-")
                .cmp(&b.display_name.starts_with("HEADLESS-"))
                .then_with(|| a.display_name.cmp(&b.display_name))
        });
    } else {
        out.sort_by(|a, b| {
            a.origin_x
                .total_cmp(&b.origin_x)
                .then_with(|| a.origin_y.total_cmp(&b.origin_y))
        });
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drm_connector_filter_skips_non_connector_entries_and_matches_pico_edid() {
        assert!(is_drm_connector_dir_name("card0-DP-1"));
        assert!(is_drm_connector_dir_name("card1-HDMI-A-1"));
        assert!(!is_drm_connector_dir_name("card0"));
        assert!(!is_drm_connector_dir_name("renderD128"));
        assert!(!is_drm_connector_dir_name("version"));

        let root = std::env::temp_dir().join(format!("pico-drm-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let pico_edid = [0u8, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x41, 0x32];

        // Non-connector entries (even with matching files) must be ignored.
        let card0 = root.join("card0");
        std::fs::create_dir_all(&card0).unwrap();
        std::fs::write(card0.join("status"), "connected\n").unwrap();
        std::fs::write(card0.join("enabled"), "disabled\n").unwrap();
        std::fs::write(card0.join("edid"), pico_edid).unwrap();
        assert!(!pico_hmd_connector_needs_enable_in(&root));

        // Connected + enabled PICO connector does not need enable.
        let dp1 = root.join("card0-DP-1");
        std::fs::create_dir_all(&dp1).unwrap();
        std::fs::write(dp1.join("status"), "connected\n").unwrap();
        std::fs::write(dp1.join("enabled"), "enabled\n").unwrap();
        std::fs::write(dp1.join("edid"), pico_edid).unwrap();
        assert!(!pico_hmd_connector_needs_enable_in(&root));

        // Connected + disabled PICO connector needs enable.
        std::fs::write(dp1.join("enabled"), "disabled\n").unwrap();
        assert!(pico_hmd_connector_needs_enable_in(&root));

        let _ = std::fs::remove_dir_all(&root);
    }
}
