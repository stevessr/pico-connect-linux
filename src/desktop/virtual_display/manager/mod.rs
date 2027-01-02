use super::*;

mod niri;
mod portal;
pub(in crate::desktop::virtual_display) mod vkms;
mod wayfire;

pub(in crate::desktop::virtual_display) fn rounded_refresh_hz(refresh_rate_khz: i32) -> u32 {
    ((refresh_rate_khz.max(60_000) + 500) / 1000) as u32
}

pub(in crate::desktop::virtual_display) fn mode_matches_or_transposed(
    r: &Resolution,
    width: u32,
    height: u32,
) -> bool {
    if !r.width.is_finite() || !r.height.is_finite() || r.width <= 0.0 || r.height <= 0.0 {
        return false;
    }
    let rw = r.width.round() as u32;
    let rh = r.height.round() as u32;
    (rw == width && rh == height) || (rw == height && rh == width)
}

use crate::desktop::hyprland;
/// Pick the lowest unused `pico-v<N>` slot (`1`, `2`, ...) and output name (`pico-v1`,
/// `pico-v2`, ...) so closing and recreating a virtual display reuses freed names instead of
/// incrementing forever (`pico-v3`, `pico-v4`, ...).
fn next_hyprland_slot(active: &HashMap<String, ActiveVirtualDisplay>) -> (u64, String) {
    let mut slot = 1u64;
    loop {
        let candidate = format!("{}{slot}", hyprland::VIRTUAL_PREFIX);
        let in_use = active
            .values()
            .any(|v| matches!(&v.backend, Some(ActiveVirtualBackend::HyprlandHeadless { spec }) if spec.name == candidate));
        if !in_use {
            return (slot, candidate);
        }
        slot += 1;
    }
}

#[cfg(test)]
fn next_hyprland_output_name(active: &HashMap<String, ActiveVirtualDisplay>) -> String {
    next_hyprland_slot(active).1
}

/// Build a numeric virtual `display_id` for `slot` (`1` = left, `2` = right, ...) whose Java
/// `HashMap`/`ConcurrentHashMap` bucket (`(h ^ (h >>> 16)) & (cap - 1)`) increases strictly with
/// `slot` across all 8 generations for both `cap = 16` and `cap = 32` (and stays above physical
/// IDs `"1"`, `"2"`).
///
/// PICO Space Pro stores displays in a Java hash map keyed by `display_id` and on reconnect opens
/// secondary displays in hash-bucket order (`slot=1 -> Left`, `slot=2 -> Right`). IDs `1001, 1002`
/// have `hash >>> 16 == 23` (low bits `0b111`), which XOR-reverses their buckets (`1002` at 6
/// before `1001` at 7) and swaps Left/Right on every reconnect. 3-digit IDs `(g+2)*100 + g*10 + s`
/// (`201..979`) have `hash < 65536` (`h >>> 16 == 0`) and `961*(g+2) + 31*g ≡ 2 (mod 32)`, so
/// slot `s` lands at bucket `(s + 2) % 16` / `(s + 18) % 32` for every generation `g = 0..8`.
fn virtual_display_id_for_slot(slot: u64, generation: u64) -> String {
    if (1..=9).contains(&slot) {
        let g = generation % 8;
        let id = (g + 2) * 100 + g * 10 + slot;
        id.to_string()
    } else {
        (1000 + generation * 16 + slot).to_string()
    }
}

impl VirtualDisplayManager {
    /// Re-apply saved mode/position/scale rules for every active Hyprland `pico-v*` display.
    /// Layout overrides recorded by `hyprland::apply_layout()` are resolved inside
    /// `hyprland::reapply_headless_outputs()` under `hyprland::layout_lock()` so a concurrent
    /// layout update can never be overwritten by an older snapshot.
    async fn reapply_hyprland_virtual_outputs(&self) {
        let _hyprland_update = self.create_lock.lock().await;
        let mut specs: Vec<hyprland::HeadlessOutputSpec> = {
            let active = self.inner.lock().await;
            active
                .values()
                .filter_map(|v| match &v.backend {
                    Some(ActiveVirtualBackend::HyprlandHeadless { spec }) => Some(spec.clone()),
                    _ => None,
                })
                .collect()
        };
        if specs.is_empty() {
            return;
        }
        specs.sort_by(|a, b| {
            hyprland::virtual_output_sort_key(&a.name)
                .cmp(&hyprland::virtual_output_sort_key(&b.name))
        });
        let _ =
            tokio::task::spawn_blocking(move || hyprland::reapply_headless_outputs(&specs)).await;
    }

    /// Listen to Hyprland's `.socket2.sock` for `configreloaded>>` events (e.g. theme switches
    /// or `hyprctl reload`) and automatically restore active `pico-v*` output rules.
    pub fn spawn_hyprland_reload_watcher(&self, stop_rx: tokio::sync::watch::Receiver<bool>) {
        if !hyprland::active() {
            return;
        }
        let Some(path) = hyprland::event_socket_path() else {
            return;
        };
        let mgr = self.clone();
        tokio::spawn(async move {
            hyprland::watch_config_reloaded_socket(path, stop_rx, move || {
                let mgr = mgr.clone();
                async move {
                    mgr.reapply_hyprland_virtual_outputs().await;
                }
            })
            .await;
        });
    }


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
        if !crate::desktop::niri::active() {
            return true;
        }
        let is_non_root = unsafe { libc::geteuid() } != 0;
        is_non_root
            && crate::desktop::niri::find_available_virtual_output(managed_outputs).is_none()
            && (!std::path::Path::new(vkms::VKMS_MODULE_DIR).exists()
                || !std::path::Path::new(vkms::VKMS_PICO_DIR).exists()
                || vkms::next_disconnected_connector_needs_privilege())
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

        if crate::desktop::niri::active() {
            return self
                .create_niri_virtual_display(&display_id, width, height, fps)
                .await;
        }

        if crate::desktop::hyprland::active() {
            let (slot, output_name) = next_hyprland_slot(&*self.inner.lock().await);
            let display_id = virtual_display_id_for_slot(slot, idx);
            let name = output_name.clone();
            let (mon, (ox, oy), spec) = tokio::task::spawn_blocking(move || {
                crate::desktop::hyprland::create_headless_output(&name, width, height, fps)
            })
            .await
            .context("Hyprland headless virtual display task panicked")??;
            let (sw, sh) = mon
                .as_ref()
                .map(|m| { let (w, h) = m.upright_size(); (w.max(320) as u32, h.max(240) as u32) })
                .unwrap_or((width, height));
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
                resolution_list: crate::desktop::display::virtual_display_resolutions(
                    sw as f32, sh as f32,
                ),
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
                    backend: Some(ActiveVirtualBackend::HyprlandHeadless { spec }),
                },
            );
            return Ok((info, None));
        }

        if super::wayfire::is_wayfire() {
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
            let fps = requested_fps.unwrap_or_else(|| rounded_refresh_hz(v.info.refresh_rate_khz));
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
            // niri returns Applied without enabling a disabled output when sent CustomMode alone.
            let disabled = crate::desktop::niri::list_virtual_outputs()
                .into_iter()
                .any(|(name, enabled)| name == out_c && !enabled);
            if disabled {
                crate::desktop::niri::set_virtual_output_enabled(&out_c, true, width, height, fps, None)?;
            } else {
                crate::desktop::niri::set_output_resolution(&out_c, width, height, fps)?;
            }
            // niri custom-mode can fall back to a resolution-only mode. Verify the result.
            for attempt in 0..5 {
                if let Ok(layout) = crate::desktop::niri::Layout::query()
                    && let Some(d) = layout.displays().into_iter().find(|d| d.display_name == out_c)
                    && d.current_resolution
                        .as_ref()
                        .is_some_and(|r| mode_matches_or_transposed(r, width, height))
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

        let (actual_w, actual_h) = actual
            .current_resolution
            .as_ref()
            .filter(|r| {
                r.width.is_finite() && r.height.is_finite() && r.width > 0.0 && r.height > 0.0
            })
            .map_or((width, height), |r| {
                (r.width.round() as u32, r.height.round() as u32)
            });

        if let Ok(mut t) = self.targets.write()
            && let Some(entry) = t.get_mut(display_id)
        {
            entry.width = actual_w;
            entry.height = actual_h;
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
            crate::desktop::display::virtual_display_resolutions(actual_w as f32, actual_h as f32);
        info!(id = %display_id, output = %output_name, width = actual_w, height = actual_h, requested_width = width, requested_height = height, "{}", crate::i18n::tr("resized niri virtual display", "已调整 niri 虚拟显示器分辨率"));
        Ok(v.info.clone())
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
                    crate::desktop::niri::set_virtual_output_enabled(&output_name, false, 0, 0, 0, None)
                })
                .await;
            }
            Some(ActiveVirtualBackend::HyprlandHeadless { spec }) => {
                let _ = tokio::task::spawn_blocking(move || {
                    crate::desktop::hyprland::remove_headless_output(&spec.name);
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
        if crate::desktop::niri::active() && !detected.is_empty() {
            let niri_states = tokio::task::spawn_blocking(|| {
                crate::desktop::niri::virtual_output_summaries()
                    .ok()
                    .map(|items| {
                        items
                            .into_iter()
                            .map(|(name, active)| (name, active.is_some()))
                            .collect::<Vec<_>>()
                    })
            })
            .await
            .ok()
            .flatten();
            self.reconcile_niri_virtuals(&detected, niri_states.as_deref())
                .await;
        }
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
        drop(managed);
        if hyprland::active() && !merged.is_empty() {
            let mut refreshed = merged.clone();
            if let Ok(snapshot) = tokio::task::spawn_blocking(move || {
                hyprland::refresh_displays_layout(&mut refreshed);
                refreshed
            }).await {
                merged = snapshot;
                let mut active = self.inner.lock().await;
                for d in &merged {
                    if let Some(v) = active.get_mut(&d.display_id) {
                        v.info = d.clone();
                    }
                }
            }
        }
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

#[cfg(test)]
mod hyprland_tests {
    use super::*;
    #[test]
    fn hyprland_output_names_reuse_lowest_free_slot() {
        let mk = |id: &str, out: &str| ActiveVirtualDisplay {
            display_id: id.into(),
            pipewire_node_id: 0,
            info: DisplayInfo {
                display_id: id.into(),
                display_name: out.into(),
                display_type: DisplayType::KDisplayTypePicoVirtual as i32,
                ..Default::default()
            },
            backend: Some(ActiveVirtualBackend::HyprlandHeadless {
                spec: hyprland::HeadlessOutputSpec {
                    name: out.into(), mode: "1920x1080@60".into(),
                    position: "0x0".into(), scale: 1.0, transform: 0,
                },
            }),
        };
        let mut active = HashMap::new();
        assert_eq!(next_hyprland_output_name(&active), "pico-v1");
        active.insert("1001".into(), mk("1001", "pico-v1"));
        assert_eq!(next_hyprland_output_name(&active), "pico-v2");
        active.insert("1002".into(), mk("1002", "pico-v2"));
        assert_eq!(next_hyprland_output_name(&active), "pico-v3");
        // Closing v2 and recreating reuses pico-v2 instead of jumping to pico-v3.
        active.remove("1002");
        assert_eq!(next_hyprland_output_name(&active), "pico-v2");
        active.insert("1003".into(), mk("1003", "pico-v2"));
        // Closing v1 reuses pico-v1.
        active.remove("1001");
        assert_eq!(next_hyprland_output_name(&active), "pico-v1");
    }

    #[test]
    fn virtual_display_ids_preserve_java_hashmap_slot_order() {
        let java_bucket = |s: &str, cap: u32| -> u32 {
            let mut h: u32 = 0;
            for b in s.bytes() {
                h = h.wrapping_mul(31).wrapping_add(u32::from(b));
            }
            let spread = h ^ (h >> 16);
            spread & (cap - 1)
        };

        for cap in [16u32, 32u32] {
            let b_main = java_bucket("1", cap);
            let b_phys2 = java_bucket("2", cap);
            for gen_a in 0..8u64 {
                for gen_b in 0..8u64 {
                    // Slot 1 (pico-v1, Left) always precedes Slot 2 (pico-v2, Right) regardless of
                    // close/recreate generation, and both follow physical IDs "1" and "2".
                    let id1 = virtual_display_id_for_slot(1, gen_a);
                    let id2 = virtual_display_id_for_slot(2, gen_b);
                    let id3 = virtual_display_id_for_slot(3, gen_a);
                    let b1 = java_bucket(&id1, cap);
                    let b2 = java_bucket(&id2, cap);
                    let b3 = java_bucket(&id3, cap);
                    assert!(b_main < b1 && b_phys2 < b1, "cap={cap} id1={id1} b1={b1}");
                    assert!(b1 < b2 && b2 < b3, "cap={cap} {id1}({b1}) {id2}({b2}) {id3}({b3})");
                }
            }
        }
    }
}
