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
use std::process::Command;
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

/// Screencopy target for a niri-managed virtual DRM output (e.g. `Virtual-1` via `vkms`).
#[derive(Debug, Clone)]
pub struct VirtualCaptureTarget {
    pub output_name: String,
    pub width: u32,
    pub height: u32,
}

enum ActiveVirtualBackend {
    Portal {
        proxy: Screencast,
        session: Session<Screencast>,
    },
    NiriDrmVirtual {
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
    niri_create_lock: Arc<Mutex<()>>,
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
            niri_create_lock: Arc::new(Mutex::new(())),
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
        let _create_guard = self.niri_create_lock.lock().await;
        let managed_outputs: Vec<String> = self
            .targets
            .read()
            .map(|t| t.values().map(|v| v.output_name.clone()).collect())
            .unwrap_or_default();

        let managed_for_lookup = managed_outputs.clone();
        let output_name = tokio::task::spawn_blocking(move || -> Result<String> {
            if let Some(name) = super::niri::find_available_virtual_output(&managed_for_lookup) {
                return Ok(name);
            }
            let before_virtuals: Vec<String> = super::niri::list_virtual_outputs()
                .into_iter()
                .map(|(n, _)| n)
                .collect();

            let need_vkms_setup = !std::path::Path::new("/sys/module/vkms").exists()
                || !std::path::Path::new("/sys/kernel/config/vkms/pico").exists();
            if need_vkms_setup {
                let script = r#"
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
  for i in 0 1 2 3 4; do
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
  done
  echo 1 > "$DEV/enabled"
fi
"#;
                let is_root = unsafe { libc::geteuid() } == 0;
                let status = if is_root {
                    Command::new("sh").args(["-c", script]).status()
                } else {
                    Command::new("pkexec").args(["sh", "-c", script]).status()
                };
                if let Ok(st) = status
                    && st.success()
                {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < deadline {
                        if let Some(chosen) =
                            super::niri::find_available_virtual_output(&managed_for_lookup)
                        {
                            // Niri may auto-enable newly connected Virtual-* outputs; disable any
                            // extra ones that were not requested so they stay idle until needed.
                            for (vname, is_enabled) in super::niri::list_virtual_outputs() {
                                if is_enabled
                                    && vname != chosen
                                    && !before_virtuals.contains(&vname)
                                    && !managed_for_lookup.contains(&vname)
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
            super::niri::find_available_virtual_output(&managed_for_lookup).ok_or_else(|| {
                anyhow::anyhow!(
                    "no Virtual-* output available in niri; load `vkms` and ensure /sys/kernel/config/vkms is available so niri can provide multiple virtual displays"
                )
            })
        })
        .await
        .context("niri Virtual output lookup panicked")??;

        let out_for_pos = output_name.clone();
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

        let out_c = output_name.clone();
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
        info!(id = %display_id, output = %output_name, width, height, "enabled niri-controlled Virtual DRM output");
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
        let width = (width.clamp(320, 4096)) & !1;
        let height = (height.clamp(240, 4096)) & !1;
        let (output_name, fps) = {
            let guard = self.inner.lock().await;
            let v = guard
                .get(display_id)
                .with_context(|| format!("unknown virtual display: {display_id}"))?;
            let fps = (v.info.refresh_rate_khz.max(60_000) / 1000) as u32;
            match &v.backend {
                Some(ActiveVirtualBackend::NiriDrmVirtual { output_name }) => {
                    (output_name.clone(), fps)
                }
                Some(ActiveVirtualBackend::Portal { .. }) | None => {
                    anyhow::bail!(
                        "live resolution change is not supported for ScreenCast portal virtual displays"
                    );
                }
            }
        };

        let out_c = output_name.clone();
        tokio::task::spawn_blocking(move || {
            super::niri::set_output_resolution(&out_c, width, height, fps)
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
        v.info.current_resolution = Some(Resolution {
            width: width as f32,
            height: height as f32,
            scale: 1.0,
        });
        v.info.resolution_list =
            super::display::standard_resolutions(width as f32, height as f32);
        info!(id = %display_id, output = %output_name, width, height, "resized niri virtual display");
        Ok(v.info.clone())
    }

    async fn shutdown_backend(backend: Option<ActiveVirtualBackend>) {
        match backend {
            Some(ActiveVirtualBackend::Portal { session, .. }) => {
                let _ = session.close().await;
            }
            Some(ActiveVirtualBackend::NiriDrmVirtual { output_name }) => {
                let _ = tokio::task::spawn_blocking(move || {
                    super::niri::set_virtual_output_enabled(&output_name, false, 0, 0, 0, None)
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
