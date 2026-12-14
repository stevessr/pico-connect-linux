//! Opt-in window wall for the raw native Home. No camera or input injection.
mod native;
mod portal;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap, os::unix::fs::MetadataExt, path::PathBuf, sync::Arc, time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{oneshot, watch},
    time::timeout,
};

const LIMIT: usize = 12;
const MAX_CMD: u64 = 1024;
const COMMAND_TIME: Duration = Duration::from_secs(1);
pub(super) const WIDTH: usize = 1024;
pub(super) const HEIGHT: usize = 640;
type Image = Arc<Vec<u8>>;

/// Commands apply only to the current headset session, not the host window manager.
#[derive(clap::Subcommand, Debug, Serialize, Deserialize)]
pub enum Command {
    /// List local niri windows (not a capture grant, not a panel ID).
    #[serde(skip)]
    Windows,
    /// Share existing Wayland toplevels without a Portal chooser (explicit local opt-in).
    ShareAll {
        /// Also include windows opened later, until clear or disconnect.
        #[arg(long)]
        follow: bool,
    },
    /// Select a one-based page of shared native windows.
    Page { number: usize },
    /// Open a system picker for ONE window. Optional short local label.
    Add { label: Option<String> },
    /// Show granted/pending window slots, coordinates and stream state.
    List,
    /// Print one page as JSON without switching to it or starting capture.
    Inspect { page: Option<usize> },
    /// Set one panel's distance, keeping its current offsets and width.
    Depth { id: u32, metres: f32 },
    /// Return just one panel to automatic grid layout.
    Reset { id: u32 },
    /// Position one window in metres relative to the initial view (right, up, forward, width).
    Place {
        id: u32,
        #[arg(allow_negative_numbers = true)]
        x: f32,
        #[arg(allow_negative_numbers = true)]
        y: f32,
        distance: f32,
        width: f32,
    },
    /// Set the distance of every window, in metres (0.4–2.9).
    Distance { metres: f32 },
    /// Return all windows to automatic grid layout.
    Grid,
    /// Stop one capture and remove its panel.
    Remove { id: u32 },
    /// Stop sharing all windows, leaving Home running.
    Clear,
}

fn path() -> PathBuf {
    super::steamvr_bridge::pico_data_dir().join("native-office.sock")
}

#[derive(Deserialize)]
struct NiriWindow {
    id: u64,
    workspace_id: Option<u64>,
    app_id: Option<String>,
}

pub async fn control(cmd: Command) -> Result<()> {
    // Inventory remains local: no titles, grant matching or server requests.
    if matches!(cmd, Command::Windows) {
        let output = timeout(
            Duration::from_secs(3),
            tokio::process::Command::new("niri")
                .args(["msg", "--json", "windows"])
                .kill_on_drop(true)
                .output(),
        )
        .await?
        .context("niri is required for local inventory; use office add for the portal picker")?;
        ensure!(
            output.status.success(),
            "niri IPC unavailable; use office add for the portal picker"
        );
        let windows: Vec<NiriWindow> = serde_json::from_slice(&output.stdout)?;
        println!("niri ID | workspace | app (not shared)");
        for window in windows {
            let workspace = window
                .workspace_id
                .map(|id| id.to_string())
                .unwrap_or_default();
            println!(
                "{} | {} | {:?}",
                window.id,
                workspace,
                window.app_id.as_deref().unwrap_or("-")
            );
        }
        return Ok(());
    }
    let connection = UnixStream::connect(path())
        .await
        .context("start PCVR with PICO_NATIVE_HOME=office and --vr-source native-openvr first")?;
    timeout(COMMAND_TIME * 3, async {
        let mut socket = connection;
        let encoded = serde_json::to_vec(&cmd)?;
        ensure!(encoded.len() <= MAX_CMD as usize, "command too long");
        socket.write_all(&encoded).await?;
        socket.shutdown().await?;
        let mut reply = String::new();
        socket.take(8192).read_to_string(&mut reply).await?;
        ensure!(reply.starts_with("OK"), "office: {reply}");
        if matches!(cmd, Command::Inspect { .. }) {
            let data = reply
                .strip_prefix("OK ")
                .context("invalid inspection reply")?;
            let _: serde_json::Value = serde_json::from_str(data)?;
            println!("{data}");
        } else {
            println!("{reply}");
        }
        Ok(())
    })
    .await?
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(super) struct Layout {
    pub x: f32,
    pub y: f32,
    pub distance: f32,
    pub width: f32,
}

impl Layout {
    fn grid(i: usize, n: usize, distance: f32) -> Self {
        let cols = (n as f32).sqrt().ceil() as usize;
        let rows = n.div_ceil(cols);
        let row = i / cols;
        let count = (n - row * cols).min(cols);
        let step = (3.4 / cols as f32).min(1.6).min(3.5 / rows as f32);
        Self {
            x: ((i % cols) as f32 - (count as f32 - 1.) * 0.5) * step,
            y: ((rows as f32 - 1.) * 0.5 - row as f32) * step * 0.65,
            distance,
            width: step * 0.96,
        }
    }
}

#[derive(Clone)]
pub(super) struct Panel {
    pub layout: Layout,
    pub pixels: Image,
}

#[derive(Clone)]
enum Status {
    Picking,
    Streaming(Image),
    Closed(String),
}

// An ID survives paging; its capture does not. Never keep a receiver alive
// through rendering: removing a slot must cancel the producer immediately.
#[derive(Default)]
pub(super) struct Grants(Vec<(u32, std::sync::Weak<()>)>);

struct Window {
    generation: Arc<()>,
    label: String,
    position: Option<Layout>,
    capture: watch::Receiver<Status>,
}

impl Window {
    fn state(&self) -> String {
        match &*self.capture.borrow() {
            Status::Picking if self.capture.has_changed().is_ok() => "pending".into(),
            Status::Streaming(_) if self.capture.has_changed().is_ok() => "live".into(),
            Status::Closed(reason) => format!("closed({reason})"),
            _ => "closed".into(),
        }
    }
}

struct Wall {
    owner: std::sync::Weak<std::sync::Mutex<Wall>>,
    native: Option<native::Browser>,
    windows: BTreeMap<u32, Window>,
    next_id: u32,
    distance: f32,
}

impl Default for Wall {
    fn default() -> Self {
        Self {
            owner: Default::default(),
            native: None,
            windows: BTreeMap::new(),
            next_id: 1,
            distance: 1.5,
        }
    }
}

impl Wall {
    // Compute automatic positions in page-local order, even for windows
    // that have never been opened. This is metadata only, not a grant.
    fn layout(&self, id: u32) -> Result<(Layout, bool)> {
        let (i, n, manual) = if let Some(b) = &self.native {
            let rank = b
                .listed
                .keys()
                .position(|&k| k == id)
                .context("unknown window")?;
            let first = rank / native::PAGE * native::PAGE;
            (
                rank - first,
                (b.listed.len() - first).min(native::PAGE),
                b.positions.get(&id).copied(),
            )
        } else {
            let rank = self
                .windows
                .keys()
                .position(|&k| k == id)
                .context("unknown window")?;
            (rank, self.windows.len(), self.windows[&id].position)
        };
        Ok((
            manual.unwrap_or_else(|| Layout::grid(i, n, self.distance)),
            manual.is_some(),
        ))
    }

    fn inspect(&self, page: Option<usize>) -> Result<String> {
        let (active, pages) = self.native.as_ref().map_or((1, 1), |b| (b.page, b.pages()));
        let page = page.unwrap_or(active);
        ensure!((1..=pages).contains(&page), "page out of range");
        let mut panels = Vec::new();
        let mut append = |id, label: &str, state: String| -> Result<()> {
            let (layout, manual) = self.layout(id)?;
            panels.push(serde_json::json!({ "id": id, "label": label, "state": state, "manual": manual, "metres": layout }));
            Ok(())
        };
        if let Some(b) = &self.native {
            for (&id, (label, disabled)) in b
                .listed
                .iter()
                .skip((page - 1) * native::PAGE)
                .take(native::PAGE)
            {
                let state = if let Some(reason) = disabled {
                    format!("closed({reason})")
                } else if page != active {
                    "off-page".into()
                } else {
                    self.windows
                        .get(&id)
                        .map_or_else(|| "pending".into(), Window::state)
                };
                append(id, label, state)?;
            }
        } else {
            for (&id, w) in &self.windows {
                append(id, &w.label, w.state())?;
            }
        }
        let data =
            serde_json::json!({"page":page,"active_page":active,"pages":pages,"panels":panels});
        Ok(format!("OK {data}"))
    }

    fn command(&mut self, command: Command) -> Result<String> {
        match command {
            Command::Windows => anyhow::bail!("inventory is client-only"),
            Command::ShareAll { follow } => {
                ensure!(
                    self.native.is_none() && self.windows.is_empty(),
                    "run office clear first"
                );
                let browser = native::Browser::start(self.owner.clone(), follow, self.next_id)?;
                self.native = Some(browser);
                return Ok("OK requested native window sharing; check office list for status; office clear stops it".into());
            }
            Command::Page { number } => {
                let browser = self
                    .native
                    .as_mut()
                    .context("start office share-all first")?;
                ensure!((1..=browser.pages()).contains(&number), "page out of range");
                if browser.page != number {
                    browser.page = number;
                    self.windows.clear();
                }
            }
            Command::Add { label } => {
                ensure!(
                    self.native.is_none(),
                    "run office clear to leave native mode first"
                );
                ensure!(
                    self.windows.len() < LIMIT,
                    "at most {LIMIT} windows; remove unused slots"
                );
                ensure!(
                    !self
                        .windows
                        .values()
                        .any(|w| matches!(*w.capture.borrow(), Status::Picking)),
                    "finish the current picker first or remove its slot"
                );
                let label = label.unwrap_or_default();
                ensure!(
                    label.len() <= 80 && !label.chars().any(char::is_control),
                    "invalid label"
                );
                let id = self.next_id;
                self.next_id = id.checked_add(1).context("no window IDs left")?;
                let (tx, capture) = watch::channel(Status::Picking);
                self.windows.insert(
                    id,
                    Window {
                        generation: Arc::new(()),
                        label,
                        position: None,
                        capture,
                    },
                );
                tokio::spawn(portal::capture(tx));
                return Ok(format!(
                    "OK #{id}: select a window on the host, then run office list"
                ));
            }
            Command::Inspect { page } => return self.inspect(page),
            Command::Depth { id, metres } => {
                let (p, _) = self.layout(id)?;
                return self.command(Command::Place {
                    id,
                    x: p.x,
                    y: p.y,
                    distance: metres,
                    width: p.width,
                });
            }
            Command::Reset { id } => {
                self.layout(id)?;
                if let Some(b) = &mut self.native {
                    b.positions.remove(&id);
                }
                if let Some(w) = self.windows.get_mut(&id) {
                    w.position = None;
                }
            }
            Command::List => {
                let mut out = String::from("OK ");
                if let Some(browser) = &self.native {
                    out.push_str(&browser.description());
                }
                out.push_str("#id state x y distance width (m) label");
                for (i, (id, w)) in self.windows.iter().enumerate() {
                    let p = w
                        .position
                        .unwrap_or_else(|| Layout::grid(i, self.windows.len(), self.distance));
                    let state = w.state();
                    out.push_str(&format!(
                        "\n#{id} {state} {:.2} {:.2} {:.2} {:.2} {}",
                        p.x, p.y, p.distance, p.width, w.label
                    ));
                }
                return Ok(out);
            }
            Command::Place {
                id,
                x,
                y,
                distance,
                width,
            } => {
                ensure!(
                    (-3.0..=3.0).contains(&x)
                        && (-1.5..=1.4).contains(&y)
                        && (0.4..=2.9).contains(&distance)
                        && (0.15..=4.).contains(&width),
                    "expected x ±3, y -1.5..1.4, distance 0.4..2.9, width 0.15..4 (m)"
                );
                let position = Layout {
                    x,
                    y,
                    distance,
                    width,
                };
                if let Some(browser) = &mut self.native {
                    ensure!(browser.listed.contains_key(&id), "unknown window");
                    browser.positions.insert(id, position);
                } else {
                    ensure!(self.windows.contains_key(&id), "unknown window");
                }
                if let Some(window) = self.windows.get_mut(&id) {
                    window.position = Some(position);
                }
            }
            Command::Distance { metres } => {
                ensure!((0.4..=2.9).contains(&metres), "expected 0.4..2.9 metres");
                self.distance = metres;
                if let Some(browser) = &mut self.native {
                    for p in browser.positions.values_mut() {
                        p.distance = metres;
                    }
                }
                for w in self.windows.values_mut() {
                    if let Some(p) = &mut w.position {
                        p.distance = metres;
                    }
                }
            }
            Command::Grid => {
                if let Some(browser) = &mut self.native {
                    browser.positions.clear();
                }
                for w in self.windows.values_mut() {
                    w.position = None;
                }
            }
            Command::Remove { id } => {
                // Revocation must not require re-opening an off-page capture.
                if let Some(browser) = &mut self.native {
                    ensure!(browser.listed.remove(&id).is_some(), "unknown window");
                    browser.positions.remove(&id);
                    browser.removed.insert(id);
                    browser.page = browser.page.min(browser.pages());
                    self.windows.remove(&id);
                } else {
                    self.windows.remove(&id).context("unknown window")?;
                }
            }
            Command::Clear => {
                self.native.take();
                self.windows.clear();
            }
        }
        Ok("OK".to_owned())
    }

    #[cfg(test)]
    fn snapshot(&self) -> Vec<Panel> {
        self.render_inputs().0
    }

    fn render_inputs(&self) -> (Vec<Panel>, Grants) {
        let mut grants = Grants::default();
        let mut panels: Vec<_> = self
            .windows
            .iter()
            .enumerate()
            .filter_map(|(i, (&id, w))| {
                if w.capture.has_changed().is_err() {
                    return None;
                }
                let Status::Streaming(pixels) = &*w.capture.borrow() else {
                    return None;
                };
                grants.0.push((id, Arc::downgrade(&w.generation)));
                Some(Panel {
                    layout: w
                        .position
                        .unwrap_or_else(|| Layout::grid(i, self.windows.len(), self.distance)),
                    pixels: pixels.clone(),
                })
            })
            .collect();
        panels.sort_by(|a, b| b.layout.distance.total_cmp(&a.layout.distance));
        (panels, grants)
    }

    fn admit(&self, grants: &Grants, submit: impl FnOnce() -> bool) -> bool {
        // The wall lock serializes remove/clear/page. Hold the stream read
        // guards only across non-blocking stereo admission, never rendering.
        let mut live = Vec::with_capacity(grants.0.len());
        for (id, generation) in &grants.0 {
            let Some(w) = self.windows.get(id) else {
                return false;
            };
            if !generation.ptr_eq(&Arc::downgrade(&w.generation)) {
                return false;
            }
            let status = w.capture.borrow();
            if !matches!(*status, Status::Streaming(_)) || w.capture.has_changed().is_err() {
                return false;
            }
            live.push(status);
        }
        submit()
    }
}

pub(super) struct Office {
    wall: Arc<std::sync::Mutex<Wall>>,
    _close: oneshot::Sender<()>,
}

impl Office {
    pub async fn start() -> Result<Self> {
        let path = path();
        let listener = super::native_openvr::bind_local(&path).await?;
        let identity = std::fs::symlink_metadata(&path)?;
        let wall = Arc::new_cyclic(|owner| {
            std::sync::Mutex::new(Wall {
                owner: owner.clone(),
                ..Wall::default()
            })
        });
        let (_close, mut end) = oneshot::channel();
        let state = wall.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = &mut end => {},
                _ = serve(listener, &state) => {},
            }
            let _ = state.lock().unwrap().command(Command::Clear);
            if std::fs::symlink_metadata(&path)
                .is_ok_and(|m| (m.dev(), m.ino()) == (identity.dev(), identity.ino()))
            {
                let _ = std::fs::remove_file(path);
            }
        });
        tracing::info!("VR Office ready: run pico-connect-linux office add to share a window");
        Ok(Self { wall, _close })
    }

    pub fn render_inputs(&self) -> (Vec<Panel>, Grants) {
        self.wall.lock().unwrap().render_inputs()
    }

    pub fn admit(&self, grants: &Grants, submit: impl FnOnce() -> bool) -> bool {
        self.wall.lock().unwrap().admit(grants, submit)
    }
}

async fn serve(listener: UnixListener, wall: &std::sync::Mutex<Wall>) {
    while let Ok((mut socket, _)) = listener.accept().await {
        if !socket
            .peer_cred()
            .is_ok_and(|c| c.uid() == unsafe { libc::geteuid() })
        {
            continue;
        }
        // Bound idle, partial and oversized requests. Never hold the lock across IO.
        let _ = timeout(COMMAND_TIME, async {
            let mut bytes = Vec::new();
            (&mut socket)
                .take(MAX_CMD + 1)
                .read_to_end(&mut bytes)
                .await?;
            let result = if bytes.len() > MAX_CMD as usize {
                Err(anyhow::anyhow!("command too long"))
            } else {
                serde_json::from_slice(&bytes)
                    .map_err(anyhow::Error::from)
                    .and_then(|c| wall.lock().unwrap().command(c))
            };
            let reply = result.unwrap_or_else(|e| format!("ERROR: {e}"));
            socket.write_all(reply.as_bytes()).await
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_home_office_inventory_is_not_a_control_or_capture_grant() {
        let rows: Vec<NiriWindow> = serde_json::from_str(
            r#"[{"id":41,"workspace_id":7,"app_id":"Editor","title":"local"},{"id":5,"app_id":null}]"#
        ).unwrap();
        assert_eq!(rows[0].id, 41);
        assert_eq!(rows[0].workspace_id, Some(7));
        assert!(rows[1].app_id.is_none());
        assert!(serde_json::from_str::<Command>(r#""Windows""#).is_err());
    }

    #[test]
    fn native_home_office_grid_and_custom_layout_are_independent() {
        let mut wall = Wall::default();
        let mut senders = vec![];
        for id in 1..=3 {
            let (tx, capture) = watch::channel(Status::Streaming(Arc::new(vec![id as u8])));
            senders.push(tx);
            wall.windows.insert(
                id,
                Window {
                    generation: Arc::new(()),
                    label: String::new(),
                    position: None,
                    capture,
                },
            );
        }
        let json = wall.command(Command::Inspect { page: None }).unwrap();
        let data: serde_json::Value =
            serde_json::from_str(json.strip_prefix("OK ").unwrap()).unwrap();
        assert_eq!(data["panels"][1]["state"], "live");
        assert_eq!(data["panels"].as_array().unwrap().len(), 3);
        wall.command(Command::Depth {
            id: 2,
            metres: 1.25,
        })
        .unwrap();
        assert_eq!(wall.windows[&2].position.unwrap().distance, 1.25);
        wall.command(Command::Reset { id: 2 }).unwrap();
        assert!(wall.windows[&2].position.is_none());
        let before = wall.snapshot();
        assert!(before[0].layout.x < 0. && before[1].layout.x > 0. && before[2].layout.x == 0.);
        assert!(before[2].layout.y < before[0].layout.y);
        wall.command(Command::Place {
            id: 2,
            x: -0.7,
            y: 0.1,
            distance: 0.75,
            width: 0.8,
        })
        .unwrap();
        assert_eq!(wall.snapshot().last().unwrap().pixels[0], 2);
        assert!(
            wall.command(Command::Distance { metres: f32::NAN })
                .is_err()
        );
        assert!(
            wall.command(Command::Place {
                id: 2,
                x: 0.,
                y: 0.,
                distance: 2.,
                width: -5.
            })
            .is_err()
        );
        wall.command(Command::Distance { metres: 2.2 }).unwrap();
        assert!(
            wall.snapshot()
                .iter()
                .all(|panel| panel.layout.distance == 2.2)
        );
        assert_eq!(wall.snapshot()[1].layout.x, -0.7);
        wall.command(Command::Grid).unwrap();
        assert_eq!(wall.snapshot()[1].layout.x, before[1].layout.x);
        senders[0].send_replace(Status::Closed("revoked".into()));
        assert_eq!(wall.snapshot().len(), 2);
        wall.command(Command::Remove { id: 2 }).unwrap();
        assert!(senders[1].is_closed());
        wall.command(Command::Clear).unwrap();
        assert!(wall.snapshot().is_empty());
        assert!(senders.iter().all(watch::Sender::is_closed));
    }

    #[test]
    fn native_home_office_revalidate_both_eyes_after_render() {
        let mut wall = Wall::default();
        let frame = |byte| Status::Streaming(Arc::new(vec![byte]));
        let mut sources = vec![];
        for id in 1..=2 {
            let (tx, capture) = watch::channel(frame(id as u8));
            sources.push(tx);
            wall.windows.insert(
                id,
                Window {
                    generation: Arc::new(()),
                    label: String::new(),
                    position: None,
                    capture,
                },
            );
        }
        let (panels, grants) = wall.render_inputs();
        let eye = || panels.iter().map(|p| p.pixels[0]).collect::<Vec<_>>();
        let left = eye();
        sources[0].send_replace(frame(9));
        assert!(wall.admit(&grants, || true)); // live video must not starve
        sources[1].send_replace(Status::Closed("revoked".into()));
        let right = eye();
        assert_eq!(left, right); // in-flight textures are still readable
        assert!(!wall.admit(&grants, || panic!("stale stereo pair admitted")));

        let (_, remaining) = wall.render_inputs();
        assert_eq!(remaining.0.len(), 1);
        assert!(wall.admit(&remaining, || true));
        wall.command(Command::Remove { id: 1 }).unwrap();
        assert!(sources[0].is_closed());
        assert!(!wall.admit(&remaining, || panic!("removed window admitted")));
        wall.command(Command::Clear).unwrap();
        assert!(wall.admit(&wall.render_inputs().1, || true));
    }

    #[tokio::test]
    async fn native_home_office_reader_publishes_only_complete_latest_frames() {
        let (tx, rx) = watch::channel(Status::Picking);
        let size = WIDTH * HEIGHT * 4;
        let mut input = vec![1; size];
        input.extend(vec![2; size]);
        input.extend_from_slice(&[3; 33]);
        assert!(
            portal::read_images(&mut input.as_slice(), &tx)
                .await
                .is_err()
        );
        let Status::Streaming(frame) = &*rx.borrow() else {
            panic!("frame missing")
        };
        assert_eq!(frame.len(), size);
        assert!(frame.iter().all(|&b| b == 2));
    }

    #[tokio::test]
    async fn native_home_office_controls_use_real_local_socket() {
        let path = std::env::temp_dir().join(format!("pico-office-{}.sock", uuid::Uuid::new_v4()));
        let listener = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let wall = std::sync::Mutex::new(Wall::default());
            serve(listener, &wall).await;
        });
        for (cmd, ok) in [
            (Command::List, true),
            (Command::Inspect { page: None }, true),
            (Command::Inspect { page: Some(2) }, false),
            (Command::Depth { id: 7, metres: 1.2 }, false),
            (Command::Reset { id: 7 }, false),
            (Command::Distance { metres: 0.1 }, false),
            (Command::Grid, true),
        ] {
            let mut peer = UnixStream::connect(&path).await.unwrap();
            peer.write_all(&serde_json::to_vec(&cmd).unwrap())
                .await
                .unwrap();
            peer.shutdown().await.unwrap();
            let mut reply = String::new();
            peer.read_to_string(&mut reply).await.unwrap();
            assert_eq!(reply.starts_with("OK"), ok);
        }
        server.abort();
        std::fs::remove_file(path).unwrap();
    }
}
