use super::super::*;

impl PeerSession {
    pub(in crate::session) fn target_fps_after_mode_change(
        &self,
        display_id: &str,
        current_fps: u32,
    ) -> u32 {
        let refresh_khz = self
            .displays
            .iter()
            .find(|d| d.display_id == display_id)
            .map_or(0, |d| d.refresh_rate_khz);
        let fps_limit = crate::refresh_rate::effective_desktop_fps_limit(
            self.cfg.desktop_fps,
            self.desktop_video_streams.len().max(1),
        );
        desktop_stream_fps(refresh_khz, current_fps as i32, fps_limit)
    }

    pub(in crate::session) fn restart_active_desktop_stream(
        &mut self,
        display_id: &str,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Option<bool> {
        let (stream_id, vch, cur_w, cur_h, cur_fps, cur_bitrate, cur_render_w, existing_tx_ch) = self
            .desktop_video_streams
            .get(display_id)
            .and_then(|vs| {
                let vch = vs
                    .connection_config
                    .as_ref()
                    .map(|c| c.channel as u8)
                    .filter(|&c| c > 0)?;
                let codec_cfg = vs.video_codec_config.as_ref()?;
                let (tx_ch, _) = self.video_tx_channels.get(&vs.stream_id)?;
                if !self.active_desktop.contains_key(display_id) {
                    return None;
                }
                Some((
                    vs.stream_id.clone(),
                    vch,
                    codec_cfg.width,
                    codec_cfg.height,
                    codec_cfg.fps,
                    codec_cfg.bitrate_kbps,
                    vs.render_width,
                    Arc::clone(tx_ch),
                ))
            })?;

        let physical_name = self.physical_display_name(display_id);
        let (enc_backend, enc_device) = self.resolve_display_encoder(physical_name.as_deref());
        let geometry = self.desktop_stream_geometry_for(width, enc_backend, enc_device.as_deref());
        let pad_right = geometry.pad_right;
        let stream_width = geometry.coded_width;

        let unchanged = cur_w == stream_width as i32
            && cur_render_w == geometry.render_width as i32
            && cur_h == height as i32
            && cur_fps == fps as i32
            && cur_bitrate == bitrate as i32;
        if unchanged {
            self.input.set_display_stream_x_scale(display_id, width, geometry.input_pad);
            return Some(false);
        }

        // Silence the old capture task BEFORE spawning the replacement so stale packets
        // cannot race onto the preserved HMD remote channel during teardown.
        let active = self.active_desktop.get(display_id)?.desktop_encoder.as_ref()?;
        let current_remote_ch = existing_tx_ch.swap(0, Ordering::Relaxed);
        let encoder = self.sender.restart_desktop_encoder(active, current_remote_ch);
        // Do not attribute a sampling interval spanning an encoder reconfiguration to its new mode.
        self.video_sample = None;
        let new_tx_ch = Arc::new(AtomicU8::new(current_remote_ch));

        let profile = self.session_protocol_profile();
        if let Some(vs) = self.desktop_video_streams.get_mut(display_id) {
            if let Some(vcc) = vs.video_codec_config.as_mut() {
                vcc.width = stream_width as i32;
                vcc.height = height as i32;
                vcc.bitrate_kbps = bitrate as i32;
                vcc.fps = fps as i32;
                vcc.gop = fps;
                *vcc = profile.wire_video_codec_config(vcc.clone());
            }
            vs.render_width = geometry.render_width as i32;
            vs.render_height = height as i32;
            vs.effective_width = stream_width as i32;
            vs.effective_height = height as i32;
        }

        let (kf_tx, kf_rx) = mpsc::channel(1);
        let (d_stop_tx, d_stop_rx) = watch::channel(false);
        self.channel_roles.insert(
            vch,
            ChannelRole::VideoKeyframeFeedback {
                keyframe_tx: kf_tx.clone(),
            },
        );
        self.video_tx_channels
            .insert(stream_id.clone(), (Arc::clone(&new_tx_ch), kf_tx));
        if let Some(prev) = self.active_desktop.insert(
            display_id.to_string(),
            ActiveStreamGroup {
                desktop_encoder: Some(encoder.clone()),
                stop_tx: d_stop_tx,
                channels: vec![vch],
            },
        ) {
            let _ = prev.stop_tx.send(true);
        }

        info!(
            display_id = %display_id,
            stream_id = %String::from_utf8_lossy(&stream_id),
            remote_ch = current_remote_ch,
            width,
            height,
            fps,
            bitrate,
            "{}",
            crate::i18n::tr("updating active desktop stream in-place (preserving stream_id)", "正在原地更新活动桌面流（保留 stream_id）")
        );
        let enc_cfg = self.desktop_encoder_config_for(
            width,
            height,
            fps,
            bitrate,
            enc_backend,
            enc_device,
        );
        self.input
            .set_display_stream_x_scale(display_id, width, geometry.input_pad);
        let display_id = display_id.to_string();
        let package = self.session_wire_cfg().media_package(self.peer_name());
        let source = self.cfg.capture_source;
        let manager = self.vdisp_mgr.clone();
        let sender = self.sender.observing_desktop_encoder(encoder);
        self.desktop_workers.launch(d_stop_rx.clone(), move || spawn_desktop_video_streamer(
            display_id, physical_name, new_tx_ch, package, source, manager,
            enc_cfg, pad_right, sender, kf_rx, d_stop_rx,
        ));
        Some(true)
    }

    pub(in crate::session) async fn handle_set_display_resolution(
        &mut self,
        req: SetDisplayResolutionRequest,
    ) -> SetDisplayResolutionResponse {
        self.handle_set_display_mode(req, None).await
    }

    pub(in crate::session) async fn handle_set_display_mode(&mut self, req: SetDisplayResolutionRequest, requested_fps: Option<u32>) -> SetDisplayResolutionResponse {
        self.cancel_desktop_plan("Desktop topology or mode changed");
        let Some(r) = req.resolution.filter(|r| {
            r.width.is_finite()
                && r.height.is_finite()
                && r.width >= 320.0
                && r.height >= 240.0
                && r.width <= 4096.0
                && r.height <= 4096.0
        }) else {
            return SetDisplayResolutionResponse {
                request_id: req.request_id,
                result: err_result(-1, "invalid display resolution"),
                display_id: req.display_id,
                resolution: req.resolution,
            };
        };

        let target_w = ((r.width.round() as u32).clamp(320, 4096)) & !1;
        let target_h = ((r.height.round() as u32).clamp(240, 4096)) & !1;
        let target_scale = if r.scale.is_finite() && r.scale > 0.0 {
            r.scale
        } else {
            1.0
        };

        let is_virtual = self.vdisp_mgr.is_virtual_display(&req.display_id).await;
        let resize_res: anyhow::Result<Option<DisplayInfo>> = if is_virtual {
            self.vdisp_mgr
                .resize_virtual_display_mode(&req.display_id, target_w, target_h, requested_fps)
                .await
                .map(Some)
        } else if let Some(d) = self.displays.iter().find(|d| d.display_id == req.display_id) {
            let output_name = d.display_name.clone();
            let fps = ((d.refresh_rate_khz.max(60_000) + 500) / 1000) as u32;
            match tokio::task::spawn_blocking(move || {
                crate::desktop::display::set_os_display_resolution(
                    &output_name,
                    target_w,
                    target_h,
                    fps,
                )
            })
            .await
            {
                Ok(Ok(())) => Ok(None),
                Ok(Err(e)) => Err(e),
                Err(e) => Err(anyhow::anyhow!("display resize task panicked: {e}")),
            }
        } else {
            Err(anyhow::anyhow!("unknown display_id: {}", req.display_id))
        };

        if let Err(e) = resize_res {
            warn!(
                display_id = %req.display_id,
                width = target_w,
                height = target_h,
                err = %format!("{e:#}"),
                "{}",
                crate::i18n::tr("SetDisplayResolutionRequest failed", "SetDisplayResolutionRequest 执行失败")
            );
            return SetDisplayResolutionResponse {
                request_id: req.request_id,
                result: err_result(-1, format!("{e:#}")),
                display_id: req.display_id,
                resolution: req.resolution,
            };
        }

        let applied_res = Resolution {
            width: target_w as f32,
            height: target_h as f32,
            scale: target_scale,
        };

        // Re-query OS display geometry so adjacent displays' origins stay accurate after resize.
        let latest_os = tokio::task::spawn_blocking(detect_displays)
            .await
            .unwrap_or_default();
        for d in &mut self.displays {
            if let Some(os_d) = latest_os.iter().find(|o| o.display_name == d.display_name) {
                d.origin_x = os_d.origin_x;
                d.origin_y = os_d.origin_y;
            }
            if d.display_id == req.display_id {
                d.current_resolution = Some(applied_res);
                if let Ok(Some(vinfo)) = &resize_res {
                    d.resolution_list = vinfo.resolution_list.clone();
                    d.refresh_rate_khz = vinfo.refresh_rate_khz;
                    d.current_resolution = vinfo.current_resolution;
                } else if !d.resolution_list.iter().any(|m| {
                    (m.width - applied_res.width).abs() < 1.0
                        && (m.height - applied_res.height).abs() < 1.0
                }) {
                    d.resolution_list.insert(0, applied_res);
                }
            }
        }
        self.sync_displays_to_runtime();

        let layout_ev = UpdateDisplayLayoutEvent {
            display_info: self.displays_for_hmd(&self.displays),
        };
        let _ = self
            .send_switch_notify(event_types::UPDATE_DISPLAY_LAYOUT, &layout_ev)
            .await;
        if !self.uses_legacy_protocol() {
            for d in &self.displays.clone() {
                let (w, h) = d
                    .current_resolution
                    .as_ref()
                    .map(|res| (res.width, res.height))
                    .unwrap_or((1920.0, 1080.0));
                let map_ev = PchWindowMapEvent {
                    container_id: d.display_id.clone(),
                    display_id: d.display_id.clone(),
                    delete: false,
                    desktop_origin_x: d.origin_x,
                    desktop_origin_y: d.origin_y,
                    desktop_width: w,
                    desktop_height: h,
                };
                let _ = self
                    .send_switch_notify(event_types::PCH_WINDOW_MAP, &map_ev)
                    .await;
            }
        }

        if let Some((fps, bitrate)) = self
            .desktop_video_streams
            .get(&req.display_id)
            .and_then(|vs| vs.video_codec_config.as_ref())
            .map(|vcc| (vcc.fps.max(15) as u32, vcc.bitrate_kbps.max(4_000) as u32))
        {
            let stream_fps = self.target_fps_after_mode_change(&req.display_id, fps);
            self.restart_active_desktop_stream(&req.display_id, target_w, target_h, stream_fps, bitrate);
            self.adaptive_resolutions.insert(req.display_id.clone(),crate::desktop::dynamic_resolution::AdaptiveResolution::new((target_w,target_h),Instant::now()));
        }

        push_runtime_log(
            &self.status,
            format!(
                "Display {} resolution -> {}x{}",
                req.display_id, target_w, target_h
            ),
        );
        info!(
            display_id = %req.display_id,
            width = target_w,
            height = target_h,
            "{}",
            crate::i18n::tr("SetDisplayResolutionRequest applied", "已应用 SetDisplayResolutionRequest")
        );
        SetDisplayResolutionResponse {
            request_id: req.request_id,
            result: ok_result(),
            display_id: req.display_id,
            resolution: Some(applied_res),
        }
    }

    /// Apply HMD `ChangeDisplayStreamingParamRequest` updates in-place for active displays.
    ///
    /// Replacing an active display's `stream_id` and sending a fresh
    /// `SetStreamingSessionParamRequest` tears down its `MediaCodec` + `SurfaceTexture` while the
    /// HMD `DesktopActivity` stays bound to the original texture, permanently freezing that
    /// display window. Updating the encoder in-place preserves `stream_id`, local channel `vch`,
    /// and the bound HMD remote channel `tx_ch`.
    pub(in crate::session) async fn change_desktop_streaming_params(
        &mut self,
        requested: &[DisplayStreamingParam],
    ) -> anyhow::Result<Vec<DisplayStreamingParam>> {
        if requested.is_empty() {
            return Ok(Vec::new());
        }

        // Preflight the union, including new screens in a mixed change request.
        // The headset may resize an already-bound display while another
        // display negotiates. Apply only geometry/FPS at its committed rate;
        // the outstanding Set retains exclusive ownership of any rebalance.
        let resizing_live = self.pending_desktop.is_some();
        let (demands, rates) = if let Some(plan) = &self.pending_desktop {
            let [p] = requested else { anyhow::bail!("Desktop negotiation in progress"); };
            let id = &p.display_id;
            anyhow::ensure!(self.active_desktop.contains_key(id)
                && !plan.videos.iter().any(|v| &v.display_id == id)
                && !plan.changes.iter().any(|change| &change.0 == id), "Desktop negotiation in progress");
            let rate = self.desktop_video_streams.get(id).and_then(|v| v.video_codec_config.as_ref())
                .ok_or_else(|| anyhow::anyhow!("No committed codec"))?.bitrate_kbps;
            (Rates::new(), Rates::from([(id.clone(), u32::try_from(rate)?)]))
        } else {
            self.desktop_plan(requested)?
        };
        let new: Vec<_> = requested.iter()
            .filter(|p| !self.active_desktop.contains_key(&p.display_id)).cloned().collect();
        let mut started = HashMap::new();
        if new.is_empty() {
            if !resizing_live {
                self.apply_desktop_rates(&rates)?;
                self.desktop_demands = demands;
            }
        } else {
            // One plan for both existing and newly requested outputs. Never
            // negotiate a different intermediate split for the new subset.
            for p in self.start_desktop_with_plan(&new, Some((demands, rates.clone()))).await? {
                started.insert(p.display_id.clone(), p);
            }
        }
        let mut applied = Vec::with_capacity(requested.len());
        for p in requested {
            if let Some(param) = started.remove(&p.display_id) {
                applied.push(param);
                continue;
            }
            let total_desktop_displays = self.desktop_video_streams.len().max(1);
            let physical_name = self.physical_display_name(&p.display_id);
            let (enc_backend, enc_device) = self.resolve_display_encoder(physical_name.as_deref());
            let (width, height, fps, bitrate, mut applied_param) = self
                .resolve_desktop_stream_params(
                    p,
                    total_desktop_displays,
                    rates[&p.display_id],
                    enc_backend,
                    enc_device.as_deref(),
                )
                .await;
            let geometry = self.desktop_stream_geometry_for(width, enc_backend, enc_device.as_deref());
            if let Some(res) = applied_param.resolution.as_mut() {
                res.width = geometry.render_width as f32;
            }
            if !resizing_live && let Some(plan) = &mut self.pending_desktop {
                plan.changes.push((p.display_id.clone(), width, height, fps));
                applied.push(applied_param);
                continue;
            }
            self.adaptive_resolutions.insert(p.display_id.clone(),crate::desktop::dynamic_resolution::AdaptiveResolution::new((width,height),Instant::now()));
            anyhow::ensure!(self.restart_active_desktop_stream(&p.display_id, width, height, fps, bitrate).is_some(),
                "Desktop stream {} unavailable", p.display_id);
            applied.push(applied_param);
        }
        self.sync_stream_activity();
        Ok(applied)
    }
}
