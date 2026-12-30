use std::{
    collections::{BTreeMap, HashMap},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

#[cfg(native_qsv)]
use super::ipc::capture_probe_output;
#[cfg(native_qsv)]
use super::ipc::query_via_socket_async;
use super::ipc::{niri_socket_path, query_via_socket, try_ipc_output_action};
use crate::desktop::display::{LogicalMonitorRect, primary_display, virtual_display_resolutions};
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};

#[derive(Deserialize)]
pub(super) struct Output {
    pub(super) current_mode: Option<usize>,
    pub(super) modes: Vec<Mode>,
    #[serde(default)]
    pub(super) vrr_supported: bool,
    #[serde(default)]
    pub(super) vrr_enabled: bool,
    pub(super) logical: Option<Logical>,
}

#[derive(Deserialize)]
pub(super) struct Mode {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) refresh_rate: i32, // millihertz, same as the wire field
}

#[derive(Deserialize)]
pub(super) struct Logical {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) transform: String,
}

pub(in crate::desktop) struct Layout {
    pub(super) outputs: BTreeMap<String, Output>,
}

/// Piecewise logical-to-pixel axis. Use a monitor's *actual* pixel span
/// (including fractional-scale rounding); a single global scale would leave
/// a dead gap between a 1x monitor and its adjacent 1.5x neighbor.
struct Axis(Vec<(f64, f64)>);

impl Axis {
    fn new(spans: Vec<(f64, f64, f64)>) -> Self {
        let mut edges: Vec<_> = spans.iter().flat_map(|&(a, b, _)| [a, b]).collect();
        edges.sort_by(f64::total_cmp);
        edges.dedup();
        let mut pixel = 0.;
        let mut points = Vec::new();
        for (i, &edge) in edges.iter().enumerate() {
            if i > 0 {
                let prev = edges[i - 1];
                let scale = spans
                    .iter()
                    .filter(|&&(a, b, _)| a <= prev && edge <= b)
                    .map(|s| s.2)
                    .max_by(f64::total_cmp)
                    .unwrap_or(1.);
                pixel += (edge - prev) * scale;
            }
            points.push((edge, pixel));
        }
        Self(points)
    }

    fn map(&self, value: f64, inverse: bool) -> f64 {
        let pair = |&(l, p): &(f64, f64)| if inverse { (p, l) } else { (l, p) };
        let mut prev = None;
        for point in &self.0 {
            let (x, y) = pair(point);
            if value <= x {
                return match prev {
                    Some((px, py)) => py + (value - px) * (y - py) / (x - px),
                    None => y + value - x,
                };
            }
            prev = Some((x, y));
        }
        prev.map_or(value, |(x, y)| y + value - x)
    }
}

impl Logical {
    pub(super) fn pixels(&self, m: &Mode) -> (u32, u32) {
        if matches!(
            self.transform.as_str(),
            "90" | "270" | "Flipped90" | "Flipped270"
        ) {
            (m.height, m.width)
        } else {
            (m.width, m.height)
        }
    }
}

impl Layout {
    pub(super) fn from_outputs(outputs: BTreeMap<String, Output>) -> Self {
        Self { outputs }
    }

    #[cfg(native_qsv)]
    pub(in crate::desktop) async fn query_for_capture(
        stop: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self> {
        use std::{process::Stdio, time::Duration};
        ensure!(
            !*stop.borrow() && stop.has_changed().is_ok(),
            "display probe stopped"
        );
        if let Some(sock) = niri_socket_path() {
            match query_via_socket_async(&sock, stop).await {
                Ok(layout) => return Ok(layout),
                Err(err) if !*stop.borrow() && stop.has_changed().is_ok() => {
                    tracing::debug!(%err, "NIRI_SOCKET async query failed; falling back to niri msg outputs");
                }
                Err(err) => return Err(err),
            }
        }
        let child = tokio::process::Command::new("niri")
            .args(["msg", "--json", "outputs"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("starting niri probe")?;
        let bytes = capture_probe_output(child, stop.clone(), Duration::from_secs(2)).await?;
        Ok(Self {
            outputs: serde_json::from_slice(&bytes).context("parsing niri outputs")?,
        })
    }

    pub(in crate::desktop) fn query() -> Result<Self> {
        if let Some(sock) = niri_socket_path() {
            match query_via_socket(&sock) {
                Ok(layout) => return Ok(layout),
                Err(err) => {
                    tracing::debug!(%err, "NIRI_SOCKET query failed; falling back to niri msg outputs");
                }
            }
        }
        let result = Command::new("niri")
            .args(["msg", "--json", "outputs"])
            .output()
            .context("running niri msg outputs")?;
        ensure!(
            result.status.success(),
            "niri msg outputs: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(Self {
            outputs: serde_json::from_slice(&result.stdout).context("parsing niri outputs")?,
        })
    }

    pub(in crate::desktop) fn refresh_capabilities(&self, name: &str) -> Option<(Vec<u32>, bool, bool)> {
        let o = self.outputs.get(name)?;
        let current = o.modes.get(o.current_mode?)?;
        let mut rates: Vec<_> = o
            .modes
            .iter()
            .filter(|m| m.width == current.width && m.height == current.height && m.refresh_rate > 0)
            .map(|m| (m.refresh_rate as u32 + 500) / 1000)
            .collect();
        rates.sort_unstable();
        rates.dedup();
        Some((rates, o.vrr_supported, o.vrr_enabled))
    }

    #[cfg(any(native_qsv, test))]
    pub(in crate::desktop) fn output_enabled(&self, name: &str) -> bool {
        self.enabled().any(|(output, _, _)| output == name)
    }

    pub(in crate::desktop) fn output_transform(&self, output: &str) -> Option<&str> {
        Some(&self.outputs.get(output)?.logical.as_ref()?.transform)
    }

    pub(in crate::desktop) fn output_refresh_mhz(&self, output: &str) -> Option<u32> {
        let o = self.outputs.get(output)?;
        let rate = o.modes.get(o.current_mode?)?.refresh_rate;
        (rate > 0).then_some(rate as u32)
    }

    fn enabled(&self) -> impl Iterator<Item = (&String, &Logical, &Mode)> {
        self.outputs.iter().filter_map(|(name, o)| {
            Some((name, o.logical.as_ref()?, o.modes.get(o.current_mode?)?))
        })
    }

    // niri has no primary output. Default to the first enabled built-in `eDP*` panel
    // (or the user-configured `--primary-display`), falling back to connector order.
    fn primary_output_name<'a>(&'a self, primary_override: Option<&str>) -> Option<&'a str> {
        if let Some(target) = primary_override {
            if let Some((name, _, _)) = self
                .enabled()
                .find(|(name, _, _)| name.eq_ignore_ascii_case(target))
            {
                return Some(name.as_str());
            }
            tracing::warn!(
                primary = target,
                "{}",
                crate::i18n::tr(
                    "configured primary display is not an active niri output; falling back to default",
                    "配置的主显示器不是活动的 niri 输出；回退到默认输出",
                )
            );
        }
        if let Some((name, _, _)) = self
            .enabled()
            .find(|(name, _, _)| name.to_ascii_lowercase().starts_with("edp"))
        {
            return Some(name.as_str());
        }
        self.enabled().next().map(|(name, _, _)| name.as_str())
    }

    fn axes(&self, primary_override: Option<&str>) -> (Axis, Axis, f64, f64) {
        let axis = |horizontal| {
            Axis::new(
                self.enabled()
                    .filter_map(|(_, l, m)| {
                        let (w, h) = l.pixels(m);
                        let (start, len, pixels) = if horizontal {
                            (l.x, l.width, w)
                        } else {
                            (l.y, l.height, h)
                        };
                        (len > 0 && pixels > 0).then(|| {
                            (
                                f64::from(start),
                                f64::from(start) + f64::from(len),
                                f64::from(pixels) / f64::from(len),
                            )
                        })
                    })
                    .collect(),
            )
        };
        let (x, y) = (axis(true), axis(false));
        let primary = self.primary_output_name(primary_override);
        let anchor = primary
            .and_then(|p| self.enabled().find(|(name, _, _)| name.as_str() == p))
            .or_else(|| self.enabled().next());
        let (ax, ay) = anchor.map_or((0., 0.), |(_, l, _)| {
            (x.map(l.x.into(), false), y.map(l.y.into(), false))
        });
        (x, y, ax, ay)
    }

    pub(in crate::desktop) fn displays(&self) -> Vec<DisplayInfo> {
        let primary_override = primary_display();
        let mut displays = self.displays_with_primary(primary_override.as_deref());
        static IDS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, u32>>> =
            std::sync::OnceLock::new();
        let mut ids = IDS
            .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        assign_stable_output_ids(&mut displays, &mut ids);
        displays
    }

    pub(in crate::desktop) fn displays_with_primary(
        &self,
        primary_override: Option<&str>,
    ) -> Vec<DisplayInfo> {
        let primary = self.primary_output_name(primary_override);
        let (x, y, ax, ay) = self.axes(primary_override);
        self.enabled()
            .enumerate()
            .map(|(idx, (name, l, m))| {
                // The ScreenCast stream is already transformed by the compositor.
                let (w, h) = l.pixels(m);
                let is_main = primary.is_some_and(|p| p == name.as_str());
                let resolution_list = if name.starts_with("Virtual-") {
                    virtual_display_resolutions(w as f32, h as f32)
                } else {
                    let mut modes = vec![Resolution {
                        width: w as f32,
                        height: h as f32,
                        scale: 1.,
                    }];
                    if let Some(output) = self.outputs.get(name) {
                        for mode in &output.modes {
                            let (mw, mh) = l.pixels(mode);
                            if mw >= 320
                                && mh >= 240
                                && !modes.iter().any(|r| {
                                    (r.width - mw as f32).abs() < 1.0
                                        && (r.height - mh as f32).abs() < 1.0
                                })
                            {
                                modes.push(Resolution {
                                    width: mw as f32,
                                    height: mh as f32,
                                    scale: 1.,
                                });
                            }
                        }
                    }
                    modes
                };
                DisplayInfo {
                    display_id: (idx + 1).to_string(),
                    display_name: name.clone(),
                    display_type: DisplayType::KDisplayTypePhysical as i32,
                    connected: true,
                    main_display: is_main,
                    capturable: Some(true),
                    refresh_rate_khz: m.refresh_rate,
                    origin_x: (x.map(l.x.into(), false) - ax).round() as f32,
                    origin_y: (y.map(l.y.into(), false) - ay).round() as f32,
                    current_resolution: Some(Resolution {
                        width: w as f32,
                        height: h as f32,
                        scale: 1.,
                    }),
                    resolution_list,
                    rotation_clockwise_degree: 0,
                }
            })
            .collect()
    }

    pub(in crate::desktop) fn rects(&self) -> HashMap<String, LogicalMonitorRect> {
        self.enabled()
            .map(|(n, l, _)| {
                (
                    n.clone(),
                    LogicalMonitorRect {
                        x: l.x,
                        y: l.y,
                        width: l.width,
                        height: l.height,
                    },
                )
            })
            .collect()
    }

    pub(in crate::desktop) fn apply(&self, displays: &[&DisplayInfo]) -> Result<String> {
        let primary_override = primary_display();
        self.apply_with_primary(displays, primary_override.as_deref())
    }

    pub(in crate::desktop) fn apply_with_primary(
        &self,
        displays: &[&DisplayInfo],
        primary_override: Option<&str>,
    ) -> Result<String> {
        let (axis_x, axis_y, ax, ay) = self.axes(primary_override);
        let mut changes = Vec::new();
        for d in displays {
            let name = d.display_name.as_str();
            let Some(l) = self.outputs.get(name).and_then(|o| o.logical.as_ref()) else {
                if d.display_type == DisplayType::KDisplayTypePicoVirtual as i32 {
                    continue;
                }
                anyhow::bail!("inactive or unknown niri output: {name}");
            };
            let position = |origin: f32, axis: &Axis, anchor: f64| -> Result<i32> {
                let v = axis.map(f64::from(origin) + anchor, true).round();
                ensure!(
                    (i32::MIN as f64..=i32::MAX as f64).contains(&v),
                    "invalid niri output position"
                );
                Ok(v as i32)
            };
            let (x, y) = (
                position(d.origin_x, &axis_x, ax)?,
                position(d.origin_y, &axis_y, ay)?,
            );
            if (x, y) != (l.x, l.y) {
                changes.push((name, x, y));
            }
        }
        for (name, x, y) in changes {
            let pos_action = serde_json::json!({
                "Position": { "position": { "Specific": { "x": x, "y": y } } }
            });
            if try_ipc_output_action(name, pos_action) {
                continue;
            }
            let out = Command::new("niri")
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
                .output()
                .context("setting niri output position")?;
            ensure!(
                out.status.success(),
                "niri output {name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(crate::tr_fmt!(
            "Synced {} display(s) via niri",
            "已通过 niri 同步 {} 台显示器",
            displays.len()
        ))
    }
}

// Preserve a connector's numeric ID for the process lifetime; the 1000+ range is reserved for managed virtual displays.
fn assign_stable_output_ids(displays: &mut [DisplayInfo], ids: &mut HashMap<String, u32>) {
    let mut next = ids.values().copied().max().unwrap_or(0) + 1;
    for d in displays {
        let id = *ids.entry(d.display_name.clone()).or_insert_with(|| {
            let id = next;
            next += 1;
            id
        });
        // Normal connector counts are far below 1000. Keep the numeric namespace disjoint even for unusual long-lived sessions.
        d.display_id = if id < 1000 {
            id.to_string()
        } else {
            (1_000_000u64 + u64::from(id)).to_string()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_scale_rotated_and_disabled_outputs() {
        let layout = Layout {
            outputs: serde_json::from_str(
                r#"{
                    "DP-2":{"modes":[],"current_mode":null,"logical":null},
                    "eDP-1":{"modes":[{"width":2560,"height":1600,"refresh_rate":165002}],"current_mode":0,"logical":{"x":-1706,"y":-30,"width":1706,"height":1066,"scale":1.5,"transform":"Normal"}},
                    "DP-1":{"modes":[{"width":800,"height":600,"refresh_rate":60000},{"width":1920,"height":1200,"refresh_rate":59997}],"current_mode":1,"logical":{"x":0,"y":10,"width":1200,"height":1920,"scale":1.0,"transform":"Flipped90"}}
                }"#,
            )
            .unwrap(),
        };
        let displays = layout.displays_with_primary(None);
        assert_eq!(displays.len(), 2);
        // Built-in eDP-1 is the default primary display when no override is given.
        let m = displays.iter().find(|d| d.main_display).unwrap();
        assert_eq!(
            (&*m.display_id, &*m.display_name, m.refresh_rate_khz),
            ("2", "eDP-1", 165002)
        );
        assert_eq!((m.origin_x, m.origin_y), (0., 0.));
        let dp = displays.iter().find(|d| d.display_name == "DP-1").unwrap();
        assert!(!dp.main_display);
        let r = dp.current_resolution.unwrap();
        assert_eq!((r.width, r.height, r.scale), (1200., 1920., 1.));
        assert_eq!((dp.origin_x, dp.origin_y), (2560., 60.));
        assert_eq!(layout.rects()["eDP-1"].x, -1706);
        layout
            .apply_with_primary(&displays.iter().collect::<Vec<_>>(), None)
            .unwrap();

        // Explicit --primary-display override selects DP-1 as primary.
        let custom = layout.displays_with_primary(Some("DP-1"));
        let dp_custom = custom.iter().find(|d| d.display_name == "DP-1").unwrap();
        let edp_custom = custom.iter().find(|d| d.display_name == "eDP-1").unwrap();
        assert!(dp_custom.main_display);
        assert!(!edp_custom.main_display);
        assert_eq!((dp_custom.origin_x, dp_custom.origin_y), (0., 0.));
        assert_eq!((edp_custom.origin_x, edp_custom.origin_y), (-2560., -60.));
        layout
            .apply_with_primary(&custom.iter().collect::<Vec<_>>(), Some("DP-1"))
            .unwrap();
    }

    #[test]
    fn resolution_list_uses_hardware_modes_for_physical_and_standard_for_virtual() {
        let layout = Layout {
            outputs: serde_json::from_str(
                r#"{
                    "eDP-1":{"modes":[{"width":2560,"height":1600,"refresh_rate":165002},{"width":2560,"height":1600,"refresh_rate":60001}],"current_mode":0,"logical":{"x":0,"y":0,"width":1706,"height":1066,"scale":1.5,"transform":"Normal"}},
                    "Virtual-1":{"modes":[{"width":1920,"height":1080,"refresh_rate":60000}],"current_mode":0,"logical":{"x":1706,"y":0,"width":1920,"height":1080,"scale":1.0,"transform":"Normal"}}
                }"#,
            )
            .unwrap(),
        };
        let displays = layout.displays_with_primary(None);
        let edp = displays.iter().find(|d| d.display_name == "eDP-1").unwrap();
        assert_eq!(edp.resolution_list.len(), 1);
        assert_eq!(
            (edp.resolution_list[0].width, edp.resolution_list[0].height),
            (2560.0, 1600.0)
        );
        let virt = displays
            .iter()
            .find(|d| d.display_name == "Virtual-1")
            .unwrap();
        assert!(virt.resolution_list.len() >= 6);
        for (w, h) in [(2560.0, 1080.0), (3440.0, 1440.0), (3840.0, 1600.0)] {
            assert!(
                virt.resolution_list
                    .iter()
                    .any(|r| (r.width - w).abs() < 1.0 && (r.height - h).abs() < 1.0),
                "missing virtual ultrawide mode {w}x{h}"
            );
        }
    }

    #[test]
    fn output_refresh_mhz_reads_current_mode_rate() {
        let layout = Layout {
            outputs: serde_json::from_str(
                r#"{
                    "HDMI-A-1":{"modes":[{"width":2560,"height":1600,"refresh_rate":120006}],"current_mode":0,"logical":{"x":0,"y":0,"width":1706,"height":1066,"scale":1.5,"transform":"Normal"}},
                    "eDP-1":{"modes":[{"width":2560,"height":1600,"refresh_rate":165002}],"current_mode":0,"logical":{"x":0,"y":1066,"width":1706,"height":1066,"scale":1.5,"transform":"Normal"}},
                    "Unconfigured":{"modes":[{"width":1920,"height":1080,"refresh_rate":60000}],"current_mode":null,"logical":null}
                }"#,
            )
            .unwrap(),
        };
        assert!(layout.output_enabled("HDMI-A-1"));
        assert!(!layout.output_enabled("Missing"));
        assert!(!layout.output_enabled("Unconfigured"));
        assert_eq!(layout.output_refresh_mhz("HDMI-A-1"), Some(120_006));
        assert_eq!(layout.output_refresh_mhz("eDP-1"), Some(165_002));
        assert_eq!(layout.output_refresh_mhz("Unconfigured"), None);
        assert_eq!(layout.output_refresh_mhz("Missing"), None);
    }

    #[test]
    fn hotplug_keeps_numeric_output_identity() {
        let d = |name: &str| DisplayInfo {
            display_name: name.into(),
            ..Default::default()
        };
        let mut ids = HashMap::new();
        let mut first = vec![d("DP-1"), d("eDP-1")];
        assign_stable_output_ids(&mut first, &mut ids);
        let mut later = vec![d("eDP-1"), d("Virtual-1")];
        assign_stable_output_ids(&mut later, &mut ids);
        assert_eq!(later[0].display_id, first[1].display_id);
        assert_ne!(later[1].display_id, first[0].display_id);
        let mut again = vec![d("DP-1")];
        assign_stable_output_ids(&mut again, &mut ids);
        assert_eq!(again[0].display_id, first[0].display_id);
    }
}
