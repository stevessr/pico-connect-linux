//! niri IPC backend. Keep compositor-logical geometry separate from PICO's
//! primary-relative pixel layout. Never use Xwayland output names on niri.
use std::{
    collections::{BTreeMap, HashMap},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::display::LogicalMonitorRect;
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};

pub(super) fn active() -> bool {
    std::env::var_os("NIRI_SOCKET").is_some_and(|s| !s.is_empty())
        || std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|s| s.split(':').any(|d| d.eq_ignore_ascii_case("niri")))
}

#[derive(Deserialize)]
struct Output {
    current_mode: Option<usize>,
    modes: Vec<Mode>,
    #[serde(default)]
    vrr_supported: bool,
    #[serde(default)]
    vrr_enabled: bool,
    logical: Option<Logical>,
}

#[derive(Deserialize)]
struct Mode {
    width: u32,
    height: u32,
    refresh_rate: i32, // millihertz, same as the wire field
}

#[derive(Deserialize)]
struct Logical {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    transform: String,
}

pub(super) struct Layout {
    outputs: BTreeMap<String, Output>,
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
    fn pixels(&self, m: &Mode) -> (u32, u32) {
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

// QSV workers own a stop watch. Do not let a stalled compositor pin a
// blocking worker or wait for a full stdout pipe before draining it.
#[cfg(native_qsv)]
async fn capture_probe_output(
    mut child: tokio::process::Child,
    mut stop: tokio::sync::watch::Receiver<bool>,
    timeout: std::time::Duration,
) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    const LIMIT: u64 = 4 * 1024 * 1024;
    let result = tokio::select! {
        biased;
        _ = stop.wait_for(|quit| *quit) => Err(anyhow::anyhow!("display probe stopped")),
        _ = tokio::time::sleep(timeout) => Err(anyhow::anyhow!("display probe timed out")),
        result = async {
            let stdout = child.stdout.take().context("missing niri stdout")?;
            let mut bytes = Vec::new();
            stdout.take(LIMIT + 1).read_to_end(&mut bytes).await?;
            ensure!(bytes.len() as u64 <= LIMIT, "niri output too large");
            ensure!(child.wait().await?.success(), "niri msg outputs failed");
            Ok(bytes)
        } => result,
    };
    if result.is_err() {
        // A cancelled read or wait does not terminate the child. Explicitly
        // reap before the retry loop can launch a replacement.
        let _ = child.start_kill();
        child.wait().await.context("reaping niri probe")?;
    }
    result
}

const IPC_LIMIT: u64 = 4 * 1024 * 1024;

fn niri_socket_path() -> Option<std::ffi::OsString> {
    std::env::var_os("NIRI_SOCKET").filter(|s| !s.is_empty())
}

#[derive(Deserialize)]
enum IpcOutputsReply {
    Ok {
        #[serde(rename = "Outputs")]
        outputs: BTreeMap<String, Output>,
    },
    Err(String),
}

#[derive(Deserialize)]
enum IpcCastsReply {
    Ok {
        #[serde(rename = "Casts")]
        casts: serde_json::Value,
    },
    Err(String),
}

#[derive(Deserialize)]
enum IpcOutputConfigReply {
    Ok {
        #[serde(rename = "OutputConfigChanged")]
        changed: String,
    },
    Err(String),
}

fn parse_ipc_outputs_reply(bytes: &[u8]) -> Result<BTreeMap<String, Output>> {
    match serde_json::from_slice::<IpcOutputsReply>(bytes).context("parsing niri IPC Outputs reply")? {
        IpcOutputsReply::Ok { outputs } => Ok(outputs),
        IpcOutputsReply::Err(msg) => anyhow::bail!("niri IPC Outputs error: {msg}"),
    }
}

fn parse_ipc_casts_reply(bytes: &[u8]) -> Result<HashMap<u32, String>> {
    match serde_json::from_slice::<IpcCastsReply>(bytes).context("parsing niri IPC Casts reply")? {
        IpcCastsReply::Ok { casts } => Ok(parse_cast_outputs_value(&casts)),
        IpcCastsReply::Err(msg) => anyhow::bail!("niri IPC Casts error: {msg}"),
    }
}

fn parse_ipc_output_config_reply(bytes: &[u8]) -> Result<()> {
    match serde_json::from_slice::<IpcOutputConfigReply>(bytes)
        .context("parsing niri IPC Output reply")?
    {
        IpcOutputConfigReply::Ok { changed } if changed == "Applied" => Ok(()),
        IpcOutputConfigReply::Ok { changed } => {
            anyhow::bail!("niri IPC output change: {changed}")
        }
        IpcOutputConfigReply::Err(msg) => anyhow::bail!("niri IPC Output error: {msg}"),
    }
}

fn ipc_request_via_socket(socket_path: &std::ffi::OsStr, request_line: &[u8]) -> Result<Vec<u8>> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    let mut stream = UnixStream::connect(socket_path).context("connecting to NIRI_SOCKET")?;
    let timeout = Some(Duration::from_secs(2));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    stream
        .write_all(request_line)
        .context("writing niri IPC request")?;
    let mut reader = BufReader::new(stream).take(IPC_LIMIT + 1);
    let mut line = Vec::new();
    reader
        .read_until(b'\n', &mut line)
        .context("reading niri IPC reply")?;
    ensure!(line.len() as u64 <= IPC_LIMIT, "niri IPC reply too large");
    Ok(line)
}

fn ipc_output_action_via_socket(
    socket_path: &std::ffi::OsStr,
    output: &str,
    action: serde_json::Value,
) -> Result<()> {
    let mut req = serde_json::to_vec(&serde_json::json!({
        "Output": { "output": output, "action": action }
    }))
    .context("encoding niri IPC Output request")?;
    req.push(b'\n');
    let reply = ipc_request_via_socket(socket_path, &req)?;
    parse_ipc_output_config_reply(&reply)
}

fn try_ipc_output_action(output: &str, action: serde_json::Value) -> bool {
    let Some(sock) = niri_socket_path() else {
        return false;
    };
    match ipc_output_action_via_socket(&sock, output, action) {
        Ok(()) => true,
        Err(err) => {
            tracing::debug!(output, %err, "NIRI_SOCKET output action failed; falling back to niri msg");
            false
        }
    }
}

fn query_via_socket(socket_path: &std::ffi::OsStr) -> Result<Layout> {
    let line = ipc_request_via_socket(socket_path, b"\"Outputs\"\n")?;
    Ok(Layout {
        outputs: parse_ipc_outputs_reply(&line)?,
    })
}

#[cfg(native_qsv)]
async fn query_via_socket_async(
    socket_path: &std::ffi::OsStr,
    stop: &tokio::sync::watch::Receiver<bool>,
) -> Result<Layout> {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let mut stop = stop.clone();
    let path = socket_path.to_owned();
    tokio::select! {
        biased;
        _ = stop.wait_for(|quit| *quit) => Err(anyhow::anyhow!("display probe stopped")),
        _ = tokio::time::sleep(Duration::from_secs(2)) => Err(anyhow::anyhow!("display probe timed out")),
        result = async move {
            let mut stream = tokio::net::UnixStream::connect(&path)
                .await
                .context("connecting to NIRI_SOCKET")?;
            stream
                .write_all(b"\"Outputs\"\n")
                .await
                .context("writing niri IPC Outputs request")?;
            let mut reader = BufReader::new(stream).take(IPC_LIMIT + 1);
            let mut line = Vec::new();
            reader
                .read_until(b'\n', &mut line)
                .await
                .context("reading niri IPC Outputs reply")?;
            ensure!(line.len() as u64 <= IPC_LIMIT, "niri IPC reply too large");
            Ok(Layout {
                outputs: parse_ipc_outputs_reply(&line)?,
            })
        } => result,
    }
}

pub(crate) fn spawn_output_watch_rx(
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Option<tokio::sync::mpsc::Receiver<()>> {
    use std::os::fd::AsFd;
    use tokio::io::unix::AsyncFd;
    use wayland_client::{
        Connection, Dispatch, Proxy, QueueHandle,
        protocol::{wl_output, wl_registry},
    };

    #[derive(Default)]
    struct WatchState {
        output_globals: HashMap<u32, wl_output::WlOutput>,
        dirty: bool,
        initialized: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for WatchState {
        fn event(
            state: &mut Self,
            reg: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            match event {
                wl_registry::Event::Global { name, interface, version }
                    if interface == "wl_output" =>
                {
                    let ver = version.min(4);
                    let out = reg.bind::<wl_output::WlOutput, _, _>(name, ver, qh, ());
                    state.output_globals.insert(name, out);
                    if state.initialized {
                        state.dirty = true;
                    }
                }
                wl_registry::Event::GlobalRemove { name } => {
                    if let Some(out) = state.output_globals.remove(&name) {
                        if out.version() >= 3 {
                            out.release();
                        }
                        state.dirty = true;
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<wl_output::WlOutput, ()> for WatchState {
        fn event(
            state: &mut Self,
            _: &wl_output::WlOutput,
            event: wl_output::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if !state.initialized {
                return;
            }
            if matches!(
                event,
                wl_output::Event::Geometry { .. }
                    | wl_output::Event::Mode { .. }
                    | wl_output::Event::Scale { .. }
                    | wl_output::Event::Done
            ) {
                state.dirty = true;
            }
        }
    }

    let conn = Connection::connect_to_env().ok()?;
    let mut queue = conn.new_event_queue::<WatchState>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let mut state = WatchState::default();
    queue.roundtrip(&mut state).ok()?;
    queue.roundtrip(&mut state).ok()?;
    state.initialized = true;
    state.dirty = false;

    let owned_fd = conn.as_fd().try_clone_to_owned().ok()?;
    // SAFETY: `owned_fd` is a duplicated fd owned exclusively by this `AsyncFd`
    // and is not closed independently while registered with tokio.
    let async_fd = unsafe { AsyncFd::register(owned_fd) }.ok()?;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        loop {
            if queue.dispatch_pending(&mut state).is_err() {
                break;
            }
            let _ = conn.flush();
            if state.dirty {
                state.dirty = false;
                let _ = tx.try_send(());
            }
            let Some(read_guard) = queue.prepare_read() else {
                continue;
            };
            tokio::select! {
                biased;
                res = stop.changed() => {
                    drop(read_guard);
                    if res.is_err() || *stop.borrow() {
                        break;
                    }
                }
                ready = async_fd.readable() => {
                    let Ok(mut guard) = ready else {
                        drop(read_guard);
                        break;
                    };
                    match read_guard.read() {
                        Ok(_) => {}
                        Err(wayland_client::backend::WaylandError::Io(e))
                            if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                    guard.clear_ready();
                }
            }
        }
    });
    Some(rx)
}

impl Layout {
    #[cfg(native_qsv)]
    pub(super) async fn query_for_capture(stop: &tokio::sync::watch::Receiver<bool>) -> Result<Self> {
        use std::{process::Stdio, time::Duration};
        ensure!(!*stop.borrow() && stop.has_changed().is_ok(), "display probe stopped");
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
        Ok(Self { outputs: serde_json::from_slice(&bytes).context("parsing niri outputs")? })
    }

    pub(super) fn query() -> Result<Self> {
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

    pub(super) fn refresh_capabilities(&self,name:&str)->Option<(Vec<u32>,bool,bool)>{
        let o=self.outputs.get(name)?;
        let current=o.modes.get(o.current_mode?)?;
        let mut rates:Vec<_>=o.modes.iter().filter(|m|m.width==current.width && m.height==current.height && m.refresh_rate>0)
            .map(|m|(m.refresh_rate as u32+500)/1000).collect();
        rates.sort_unstable();rates.dedup();
        Some((rates,o.vrr_supported,o.vrr_enabled))
    }

    #[cfg(any(native_qsv, test))]
    pub(super) fn output_enabled(&self, name: &str) -> bool {
        self.enabled().any(|(output, _, _)| output == name)
    }

    pub(super) fn output_transform(&self, output: &str) -> Option<&str> {
        Some(&self.outputs.get(output)?.logical.as_ref()?.transform)
    }

    pub(super) fn output_refresh_mhz(&self, output: &str) -> Option<u32> {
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

    pub(super) fn displays(&self) -> Vec<DisplayInfo> {
        let primary_override = super::display::primary_display();
        let mut displays = self.displays_with_primary(primary_override.as_deref());
        static IDS: std::sync::OnceLock<std::sync::Mutex<HashMap<String,u32>>> = std::sync::OnceLock::new();
        let mut ids = IDS.get_or_init(|| std::sync::Mutex::new(HashMap::new())).lock().unwrap();
        assign_stable_output_ids(&mut displays, &mut ids);
        displays
    }

    pub(super) fn displays_with_primary(&self, primary_override: Option<&str>) -> Vec<DisplayInfo> {
        let primary = self.primary_output_name(primary_override);
        let (x, y, ax, ay) = self.axes(primary_override);
        self.enabled()
            .enumerate()
            .map(|(idx, (name, l, m))| {
                // The ScreenCast stream is already transformed by the compositor.
                let (w, h) = l.pixels(m);
                let is_main = primary.is_some_and(|p| p == name.as_str());
                let resolution_list = if name.starts_with("Virtual-") {
                    super::display::standard_resolutions(w as f32, h as f32)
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

    pub(super) fn rects(&self) -> HashMap<String, LogicalMonitorRect> {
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

    pub(super) fn apply(&self, displays: &[&DisplayInfo]) -> Result<String> {
        let primary_override = super::display::primary_display();
        self.apply_with_primary(displays, primary_override.as_deref())
    }

    pub(super) fn apply_with_primary(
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

/// Newer niri versions expose the exact monitor for each portal PipeWire node.
/// Older versions may lack "casts" or "pw_node_id"; portal positions still work.
pub(super) fn cast_outputs() -> HashMap<u32, String> {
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
pub(super) fn list_virtual_outputs() -> Vec<(String, bool)> {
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
pub(super) fn virtual_output_summaries()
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

/// Find an available `Virtual-*` output in niri (e.g. from `vkms`), preferring inactive ones
/// first and falling back to an unmanaged enabled `Virtual-*` output.
pub(super) fn find_available_virtual_output(exclude: &[String]) -> Option<String> {
    let layout = Layout::query().ok()?;
    layout
        .outputs
        .iter()
        .find(|(name, o)| {
            name.starts_with("Virtual-")
                && o.logical.is_none()
                && !exclude.iter().any(|e| e == *name)
        })
        .or_else(|| {
            layout
                .outputs
                .iter()
                .find(|(name, _)| name.starts_with("Virtual-") && !exclude.iter().any(|e| e == *name))
        })
        .map(|(name, _)| name.clone())
}

/// Set the mode/resolution of a niri output via `NIRI_SOCKET` IPC (falling back to `niri msg`).
/// For `Virtual-*` outputs, tries `custom-mode` first so arbitrary resolutions work, then
/// falls back to `mode`. For physical outputs, uses `mode` directly.
pub(super) fn set_output_resolution(name: &str, width: u32, height: u32, fps: u32) -> Result<()> {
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
        let custom_action = serde_json::json!({
            "CustomMode": { "mode": { "width": width, "height": height, "refresh": f64::from(fps) } }
        });
        if try_ipc_output_action(name, custom_action)
            || try_ipc_output_action(name, mode_action)
        {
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
pub(super) fn set_virtual_output_enabled(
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

fn parse_cast_outputs_value(value: &serde_json::Value) -> HashMap<u32, String> {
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
    #[cfg(native_qsv)]
    #[tokio::test]
    async fn capture_probe_drains_large_output_and_reaps_on_timeout_stop_and_close() {
        use std::{process::Stdio, time::Duration};
        use tokio::{process::Command, sync::watch, time::timeout};
        let (_keep, stop) = watch::channel(false);
        let child = Command::new("head").args(["-c", "262144", "/dev/zero"])
            .stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let bytes = capture_probe_output(child, stop, Duration::from_secs(2)).await.unwrap();
        assert_eq!(bytes.len(), 262144);

        for cancel in [None, Some(true), Some(false)] {
            let (quit, stop) = watch::channel(false);
            let child = Command::new("sleep").arg("30")
                .stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
            let pid = child.id().unwrap() as libc::pid_t;
            let deadline = if cancel.is_none() { Duration::from_millis(50) } else { Duration::from_secs(10) };
            let probe = capture_probe_output(child, stop, deadline);
            let (result, ()) = tokio::join!(timeout(Duration::from_secs(2), probe), async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                match cancel {
                    Some(true) => quit.send(true).unwrap(),
                    Some(false) => drop(quit),
                    None => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            });
            let err = result.unwrap().unwrap_err();
            assert!(err.to_string().contains(if cancel.is_some() { "stopped" } else { "timed out" }));
            // Linux retains /proc entries for zombies until they are reaped.
            assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        }
    }

    #[test]
    fn mixed_scale_rotated_and_disabled_outputs() {
        let layout = Layout {outputs:serde_json::from_str(r#"{
            "DP-2":{"modes":[],"current_mode":null,"logical":null},
            "eDP-1":{"modes":[{"width":2560,"height":1600,"refresh_rate":165002}],"current_mode":0,"logical":{"x":-1706,"y":-30,"width":1706,"height":1066,"scale":1.5,"transform":"Normal"}},
            "DP-1":{"modes":[{"width":800,"height":600,"refresh_rate":60000},{"width":1920,"height":1200,"refresh_rate":59997}],"current_mode":1,"logical":{"x":0,"y":10,"width":1200,"height":1920,"scale":1.0,"transform":"Flipped90"}}
        }"#).unwrap()};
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
    fn cast_mapping_uses_granted_node_and_output_only() {
        let mapping=parse_cast_outputs(br#"[{"pw_node_id":32,"target":{"Output":{"name":"DP-2"}}},{"pw_node_id":34,"target":{"Window":{"id":1}}},{"pw_node_id":null,"target":{"Output":{"name":"eDP-1"}}}]"#);
        assert_eq!(mapping, HashMap::from([(32, String::from("DP-2"))]));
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
        assert!(virt.resolution_list.len() >= 3);
    }

    #[test]
    fn set_output_resolution_rejects_too_small_dimensions() {
        assert!(set_output_resolution("Virtual-1", 100, 100, 60).is_err());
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
}

// Preserve a connector's numeric ID for the process lifetime; the 1000+ range is reserved for managed virtual displays.
fn assign_stable_output_ids(displays: &mut [DisplayInfo], ids: &mut HashMap<String,u32>) {
    let mut next = ids.values().copied().max().unwrap_or(0) + 1;
    for d in displays {
        let id = *ids.entry(d.display_name.clone()).or_insert_with(|| { let id = next; next += 1; id });
        // Normal connector counts are far below 1000. Keep the numeric namespace disjoint even for unusual long-lived sessions.
        d.display_id = if id < 1000 { id.to_string() } else { (1_000_000u64 + u64::from(id)).to_string() };
    }
}
#[cfg(test)]
#[test]
fn hotplug_keeps_numeric_output_identity() {
    let d = |name: &str| DisplayInfo { display_name: name.into(), ..Default::default() };
    let mut ids = HashMap::new();
    let mut first = vec![d("DP-1"),d("eDP-1")];
    assign_stable_output_ids(&mut first,&mut ids);
    let mut later = vec![d("eDP-1"),d("Virtual-1")];
    assign_stable_output_ids(&mut later,&mut ids);
    assert_eq!(later[0].display_id,first[1].display_id);
    assert_ne!(later[1].display_id,first[0].display_id);
    let mut again = vec![d("DP-1")];
    assign_stable_output_ids(&mut again,&mut ids);
    assert_eq!(again[0].display_id,first[0].display_id);
}

#[cfg(test)]
#[test]
fn parse_niri_ipc_outputs_reply_handles_ok_and_err() {
    let ok = br#"{"Ok":{"Outputs":{"DP-1":{"current_mode":0,"modes":[{"width":1920,"height":1080,"refresh_rate":60000}],"vrr_supported":false,"vrr_enabled":false,"logical":{"x":0,"y":0,"width":1920,"height":1080,"transform":"Normal"}}}}}"#;
    let parsed = parse_ipc_outputs_reply(ok).unwrap();
    assert!(parsed.contains_key("DP-1"));
    let err = br#"{"Err":"boom"}"#;
    assert!(parse_ipc_outputs_reply(err).is_err());
}

#[cfg(test)]
#[test]
fn parse_niri_ipc_casts_and_output_config_replies() {
    let casts_ok = br#"{"Ok":{"Casts":[{"pw_node_id":42,"target":{"Output":{"name":"DP-2"}}},{"pw_node_id":99,"target":{"Window":{"id":7}}}]}}"#;
    assert_eq!(
        parse_ipc_casts_reply(casts_ok).unwrap(),
        HashMap::from([(42, String::from("DP-2"))])
    );
    assert!(parse_ipc_casts_reply(br#"{"Err":"unsupported"}"#).is_err());

    assert!(parse_ipc_output_config_reply(br#"{"Ok":{"OutputConfigChanged":"Applied"}}"#).is_ok());
    assert!(
        parse_ipc_output_config_reply(br#"{"Ok":{"OutputConfigChanged":"OutputWasMissing"}}"#)
            .is_err()
    );
    assert!(parse_ipc_output_config_reply(br#"{"Err":"bad request"}"#).is_err());
}

#[cfg(test)]
#[test]
fn niri_ipc_output_action_roundtrips_over_unix_socket() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("niri.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let req: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(req["Output"]["output"], "Virtual-1");
        assert_eq!(req["Output"]["action"], "On");
        stream
            .write_all(b"{\"Ok\":{\"OutputConfigChanged\":\"Applied\"}}\n")
            .unwrap();
    });
    ipc_output_action_via_socket(sock.as_os_str(), "Virtual-1", serde_json::json!("On")).unwrap();
    server.join().unwrap();
}
