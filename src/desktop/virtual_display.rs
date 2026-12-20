//! Native Linux / KDE Plasma 6 Wayland Virtual Display manager via `org.freedesktop.portal.ScreenCast`
//! (`SourceType::Virtual`).
//!
//! On KDE Plasma 6 (`AvailableSourceTypes = 7`, supporting `Virtual`), opening a `Screencast`
//! portal session with `SourceType::Virtual` creates a REAL hardware-accelerated virtual display
//! inside KWin (visible in KDE Display Configuration, draggable/arrangable via `kscreen-doctor`,
//! and capturable via PipeWire `node_id`) without any kernel modules or dummy HDMI plugs!

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    StartCastOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};
use tokio::sync::{Mutex, Notify, OnceCell, broadcast, watch};
use tracing::{info, warn};

use crate::desktop::display::{
    LogicalMonitorRect, detect_logical_rects, detect_virtual_output_rects, isolate_virtual_output,
};
use crate::desktop::hyprland;
use crate::desktop::wayfire::{self, HeadlessOutput, OutputRegistry};
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, DisplayType, Resolution};
use crate::runtime::{PortalDialogGuard, RuntimeState, TrackingControlCmd};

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
    /// A node number may be reused immediately after a portal restart.
    pub(super) physical_session: Option<Arc<()>>,
    pub node_id: u32,
    pub pw_fd: Option<OwnedFd>,
    pub crop: Option<PipeWireCrop>,
    /// Native (or post-crop) pixel dimensions `(width, height)` of this stream if known.
    pub capture_size: Option<(u32, u32)>,
}

pub struct ActiveVirtualDisplay {
    pub display_id: String,
    pub pipewire_node_id: u32,
    pub info: DisplayInfo,
    // Holding the portal proxy & session keeps the KWin virtual display alive until closed
    // and lets us call `open_pipe_wire_remote` fresh for every GStreamer pipeline spawn.
    proxy: Option<Arc<Screencast>>,
    session: Option<Arc<Session<Screencast>>>,
    /// Hyprland headless output name (`pico-v1`, ...) to remove when this display closes.
    hyprland_output: Option<String>,
    wayfire_output: Option<HeadlessOutput>,
}

/// What `reopen_physical` did about a failed physical-monitor ScreenCast session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PhysicalReopen {
    /// This call closed the failed session and a new one is active.
    Reopened,
    /// Another stream already replaced the failed session; nothing was closed.
    AlreadyReplaced,
    /// No session is active afterwards.
    Failed,
}

impl PhysicalReopen {
    /// Whether a physical session is active, so the stream can open its source again.
    pub(super) fn is_active(self) -> bool {
        self != Self::Failed
    }
}

/// `(PipeWire node_id, optional workspace crop, native/cropped size)` of one mapped display.
type NodeMapping = (u32, Option<PipeWireCrop>, Option<(u32, u32)>);

struct PhysicalPortalState {
    identity: Arc<()>,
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

#[derive(Clone)]
pub struct VirtualDisplayManager {
    inner: Arc<Mutex<HashMap<String, ActiveVirtualDisplay>>>,
    physical: Arc<Mutex<Option<PhysicalPortalState>>>,
    physical_reopen: Arc<Mutex<()>>,
    physical_in_flight: Arc<AtomicBool>,
    physical_notify: Arc<Notify>,
    wayfire_capture: Arc<Mutex<()>>,
    wayfire_virtual_creation: Arc<Mutex<()>>,
    wayfire_outputs: Arc<OnceCell<Arc<OutputRegistry>>>,
    portal_input: Option<(
        Arc<RwLock<RuntimeState>>,
        broadcast::Sender<TrackingControlCmd>,
    )>,
    next_id: Arc<AtomicU64>,
    /// Physical display ids shared in the ScreenCast dialog; `None` while unknown (no session
    /// yet, or a compositor whose streams cannot be matched to monitors).
    shared: Arc<watch::Sender<Option<Vec<String>>>>,
}

impl Default for VirtualDisplayManager {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            physical: Arc::new(Mutex::new(None)),
            physical_reopen: Arc::new(Mutex::new(())),
            physical_in_flight: Arc::new(AtomicBool::new(false)),
            physical_notify: Arc::new(Notify::new()),
            wayfire_capture: Arc::new(Mutex::new(())),
            wayfire_virtual_creation: Arc::new(Mutex::new(())),
            wayfire_outputs: Arc::new(OnceCell::new()),
            portal_input: None,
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
        let _ = std::fs::write(p, token);
    }
}

impl VirtualDisplayManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_portal_input(
        status: Arc<RwLock<RuntimeState>>,
        commands: broadcast::Sender<TrackingControlCmd>,
    ) -> Self {
        Self {
            portal_input: Some((status, commands)),
            ..Self::default()
        }
    }

    /// Hold off new PCH edge captures while a portal request runs; with `release_pch`, also
    /// hand an active PCH session back to the desktop so the user can use the picker.
    fn portal_dialog(&self, release_pch: bool) -> Option<PortalDialogGuard> {
        self.portal_input.as_ref().map(|(status, commands)| {
            let guard = PortalDialogGuard::new(Some(Arc::clone(status)));
            if release_pch {
                let _ = commands.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
            }
            guard
        })
    }

    async fn wayfire_output_registry(&self) -> Result<&Arc<OutputRegistry>> {
        self.wayfire_outputs.get_or_try_init(OutputRegistry::open).await
    }

    pub(crate) async fn clean_up_wayfire_outputs(&self) {
        if wayfire::is_wayfire()
            && let Err(error) = self.wayfire_output_registry().await
        {
            warn!(%error, "could not clean up Wayfire virtual outputs");
        }
    }

    /// Create a compositor-owned virtual output and keep its capture or IPC handle alive.
    pub async fn create_virtual_display(
        &self,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(DisplayInfo, Option<u32>)> {
        let idx = self.next_id.fetch_add(1, Ordering::Relaxed);
        let display_id = (1000 + idx).to_string();
        if wayfire::is_wayfire() {
            let _creation = self.wayfire_virtual_creation.lock().await;
            let registry = self.wayfire_output_registry().await?;
            let (output, info) =
                HeadlessOutput::create(registry.clone(), display_id.clone(), width, height).await?;
            info!(id = %display_id, output = %info.display_name, "created Wayfire virtual display");
            self.inner.lock().await.insert(
                display_id.clone(),
                ActiveVirtualDisplay {
                    display_id,
                    pipewire_node_id: 0,
                    info: info.clone(),
                    proxy: None,
                    session: None,
                    hyprland_output: None,
                    wayfire_output: Some(output),
                },
            );
            return Ok((info, None));
        }

        let outputs_before = layout_outputs().await;

        // On Hyprland, create a real headless output directly via `hyprctl` and capture it
        // via wlr-screencopy (`wf-recorder -o pico-vN`), bypassing xdg-desktop-portal-hyprland
        // and hyprland-preview-share-picker (which panics on headless outputs).
        if hyprland::active() {
            let output_name = format!("{}{idx}", hyprland::VIRTUAL_PREFIX);
            let mon = hyprland::create_headless_output(&output_name, width, height, fps)?;
            let (sw, sh) = mon
                .as_ref()
                .map(|m| (m.width, m.height))
                .unwrap_or((width as i32, height as i32));
            let (ox, oy) = mon.as_ref().map(|m| (m.x, m.y)).unwrap_or((1920, 0));
            // Physical pixels: the headset multiplies by `scale`, so keep it 1.0.
            let scale = 1.0;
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
                    width: sw.max(320) as f32,
                    height: sh.max(240) as f32,
                    scale,
                }),
                resolution_list: vec![Resolution {
                    width: sw.max(320) as f32,
                    height: sh.max(240) as f32,
                    scale,
                }],
                rotation_clockwise_degree: 0,
            };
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
                    proxy: None,
                    session: None,
                    hyprland_output: Some(output_name),
                    wayfire_output: None,
                },
            );
            return Ok((info, None));
        }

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
                    "created native Wayland/KDE virtual display via ScreenCast portal"
                );
                self.inner.lock().await.insert(
                    display_id.clone(),
                    ActiveVirtualDisplay {
                        display_id,
                        pipewire_node_id: node_id,
                        info: info.clone(),
                        proxy: Some(Arc::new(proxy)),
                        session: Some(Arc::new(session)),
                        hyprland_output: None,
                        wayfire_output: None,
                    },
                );
                Ok((info, Some(node_id)))
            }
            Err(e) => {
                warn!("ScreenCast virtual display creation failed or rejected by user: {e}");
                Err(e)
            }
        }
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
        let _open = self.physical_reopen.lock().await;
        self.ensure_physical_locked(displays).await;
    }

    async fn ensure_physical_locked(&self, displays: &[DisplayInfo]) {
        if self.physical.lock().await.is_some() {
            return;
        }
        match self.open_physical_portal(displays, false).await {
            Ok(state) => {
                info!(
                    mapped = ?state.nodes,
                    "Wayland ScreenCast portal physical monitor capture active"
                );
                let mut guard = self.physical.lock().await;
                if guard.is_none() {
                    self.publish_shared(&state);
                    *guard = Some(state);
                } else {
                    let _ = state.session.close().await;
                }
            }
            Err(e) => {
                warn!("Wayland ScreenCast physical monitor portal unavailable: {e}");
            }
        }
    }

    /// Open the physical-monitor ScreenCast session. With `ask_again` the saved restore token
    /// is not used, so the portal shows its monitor dialog.
    async fn open_physical_portal(
        &self,
        displays: &[DisplayInfo],
        ask_again: bool,
    ) -> Result<PhysicalPortalState> {
        let proxy = Screencast::new()
            .await
            .context("connecting to org.freedesktop.portal.ScreenCast")?;
        let session = proxy
            .create_session(CreateSessionOptions::default())
            .await
            .context("ScreenCast CreateSession")?;

        let saved_token = if ask_again {
            None
        } else {
            load_restore_token()
        };
        // A saved choice restores without a picker (stream recovery reopens this way), so an
        // active PCH session stays in the headset; only a picker takes the input back.
        let _input_guard = self.portal_dialog(saved_token.is_none());
        let select_opts = SelectSourcesOptions::default()
            .set_cursor_mode(CursorMode::EMBEDDED)
            .set_sources(SourceType::MONITOR)
            .set_multiple(true)
            .set_restore_token(saved_token.as_deref())
            .set_persist_mode(PersistMode::ExplicitlyRevoked);
        proxy
            .select_sources(&session, select_opts)
            .await
            .context("ScreenCast SelectSources(Monitor)")?
            .response()
            .context("ScreenCast SelectSources response")?;

        let response = proxy
            .start(&session, None, StartCastOptions::default())
            .await
            .context("ScreenCast Start")?
            .response()
            .context("ScreenCast Start response")?;

        if let Some(tok) = response.restore_token() {
            save_restore_token(tok);
        }

        let streams = response.streams();
        if streams.is_empty() {
            let _ = session.close().await;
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
                            "portal granted combined workspace PipeWire stream; splitting per monitor via videocrop"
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
                                "mapped physical monitor via combined workspace videocrop"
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
                    "portal granted physical monitor PipeWire stream"
                );

                // Match to DisplayInfo by exact logical (x, y) from kscreen-doctor first,
                // falling back to DisplayInfo origin or orientation if pos is None.
                let best = if exact {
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
                        "could not identify the granted monitor"
                    );
                }
            }
        }

        if nodes.is_empty() && exact {
            let _ = session.close().await;
            anyhow::bail!(
                "no granted {} monitor could be mapped to a ScreenCast stream",
                backend.name()
            );
        }
        // Only when no stream could be matched to a monitor at all: a monitor the user did not
        // share must not stream another monitor's picture (squeezed into its size).
        let fallback_node = if exact || !nodes.is_empty() {
            None
        } else {
            first_node
        };
        Ok(PhysicalPortalState {
            identity: Arc::new(()),
            proxy,
            session,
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

    /// Look up the Hyprland headless Wayland output name (`pico-v1`, ...) for a virtual display.
    pub async fn hyprland_output(&self, display_id: &str) -> Option<String> {
        self.inner
            .lock()
            .await
            .get(display_id)
            .and_then(|v| v.hyprland_output.clone())
    }

    /// Close the ScreenCast session and remove any compositor output owned by the client.
    pub async fn close_virtual_display(&self, display_id: &str) -> bool {
        let _layout_update = self.wayfire_virtual_creation.lock().await;
        let Some(mut display) = self.inner.lock().await.remove(display_id) else {
            return false;
        };
        if let Some(session) = display.session.take() {
            let _ = session.close().await;
        }
        if let Some(output) = display.wayfire_output.take()
            && let Err(e) = output.close().await
        {
            warn!(id = %display_id, "could not destroy Wayfire output: {e:#}");
        }
        crate::desktop::display::register_virtual_output(&display.info.display_name, None);
        if let Some(name) = display.hyprland_output {
            hyprland::remove_headless_output(&name);
        }
        info!(id = %display_id, "closed virtual display");
        true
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

    /// Whether `display_id` is one of our virtual displays (each has its own portal session).
    pub async fn is_virtual(&self, display_id: &str) -> bool {
        self.inner.lock().await.contains_key(display_id)
    }

    /// Look up the actual native (or post-crop) capture dimensions for a display if known.
    pub async fn pipewire_capture_size(&self, display_id: &str) -> Option<(u32, u32)> {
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

    /// Open a BRAND-NEW exclusive PipeWire remote FD (`OpenPipeWireRemote`) + `node_id` for a
    /// virtual or physical display so each `gst-launch-1.0 pipewiresrc` process has its own
    /// independent PipeWire client connection (safe for multi-display & IDR restarts!).
    pub async fn open_pipewire_source(&self, display_id: &str) -> Option<PipeWireSource> {
        let wayfire_monitor = self.uses_wayfire_monitor(display_id).await;
        self.open_pipewire_source_for_stream(display_id, wayfire_monitor)
            .await
    }

    pub(super) async fn open_pipewire_source_for_stream(
        &self,
        display_id: &str,
        wayfire_monitor: bool,
    ) -> Option<PipeWireSource> {
        for attempt in 0..2 {
            if wayfire_monitor && let Err(error) = self.ensure_wayfire_capture(display_id).await {
                warn!(display = %display_id, "Wayfire virtual output sharing failed: {error:#}");
                return None;
            }
            let virtual_source = {
                let map = self.inner.lock().await;
                map.get(display_id).and_then(|v| {
                    if v.pipewire_node_id == 0 {
                        return None;
                    }
                    let size = v.info.current_resolution.as_ref().map(|r| {
                        (
                            ((r.width.round() as u32) & !1).max(320),
                            ((r.height.round() as u32) & !1).max(240),
                        )
                    });
                    Some((v.pipewire_node_id, size, v.proxy.clone().zip(v.session.clone())))
                })
            };
            let Some((node_id, capture_size, portal)) = virtual_source else {
                break;
            };
            let pw_fd = match portal {
                Some((proxy, session)) => proxy
                    .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
                    .await
                    .ok(),
                None => None,
            };
            if wayfire_monitor && pw_fd.is_none() {
                if attempt == 0 {
                    self.invalidate_wayfire_capture(display_id, node_id).await;
                    continue;
                }
                return None;
            }
            return Some(PipeWireSource {
                physical_session: None,
                node_id,
                pw_fd,
                crop: None,
                capture_size,
            });
        }
        if wayfire_monitor {
            return None;
        }
        for attempt in 0..2 {
            let failed_session;
            {
                // A concurrent reopen may have taken the old session out of the slot.
                let _open = self.physical_reopen.lock().await;
                let guard = self.physical.lock().await;
                let phys = guard.as_ref()?;
                let (nid, crop, capture_size) = phys
                    .nodes
                    .get(display_id)
                    .copied()
                    .or_else(|| phys.fallback_node.map(|n| (n, None, None)))?;
                failed_session = phys.identity.clone();
                match phys
                    .proxy
                    .open_pipe_wire_remote(&phys.session, OpenPipeWireRemoteOptions::default())
                    .await
                {
                    Ok(fd) => {
                        return Some(PipeWireSource {
                            physical_session: Some(phys.identity.clone()),
                            node_id: nid,
                            pw_fd: Some(fd),
                            crop,
                            capture_size,
                        });
                    }
                    Err(e) => {
                        // The session is gone (its node ids may now belong to unrelated PipeWire
                        // objects): never hand out a stale node id without the portal fd.
                        warn!(display = %display_id, attempt, "ScreenCast portal remote unavailable: {e}");
                    }
                }
            }
            if attempt == 0 && !self.reopen_physical(&failed_session).await.is_active() {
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
        let _open = self.physical_reopen.lock().await;
        if let Some(old) = self.physical.lock().await.take() {
            let _ = old.session.close().await;
        }
        match self.open_physical_portal(&displays, true).await {
            Ok(state) => {
                info!(mapped = ?state.nodes, "Wayland ScreenCast physical monitors re-selected");
                self.publish_shared(&state);
                let mut ids: Vec<String> = state.nodes.keys().cloned().collect();
                ids.sort();
                *self.physical.lock().await = Some(state);
                Ok(ids)
            }
            Err(e) => {
                self.ensure_physical_locked(&displays).await;
                Err(e)
            }
        }
    }

    /// Drop the physical-monitor ScreenCast session (its streams can end when monitors are
    /// disabled/enabled or KWin restarts the stream) and open a new one with the saved restore
    /// token. A session another stream already replaced is left alone.
    pub(super) async fn reopen_physical(&self, failed_session: &Arc<()>) -> PhysicalReopen {
        let _reopen = self.physical_reopen.lock().await;
        let old = {
            let mut current = self.physical.lock().await;
            if let Some(state) = current.as_ref()
                && !Arc::ptr_eq(&state.identity, failed_session)
            {
                return PhysicalReopen::AlreadyReplaced;
            }
            current.take()
        };
        let Some(old) = old else {
            return PhysicalReopen::Failed;
        };
        let displays = old.displays.clone();
        let _ = old.session.close().await;
        warn!("re-opening Wayland ScreenCast physical monitor session");
        self.ensure_physical_locked(&displays).await;
        if self.physical.lock().await.is_some() {
            PhysicalReopen::Reopened
        } else {
            PhysicalReopen::Failed
        }
    }

    /// Close all active virtual displays and their Wayland ScreenCast portal sessions.
    pub async fn close_all(&self) {
        let _layout_update = self.wayfire_virtual_creation.lock().await;
        if let Some(phys) = self.physical.lock().await.take() {
            let _ = phys.session.close().await;
            info!("closed physical monitor ScreenCast portal session");
        }
        let drained: Vec<ActiveVirtualDisplay> = {
            let mut map = self.inner.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for mut v in drained {
            if let Some(output) = v.wayfire_output.take()
                && let Err(e) = output.close().await
            {
                warn!(id = %v.display_id, "failed to close Wayfire virtual display: {e:#}");
            }
            if let Some(sess) = v.session.take() {
                let _ = sess.close().await;
            }
            if let Some(name) = v.hyprland_output.take() {
                hyprland::remove_headless_output(&name);
            }
            info!(id = %v.display_id, "closed virtual display on shutdown");
        }
    }

    pub async fn list_virtual_displays(&self) -> Vec<(DisplayInfo, u32)> {
        self.inner
            .lock()
            .await
            .values()
            .map(|v| (v.info.clone(), v.pipewire_node_id))
            .collect()
    }

    pub async fn merge_virtual_displays(&self, displays: &mut Vec<DisplayInfo>) {
        let leftovers = self.wayfire_outputs.get()
            .and_then(|registry| registry.recorded_outputs().ok())
            .unwrap_or_default();
        let mut active = self.inner.lock().await;
        let mut virtual_displays: Vec<_> = active.values_mut().collect();
        virtual_displays.sort_unstable_by(|a, b| a.display_id.cmp(&b.display_id));
        for v in virtual_displays {
            if v.wayfire_output.is_some()
                && let Some(output) = displays
                    .iter()
                    .find(|d| d.display_name == v.info.display_name)
            {
                v.info.origin_x = output.origin_x;
                v.info.origin_y = output.origin_y;
            }
            if v.wayfire_output.is_none() && displays.iter().any(|d| d.display_id == v.display_id) {
                continue;
            }
            displays.retain(|d| {
                d.display_id != v.display_id
                    && (v.wayfire_output.is_none() || d.display_name != v.info.display_name)
            });
            displays.push(v.info.clone());
        }
        // A best-effort destroy can fail. Keep our recorded outputs out of the physical list.
        displays.retain(|display| {
            display.display_type == DisplayType::KDisplayTypePicoVirtual as i32
                || !leftovers.iter().any(|(_, name)| *name == display.display_name)
        });
    }

    pub async fn uses_wayfire_monitor(&self, display_id: &str) -> bool {
        self.inner
            .lock()
            .await
            .get(display_id)
            .is_some_and(|display| display.wayfire_output.is_some())
    }

    pub async fn invalidate_wayfire_capture(&self, display_id: &str, node_id: u32) {
        let session = {
            let mut displays = self.inner.lock().await;
            let Some(display) = displays.get_mut(display_id) else {
                return;
            };
            if display.wayfire_output.is_none() || display.pipewire_node_id != node_id {
                return;
            }
            display.pipewire_node_id = 0;
            display.proxy = None;
            display.session.take()
        };
        if let Some(session) = session {
            let _ = session.close().await;
        }
    }

    async fn ensure_wayfire_capture(&self, display_id: &str) -> Result<()> {
        // Overlapping stream requests must share the same dialog and portal session.
        let _capture = self.wayfire_capture.lock().await;
        let name = {
            let displays = self.inner.lock().await;
            let display = displays
                .get(display_id)
                .context("virtual display was closed")?;
            if display.session.is_some() {
                return Ok(());
            }
            display.info.display_name.clone()
        };

        let _input_guard = self.portal_dialog(true);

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
                wayfire::matches_selected_output(&name, stream.position()).await?,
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
                if let Some(display) = displays.get_mut(display_id) {
                    display.pipewire_node_id = node_id;
                    display.proxy = Some(Arc::new(proxy));
                    display.session = Some(Arc::new(session));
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
                proxy: None,
                session: None,
                hyprland_output: None,
                wayfire_output: Some(wayfire::test_output(name)),
            },
        );

        let mut discovered = vec![DisplayInfo {
            display_id: "2".into(),
            display_name: name.into(),
            ..Default::default()
        }];
        manager.merge_virtual_displays(&mut discovered).await;
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].display_id, display_id);

        assert!(manager.close_virtual_display(&display_id).await);
        assert!(!manager.close_virtual_display(&display_id).await);
        discovered.clear();
        manager.merge_virtual_displays(&mut discovered).await;
        assert!(discovered.is_empty());
    }
}

#[cfg(test)]
mod portal_input_tests {
    use super::*;

    #[test]
    fn only_a_picker_takes_pch_input_back() {
        let status = Arc::new(RwLock::new(RuntimeState::default()));
        let (tx, mut commands) = broadcast::channel(4);
        let mgr = VirtualDisplayManager::with_portal_input(Arc::clone(&status), tx);

        let silent = mgr.portal_dialog(false);
        assert!(status.read().unwrap().portal_dialog_active());
        assert!(commands.try_recv().is_err());
        drop(silent);
        assert!(!status.read().unwrap().portal_dialog_active());

        let picker = mgr.portal_dialog(true);
        assert!(status.read().unwrap().portal_dialog_active());
        assert!(matches!(
            commands.try_recv(),
            Ok(TrackingControlCmd::ReleasePchCapture { cursor_pos: None })
        ));
        drop(picker);
        assert!(!status.read().unwrap().portal_dialog_active());
    }
}
