use std::{collections::HashMap, process::Command};

use anyhow::{Context, Result, ensure};

use super::ipc::{
    ipc_request_via_socket, niri_socket_path, parse_ipc_casts_reply, try_ipc_output_action,
};
use super::layout::Layout;

/// Newer niri versions expose the exact monitor for each portal PipeWire node.
/// Older versions may lack "casts" or "pw_node_id"; portal positions still work.
pub(in crate::desktop) fn cast_outputs() -> HashMap<u32, String> {
    if let Some(sock) = niri_socket_path() {
        match ipc_request_via_socket(&sock, b"\"Casts\"\n")
            .and_then(|line| parse_ipc_casts_reply(&line))
        {
            Ok(map) => return map,
            Err(err) => {
                tracing::debug!(%err, "NIRI_SOCKET Casts query failed; falling back to niri msg casts");
            }
        }
    }
    let Ok(out) = Command::new("niri")
        .args(["msg", "--json", "casts"])
        .output()
    else {
        return HashMap::new();
    };
    if !out.status.success() {
        return HashMap::new();
    }
    parse_cast_outputs(&out.stdout)
}

/// List all `Virtual-*` outputs known to niri as `(name, is_enabled)`.
pub(in crate::desktop) fn list_virtual_outputs() -> Vec<(String, bool)> {
    let Ok(layout) = Layout::query() else {
        return Vec::new();
    };
    layout
        .outputs
        .iter()
        .filter(|(name, _)| name.starts_with("Virtual-"))
        .map(|(name, o)| (name.clone(), o.logical.is_some()))
        .collect()
}

/// Describe all `Virtual-*` outputs in niri as `(name, Option<(width, height, refresh_mhz, x, y)>)`.
pub(in crate::desktop) fn virtual_output_summaries()
-> Result<Vec<(String, Option<(u32, u32, i32, i32, i32)>)>> {
    let layout = Layout::query()?;
    Ok(layout
        .outputs
        .iter()
        .filter(|(name, _)| name.starts_with("Virtual-"))
        .map(|(name, o)| {
            let active = o.logical.as_ref().and_then(|l| {
                let m = o.modes.get(o.current_mode?)?;
                let (w, h) = l.pixels(m);
                Some((w, h, m.refresh_rate, l.x, l.y))
            });
            (name.clone(), active)
        })
        .collect())
}

fn drm_virtual_output_connected_in(drm_dir: &std::path::Path, name: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(drm_dir) else {
        return true;
    };
    let suffix = format!("-{name}");
    entries.flatten().any(|entry| {
        let fname = entry.file_name();
        let Some(fname) = fname.to_str() else {
            return false;
        };
        if !fname.ends_with(&suffix) {
            return false;
        }
        std::fs::read_to_string(entry.path().join("status"))
            .is_ok_and(|s| s.trim() == "connected")
    })
}

fn drm_virtual_output_connected(name: &str) -> bool {
    drm_virtual_output_connected_in(std::path::Path::new("/sys/class/drm"), name)
}

/// Find an available `Virtual-*` output in niri (e.g. from `vkms`), preferring inactive ones
/// first and falling back to an unmanaged enabled `Virtual-*` output.
/// Ignores orphaned outputs that have no connected `/sys/class/drm/card*-Virtual-*` connector.
pub(in crate::desktop) fn find_available_virtual_output(exclude: &[String]) -> Option<String> {
    let layout = Layout::query().ok()?;
    layout
        .outputs
        .iter()
        .find(|(name, o)| {
            name.starts_with("Virtual-")
                && o.logical.is_none()
                && !exclude.iter().any(|e| e == *name)
                && drm_virtual_output_connected(name)
        })
        .or_else(|| {
            layout.outputs.iter().find(|(name, _)| {
                name.starts_with("Virtual-")
                    && !exclude.iter().any(|e| e == *name)
                    && drm_virtual_output_connected(name)
            })
        })
        .map(|(name, _)| name.clone())
}

fn matching_standard_mode_refresh(
    modes: &[super::layout::Mode],
    width: u32,
    height: u32,
    fps: u32,
) -> Option<f64> {
    let target_mhz = i32::try_from(fps).ok()?.saturating_mul(1000);
    modes
        .iter()
        .filter(|m| {
            m.width == width
                && m.height == height
                && m.refresh_rate > 0
                && (m.refresh_rate - target_mhz).abs() <= 500
        })
        .min_by_key(|m| (m.refresh_rate - target_mhz).abs())
        .map(|m| f64::from(m.refresh_rate) / 1000.0)
}

/// Set the mode/resolution of a niri output via `NIRI_SOCKET` IPC (falling back to `niri msg`).
/// For `Virtual-*` outputs, prefers a matching built-in mode first (e.g. `1920x1080@60.000`)
/// and falls back to `custom-mode` for arbitrary resolutions/rates, then `mode`. For physical
/// outputs, uses `mode` directly.
pub(in crate::desktop) fn set_output_resolution(
    name: &str,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<()> {
    ensure!(
        width >= 320 && height >= 240,
        "invalid output resolution {width}x{height}"
    );
    let mode_arg = format!("{width}x{height}");
    let mode_action = serde_json::json!({
        "Mode": { "mode": { "Specific": { "width": width, "height": height, "refresh": serde_json::Value::Null } } }
    });
    if name.starts_with("Virtual-") {
        let fps = fps.max(60);
        let standard_refresh = Layout::query().ok().and_then(|l| {
            matching_standard_mode_refresh(&l.outputs.get(name)?.modes, width, height, fps)
        });
        if let Some(exact_hz) = standard_refresh {
            let exact_action = serde_json::json!({
                "Mode": { "mode": { "Specific": { "width": width, "height": height, "refresh": exact_hz } } }
            });
            if try_ipc_output_action(name, exact_action) {
                return Ok(());
            }
            let exact_arg = format!("{width}x{height}@{exact_hz:.3}");
            if let Ok(exact_out) = Command::new("niri")
                .args(["msg", "output", name, "mode", &exact_arg])
                .output()
                && exact_out.status.success()
            {
                return Ok(());
            }
        }
        let custom_action = serde_json::json!({
            "CustomMode": { "mode": { "width": width, "height": height, "refresh": f64::from(fps) } }
        });
        if try_ipc_output_action(name, custom_action) {
            return Ok(());
        }
        let custom = format!("{width}x{height}@{fps}.000");
        let custom_out = Command::new("niri")
            .args(["msg", "output", name, "custom-mode", &custom])
            .output()
            .with_context(|| format!("running niri msg output {name} custom-mode {custom}"))?;
        if custom_out.status.success() {
            return Ok(());
        }
        // Only fall back to resolution-only Mode if CustomMode failed via both IPC and CLI,
        // because niri replies Applied while falling back to the preferred mode (e.g. 1024x768)
        // when the requested resolution is not in the built-in mode list.
        if try_ipc_output_action(name, mode_action) {
            return Ok(());
        }
        let fb_out = Command::new("niri")
            .args(["msg", "output", name, "mode", &mode_arg])
            .output()
            .with_context(|| format!("running niri msg output {name} mode {mode_arg}"))?;
        ensure!(
            fb_out.status.success(),
            "niri output {name} custom-mode ({}) and mode ({}) failed",
            String::from_utf8_lossy(&custom_out.stderr).trim(),
            String::from_utf8_lossy(&fb_out.stderr).trim(),
        );
        return Ok(());
    }

    if try_ipc_output_action(name, mode_action) {
        return Ok(());
    }
    let out = Command::new("niri")
        .args(["msg", "output", name, "mode", &mode_arg])
        .output()
        .with_context(|| format!("running niri msg output {name} mode {mode_arg}"))?;
    ensure!(
        out.status.success(),
        "niri output {name} mode {mode_arg}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// Enable or disable a `Virtual-*` output in niri via `NIRI_SOCKET` IPC (falling back to `niri msg`).
pub(in crate::desktop) fn set_virtual_output_enabled(
    name: &str,
    enable: bool,
    width: u32,
    height: u32,
    fps: u32,
    pos: Option<(i32, i32)>,
) -> Result<()> {
    let (action, ipc_action) = if enable {
        ("on", serde_json::json!("On"))
    } else {
        ("off", serde_json::json!("Off"))
    };
    if !try_ipc_output_action(name, ipc_action) {
        let out = Command::new("niri")
            .args(["msg", "output", name, action])
            .output()
            .with_context(|| format!("running niri msg output {name} {action}"))?;
        ensure!(
            out.status.success(),
            "niri output {name} {action}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    if enable
        && width > 0
        && height > 0
        && let Err(e) = set_output_resolution(name, width, height, fps)
    {
        tracing::warn!(output = name, width, height, err = %e, "{}", crate::i18n::tr("set_output_resolution failed", "设置输出分辨率失败"));
    }
    if enable && let Some((x, y)) = pos {
        let pos_action = serde_json::json!({
            "Position": { "position": { "Specific": { "x": x, "y": y } } }
        });
        if !try_ipc_output_action(name, pos_action) {
            let pos_out = Command::new("niri")
                .args([
                    "msg",
                    "output",
                    name,
                    "position",
                    "set",
                    "--",
                    &x.to_string(),
                    &y.to_string(),
                ])
                .output();
            if let Ok(po) = pos_out
                && !po.status.success()
            {
                tracing::warn!(
                    output = name,
                    x,
                    y,
                    err = %String::from_utf8_lossy(&po.stderr),
                    "{}",
                    crate::i18n::tr("niri virtual output position set failed", "设置 niri 虚拟输出位置失败")
                );
            }
        }
    }
    Ok(())
}

pub(super) fn parse_cast_outputs_value(value: &serde_json::Value) -> HashMap<u32, String> {
    let Some(casts) = value.as_array() else {
        return HashMap::new();
    };
    casts
        .iter()
        .filter_map(|c| {
            Some((
                c.get("pw_node_id")?.as_u64()?.try_into().ok()?,
                c.pointer("/target/Output/name")?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

fn parse_cast_outputs(data: &[u8]) -> HashMap<u32, String> {
    let casts: serde_json::Value = serde_json::from_slice(data).unwrap_or_default();
    parse_cast_outputs_value(&casts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cast_mapping_uses_granted_node_and_output_only() {
        let mapping = parse_cast_outputs(
            br#"[{"pw_node_id":32,"target":{"Output":{"name":"DP-2"}}},{"pw_node_id":34,"target":{"Window":{"id":1}}},{"pw_node_id":null,"target":{"Output":{"name":"eDP-1"}}}]"#,
        );
        assert_eq!(mapping, HashMap::from([(32, String::from("DP-2"))]));
    }

    #[test]
    fn set_output_resolution_rejects_too_small_dimensions() {
        assert!(set_output_resolution("Virtual-1", 100, 100, 60).is_err());
    }

    #[test]
    fn matching_standard_mode_refresh_prefers_exact_builtin_mode() {
        let modes = vec![
            super::super::layout::Mode {
                width: 1024,
                height: 768,
                refresh_rate: 60004,
            },
            super::super::layout::Mode {
                width: 1920,
                height: 1080,
                refresh_rate: 60000,
            },
            super::super::layout::Mode {
                width: 1920,
                height: 1080,
                refresh_rate: 59940,
            },
        ];
        assert_eq!(matching_standard_mode_refresh(&modes, 1920, 1080, 60), Some(60.0));
        assert_eq!(matching_standard_mode_refresh(&modes, 2560, 1440, 60), None);
        assert_eq!(matching_standard_mode_refresh(&modes, 1920, 1080, 90), None);
    }

    #[test]
    fn drm_virtual_output_connected_checks_sysfs_status() {
        let base = std::env::temp_dir().join(format!(
            "pico-drm-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let v1 = base.join("card2-Virtual-1");
        let v2 = base.join("card2-Virtual-2");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::create_dir_all(&v2).unwrap();
        std::fs::write(v1.join("status"), "connected\n").unwrap();
        std::fs::write(v2.join("status"), "disconnected\n").unwrap();

        assert!(drm_virtual_output_connected_in(&base, "Virtual-1"));
        assert!(!drm_virtual_output_connected_in(&base, "Virtual-2"));
        assert!(!drm_virtual_output_connected_in(&base, "Virtual-3"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
