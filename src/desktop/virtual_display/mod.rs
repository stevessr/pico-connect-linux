//! Native Linux / KDE Plasma 6 Wayland Virtual Display manager via `org.freedesktop.portal.ScreenCast`
//! (`SourceType::Virtual`).
//!
//! On KDE Plasma 6 (`AvailableSourceTypes = 7`, supporting `Virtual`), opening a `Screencast`
//! portal session with `SourceType::Virtual` creates a REAL hardware-accelerated virtual display
//! inside KWin (visible in KDE Display Configuration, draggable/arrangable via `kscreen-doctor`,
//! and capturable via PipeWire `node_id`) without any kernel modules or dummy HDMI plugs!

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use ashpd::zbus;
use super::wayfire::{self, HeadlessOutput, OutputRegistry};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    StartCastOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};
use tokio::sync::{Mutex, Notify, watch};
use tracing::{info, warn};

use crate::desktop::display::{
    LogicalMonitorRect, detect_displays, detect_logical_rects, detect_virtual_output_rects, isolate_virtual_output,
};
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};

/// Pixel margins to crop from a combined workspace PipeWire stream (GStreamer `videocrop`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipeWireCrop {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PipeWireCrop {
    pub fn is_empty(&self) -> bool {
        self.left <= 0 && self.top <= 0 && self.right <= 0 && self.bottom <= 0
    }
}

/// A freshly opened PipeWire video source from the Wayland ScreenCast portal.
/// Each GStreamer `pipewiresrc` process MUST receive its own exclusive `pw_fd`
/// (a PipeWire remote fd is a stateful client Unix socket and cannot be shared).
pub struct PipeWireSource {
    pub node_id: u32,
    pub(super) physical_generation: Option<u64>,
    pub(super) portal_fd_required: bool,
    pub pw_fd: Option<OwnedFd>,
    pub crop: Option<PipeWireCrop>,
    /// Native (or post-crop) pixel dimensions `(width, height)` of this stream if known.
    pub capture_size: Option<(u32, u32)>,
}

/// Screencopy target for a niri-managed virtual DRM output (e.g. `Virtual-1` via `vkms`).
#[derive(Debug, Clone)]
pub struct VirtualCaptureTarget {
    pub output_name: String,
    pub width: u32,
    pub height: u32,
}

enum WayfirePortalOutput {
    /// The stream identified its output, but Wayfire IPC has not returned its ID yet.
    Named(String),
    Identified(HeadlessOutput),
}

struct WayfirePortalCleanup {
    registry: Arc<OutputRegistry>,
    session: Option<Arc<Session<Screencast>>>,
    output: Option<WayfirePortalOutput>,
    layout: Option<wayfire::PortalLayout>,
}

fn save_wayfire_virtual_token(path: &std::path::Path, token: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(uuid::Uuid::new_v4().to_string());
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = file
        .write_all(token.as_bytes())
        .and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result.context("saving the Wayfire virtual restore token")
}

enum ActiveVirtualBackend {
    Portal {
        proxy: Screencast,
        session: Session<Screencast>,
    },
    WayfirePortal {
        proxy: Screencast,
        session: Arc<Session<Screencast>>,
        output: HeadlessOutput,
    },
    WayfireMonitor {
        output: HeadlessOutput,
        proxy: Option<Arc<Screencast>>,
        session: Option<Arc<Session<Screencast>>>,
    },
    NiriDrmVirtual {
        output_name: String,
    },
    HyprlandHeadless {
        spec: crate::desktop::hyprland::HeadlessOutputSpec,
    },
}

pub struct ActiveVirtualDisplay {
    pub display_id: String,
    pub pipewire_node_id: u32,
    pub info: DisplayInfo,
    backend: Option<ActiveVirtualBackend>,
}

/// `(PipeWire node_id, optional workspace crop, native/cropped size)` of one mapped display.
type NodeMapping = (u32, Option<PipeWireCrop>, Option<(u32, u32)>);

// If a benchmark is cancelled while the screen picker is visible, close its
// session as well. The portal library does not close sessions on Drop.
struct PendingPortal(Option<Session<Screencast>>);
impl Drop for PendingPortal {
    fn drop(&mut self) {
        if let Some(session) = self.0.take()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(async move { let _ = session.close().await; });
        }
    }
}

struct PhysicalPortalState {
    temporary: bool,
    proxy: Screencast,
    session: Session<Screencast>,
    /// Mapped `display_id` -> `(PipeWire node_id, optional workspace crop, native/cropped size)`.
    nodes: HashMap<String, NodeMapping>,
    /// Legacy fallback for compositors without an exact per-monitor mapping (never used when
    /// the backend maps ScreenCast streams exactly, e.g. niri).
    fallback_node: Option<u32>,
    /// Displays the session was opened for (to re-open it when its streams end).
    displays: Vec<DisplayInfo>,
}

/// Default maximum number of virtual displays allowed per session / CLI invocation.
pub const DEFAULT_MAX_VIRTUAL_DISPLAYS: usize = 3;

/// Default refresh rate (Hz) used when creating virtual displays without an explicit override.
pub const DEFAULT_VIRTUAL_DISPLAY_FPS: u32 = 90;

#[derive(Clone)]
pub struct VirtualDisplayManager {
    inner: Arc<Mutex<HashMap<String, ActiveVirtualDisplay>>>,
    targets: Arc<std::sync::RwLock<HashMap<String, VirtualCaptureTarget>>>,
    physical: Arc<Mutex<Option<PhysicalPortalState>>>,
    physical_request: Arc<Mutex<()>>,
    physical_generation: Arc<AtomicU64>,
    physical_in_flight: Arc<AtomicBool>,
    physical_notify: Arc<Notify>,
    wayfire_capture: Arc<Mutex<()>>,
    wayfire_outputs: Arc<std::sync::RwLock<Option<Arc<OutputRegistry>>>>,
    pending_wayfire_portal_cleanup: Arc<Mutex<HashMap<String, WayfirePortalCleanup>>>,
    niri_create_lock: Arc<Mutex<()>>,
    create_lock: Arc<Mutex<()>>,
    max_displays: Arc<AtomicUsize>,
    next_id: Arc<AtomicU64>,
    /// Physical display ids shared in the ScreenCast dialog; `None` while unknown (no session
    /// yet, or a compositor whose streams cannot be matched to monitors).
    shared: Arc<watch::Sender<Option<Vec<String>>>>,
}

impl Default for VirtualDisplayManager {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            targets: Arc::new(std::sync::RwLock::new(HashMap::new())),
            physical: Arc::new(Mutex::new(None)),
            physical_request: Arc::new(Mutex::new(())),
            physical_generation: Arc::new(AtomicU64::new(0)),
            physical_in_flight: Arc::new(AtomicBool::new(false)),
            physical_notify: Arc::new(Notify::new()),
            wayfire_capture: Arc::new(Mutex::new(())),
            wayfire_outputs: Arc::new(std::sync::RwLock::new(None)),
            pending_wayfire_portal_cleanup: Arc::new(Mutex::new(HashMap::new())),
            niri_create_lock: Arc::new(Mutex::new(())),
            create_lock: Arc::new(Mutex::new(())),
            max_displays: Arc::new(AtomicUsize::new(DEFAULT_MAX_VIRTUAL_DISPLAYS)),
            shared: Arc::new(watch::channel(None).0),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }
}

fn restore_token_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(
        base.join("pico-connect-linux")
            .join("screencast_restore_token"),
    )
}

fn load_restore_token() -> Option<String> {
    let p = restore_token_path()?;
    let s = std::fs::read_to_string(p).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn save_restore_token(token: &str) {
    if token.is_empty() {
        return;
    }
    if let Some(p) = restore_token_path() {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = p.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            file.write_all(token.as_bytes())?;
            std::fs::rename(&tmp, &p)
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            warn!(err = %e, "{}", crate::i18n::tr("could not persist ScreenCast restore token", "无法保存 ScreenCast 授权恢复令牌"));
        }
    }
}


mod manager;
#[cfg(test)]
mod tests;

/// Merge by manager ID and, for niri DRM virtual connectors, by exact connector name.
pub fn merge_display_lists(mut detected: Vec<DisplayInfo>, managed: Vec<DisplayInfo>) -> Vec<DisplayInfo> {
    for mut v in managed {
        let matches = |d: &DisplayInfo| d.display_id == v.display_id
            || (v.display_name.starts_with("Virtual-") && d.display_name == v.display_name);
        if let Some(os) = detected.iter().find(|d| matches(d) && d.display_type != DisplayType::KDisplayTypePicoVirtual as i32) {
            v.origin_x = os.origin_x;
            v.origin_y = os.origin_y;
            v.main_display = os.main_display;
            v.rotation_clockwise_degree = os.rotation_clockwise_degree;
            if os.refresh_rate_khz > 0 { v.refresh_rate_khz = os.refresh_rate_khz; }
            if os.current_resolution.is_some() { v.current_resolution = os.current_resolution.clone(); }
        }
        detected.retain(|d| d.display_id != v.display_id
            && !(v.display_name.starts_with("Virtual-") && d.display_name == v.display_name));
        detected.push(v);
    }
    let mut ids = std::collections::HashSet::new();
    detected.retain(|d| ids.insert(d.display_id.clone()));
    detected
}


pub fn validate_virtual_mode(width: u32, height: u32, fps: u32) -> anyhow::Result<(u32,u32,u32)> {
    anyhow::ensure!((320..=4096).contains(&width) && (240..=4096).contains(&height) && width % 2 == 0 && height % 2 == 0, "virtual display requires even dimensions within 320×240–4096×4096");
    anyhow::ensure!((1..=165).contains(&fps), "virtual display refresh must be 1–165 Hz");
    Ok((width,height,fps.max(60)))
}

async fn layout_outputs() -> HashMap<String, LogicalMonitorRect> {
    tokio::task::spawn_blocking(detect_virtual_output_rects)
        .await
        .unwrap_or_default()
}

/// The output that a just-created virtual monitor added to the layout (KWin lays it out a
/// moment after the portal answers). `None` if the backend does not list it.
async fn new_layout_output(
    before: &HashMap<String, LogicalMonitorRect>,
) -> Option<(String, LogicalMonitorRect)> {
    for _ in 0..10 {
        let mut new: Vec<(String, LogicalMonitorRect)> = layout_outputs()
            .await
            .into_iter()
            .filter(|(name, _)| !before.contains_key(name))
            .collect();
        if new.len() == 1 {
            return new.pop();
        }
        if new.len() > 1 {
            let names: Vec<&String> = new.iter().map(|(n, _)| n).collect();
            warn!(
                ?names,
                "several new outputs after creating a virtual display"
            );
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

