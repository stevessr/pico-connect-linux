use super::super::*;

impl VirtualDisplayManager {
    pub(super) async fn wayfire_output_registry(&self) -> Result<Arc<OutputRegistry>> {
        let registry = OutputRegistry::open().await?;
        *self.wayfire_outputs.write().unwrap() = Some(registry.clone());
        Ok(registry)
    }

    pub(crate) async fn clean_up_wayfire_outputs(&self) {
        if crate::desktop::wayfire::is_wayfire()
            && let Err(error) = self.wayfire_output_registry().await
        {
            warn!(%error, "could not clean up Wayfire virtual outputs");
        }
    }

    /// Use the experimental Wayfire VIRTUAL source that returns the output name as the stream ID.
    pub(super) async fn create_experimental_wayfire_virtual(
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

    pub(super) async fn retry_one_wayfire_portal_cleanup(
        &self,
        display_id: &str,
        cleanup: WayfirePortalCleanup,
    ) -> bool {
        let registry = cleanup.registry.clone();
        let _layout_guard = registry.lock_layout().await;
        self.finish_wayfire_portal_cleanup(display_id, cleanup)
            .await
    }

    pub(super) fn schedule_wayfire_portal_cleanup(&self) {
        let manager = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let _creation = manager.create_lock.lock().await;
            manager.retry_wayfire_portal_cleanup().await;
        });
    }

    pub(super) async fn retry_wayfire_portal_cleanup(&self) {
        let pending = std::mem::take(&mut *self.pending_wayfire_portal_cleanup.lock().await);
        for (id, cleanup) in pending {
            self.retry_one_wayfire_portal_cleanup(&id, cleanup).await;
        }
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

    pub(super) async fn ensure_wayfire_capture(&self, display_id: &str) -> Result<()> {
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
}
