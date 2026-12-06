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
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    StartCastOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};
use tokio::sync::{Mutex, Notify};
use tracing::{info, warn};

use crate::desktop::display::{detect_displays, detect_logical_rects};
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
    pub pw_fd: Option<OwnedFd>,
    pub crop: Option<PipeWireCrop>,
    /// Native (or post-crop) pixel dimensions `(width, height)` of this stream if known.
    pub capture_size: Option<(u32, u32)>,
}

/// Screencopy target for a virtual display (either a headless compositor output or a
/// compositor-managed virtual DRM output like `Virtual-1` on `vkms`).
#[derive(Debug, Clone)]
pub struct VirtualCaptureTarget {
    pub wayland_display: Option<String>,
    pub output_name: String,
    pub width: u32,
    pub height: u32,
}

struct HeadlessCompositor {
    child: Child,
    wayland_display: String,
    output_name: String,
    config_dir: PathBuf,
}

impl Drop for HeadlessCompositor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.config_dir);
    }
}

enum ActiveVirtualBackend {
    Portal {
        proxy: Screencast,
        session: Session<Screencast>,
    },
    NiriDrmVirtual {
        output_name: String,
    },
    HeadlessWayland(HeadlessCompositor),
}

pub struct ActiveVirtualDisplay {
    pub display_id: String,
    pub pipewire_node_id: u32,
    pub info: DisplayInfo,
    backend: Option<ActiveVirtualBackend>,
}

/// `(PipeWire node_id, optional workspace crop, native/cropped size)` of one mapped display.
type NodeMapping = (u32, Option<PipeWireCrop>, Option<(u32, u32)>);

struct PhysicalPortalState {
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
    targets: Arc<std::sync::RwLock<HashMap<String, VirtualCaptureTarget>>>,
    physical: Arc<Mutex<Option<PhysicalPortalState>>>,
    physical_in_flight: Arc<AtomicBool>,
    physical_notify: Arc<Notify>,
    next_id: Arc<AtomicU64>,
}

impl Default for VirtualDisplayManager {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            targets: Arc::new(std::sync::RwLock::new(HashMap::new())),
            physical: Arc::new(Mutex::new(None)),
            physical_in_flight: Arc::new(AtomicBool::new(false)),
            physical_notify: Arc::new(Notify::new()),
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

    /// Whether virtual display creation on the current desktop bypasses the Wayland ScreenCast
    /// portal dialog (true on niri, which uses `Virtual-*` DRM outputs or headless `labwc`).
    pub fn uses_headless_on_current_desktop() -> bool {
        super::niri::active()
    }

    /// Create a virtual monitor.
    ///
    /// On niri (which does not implement `org.gnome.Mutter.ScreenCast.Session.RecordVirtual`),
    /// prefers an inactive `Virtual-*` DRM output (e.g. `vkms`) if available, and otherwise
    /// launches a headless `labwc` Wayland compositor with `zwlr_screencopy` + virtual input.
    /// Elsewhere (KDE Plasma 6, GNOME), uses `org.freedesktop.portal.ScreenCast` (`SourceType::Virtual`).
    pub async fn create_virtual_display(
        &self,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(DisplayInfo, Option<u32>)> {
        let idx = self.next_id.fetch_add(1, Ordering::Relaxed);
        let display_id = (1000 + idx).to_string();

        if super::niri::active() {
            return self
                .create_niri_virtual_display(&display_id, width, height, fps)
                .await;
        }

        match self
            .try_create_portal_virtual(&display_id, width, height, fps)
            .await
        {
            Ok((info, node_id, proxy, session)) => {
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
                        backend: Some(ActiveVirtualBackend::Portal { proxy, session }),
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

    async fn create_niri_virtual_display(
        &self,
        display_id: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<(DisplayInfo, Option<u32>)> {
        let managed_outputs: Vec<String> = self
            .targets
            .read()
            .map(|t| {
                t.values()
                    .filter(|v| v.wayland_display.is_none())
                    .map(|v| v.output_name.clone())
                    .collect()
            })
            .unwrap_or_default();

        let existing = tokio::task::spawn_blocking(detect_displays)
            .await
            .unwrap_or_default();
        let origin_x = existing
            .iter()
            .filter_map(|d| {
                d.current_resolution
                    .as_ref()
                    .map(|r| d.origin_x + r.width)
            })
            .fold(0.0_f32, f32::max);

        if let Some(output_name) = tokio::task::spawn_blocking(move || {
            super::niri::find_inactive_virtual_output(&managed_outputs)
        })
        .await
        .ok()
        .flatten()
        {
            let out_c = output_name.clone();
            tokio::task::spawn_blocking(move || {
                super::niri::set_virtual_output_enabled(&out_c, true, width, height, fps)
            })
            .await
            .context("niri Virtual output task panicked")??;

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
                        wayland_display: None,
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
            info!(id = %display_id, output = %output_name, width, height, "enabled niri Virtual DRM output");
            return Ok((info, None));
        }

        let did = display_id.to_string();
        let hc = tokio::task::spawn_blocking(move || {
            spawn_headless_labwc(&did, width, height, fps)
        })
        .await
        .context("headless labwc task panicked")??;

        let info = DisplayInfo {
            display_id: display_id.to_string(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            display_name: format!("PICO Virtual ({})", hc.wayland_display),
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
                    wayland_display: Some(hc.wayland_display.clone()),
                    output_name: hc.output_name.clone(),
                    width,
                    height,
                },
            );
        }
        info!(
            id = %display_id,
            wayland_display = %hc.wayland_display,
            output = %hc.output_name,
            width,
            height,
            "created headless Wayland virtual display (labwc) for niri"
        );
        self.inner.lock().await.insert(
            display_id.to_string(),
            ActiveVirtualDisplay {
                display_id: display_id.to_string(),
                pipewire_node_id: 0,
                info: info.clone(),
                backend: Some(ActiveVirtualBackend::HeadlessWayland(hc)),
            },
        );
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
        if self.physical.lock().await.is_some() {
            return;
        }
        match Self::open_physical_portal(displays).await {
            Ok(state) => {
                info!(
                    mapped = ?state.nodes,
                    "Wayland ScreenCast portal physical monitor capture active"
                );
                let mut guard = self.physical.lock().await;
                if guard.is_none() {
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

    async fn open_physical_portal(displays: &[DisplayInfo]) -> Result<PhysicalPortalState> {
        let proxy = Screencast::new()
            .await
            .context("connecting to org.freedesktop.portal.ScreenCast")?;
        let session = proxy
            .create_session(CreateSessionOptions::default())
            .await
            .context("ScreenCast CreateSession")?;

        let saved_token = load_restore_token();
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
        Ok(PhysicalPortalState {
            proxy,
            session,
            nodes,
            fallback_node: if exact { None } else { first_node },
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
        if let Ok(mut t) = self.targets.write() {
            t.remove(display_id);
        }
        if let Some(mut v) = self.inner.lock().await.remove(display_id) {
            Self::shutdown_backend(v.backend.take()).await;
            info!(id = %display_id, "closed virtual display");
            true
        } else {
            false
        }
    }

    async fn shutdown_backend(backend: Option<ActiveVirtualBackend>) {
        match backend {
            Some(ActiveVirtualBackend::Portal { session, .. }) => {
                let _ = session.close().await;
            }
            Some(ActiveVirtualBackend::NiriDrmVirtual { output_name }) => {
                let _ = tokio::task::spawn_blocking(move || {
                    super::niri::set_virtual_output_enabled(&output_name, false, 0, 0, 0)
                })
                .await;
            }
            Some(ActiveVirtualBackend::HeadlessWayland(hc)) => {
                let _ = tokio::task::spawn_blocking(move || drop(hc)).await;
            }
            None => {}
        }
    }

    /// Look up the screencopy target `(wayland_display_override, output_name)` for a
    /// headless or DRM-virtual display managed by `VirtualDisplayManager`.
    pub fn screencopy_target(&self, display_id: &str) -> Option<(Option<String>, String)> {
        let t = self.targets.read().ok()?;
        let entry = t.get(display_id)?;
        Some((entry.wayland_display.clone(), entry.output_name.clone()))
    }

    /// List active headless Wayland virtual displays as `(display_id, wayland_display, w, h)`
    /// for routing virtual pointer & keyboard events.
    pub fn headless_displays(&self) -> Vec<(String, String, u32, u32)> {
        let Ok(t) = self.targets.read() else {
            return Vec::new();
        };
        t.iter()
            .filter_map(|(id, v)| {
                v.wayland_display
                    .as_ref()
                    .map(|wd| (id.clone(), wd.clone(), v.width, v.height))
            })
            .collect()
    }

    /// Output names of DRM virtual displays managed by `VirtualDisplayManager` (so `detect_displays`
    /// results can be deduplicated cleanly).
    pub fn managed_output_names(&self) -> Vec<String> {
        let Ok(t) = self.targets.read() else {
            return Vec::new();
        };
        t.values()
            .filter(|v| v.wayland_display.is_none())
            .map(|v| v.output_name.clone())
            .collect()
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

    /// Open a BRAND-NEW exclusive PipeWire remote FD (`OpenPipeWireRemote`) + `node_id` for a
    /// virtual or physical display so each `gst-launch-1.0 pipewiresrc` process has its own
    /// independent PipeWire client connection (safe for multi-display & IDR restarts!).
    pub async fn open_pipewire_source(&self, display_id: &str) -> Option<PipeWireSource> {
        {
            let map = self.inner.lock().await;
            if let Some(v) = map.get(display_id)
                && v.pipewire_node_id > 0
            {
                let pw_fd = match &v.backend {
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
                    pw_fd,
                    crop: None,
                    capture_size,
                });
            }
        }
        for attempt in 0..2 {
            {
                let guard = self.physical.lock().await;
                let phys = guard.as_ref()?;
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
            if attempt == 0 && !self.reopen_physical().await {
                break;
            }
        }
        None
    }

    /// Drop the physical-monitor ScreenCast session (its streams can end when monitors are
    /// disabled/enabled or KWin restarts the stream) and open a new one with the saved restore
    /// token. Returns whether a session is active afterwards.
    pub async fn reopen_physical(&self) -> bool {
        let old = self.physical.lock().await.take();
        let Some(old) = old else {
            return false;
        };
        let displays = old.displays.clone();
        let _ = old.session.close().await;
        warn!("re-opening Wayland ScreenCast physical monitor session");
        self.ensure_physical_monitors(&displays).await;
        self.physical.lock().await.is_some()
    }

    /// Close all active virtual displays and their Wayland ScreenCast portal sessions.
    pub async fn close_all(&self) {
        if let Some(phys) = self.physical.lock().await.take() {
            let _ = phys.session.close().await;
            info!("closed physical monitor ScreenCast portal session");
        }
        if let Ok(mut t) = self.targets.write() {
            t.clear();
        }
        let drained: Vec<ActiveVirtualDisplay> = {
            let mut map = self.inner.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for mut v in drained {
            Self::shutdown_backend(v.backend.take()).await;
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
}

fn spawn_headless_labwc(
    display_id: &str,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<HeadlessCompositor> {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let config_dir = base.join(format!("pico-vdisp-{}-{display_id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&config_dir);
    std::fs::create_dir_all(&config_dir)
        .with_context(|| format!("creating virtual display config dir {}", config_dir.display()))?;

    let menu_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<openbox_menu>
  <menu id="root-menu" label="PICO Virtual Display">
    <item label="Terminal">
      <action name="Execute" command="sh -c 'for t in foot kitty alacritty wezterm konsole gnome-terminal xterm; do command -v $t >/dev/null && exec $t; done'" />
    </item>
    <item label="Launcher">
      <action name="Execute" command="sh -c 'for l in fuzzel wofi rofi dmenu_run; do command -v $l >/dev/null && exec $l; done'" />
    </item>
    <separator />
    <item label="Reconfigure">
      <action name="Reconfigure" />
    </item>
  </menu>
</openbox_menu>
"#;
    let rc_xml = r#"<?xml version="1.0"?>
<labwc_config>
  <core>
    <decoration>server</decoration>
  </core>
</labwc_config>
"#;
    std::fs::write(config_dir.join("menu.xml"), menu_xml)?;
    std::fs::write(config_dir.join("rc.xml"), rc_xml)?;

    let marker = config_dir.join("wayland_display");
    let startup_cmd = format!(
        "sh -c 'printf \"%s\" \"$WAYLAND_DISPLAY\" > \"{}\"'",
        marker.display()
    );

    let mut child = Command::new("labwc")
        .arg("-C")
        .arg(&config_dir)
        .arg("-s")
        .arg(&startup_cmd)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env("WLR_BACKENDS", "headless")
        .env("WLR_HEADLESS_OUTPUTS", "1")
        .env("WLR_LIBINPUT_NO_DEVICES", "1")
        .env("XDG_CONFIG_HOME", &config_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning headless labwc for niri virtual display (is labwc installed?)")?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut wayland_display = None;
    while Instant::now() < deadline {
        if let Ok(s) = std::fs::read_to_string(&marker) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                wayland_display = Some(trimmed.to_string());
                break;
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            let err = child
                .stderr
                .take()
                .and_then(|mut s| {
                    let mut buf = String::new();
                    std::io::Read::read_to_string(&mut s, &mut buf).ok()?;
                    Some(buf)
                })
                .unwrap_or_default();
            let _ = std::fs::remove_dir_all(&config_dir);
            anyhow::bail!("headless labwc exited early ({status}): {err}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let Some(wayland_display) = wayland_display else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&config_dir);
        anyhow::bail!("timed out waiting for headless labwc WAYLAND_DISPLAY");
    };

    let output_name = "HEADLESS-1".to_string();
    let mode_arg = format!("{width}x{height}@{fps}Hz");
    match Command::new("wlr-randr")
        .args(["--output", &output_name, "--custom-mode", &mode_arg])
        .env("WAYLAND_DISPLAY", &wayland_display)
        .env_remove("DISPLAY")
        .output()
    {
        Ok(out) if !out.status.success() => {
            warn!(
                mode = %mode_arg,
                stderr = %String::from_utf8_lossy(&out.stderr),
                "wlr-randr custom-mode failed on headless labwc"
            );
        }
        Err(e) => {
            warn!("wlr-randr unavailable ({e}); headless virtual display stays at default size");
        }
        Ok(_) => {}
    }

    Ok(HeadlessCompositor {
        child,
        wayland_display,
        output_name,
        config_dir,
    })
}
