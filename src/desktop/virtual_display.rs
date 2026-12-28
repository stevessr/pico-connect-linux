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
use std::process::Command;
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
        output_name: String,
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

impl VirtualDisplayManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_displays(max_displays: usize) -> Self {
        let mgr = Self::default();
        mgr.set_max_displays(max_displays);
        mgr
    }

    pub fn set_max_displays(&self, max_displays: usize) {
        self.max_displays
            .store(max_displays.clamp(1, 31), Ordering::Release);
    }

    pub fn max_displays(&self) -> usize {
        self.max_displays.load(Ordering::Acquire).clamp(1, 31)
    }

    async fn wayfire_output_registry(&self) -> Result<Arc<OutputRegistry>> {
        let registry = OutputRegistry::open().await?;
        *self.wayfire_outputs.write().unwrap() = Some(registry.clone());
        Ok(registry)
    }

    pub(crate) async fn clean_up_wayfire_outputs(&self) {
        if super::wayfire::is_wayfire()
            && let Err(error) = self.wayfire_output_registry().await
        {
            warn!(%error, "could not clean up Wayfire virtual outputs");
        }
    }

    /// Whether virtual display creation on the current desktop may show a desktop dialog
    /// (ScreenCast portal on KDE/GNOME, or `pkexec` on niri when `vkms` / configfs outputs must be created).
    pub fn needs_dialog_for_virtual() -> bool {
        Self::needs_dialog_for_outputs(&[])
    }

    /// Instance-aware check that accounts for `Virtual-*` outputs already managed by this manager.
    pub fn needs_dialog(&self) -> bool {
        let managed = self.managed_output_names();
        Self::needs_dialog_for_outputs(&managed)
    }

    fn needs_dialog_for_outputs(managed_outputs: &[String]) -> bool {
        if !super::niri::active() {
            return true;
        }
        let is_non_root = unsafe { libc::geteuid() } != 0;
        is_non_root
            && super::niri::find_available_virtual_output(managed_outputs).is_none()
            && (!std::path::Path::new("/sys/module/vkms").exists()
                || !std::path::Path::new("/sys/kernel/config/vkms/pico").exists())
    }

    /// Create a virtual monitor.
    ///
    /// On niri (which does not implement `org.gnome.Mutter.ScreenCast.Session.RecordVirtual`),
    /// uses a niri-controlled `Virtual-*` DRM output (via `vkms`) so niri manages its layout,
    /// windows, screencopy capture, and virtual pointer input natively.
    /// Elsewhere (KDE Plasma 6, GNOME), uses `org.freedesktop.portal.ScreenCast` (`SourceType::Virtual`).
    pub async fn create_virtual_display(
        &self,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(DisplayInfo, Option<u32>)> {
        let (width, height, fps) = validate_virtual_mode(width, height, fps)?;
        let _creation = self.create_lock.lock().await;
        let current_count = self.inner.lock().await.len();
        let max = self.max_displays();
        anyhow::ensure!(
            current_count < max,
            "virtual display limit reached ({current_count}/{max}); raise with --max-virtual-displays"
        );

        let idx = self.next_id.fetch_add(1, Ordering::Relaxed);
        let display_id = (1000 + idx).to_string();

        if super::niri::active() {
            return self
                .create_niri_virtual_display(&display_id, width, height, fps)
                .await;
        }

        if super::hyprland::active() {
            let output_name = format!("{}{idx}", super::hyprland::VIRTUAL_PREFIX);
            let name = output_name.clone();
            let mon = tokio::task::spawn_blocking(move || {
                super::hyprland::create_headless_output(&name, width, height, fps)
            })
            .await
            .context("Hyprland headless virtual display task panicked")??;
            let (sw, sh) = mon
                .as_ref()
                .map(|m| (m.width.max(320) as u32, m.height.max(240) as u32))
                .unwrap_or((width, height));
            let (ox, oy) = mon.as_ref().map(|m| (m.x, m.y)).unwrap_or((1920, 0));
            let info = DisplayInfo {
                display_id: display_id.clone(),
                display_type: DisplayType::KDisplayTypePicoVirtual as i32,
                display_name: output_name.clone(),
                refresh_rate_khz: fps.max(60) as i32 * 1000,
                main_display: false,
                connected: true,
                capturable: Some(true),
                origin_x: ox as f32,
                origin_y: oy as f32,
                current_resolution: Some(Resolution {
                    width: sw as f32,
                    height: sh as f32,
                    scale: 1.0,
                }),
                resolution_list: super::display::standard_resolutions(sw as f32, sh as f32),
                rotation_clockwise_degree: 0,
            };
            if let Ok(mut t) = self.targets.write() {
                t.insert(
                    display_id.clone(),
                    VirtualCaptureTarget {
                        output_name: output_name.clone(),
                        width: sw,
                        height: sh,
                    },
                );
            }
            info!(
                id = %display_id,
                output = %output_name,
                w = sw,
                h = sh,
                x = ox,
                y = oy,
                "created Hyprland headless virtual display"
            );
            self.inner.lock().await.insert(
                display_id.clone(),
                ActiveVirtualDisplay {
                    display_id,
                    pipewire_node_id: 0,
                    info: info.clone(),
                    backend: Some(ActiveVirtualBackend::HyprlandHeadless { output_name }),
                },
            );
            return Ok((info, None));
        }

        if wayfire::is_wayfire() {
            self.retry_wayfire_portal_cleanup().await;
            if std::env::var_os("PICO_WAYFIRE_EXPERIMENTAL_VIRTUAL").as_deref()
                == Some(std::ffi::OsStr::new("1"))
            {
                return self
                    .create_experimental_wayfire_virtual(display_id, width, height)
                    .await;
            }
            let registry = self.wayfire_output_registry().await?;
            let (output, info) =
                HeadlessOutput::create(registry, display_id.clone(), width, height).await?;
            info!(id = %display_id, output = %info.display_name, "created Wayfire virtual display");
            self.inner.lock().await.insert(
                display_id.clone(),
                ActiveVirtualDisplay {
                    display_id,
                    pipewire_node_id: 0,
                    info: info.clone(),
                    backend: Some(ActiveVirtualBackend::WayfireMonitor {
                        output,
                        proxy: None,
                        session: None,
                    }),
                },
            );
            return Ok((info, None));
        }

        let outputs_before = layout_outputs().await;
        match self
            .try_create_portal_virtual(&display_id, width, height, fps)
            .await
        {
            Ok((info, node_id, proxy, session)) => {
                match new_layout_output(&outputs_before).await {
                    Some((output, _)) => {
                        let name = info.display_name.clone();
                        let rect = tokio::task::spawn_blocking(move || {
                            isolate_virtual_output(&output, &name).map(|r| (output, r))
                        })
                        .await
                        .ok()
                        .flatten();
                        info!(id = %display_id, ?rect, "virtual display's compositor output");
                    }
                    None => {
                        warn!(id = %display_id, "virtual display's compositor output not found")
                    }
                }
                info!(
                    id = %display_id,
                    node_id,
                    w = info.current_resolution.as_ref().map(|r| r.width).unwrap_or(width as f32),
                    h = info.current_resolution.as_ref().map(|r| r.height).unwrap_or(height as f32),
                    "{}",
                    crate::i18n::tr("created native Wayland/KDE virtual display via ScreenCast portal", "已通过 ScreenCast 门户创建原生 Wayland/KDE 虚拟显示器")
                );
                self.inner.lock().await.insert(
                    display_id.clone(),
                    ActiveVirtualDisplay {
                        display_id,
                        pipewire_node_id: node_id,
                        info: info.clone(),
                        backend: Some(ActiveVirtualBackend::Portal { proxy, session }),
                    },
                );
                Ok((info, Some(node_id)))
            }
            Err(e) => {
                warn!(err = %e, "{}", crate::i18n::tr("ScreenCast virtual display creation failed or rejected by user", "ScreenCast 虚拟显示器创建失败或被用户拒绝"));
                Err(e)
            }
        }
    }

    fn ensure_niri_virtual_output_blocking(
        exclude: &[String],
        connector_count: usize,
    ) -> Result<String> {
        if let Some(name) = super::niri::find_available_virtual_output(exclude) {
            return Ok(name);
        }
        let before_virtuals: Vec<String> = super::niri::list_virtual_outputs()
            .into_iter()
            .map(|(n, _)| n)
            .collect();

        let need_vkms_setup = !std::path::Path::new("/sys/module/vkms").exists()
            || !std::path::Path::new("/sys/kernel/config/vkms/pico").exists();
        if need_vkms_setup {
            let max_idx = connector_count.clamp(1, 31) - 1;
            let script = format!(
                r#"
set -e
if [ ! -d /sys/module/vkms ]; then
  modprobe vkms create_default_dev=0 2>/dev/null || modprobe vkms
  i=0
  while [ ! -d /sys/kernel/config/vkms ] && [ "$i" -lt 20 ]; do
    sleep 0.05
    i=$((i + 1))
  done
fi
if [ -d /sys/kernel/config/vkms ] && [ ! -d /sys/kernel/config/vkms/pico ]; then
  DEV=/sys/kernel/config/vkms/pico
  mkdir -p "$DEV"
  i=0
  while [ "$i" -le {max_idx} ]; do
    n=$((i + 1))
    st=1
    for p in /sys/class/drm/card*-Virtual-"$n"/status; do
      if [ -e "$p" ]; then st=2; break; fi
    done
    mkdir -p "$DEV/crtcs/crtc$i"
    mkdir -p "$DEV/planes/primary$i"
    echo 1 > "$DEV/planes/primary$i/type"
    ln -s "$DEV/crtcs/crtc$i" "$DEV/planes/primary$i/possible_crtcs/crtc$i"
    mkdir -p "$DEV/planes/cursor$i"
    echo 2 > "$DEV/planes/cursor$i/type"
    ln -s "$DEV/crtcs/crtc$i" "$DEV/planes/cursor$i/possible_crtcs/crtc$i"
    mkdir -p "$DEV/encoders/enc$i"
    ln -s "$DEV/crtcs/crtc$i" "$DEV/encoders/enc$i/possible_crtcs/crtc$i"
    mkdir -p "$DEV/connectors/conn$i"
    echo "$st" > "$DEV/connectors/conn$i/status"
    ln -s "$DEV/encoders/enc$i" "$DEV/connectors/conn$i/possible_encoders/enc$i"
    i=$((i + 1))
  done
  echo 1 > "$DEV/enabled"
fi
"#
            );
            let is_root = unsafe { libc::geteuid() } == 0;
            let status = if is_root {
                Command::new("sh").args(["-c", &script]).status()
            } else {
                Command::new("pkexec").args(["sh", "-c", &script]).status()
            };
            if let Ok(st) = status
                && st.success()
            {
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if let Some(chosen) = super::niri::find_available_virtual_output(exclude) {
                        // Niri may auto-enable newly connected Virtual-* outputs; disable any
                        // extra ones that were not requested so they stay idle until needed.
                        for (vname, is_enabled) in super::niri::list_virtual_outputs() {
                            if is_enabled
                                && vname != chosen
                                && !before_virtuals.contains(&vname)
                                && !exclude.contains(&vname)
                            {
                                let _ = super::niri::set_virtual_output_enabled(
                                    &vname, false, 0, 0, 0, None,
                                );
                            }
                        }
                        return Ok(chosen);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        super::niri::find_available_virtual_output(exclude).ok_or_else(|| {
            anyhow::anyhow!(
                "no Virtual-* output available in niri; load `vkms` and ensure /sys/kernel/config/vkms is available so niri can provide multiple virtual displays"
            )
        })
    }

    async fn enable_niri_virtual_output_right(
        output_name: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<f32> {
        let out_for_pos = output_name.to_string();
        let existing = tokio::task::spawn_blocking(detect_displays)
            .await
            .unwrap_or_default();
        let origin_x = existing
            .iter()
            .filter(|d| d.display_name != out_for_pos)
            .filter_map(|d| {
                d.current_resolution
                    .as_ref()
                    .map(|r| d.origin_x + r.width)
            })
            .fold(0.0_f32, f32::max);

        let out_c = output_name.to_string();
        tokio::task::spawn_blocking(move || {
            let logical_right = super::niri::Layout::query()
                .map(|l| {
                    l.rects()
                        .into_iter()
                        .filter(|(n, _)| n != &out_c)
                        .map(|(_, r)| r.x + r.width)
                        .max()
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            super::niri::set_virtual_output_enabled(
                &out_c,
                true,
                width,
                height,
                fps,
                Some((logical_right, 0)),
            )
        })
        .await
        .context("niri Virtual output task panicked")??;
        Ok(origin_x)
    }

    /// Create and enable a niri `Virtual-*` display from CLI without tying its lifetime to a session.
    pub async fn create_niri_virtual_display_standalone(
        width: u32,
        height: u32,
        fps: u32,
        max_displays: usize,
    ) -> Result<DisplayInfo> {
        anyhow::ensure!(
            super::niri::active(),
            "CLI virtual display creation is only supported under niri"
        );
        let max = max_displays.clamp(1, 31);
        let virtuals = tokio::task::spawn_blocking(super::niri::list_virtual_outputs)
            .await
            .context("listing niri virtual outputs panicked")?;
        let active_virtuals: Vec<String> = virtuals
            .into_iter()
            .filter_map(|(name, enabled)| enabled.then_some(name))
            .collect();
        anyhow::ensure!(
            active_virtuals.len() < max,
            "virtual display limit reached ({}/{}); raise with --max-virtual-displays",
            active_virtuals.len(),
            max
        );

        let output_name = tokio::task::spawn_blocking(move || {
            Self::ensure_niri_virtual_output_blocking(&active_virtuals, max.max(5))
        })
        .await
        .context("niri Virtual output lookup panicked")??;

        let origin_x =
            Self::enable_niri_virtual_output_right(&output_name, width, height, fps).await?;

        Ok(DisplayInfo {
            display_id: output_name.clone(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            display_name: output_name,
            refresh_rate_khz: fps.max(60) as i32 * 1000,
            main_display: false,
            connected: true,
            capturable: Some(true),
            origin_x,
            origin_y: 0.0,
            current_resolution: Some(Resolution {
                width: width as f32,
                height: height as f32,
                scale: 1.0,
            }),
            resolution_list: super::display::standard_resolutions(width as f32, height as f32),
            rotation_clockwise_degree: 0,
        })
    }

    /// List all niri `Virtual-*` outputs and their active geometry if enabled.
    pub fn list_niri_virtual_displays()
    -> Result<Vec<(String, Option<(u32, u32, i32, i32, i32)>)>> {
        anyhow::ensure!(
            super::niri::active(),
            "CLI virtual display listing is only supported under niri"
        );
        super::niri::virtual_output_summaries()
    }

    /// Disable a specific niri `Virtual-*` output, or all enabled `Virtual-*` outputs when `target` is `None`/empty.
    pub fn disable_niri_virtual_displays(target: Option<&str>) -> Result<Vec<String>> {
        anyhow::ensure!(
            super::niri::active(),
            "CLI virtual display disable is only supported under niri"
        );
        let virtuals = super::niri::list_virtual_outputs();
        let requested = target.map(str::trim).filter(|s| !s.is_empty());
        let to_disable: Vec<String> = match requested {
            None => virtuals
                .into_iter()
                .filter_map(|(name, enabled)| enabled.then_some(name))
                .collect(),
            Some(spec) => {
                let normalized = if spec.chars().all(|c| c.is_ascii_digit()) {
                    format!("Virtual-{spec}")
                } else {
                    spec.to_string()
                };
                let found = virtuals
                    .into_iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&normalized))
                    .map(|(name, _)| name)
                    .ok_or_else(|| anyhow::anyhow!("unknown niri virtual output: {spec}"))?;
                vec![found]
            }
        };

        for name in &to_disable {
            super::niri::set_virtual_output_enabled(name, false, 0, 0, 0, None)?;
        }
        Ok(to_disable)
    }

    /// Delete a specific niri `Virtual-*` output (disconnecting its VKMS ConfigFS connector),
    /// or delete all virtual displays when `target` is `None`/empty (tearing down `/sys/kernel/config/vkms/pico`
    /// and unloading `vkms` if unused).
    pub fn delete_niri_virtual_displays(target: Option<&str>) -> Result<Vec<String>> {
        anyhow::ensure!(
            super::niri::active(),
            "CLI virtual display deletion is only supported under niri"
        );
        let virtuals = super::niri::list_virtual_outputs();
        let requested = target.map(str::trim).filter(|s| !s.is_empty());

        let targets_to_delete: Vec<String> = match requested {
            None => virtuals.iter().map(|(name, _)| name.clone()).collect(),
            Some(spec) => {
                let normalized = if spec.chars().all(|c| c.is_ascii_digit()) {
                    format!("Virtual-{spec}")
                } else {
                    spec.to_string()
                };
                let found = virtuals
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&normalized))
                    .map(|(name, _)| name.clone())
                    .ok_or_else(|| anyhow::anyhow!("unknown niri virtual output: {spec}"))?;
                vec![found]
            }
        };

        for (name, enabled) in &virtuals {
            if *enabled && targets_to_delete.contains(name) {
                let _ = super::niri::set_virtual_output_enabled(name, false, 0, 0, 0, None);
            }
        }

        let is_root = unsafe { libc::geteuid() } == 0;
        let run_priv = |script: &str| -> Result<()> {
            let status = if is_root {
                Command::new("sh").args(["-c", script]).status()
            } else {
                Command::new("pkexec").args(["sh", "-c", script]).status()
            }
            .context("running privileged vkms cleanup")?;
            anyhow::ensure!(status.success(), "vkms cleanup failed (exit {status})");
            Ok(())
        };

        if requested.is_none() {
            let has_configfs = std::path::Path::new("/sys/kernel/config/vkms/pico").exists();
            let has_vkms = std::path::Path::new("/sys/module/vkms").exists();
            if has_configfs || has_vkms {
                let script = r#"
set -e
for DEV in /sys/kernel/config/vkms/*; do
  [ -d "$DEV" ] || continue
  if [ -e "$DEV/enabled" ]; then
    echo 0 > "$DEV/enabled" 2>/dev/null || true
  fi
  rm -f "$DEV"/planes/*/possible_crtcs/* "$DEV"/encoders/*/possible_crtcs/* "$DEV"/connectors/*/possible_encoders/* 2>/dev/null || true
  rmdir "$DEV"/connectors/* "$DEV"/encoders/* "$DEV"/planes/* "$DEV"/crtcs/* "$DEV" 2>/dev/null || true
done
modprobe -r vkms 2>/dev/null || true
"#;
                run_priv(script)?;
            }
            return Ok(targets_to_delete);
        }

        let target_name = &targets_to_delete[0];
        let mut conn_idx: Option<usize> = None;
        if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
            let mut pico_card: Option<String> = None;
            for entry in entries.flatten() {
                let fname = entry.file_name().to_string_lossy().to_string();
                if fname.ends_with(&format!("-{target_name}"))
                    && let Ok(link) = std::fs::read_link(entry.path())
                    && link.to_string_lossy().contains("/faux/pico/")
                {
                    pico_card = fname.split('-').next().map(str::to_string);
                    break;
                }
            }
            if let Some(card) = pico_card {
                let prefix = format!("{card}-Virtual-");
                let mut nums: Vec<u32> = std::fs::read_dir("/sys/class/drm")
                    .ok()
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|e| {
                        let s = e.file_name().to_string_lossy().to_string();
                        s.strip_prefix(&prefix)?.parse::<u32>().ok()
                    })
                    .collect();
                nums.sort_unstable();
                if let Some(target_num) = target_name
                    .strip_prefix("Virtual-")
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    conn_idx = nums.iter().position(|&n| n == target_num);
                }
            }
        }

        if let Some(idx) = conn_idx {
            let conn_status = format!("/sys/kernel/config/vkms/pico/connectors/conn{idx}/status");
            if std::path::Path::new(&conn_status).exists() {
                let script = format!("echo 2 > '{conn_status}'");
                run_priv(&script)?;
                return Ok(targets_to_delete);
            }
        }

        anyhow::bail!(
            "{target_name} belongs to the default vkms device and cannot be removed individually; use `virtual-display disable {target_name}` or `virtual-display delete` to remove all"
        );
    }

    async fn create_niri_virtual_display(
        &self,
        display_id: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(DisplayInfo, Option<u32>)> {
        let _create_guard = self.niri_create_lock.lock().await;
        let managed_outputs: Vec<String> = self
            .targets
            .read()
            .map(|t| t.values().map(|v| v.output_name.clone()).collect())
            .unwrap_or_default();

        let connector_count = self.max_displays().max(5);
        let managed_for_lookup = managed_outputs.clone();
        let output_name = tokio::task::spawn_blocking(move || {
            Self::ensure_niri_virtual_output_blocking(&managed_for_lookup, connector_count)
        })
        .await
        .context("niri Virtual output lookup panicked")??;

        let origin_x =
            Self::enable_niri_virtual_output_right(&output_name, width, height, fps).await?;

        let info = DisplayInfo {
            display_id: display_id.to_string(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            display_name: output_name.clone(),
            refresh_rate_khz: fps.max(60) as i32 * 1000,
            main_display: false,
            connected: true,
            capturable: Some(true),
            origin_x,
            origin_y: 0.0,
            current_resolution: Some(Resolution {
                width: width as f32,
                height: height as f32,
                scale: 1.0,
            }),
            resolution_list: super::display::standard_resolutions(width as f32, height as f32),
            rotation_clockwise_degree: 0,
        };
        if let Ok(mut t) = self.targets.write() {
            t.insert(
                display_id.to_string(),
                VirtualCaptureTarget {
                    output_name: output_name.clone(),
                    width,
                    height,
                },
            );
        }
        self.inner.lock().await.insert(
            display_id.to_string(),
            ActiveVirtualDisplay {
                display_id: display_id.to_string(),
                pipewire_node_id: 0,
                info: info.clone(),
                backend: Some(ActiveVirtualBackend::NiriDrmVirtual {
                    output_name: output_name.clone(),
                }),
            },
        );
        info!(id = %display_id, output = %output_name, width, height, "{}", crate::i18n::tr("enabled niri-controlled Virtual DRM output", "已启用 niri 控制的虚拟 DRM 输出"));
        Ok((info, None))
    }

    /// Spawn a background task to acquire the Wayland `org.freedesktop.portal.ScreenCast`
    /// (`SourceType::MONITOR`) session without ever blocking the PICO KeepAlive/RPC loop.
    /// Safe to call multiple times: deduplicated by `physical_in_flight`.
    pub fn ensure_physical_monitors_bg(&self, displays: Vec<DisplayInfo>) {
        if self.physical_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        let mgr = self.clone();
        tokio::spawn(async move {
            mgr.ensure_physical_monitors(&displays).await;
            mgr.physical_in_flight.store(false, Ordering::Release);
            mgr.physical_notify.notify_waiters();
        });
    }

    /// Returns whether a physical portal request is currently waiting for user approval.
    pub fn is_physical_in_flight(&self) -> bool {
        self.physical_in_flight.load(Ordering::Acquire)
    }

    /// Wait until an in-flight physical portal request finishes (or returns immediately if idle).
    pub async fn wait_physical_attempt(&self) {
        let notified = self.physical_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.physical_in_flight.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }

    /// Open (or reuse) a Wayland `org.freedesktop.portal.ScreenCast` (`SourceType::MONITOR`)
    /// session for physical desktop displays. Uses `PersistMode::ExplicitlyRevoked` + restore token
    /// so the KDE/GNOME permission dialog is shown at most once.
    pub async fn ensure_physical_monitors(&self, displays: &[DisplayInfo]) {
        let _request = self.physical_request.lock().await;
        self.ensure_physical_monitors_locked(displays).await;
    }

    async fn ensure_physical_monitors_locked(&self, displays: &[DisplayInfo]) {
        if self.physical.lock().await.is_some() {
            return;
        }
        match Self::open_physical_portal(displays, false, false).await {
            Ok(state) => {
                info!(
                    mapped = ?state.nodes,
                    "{}",
                    crate::i18n::tr("Wayland ScreenCast portal physical monitor capture active", "Wayland ScreenCast 门户物理显示器采集已激活")
                );
                let mut guard = self.physical.lock().await;
                if guard.is_none() {
                    self.publish_shared(&state);
                    *guard = Some(state);
                    self.physical_generation.fetch_add(1, Ordering::AcqRel);
                } else {
                    let _ = state.session.close().await;
                }
            }
            Err(e) => {
                warn!(err = %e, "{}", crate::i18n::tr("Wayland ScreenCast physical monitor portal unavailable", "Wayland ScreenCast 物理显示器门户不可用"));
            }
        }
    }

    /// One explicit, nonpersistent grant. This manager is never shared with a live peer.
    pub(super) async fn open_benchmark_portal(&self, displays: &[DisplayInfo]) -> Result<()> {
        let state = Self::open_physical_portal(displays, true, true).await?;
        *self.physical.lock().await = Some(state);
        Ok(())
    }

    /// Open the physical-monitor ScreenCast session. With `ask_again` the saved restore token
    /// is not used, so the portal shows its monitor dialog.
    async fn open_physical_portal(
        displays: &[DisplayInfo],
        ask_again: bool,
        temporary: bool,
    ) -> Result<PhysicalPortalState> {
        let proxy = Screencast::new()
            .await
            .context("connecting to org.freedesktop.portal.ScreenCast")?;
        let session = proxy
            .create_session(CreateSessionOptions::default())
            .await
            .context("ScreenCast CreateSession")?;

        let mut pending = PendingPortal(Some(session));
        let session = pending.0.as_ref().unwrap();
        let saved_token = if ask_again {
            None
        } else {
            load_restore_token()
        };
        if !temporary { info!(restore = saved_token.is_some(), "{}", crate::i18n::tr("requesting one persistent ScreenCast session for all physical monitors", "正在为所有物理显示器申请统一的持久 ScreenCast 会话")); }
        let select_opts = SelectSourcesOptions::default()
            .set_cursor_mode(CursorMode::EMBEDDED)
            .set_sources(SourceType::MONITOR)
            .set_multiple(true)
            .set_restore_token(saved_token.as_deref())
            .set_persist_mode(if temporary { PersistMode::DoNot } else { PersistMode::ExplicitlyRevoked });
        proxy
            .select_sources(session, select_opts)
            .await
            .context("ScreenCast SelectSources(Monitor)")?
            .response()
            .context("ScreenCast SelectSources response")?;

        let response = proxy
            .start(session, None, StartCastOptions::default())
            .await
            .context("ScreenCast Start")?
            .response()
            .context("ScreenCast Start response")?;

        if !temporary && let Some(tok) = response.restore_token() {
            save_restore_token(tok);
        } else if !temporary {
            if let Some(path) = restore_token_path() {
                let _ = std::fs::remove_file(path);
            }
            info!("{}", crate::i18n::tr("ScreenCast portal did not grant persistent authorization", "ScreenCast 门户未授予持久授权"));
        }

        let streams = response.streams();
        if streams.is_empty() {
            return Err(anyhow::anyhow!(
                "ScreenCast portal returned 0 monitor streams"
            ));
        }

        let physical_displays: Vec<&DisplayInfo> = displays
            .iter()
            .filter(|d| d.display_type != DisplayType::KDisplayTypePicoVirtual as i32)
            .collect();
        let logical_rects = tokio::task::spawn_blocking(detect_logical_rects)
            .await
            .unwrap_or_default();

        let mut nodes: HashMap<String, NodeMapping> = HashMap::new();
        let mut first_node = None;
        let mut used_display_ids = std::collections::HashSet::new();

        // Check whether KDE granted a single combined workspace stream covering all physical monitors
        // (e.g. `pos=None, size=Some((3000, 1920))`). If so, automatically compute per-monitor
        // `videocrop` rectangles so each display renders ONLY its own monitor with zero squishing!
        let mut mapped_via_workspace_crop = false;
        // Backends that know which output each ScreenCast stream shows (niri) map streams
        // exactly; others (KDE) match by position/size and may crop a combined workspace stream.
        let backend = super::backend::primary();
        let cast_outputs = tokio::task::spawn_blocking(move || backend.screencast_outputs())
            .await
            .ok()
            .flatten();
        let exact = cast_outputs.is_some();
        let cast_outputs = cast_outputs.unwrap_or_default();
        if !exact && streams.len() == 1 && logical_rects.len() > 1 {
            let s = &streams[0];
            if s.position().is_none()
                && let Some((sw, sh)) = s.size()
            {
                let min_x = logical_rects.values().map(|r| r.x).min().unwrap_or(0);
                let min_y = logical_rects.values().map(|r| r.y).min().unwrap_or(0);
                let max_x = logical_rects
                    .values()
                    .map(|r| r.x + r.width)
                    .max()
                    .unwrap_or(1);
                let max_y = logical_rects
                    .values()
                    .map(|r| r.y + r.height)
                    .max()
                    .unwrap_or(1);
                let bbox_w = (max_x - min_x).max(1);
                let bbox_h = (max_y - min_y).max(1);
                if sw >= bbox_w - 8 && sh >= bbox_h - 8 {
                    let sx = sw as f64 / bbox_w as f64;
                    let sy = sh as f64 / bbox_h as f64;
                    if (sx - sy).abs() / sx.max(sy) < 0.15 {
                        let nid = s.pipe_wire_node_id();
                        first_node.get_or_insert(nid);
                        info!(
                            pw_node = nid,
                            stream_w = sw,
                            stream_h = sh,
                            bbox_w,
                            bbox_h,
                            "{}",
                            crate::i18n::tr("portal granted combined workspace PipeWire stream; splitting per monitor via videocrop", "门户授予了合并工作区 PipeWire 流；正在通过 videocrop 按显示器拆分")
                        );
                        for d in &physical_displays {
                            let Some(rect) = logical_rects.get(&d.display_name) else {
                                continue;
                            };
                            let left =
                                ((rect.x - min_x) as f64 * sx).round().clamp(0.0, sw as f64) as i32;
                            let top =
                                ((rect.y - min_y) as f64 * sy).round().clamp(0.0, sh as f64) as i32;
                            let cw = (((rect.width as f64 * sx)
                                .round()
                                .clamp(2.0, (sw - left).max(2) as f64)
                                as i32)
                                & !1)
                                .max(2);
                            let ch = (((rect.height as f64 * sy)
                                .round()
                                .clamp(2.0, (sh - top).max(2) as f64)
                                as i32)
                                & !1)
                                .max(2);
                            let right = (sw - left - cw).max(0);
                            let bottom = (sh - top - ch).max(0);
                            let crop = PipeWireCrop {
                                left,
                                top,
                                right,
                                bottom,
                            };
                            info!(
                                display = %d.display_id,
                                name = %d.display_name,
                                pw_node = nid,
                                left,
                                top,
                                right,
                                bottom,
                                crop_w = cw,
                                crop_h = ch,
                                "{}",
                                crate::i18n::tr("mapped physical monitor via combined workspace videocrop", "已通过合并工作区 videocrop 映射物理显示器")
                            );
                            nodes.insert(
                                d.display_id.clone(),
                                (nid, Some(crop), Some((cw as u32, ch as u32))),
                            );
                        }
                        mapped_via_workspace_crop = !nodes.is_empty();
                    }
                }
            }
        }

        if !mapped_via_workspace_crop {
            for s in streams {
                let nid = s.pipe_wire_node_id();
                first_node.get_or_insert(nid);
                let pos = s.position();
                let size = s.size();
                info!(
                    pw_node = nid,
                    pos = ?pos,
                    size = ?size,
                    "{}",
                    crate::i18n::tr("portal granted physical monitor PipeWire stream", "门户已授予物理显示器 PipeWire 流")
                );

                // Match to DisplayInfo by exact logical (x, y) from kscreen-doctor first,
                // falling back to DisplayInfo origin or orientation if pos is None.
                let best = if exact || temporary {
                    // Portal size is logical, not necessarily the encoded frame size.
                    // Do not guess between two monitors of the same size/orientation.
                    let name = cast_outputs.get(&nid);
                    physical_displays.iter().copied().find(|d| {
                        if let Some(name) = name {
                            return &d.display_name == name;
                        }
                        physical_displays.len() == 1
                            || logical_rects
                                .get(&d.display_name)
                                .is_some_and(|r| Some((r.x, r.y)) == pos)
                    })
                } else if let Some((px, py)) = pos {
                    physical_displays
                        .iter()
                        .filter(|d| !used_display_ids.contains(&d.display_id))
                        .min_by_key(|d| {
                            if let Some(lr) = logical_rects.get(&d.display_name) {
                                (lr.x as i64 - px as i64).abs() + (lr.y as i64 - py as i64).abs()
                            } else {
                                let dx = (d.origin_x.round() as i64 - px as i64).abs();
                                let dy = (d.origin_y.round() as i64 - py as i64).abs();
                                dx + dy
                            }
                        })
                        .copied()
                } else if let Some((sw, sh)) = size {
                    let stream_portrait = sh > sw;
                    physical_displays
                        .iter()
                        .filter(|d| !used_display_ids.contains(&d.display_id))
                        .find(|d| {
                            d.current_resolution
                                .as_ref()
                                .is_some_and(|r| (r.height > r.width) == stream_portrait)
                        })
                        .or_else(|| {
                            physical_displays
                                .iter()
                                .find(|d| !used_display_ids.contains(&d.display_id))
                        })
                        .copied()
                } else {
                    physical_displays
                        .iter()
                        .find(|d| !used_display_ids.contains(&d.display_id))
                        .copied()
                };

                if let Some(d) = best {
                    used_display_ids.insert(d.display_id.clone());
                    let cap_sz = size.and_then(|(w, h)| {
                        if w > 0 && h > 0 {
                            Some(((w as u32) & !1, (h as u32) & !1))
                        } else {
                            None
                        }
                    });
                    // The portal reports the logical size (e.g. 1920x1080 for a 3840x2160 output
                    // at 200%), but compositors stream outputs in physical pixels: announce and
                    // encode the output's real resolution. Keep the portal's orientation in case
                    // the detected mode is not rotated.
                    let physical = d
                        .current_resolution
                        .as_ref()
                        .map(|r| (r.width as u32 & !1, r.height as u32 & !1))
                        .filter(|&(w, h)| w >= 320 && h >= 240)
                        .map(|(w, h)| match cap_sz {
                            Some((lw, lh)) if (lw > lh) != (w > h) => (h, w),
                            _ => (w, h),
                        });
                    let cap_sz = if exact { physical } else { physical.or(cap_sz) };
                    nodes.insert(d.display_id.clone(), (nid, None, cap_sz));
                } else if exact {
                    warn!(
                        nid,
                        ?pos,
                        backend = backend.name(),
                        "{}",
                        crate::i18n::tr("could not identify the granted monitor", "无法识别门户授予的显示器")
                    );
                }
            }
        }

        if nodes.is_empty() && exact {
            anyhow::bail!(
                "no granted {} monitor could be mapped to a ScreenCast stream",
                backend.name()
            );
        }
        let missing: Vec<_> = physical_displays.iter().filter(|d| !nodes.contains_key(&d.display_id))
            .map(|d| d.display_name.as_str()).collect();
        if !missing.is_empty() {
            warn!(?missing, "{}", crate::i18n::tr("not all physical monitors mapped to authorized streams; preserving the user's selection", "部分物理显示器未映射到已授权视频流；保留用户的选择"));
        }
        // Only when no stream could be matched to a monitor at all: a monitor the user did not
        // share must not stream another monitor's picture (squeezed into its size).
        let fallback_node = if temporary || exact || !nodes.is_empty() {
            None
        } else {
            first_node
        };
        Ok(PhysicalPortalState {
            temporary,
            proxy,
            session: pending.0.take().unwrap(),
            nodes,
            fallback_node,
            displays: displays.to_vec(),
        })
    }

    async fn try_create_portal_virtual(
        &self,
        display_id: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(DisplayInfo, u32, Screencast, Session<Screencast>)> {
        let proxy = Screencast::new()
            .await
            .context("connecting to org.freedesktop.portal.ScreenCast")?;
        let session = proxy
            .create_session(CreateSessionOptions::default())
            .await
            .context("ScreenCast CreateSession")?;

        let select_opts = SelectSourcesOptions::default()
            .set_cursor_mode(CursorMode::EMBEDDED)
            .set_sources(SourceType::VIRTUAL)
            .set_multiple(false);
        proxy
            .select_sources(&session, select_opts)
            .await
            .context("ScreenCast SelectSources(Virtual)")?
            .response()
            .context("ScreenCast SelectSources response")?;

        let streams = proxy
            .start(&session, None, StartCastOptions::default())
            .await
            .context("ScreenCast Start")?
            .response()
            .context("ScreenCast Start response")?;

        let stream = streams
            .streams()
            .first()
            .ok_or_else(|| anyhow::anyhow!("ScreenCast portal returned 0 streams"))?;

        let node_id = stream.pipe_wire_node_id();
        let (sw, sh) = stream.size().unwrap_or((width as i32, height as i32));
        let (ox, oy) = stream.position().unwrap_or((1920, 0));

        let info = DisplayInfo {
            display_id: display_id.to_string(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            display_name: format!("PICO Virtual (PW#{node_id})"),
            refresh_rate_khz: fps.max(60) as i32 * 1000,
            main_display: false,
            connected: true,
            capturable: Some(true),
            origin_x: ox as f32,
            origin_y: oy as f32,
            current_resolution: Some(Resolution {
                width: sw.max(320) as f32,
                height: sh.max(240) as f32,
                scale: 1.0,
            }),
            resolution_list: vec![Resolution {
                width: sw.max(320) as f32,
                height: sh.max(240) as f32,
                scale: 1.0,
            }],
            rotation_clockwise_degree: 0,
        };
        Ok((info, node_id, proxy, session))
    }

    /// Close and destroy an active virtual display (closes KWin's portal session,
    /// disables a niri `Virtual-*` output, or stops the headless `labwc` compositor).
    pub async fn close_virtual_display(&self, display_id: &str) -> bool {
        let _operation = self.create_lock.lock().await;
        if let Ok(mut t) = self.targets.write() {
            t.remove(display_id);
        }
        if let Some(mut v) = self.inner.lock().await.remove(display_id) {
            self.shutdown_backend(&v.display_id, v.backend.take()).await;
            crate::desktop::display::register_virtual_output(&v.info.display_name, None);
            info!(id = %display_id, "{}", crate::i18n::tr("closed virtual display", "已关闭虚拟显示器"));
            true
        } else {
            false
        }
    }

    /// Returns whether `display_id` is an active virtual display managed by this manager.
    pub async fn is_virtual_display(&self, display_id: &str) -> bool {
        self.inner.lock().await.contains_key(display_id)
    }

    /// Resize an active virtual display (currently supported for niri-managed `Virtual-*` outputs).
    pub async fn resize_virtual_display(
        &self,
        display_id: &str,
        width: u32,
        height: u32,
    ) -> Result<DisplayInfo> {
        self.resize_virtual_display_mode(display_id, width, height, None).await
    }

    /// Change an existing virtual output mode and read the compositor's actual applied mode.
    pub async fn resize_virtual_display_mode(&self, display_id: &str, width: u32, height: u32, requested_fps: Option<u32>) -> Result<DisplayInfo> {
        let _operation = self.create_lock.lock().await;
        let (output_name, fps) = {
            let guard = self.inner.lock().await;
            let v = guard
                .get(display_id)
                .with_context(|| format!("unknown virtual display: {display_id}"))?;
            let fps = requested_fps.unwrap_or((v.info.refresh_rate_khz.max(60_000) / 1000) as u32);
            match &v.backend {
                Some(ActiveVirtualBackend::NiriDrmVirtual { output_name }) => {
                    (output_name.clone(), fps)
                }
                Some(ActiveVirtualBackend::HyprlandHeadless { .. }) => {
                    anyhow::bail!(
                        "live resolution change is not supported for Hyprland headless virtual displays"
                    );
                }
                Some(
                    ActiveVirtualBackend::Portal { .. }
                    | ActiveVirtualBackend::WayfirePortal { .. }
                    | ActiveVirtualBackend::WayfireMonitor { .. },
                )
                | None => {
                    anyhow::bail!(
                        "live resolution change is not supported for ScreenCast portal virtual displays"
                    );
                }
            }
        };

        let (width,height,fps) = validate_virtual_mode(width,height,fps)?;
        let out_c = output_name.clone();
        let actual = tokio::task::spawn_blocking(move || -> Result<DisplayInfo> {
            super::niri::set_output_resolution(&out_c, width, height, fps)?;
            // niri custom-mode can fall back to a resolution-only mode. Verify the result.
            for attempt in 0..5 {
                if let Ok(layout) = super::niri::Layout::query()
                    && let Some(d) = layout.displays().into_iter().find(|d| d.display_name == out_c)
                    && d.current_resolution.as_ref().is_some_and(|r| r.width as u32 == width && r.height as u32 == height)
                    && (d.refresh_rate_khz - fps as i32 * 1000).abs() <= 1500
                {
                    return Ok(d);
                }
                if attempt < 4 { std::thread::sleep(std::time::Duration::from_millis(100)); }
            }
            anyhow::bail!("niri did not confirm requested {width}x{height}@{fps} mode; rescan for actual mode")
        })
        .await
        .context("niri virtual output resize task panicked")??;

        if let Ok(mut t) = self.targets.write()
            && let Some(entry) = t.get_mut(display_id)
        {
            entry.width = width;
            entry.height = height;
        }

        let mut guard = self.inner.lock().await;
        let v = guard
            .get_mut(display_id)
            .with_context(|| format!("virtual display {display_id} closed during resize"))?;
        v.info.current_resolution = actual.current_resolution;
        v.info.refresh_rate_khz = actual.refresh_rate_khz;
        v.info.origin_x = actual.origin_x;
        v.info.origin_y = actual.origin_y;
        v.info.resolution_list =
            super::display::standard_resolutions(width as f32, height as f32);
        info!(id = %display_id, output = %output_name, width, height, "{}", crate::i18n::tr("resized niri virtual display", "已调整 niri 虚拟显示器分辨率"));
        Ok(v.info.clone())
    }

    /// Use the experimental Wayfire VIRTUAL source that returns the output name as the stream ID.
    async fn create_experimental_wayfire_virtual(
        &self,
        display_id: String,
        width: u32,
        height: u32,
    ) -> Result<(DisplayInfo, Option<u32>)> {
        let deadline = tokio::time::Instant::now() + wayfire::CHOOSER_TIMEOUT;
        let proxy = tokio::time::timeout_at(deadline, async {
            let proxy = Screencast::new().await?;
            anyhow::ensure!(
                proxy.available_source_types().await?.contains(SourceType::VIRTUAL),
                "experimental Wayfire virtual displays require VIRTUAL support in the ScreenCast backend"
            );
            Ok::<_, anyhow::Error>(proxy)
        })
        .await
        .context("waiting for the Wayfire ScreenCast portal")??;
        let registry = self.wayfire_output_registry().await?;
        let _layout_guard = registry.lock_layout().await;
        let layout = wayfire::PortalLayout::capture(&registry).await?;
        let token_path =
            restore_token_path().map(|p| p.with_file_name("wayfire_virtual_restore_token"));
        let token = token_path
            .as_deref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .filter(|token| !token.trim().is_empty());
        // A rejected restore token can still open the chooser.
        let session = Arc::new(
            tokio::time::timeout_at(
                deadline,
                proxy.create_session(CreateSessionOptions::default()),
            )
            .await
            .context("creating the Wayfire virtual ScreenCast session")??,
        );
        let mut portal_output = None;
        let result = tokio::time::timeout_at(deadline, async {
            proxy
                .select_sources(
                    &session,
                    SelectSourcesOptions::default()
                        .set_sources(SourceType::VIRTUAL)
                        .set_cursor_mode(CursorMode::EMBEDDED)
                        .set_multiple(false)
                        .set_restore_token(token.as_deref().map(str::trim))
                        .set_persist_mode(PersistMode::ExplicitlyRevoked),
                )
                .await?
                .response()?;
            let streams = proxy
                .start(&session, None, StartCastOptions::default())
                .await?
                .response()?;
            let [stream] = streams.streams() else {
                anyhow::bail!("expected one Wayfire virtual stream");
            };
            let name = stream
                .id()
                .filter(|id| !id.is_empty())
                .context("patched backend did not report the output name")?;
            portal_output = Some(WayfirePortalOutput::Named(name.to_owned()));
            let output = layout
                .identify_portal_output(&registry, name)
                .await?
                .context("patched Wayfire portal did not identify a new compositor output")?;
            portal_output = Some(WayfirePortalOutput::Identified(output.clone()));
            output.record()?;
            anyhow::ensure!(
                stream.source_type() == Some(SourceType::VIRTUAL),
                "expected a virtual source"
            );
            let node_id = stream.pipe_wire_node_id();
            anyhow::ensure!(node_id != 0, "Wayfire portal returned no PipeWire node");
            let (width, height) = stream.size().unwrap_or((width as i32, height as i32));
            let resolution = Resolution {
                width: width.max(320) as f32,
                height: height.max(240) as f32,
                scale: 1.0,
            };
            let mut info = DisplayInfo {
                display_id: display_id.clone(),
                display_type: DisplayType::KDisplayTypePicoVirtual as i32,
                display_name: name.to_owned(),
                // The Wayfire headless output mode is 60 Hz.
                refresh_rate_khz: 60_000,
                connected: true,
                capturable: Some(true),
                current_resolution: Some(resolution.clone()),
                resolution_list: vec![resolution],
                ..Default::default()
            };
            layout.place_portal_output(&output, &mut info).await?;
            if let (Some(path), Some(token)) = (token_path.as_deref(), streams.restore_token())
                && let Err(error) = save_wayfire_virtual_token(path, token)
            {
                warn!(%error, "could not save the experimental Wayfire restore token");
            }
            Ok((info, node_id, output))
        })
        .await
        .context("setting up the Wayfire virtual display")
        .and_then(|result| result);
        match result {
            Ok((info, node_id, output)) => {
                self.inner.lock().await.insert(
                    display_id.clone(),
                    ActiveVirtualDisplay {
                        display_id,
                        pipewire_node_id: node_id,
                        info: info.clone(),
                        backend: Some(ActiveVirtualBackend::WayfirePortal { proxy, session, output }),
                    },
                );
                Ok((info, Some(node_id)))
            }
            Err(error) => {
                let cleanup = WayfirePortalCleanup {
                    registry: registry.clone(),
                    session: Some(session),
                    output: portal_output,
                    layout: Some(layout),
                };
                if self
                    .finish_wayfire_portal_cleanup(&display_id, cleanup)
                    .await
                {
                    self.schedule_wayfire_portal_cleanup();
                }
                Err(error)
            }
        }
    }

    async fn close_experimental_session(session: &Session<Screencast>) -> bool {
        match tokio::time::timeout(Duration::from_secs(3), session.close()).await {
            Ok(Ok(())) => return true,
            // A timed-out Close can finish before the retry reaches the portal.
            Ok(Err(ashpd::Error::Zbus(zbus::Error::MethodError(name, _, _))))
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.UnknownObject"
                        | "org.freedesktop.DBus.Error.UnknownMethod"
                ) =>
            {
                return true;
            }
            Ok(Err(e)) => warn!(%e, "could not close the Wayfire virtual ScreenCast session"),
            Err(_) => warn!("timed out closing the Wayfire virtual ScreenCast session"),
        }
        false
    }

    /// Run with the compositor layout lock held. Return whether work remains queued.
    async fn finish_wayfire_portal_cleanup(
        &self,
        display_id: &str,
        mut cleanup: WayfirePortalCleanup,
    ) -> bool {
        if cleanup.registry.was_replaced() {
            cleanup.output = None;
            cleanup.layout = None;
        }
        if cleanup.layout.is_none() && cleanup.output.is_some() {
            match wayfire::PortalLayout::capture(&cleanup.registry).await {
                Ok(layout) => cleanup.layout = Some(layout),
                Err(error) => {
                    warn!(id = display_id, %error, "could not capture the Wayfire layout before cleanup");
                }
            }
        }

        let closed = if let Some(session) = &cleanup.session {
            Self::close_experimental_session(session).await
        } else {
            false
        };
        if closed {
            cleanup.session = None;
        }

        let mut restored = true;
        if let Some(layout) = &cleanup.layout {
            if let Some(WayfirePortalOutput::Named(name)) = &cleanup.output {
                match layout.identify_portal_output(&cleanup.registry, name).await {
                    Ok(output) => cleanup.output = output.map(WayfirePortalOutput::Identified),
                    Err(error) => {
                        warn!(id = display_id, %error, "could not identify the Wayfire output during cleanup")
                    }
                }
            }
            if let Some(WayfirePortalOutput::Identified(output)) = &cleanup.output {
                match output.remove_portal_output(closed).await {
                    Ok(()) => cleanup.output = None,
                    Err(error) => {
                        warn!(id = display_id, %error, "could not remove the Wayfire portal output")
                    }
                }
            }
            // A later session close or output removal can move other outputs again. Keep
            // the original snapshot for those retries even if this restoration succeeds.
            if let Err(error) = layout.restore(&cleanup.registry).await {
                warn!(id = display_id, %error, "could not restore the Wayfire output layout");
                restored = false;
            }
        }

        if cleanup.session.is_none() && cleanup.output.is_none() && restored {
            return false;
        }
        self.pending_wayfire_portal_cleanup
            .lock()
            .await
            .insert(display_id.to_owned(), cleanup);
        true
    }

    async fn retry_one_wayfire_portal_cleanup(
        &self,
        display_id: &str,
        cleanup: WayfirePortalCleanup,
    ) -> bool {
        let registry = cleanup.registry.clone();
        let _layout_guard = registry.lock_layout().await;
        self.finish_wayfire_portal_cleanup(display_id, cleanup)
            .await
    }

    fn schedule_wayfire_portal_cleanup(&self) {
        let manager = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let _creation = manager.create_lock.lock().await;
            manager.retry_wayfire_portal_cleanup().await;
        });
    }

    async fn retry_wayfire_portal_cleanup(&self) {
        let pending = std::mem::take(&mut *self.pending_wayfire_portal_cleanup.lock().await);
        for (id, cleanup) in pending {
            self.retry_one_wayfire_portal_cleanup(&id, cleanup).await;
        }
    }

    async fn shutdown_backend(&self, display_id: &str, backend: Option<ActiveVirtualBackend>) {
        match backend {
            Some(ActiveVirtualBackend::WayfireMonitor { output, session, .. }) => {
                if let Err(e) = output.close().await {
                    warn!(id = %display_id, "failed to close Wayfire virtual display: {e:#}");
                }
                if let Some(session) = session {
                    let _ = session.close().await;
                }
            }
            Some(ActiveVirtualBackend::WayfirePortal { session, output, .. }) => {
                let cleanup = WayfirePortalCleanup {
                    registry: output.registry().clone(),
                    session: Some(session),
                    output: Some(WayfirePortalOutput::Identified(output)),
                    layout: None,
                };
                if self.retry_one_wayfire_portal_cleanup(display_id, cleanup).await {
                    self.schedule_wayfire_portal_cleanup();
                }
            }
            Some(ActiveVirtualBackend::Portal { session, .. }) => {
                let _ = session.close().await;
            }
            Some(ActiveVirtualBackend::NiriDrmVirtual { output_name }) => {
                let _ = tokio::task::spawn_blocking(move || {
                    super::niri::set_virtual_output_enabled(&output_name, false, 0, 0, 0, None)
                })
                .await;
            }
            Some(ActiveVirtualBackend::HyprlandHeadless { output_name }) => {
                let _ = tokio::task::spawn_blocking(move || {
                    super::hyprland::remove_headless_output(&output_name);
                })
                .await;
            }
            None => {}
        }
    }

    /// Look up the screencopy output name for a DRM-virtual display managed by `VirtualDisplayManager`.
    pub fn screencopy_target(&self, display_id: &str) -> Option<String> {
        let t = self.targets.read().ok()?;
        t.get(display_id).map(|e| e.output_name.clone())
    }

    /// Output names of DRM virtual displays managed by `VirtualDisplayManager` (so `detect_displays`
    /// results can be deduplicated cleanly).
    pub fn managed_output_names(&self) -> Vec<String> {
        let Ok(t) = self.targets.read() else {
            return Vec::new();
        };
        t.values().map(|v| v.output_name.clone()).collect()
    }

    /// Look up the PipeWire node ID for an active virtual or physical portal display.
    pub async fn pipewire_node_id(&self, display_id: &str) -> Option<u32> {
        if let Some(v) = self.inner.lock().await.get(display_id)
            && v.pipewire_node_id > 0
        {
            return Some(v.pipewire_node_id);
        }
        if let Some(phys) = self.physical.lock().await.as_ref() {
            if let Some(&(nid, _, _)) = phys.nodes.get(display_id) {
                return Some(nid);
            }
            if let Some(nid) = phys.fallback_node {
                return Some(nid);
            }
        }
        None
    }

    /// Look up the actual native (or post-crop) capture dimensions for a display if known.
    pub async fn pipewire_capture_size(&self, display_id: &str) -> Option<(u32, u32)> {
        if let Ok(t) = self.targets.read()
            && let Some(entry) = t.get(display_id)
        {
            return Some((entry.width & !1, entry.height & !1));
        }
        if let Some(v) = self.inner.lock().await.get(display_id)
            && let Some(res) = &v.info.current_resolution
        {
            let w = (res.width.round() as u32) & !1;
            let h = (res.height.round() as u32) & !1;
            if w >= 320 && h >= 240 {
                return Some((w, h));
            }
        }
        if let Some(phys) = self.physical.lock().await.as_ref()
            && let Some(&(_, _, cap_sz)) = phys.nodes.get(display_id)
        {
            return cap_sz;
        }
        None
    }

    pub async fn uses_wayfire_monitor(&self, display_id: &str) -> bool {
        matches!(
            self.inner
                .lock()
                .await
                .get(display_id)
                .and_then(|v| v.backend.as_ref()),
            Some(ActiveVirtualBackend::WayfireMonitor { .. })
        )
    }

    pub async fn invalidate_wayfire_capture(&self, display_id: &str, node_id: u32) {
        let session = {
            let mut displays = self.inner.lock().await;
            let Some(display) = displays.get_mut(display_id) else {
                return;
            };
            if display.pipewire_node_id != node_id {
                return;
            }
            let Some(ActiveVirtualBackend::WayfireMonitor { proxy, session, .. }) =
                display.backend.as_mut()
            else {
                return;
            };
            display.pipewire_node_id = 0;
            *proxy = None;
            session.take()
        };
        if let Some(session) = session {
            let _ = session.close().await;
        }
    }

    async fn ensure_wayfire_capture(&self, display_id: &str) -> Result<()> {
        // Overlapping stream requests must share the same dialog and portal session.
        let _capture = self.wayfire_capture.lock().await;
        let output = {
            let displays = self.inner.lock().await;
            let display = displays
                .get(display_id)
                .context("virtual display was closed")?;
            let Some(ActiveVirtualBackend::WayfireMonitor { output, session, .. }) =
                display.backend.as_ref()
            else {
                anyhow::bail!("not a Wayfire monitor");
            };
            output.ensure_current()?;
            if session.is_some() && display.pipewire_node_id > 0 {
                return Ok(());
            }
            output.clone()
        };
        let name = output.name().to_owned();
        let proxy = Screencast::new().await?;
        let session = proxy
            .create_session(CreateSessionOptions::default())
            .await?;
        let result = tokio::time::timeout(wayfire::CHOOSER_TIMEOUT, async {
            info!(display = %display_id, output = %name, "waiting for Wayfire virtual output sharing confirmation");
            proxy
                .select_sources(
                    &session,
                    SelectSourcesOptions::default()
                        .set_sources(SourceType::MONITOR)
                        .set_cursor_mode(CursorMode::EMBEDDED)
                        .set_multiple(false),
                )
                .await?
                .response()?;
            let response = proxy
                .start(&session, None, StartCastOptions::default())
                .await?
                .response()?;
            let [stream] = response.streams() else {
                anyhow::bail!("ScreenCast did not grant exactly one output");
            };
            anyhow::ensure!(
                output.matches_selected(stream.position()).await?,
                "choose {name} in the ScreenCast dialog"
            );
            Ok(stream.pipe_wire_node_id())
        })
        .await
        .context("timed out waiting for Wayfire output sharing confirmation")
        .and_then(|result| result);

        match result {
            Ok(node_id) => {
                let mut displays = self.inner.lock().await;
                if let Some(display) = displays.get_mut(display_id)
                    && let Some(ActiveVirtualBackend::WayfireMonitor {
                        proxy: slot_proxy,
                        session: slot_session,
                        ..
                    }) = display.backend.as_mut()
                {
                    display.pipewire_node_id = node_id;
                    *slot_proxy = Some(Arc::new(proxy));
                    *slot_session = Some(Arc::new(session));
                    info!(display = %display_id, output = %name, node_id, "Wayfire virtual output PipeWire capture active");
                    return Ok(());
                }
                drop(displays);
                let _ = session.close().await;
                anyhow::bail!("virtual display was closed");
            }
            Err(error) => {
                let _ = session.close().await;
                Err(error)
            }
        }
    }

    /// Open a BRAND-NEW exclusive PipeWire remote FD (`OpenPipeWireRemote`) + `node_id` for a
    /// virtual or physical display so each `gst-launch-1.0 pipewiresrc` process has its own
    /// independent PipeWire client connection (safe for multi-display & IDR restarts!).
    pub async fn open_pipewire_source(&self, display_id: &str) -> Option<PipeWireSource> {
        let wayfire_monitor = self.uses_wayfire_monitor(display_id).await;
        if wayfire_monitor {
            for attempt in 0..2 {
                if let Err(error) = self.ensure_wayfire_capture(display_id).await {
                    warn!(display = %display_id, "Wayfire virtual output sharing failed: {error:#}");
                    return None;
                }
                let source = {
                    let map = self.inner.lock().await;
                    let v = map.get(display_id)?;
                    if v.pipewire_node_id == 0 {
                        return None;
                    }
                    let size = v.info.current_resolution.as_ref().map(|r| {
                        (
                            ((r.width.round() as u32) & !1).max(320),
                            ((r.height.round() as u32) & !1).max(240),
                        )
                    });
                    let Some(ActiveVirtualBackend::WayfireMonitor { proxy, session, .. }) =
                        v.backend.as_ref()
                    else {
                        return None;
                    };
                    (
                        v.pipewire_node_id,
                        size,
                        proxy.clone().zip(session.clone()),
                    )
                };
                let (node_id, capture_size, portal) = source;
                let pw_fd = match portal {
                    Some((proxy, session)) => proxy
                        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
                        .await
                        .ok(),
                    None => None,
                };
                if pw_fd.is_none() {
                    if attempt == 0 {
                        self.invalidate_wayfire_capture(display_id, node_id).await;
                        continue;
                    }
                    warn!(display = %display_id, "Wayfire virtual display's ScreenCast remote is unavailable");
                    return None;
                }
                return Some(PipeWireSource {
                    node_id,
                    physical_generation: None,
                    portal_fd_required: true,
                    pw_fd,
                    crop: None,
                    capture_size,
                });
            }
            return None;
        }
        {
            let map = self.inner.lock().await;
            if let Some(v) = map.get(display_id)
                && v.pipewire_node_id > 0
            {
                let pw_fd = match &v.backend {
                    Some(ActiveVirtualBackend::WayfirePortal { proxy, session, .. }) => Some(proxy
                        .open_pipe_wire_remote(session, OpenPipeWireRemoteOptions::default())
                        .await.ok()?),
                    Some(ActiveVirtualBackend::Portal { proxy, session }) => proxy
                        .open_pipe_wire_remote(session, OpenPipeWireRemoteOptions::default())
                        .await
                        .ok(),
                    _ => None,
                };
                let capture_size = v.info.current_resolution.as_ref().map(|r| {
                    (
                        ((r.width.round() as u32) & !1).max(320),
                        ((r.height.round() as u32) & !1).max(240),
                    )
                });
                return Some(PipeWireSource {
                    node_id: v.pipewire_node_id,
                    physical_generation: None,
                    portal_fd_required: matches!(v.backend, Some(ActiveVirtualBackend::WayfirePortal { .. })),
                    pw_fd,
                    crop: None,
                    capture_size,
                });
            }
        }
        for attempt in 0..2 {
            let failed_generation;
            {
                let guard = self.physical.lock().await;
                let phys = guard.as_ref()?;
                failed_generation = self.physical_generation.load(Ordering::Acquire);
                let (nid, crop, capture_size) = phys
                    .nodes
                    .get(display_id)
                    .copied()
                    .or_else(|| phys.fallback_node.map(|n| (n, None, None)))?;
                match phys
                    .proxy
                    .open_pipe_wire_remote(&phys.session, OpenPipeWireRemoteOptions::default())
                    .await
                {
                    Ok(fd) => {
                        return Some(PipeWireSource {
                            node_id: nid,
                            portal_fd_required: false,
                            physical_generation: (!phys.temporary).then_some(failed_generation),
                            pw_fd: Some(fd),
                            crop,
                            capture_size,
                        });
                    }
                    Err(e) => {
                        // The session is gone (its node ids may now belong to unrelated PipeWire
                        // objects): never hand out a stale node id without the portal fd.
                        if phys.temporary { return None; }
                        warn!(display = %display_id, attempt, err = %e, "{}", crate::i18n::tr("ScreenCast portal remote unavailable", "ScreenCast 门户远端不可用"));
                    }
                }
            }
            if attempt == 0 && !self.reopen_physical(failed_generation).await {
                break;
            }
        }
        None
    }

    fn publish_shared(&self, state: &PhysicalPortalState) {
        let shared = state.fallback_node.is_none().then(|| {
            let mut ids: Vec<String> = state.nodes.keys().cloned().collect();
            ids.sort();
            ids
        });
        self.shared.send_if_modified(|cur| {
            let changed = *cur != shared;
            *cur = shared;
            changed
        });
    }

    /// Physical display ids the user shared (`None` while unknown: then show every monitor).
    pub fn shared_physical(&self) -> Option<Vec<String>> {
        self.shared.borrow().clone()
    }

    #[cfg(test)]
    pub(crate) fn set_shared_physical_for_test(&self, ids: Vec<String>) {
        self.shared.send_replace(Some(ids));
    }

    /// Notified whenever the set of shared physical monitors changes.
    pub fn subscribe_shared(&self) -> watch::Receiver<Option<Vec<String>>> {
        self.shared.subscribe()
    }

    /// Show the ScreenCast monitor dialog again (ignoring the saved choice) so the user can
    /// change which monitors are shared. Returns the shared display ids. If the dialog is
    /// cancelled the previous choice is restored.
    pub async fn reselect_physical_monitors(
        &self,
        displays: Vec<DisplayInfo>,
    ) -> Result<Vec<String>> {
        if let Some(old) = self.physical.lock().await.take() {
            let _ = old.session.close().await;
        }
        match Self::open_physical_portal(&displays, true, false).await {
            Ok(state) => {
                info!(mapped = ?state.nodes, "{}", crate::i18n::tr("Wayland ScreenCast physical monitors re-selected", "已重新选择 Wayland ScreenCast 物理显示器"));
                self.publish_shared(&state);
                let mut ids: Vec<String> = state.nodes.keys().cloned().collect();
                ids.sort();
                *self.physical.lock().await = Some(state);
                Ok(ids)
            }
            Err(e) => {
                self.ensure_physical_monitors(&displays).await;
                Err(e)
            }
        }
    }

    /// Drop the physical-monitor ScreenCast session (its streams can end when monitors are
    /// disabled/enabled or KWin restarts the stream) and open a new one with the saved restore
    /// token. Returns whether a session is active afterwards.
    pub(super) async fn reopen_physical(&self, failed_generation: u64) -> bool {
        let _request = self.physical_request.lock().await;
        if self.physical_generation.load(Ordering::Acquire) != failed_generation {
            return self.physical.lock().await.is_some();
        }
        let old = self.physical.lock().await.take();
        let Some(old) = old else {
            return false;
        };
        let displays = old.displays.clone();
        let _ = old.session.close().await;
        warn!("{}", crate::i18n::tr("re-opening Wayland ScreenCast physical monitor session", "正在重新打开 Wayland ScreenCast 物理显示器会话"));
        self.ensure_physical_monitors_locked(&displays).await;
        self.physical.lock().await.is_some()
    }

    /// Close all active virtual displays and their Wayland ScreenCast portal sessions.
    pub async fn close_all(&self) {
        let _operation = self.create_lock.lock().await;
        self.retry_wayfire_portal_cleanup().await;
        if let Some(phys) = self.physical.lock().await.take() {
            let _ = phys.session.close().await;
            info!("{}", crate::i18n::tr("closed physical monitor ScreenCast portal session", "已关闭物理显示器 ScreenCast 门户会话"));
        }
        if let Ok(mut t) = self.targets.write() {
            t.clear();
        }
        let drained: Vec<ActiveVirtualDisplay> = {
            let mut map = self.inner.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for mut v in drained {
            self.shutdown_backend(&v.display_id, v.backend.take()).await;
            crate::desktop::display::register_virtual_output(&v.info.display_name, None);
            info!(id = %v.display_id, "{}", crate::i18n::tr("closed virtual display on shutdown", "关闭时已关闭虚拟显示器"));
        }
    }

    /// Reconcile compositor enumeration with managed virtual screens. The compositor may
    /// enumerate the same niri DRM connector under a physical ID; keep the manager's protocol
    /// ID and virtual type, but use the detected geometry. Portal virtual names are not
    /// interpreted as DRM connector aliases.
    pub async fn merge_detected_displays(&self, mut detected: Vec<DisplayInfo>) -> Vec<DisplayInfo> {
        let leftovers = self
            .wayfire_outputs
            .read()
            .unwrap()
            .as_ref()
            .and_then(|registry| registry.recorded_outputs().ok())
            .unwrap_or_default();
        let mut managed = self.inner.lock().await;
        for v in managed.values_mut() {
            if matches!(
                v.backend,
                Some(
                    ActiveVirtualBackend::WayfirePortal { .. }
                        | ActiveVirtualBackend::WayfireMonitor { .. }
                )
            ) {
                if let Some(os) = detected.iter().find(|d| d.display_name == v.info.display_name) {
                    v.info.origin_x = os.origin_x;
                    v.info.origin_y = os.origin_y;
                }
                detected.retain(|d| d.display_name != v.info.display_name);
            }
        }
        let mut virtuals: Vec<_> = managed.values().map(|v| v.info.clone()).collect();
        virtuals.sort_by(|a, b| a.display_id.cmp(&b.display_id));
        let mut merged = merge_display_lists(detected, virtuals);
        // A best-effort destroy can fail. Keep our recorded outputs out of the physical list.
        merged.retain(|display| {
            display.display_type == DisplayType::KDisplayTypePicoVirtual as i32
                || !leftovers
                    .iter()
                    .any(|(_, name)| *name == display.display_name)
        });
        merged
    }

    pub async fn list_virtual_displays(&self) -> Vec<(DisplayInfo, u32)> {
        self.inner
            .lock()
            .await
            .values()
            .map(|v| (v.info.clone(), v.pipewire_node_id))
            .collect()
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_virtual_output_replaces_os_alias_without_hiding_other_outputs() {
        let physical = DisplayInfo { display_id: "1".into(), display_name: "Virtual-1".into(), origin_x: 2561.0, origin_y: -1067.0, display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default() };
        let other = DisplayInfo { display_id: "2".into(), display_name: "eDP-1".into(), ..Default::default() };
        let unmanaged = DisplayInfo { display_id: "3".into(), display_name: "Virtual-2".into(), ..Default::default() };
        let managed = DisplayInfo { display_id: "1003".into(), display_name: "Virtual-1".into(), display_type: DisplayType::KDisplayTypePicoVirtual as i32, ..Default::default() };
        let merged = merge_display_lists(vec![physical, other, unmanaged, managed.clone()], vec![managed]);
        assert_eq!(merged.len(), 3);
        let v = merged.iter().find(|d| d.display_id == "1003").unwrap();
        assert_eq!(v.display_type, DisplayType::KDisplayTypePicoVirtual as i32);
        assert_eq!((v.origin_x, v.origin_y), (2561.0, -1067.0));
        assert!(merged.iter().any(|d| d.display_name == "Virtual-2"));
        assert!(!merged.iter().any(|d| d.display_id == "1"));
        let canonical = v.clone();
        assert_eq!(merge_display_lists(merged.clone(), vec![canonical]), merged);
    }

    #[tokio::test]
    async fn virtual_display_limit_defaults_to_three_and_can_be_raised() {
        let mgr = VirtualDisplayManager::new();
        assert_eq!(mgr.max_displays(), 3);

        mgr.set_max_displays(5);
        assert_eq!(mgr.max_displays(), 5);

        let raised = VirtualDisplayManager::with_max_displays(8);
        assert_eq!(raised.max_displays(), 8);

        // Pre-fill 3 entries to verify create_virtual_display enforces the configured limit.
        {
            let mut inner = mgr.inner.lock().await;
            for i in 1..=5 {
                inner.insert(
                    format!("100{i}"),
                    ActiveVirtualDisplay {
                        display_id: format!("100{i}"),
                        pipewire_node_id: 0,
                        info: DisplayInfo::default(),
                        backend: None,
                    },
                );
            }
        }
        let err = mgr.create_virtual_display(1920, 1080, 60).await.unwrap_err();
        assert!(err.to_string().contains("5/5"));
    }
}

/// Validate before allocating a compositor resource, including encoder alignment.
pub fn validate_virtual_mode(width: u32, height: u32, fps: u32) -> anyhow::Result<(u32,u32,u32)> {
    anyhow::ensure!((320..=4096).contains(&width) && (240..=4096).contains(&height) && width % 2 == 0 && height % 2 == 0, "virtual display requires even dimensions within 320×240–4096×4096");
    anyhow::ensure!((1..=165).contains(&fps), "virtual display refresh must be 1–165 Hz");
    Ok((width,height,fps.max(60)))
}
#[cfg(test)]
#[test]
fn custom_virtual_mode_validation() {
    assert_eq!(validate_virtual_mode(1200,1920,90).unwrap(), (1200,1920,90));
    assert_eq!(validate_virtual_mode(2560,1600,165).unwrap(), (2560,1600,165));
    assert!(validate_virtual_mode(2560,1600,166).is_err());
    assert!(validate_virtual_mode(1201,1920,90).is_err());
    assert!(validate_virtual_mode(4098,1920,90).is_err());
    assert!(validate_virtual_mode(1920,1080,0).is_err());
}

/// The compositor's virtual outputs (name -> logical rect).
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

#[cfg(test)]
mod wayfire_monitor_tests {
    use super::*;

    #[tokio::test]
    async fn unreachable_wayfire_ipc_does_not_leave_a_virtual_display_on_reconnect() {
        let manager = VirtualDisplayManager::new();
        let display_id = "1001".to_string();
        let name = "HEADLESS-9";
        let info = DisplayInfo {
            display_id: display_id.clone(),
            display_name: name.into(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            ..Default::default()
        };
        manager.inner.lock().await.insert(
            display_id.clone(),
            ActiveVirtualDisplay {
                display_id: display_id.clone(),
                pipewire_node_id: 0,
                info,
                backend: Some(ActiveVirtualBackend::WayfireMonitor {
                    output: wayfire::test_output(name),
                    proxy: None,
                    session: None,
                }),
            },
        );

        let discovered = manager
            .merge_detected_displays(vec![DisplayInfo {
                display_id: "2".into(),
                display_name: name.into(),
                ..Default::default()
            }])
            .await;
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].display_id, display_id);

        assert!(manager.close_virtual_display(&display_id).await);
        assert!(!manager.close_virtual_display(&display_id).await);
        assert!(manager.merge_detected_displays(Vec::new()).await.is_empty());
    }
}
