use super::super::*;

impl VirtualDisplayManager {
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
    pub(crate) async fn open_benchmark_portal(&self, displays: &[DisplayInfo]) -> Result<()> {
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
        let backend = crate::desktop::backend::primary();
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

    pub(super) async fn try_create_portal_virtual(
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
    pub(crate) async fn reopen_physical(&self, failed_generation: u64) -> bool {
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
}
