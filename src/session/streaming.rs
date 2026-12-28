use super::*;

impl PeerSession {
    pub(super) fn desktop_plan(&self, requested: &[DisplayStreamingParam]) -> anyhow::Result<(Rates, Rates)> {
        anyhow::ensure!(self.pending_desktop.is_none(), "Desktop channel negotiation in progress");
        let visible = self.displays_for_hmd(&self.displays);
        let mut demands = self.desktop_demands.clone();
        let mut seen = std::collections::HashSet::new();
        for p in requested {
            anyhow::ensure!(seen.insert(&p.display_id), "Duplicate desktop stream ID: {}", p.display_id);
            let display = visible.iter().find(|d| d.connected && d.display_id == p.display_id);
            let synthetic = self.displays.is_empty() && p.display_id == "1"
                && self.cfg.capture_source == crate::media::encoder::CaptureSource::TestPattern;
            anyhow::ensure!(display.is_some() || synthetic, "Unavailable desktop output {}", p.display_id);
            let host = self.cfg.display_target_kbps(display);
            // USB keeps the lower headset/link ceiling. A TCP request cannot
            // silently replace a configured per-output target or its default.
            let demand = if self.sender.is_usb() {
                desktop_target_kbps(host, p.bitrate_kbps, true, false, false).min(host)
            } else if desktop_peer_limits_enabled() {
                desktop_peer_bitrate(host, p.bitrate_kbps)
            } else { host };
            demands.insert(p.display_id.clone(), demand);
        }
        let rates = budget::allocate(demands.clone(), self.cfg.desktop_cap_kbps())?;
        for (id, &rate) in &rates {
            let Some(active) = self.active_desktop.get(id) else { continue; };
            let vs = self.desktop_video_streams.get(id).ok_or_else(|| anyhow::anyhow!("Missing active output {id}"))?;
            if vs.video_codec_config.as_ref().is_some_and(|c| c.bitrate_kbps == rate as i32) { continue; }
            anyhow::ensure!(active.desktop_encoder.is_some() && vs.video_codec_config.is_some()
                && vs.connection_config.as_ref().is_some_and(|c| c.channel as u8 != 0)
                && self.video_tx_channels.contains_key(&vs.stream_id)
                && self.adaptive_resolutions.contains_key(id), "Cannot rebalance output {id}");
        }
        Ok((demands, rates))
    }

    pub(super) fn apply_desktop_rates(&mut self, rates: &Rates) -> anyhow::Result<()> {
        let mut changes = Vec::new();
        for (id, &rate) in rates {
            if !self.active_desktop.contains_key(id) { continue; }
            let vs = self.desktop_video_streams.get(id).ok_or_else(|| anyhow::anyhow!("Missing stream for {id}"))?;
            let vcc = vs.video_codec_config.as_ref().ok_or_else(|| anyhow::anyhow!("missing codec for {id}"))?;
            if vcc.bitrate_kbps == rate as i32 { continue; }
            // Use the unpadded content dimensions, not HEVC coded width.
            let size = self.adaptive_resolutions.get(id).ok_or_else(|| anyhow::anyhow!("missing geometry for {id}"))?.current;
            changes.push((rate as i32 > vcc.bitrate_kbps, id, size, vcc.fps as u32, rate));
        }
        // Complete all decreases before committing any increases. Each new
        // worker is gated on actual termination of retired capture tasks.
        changes.sort_unstable();
        for (_, id, (w, h), fps, rate) in changes {
            anyhow::ensure!(self.restart_active_desktop_stream(id, w, h, fps, rate).is_some(),
                "Cannot reconfigure desktop output {id}");
        }
        Ok(())
    }

    pub(super) fn reconcile_desktop_outputs(&mut self, displays: &[DisplayInfo]) {
        if self.displays == displays { return; }
        let removed: Vec<_> = self.displays.iter().filter(|old| {
            !displays.iter().any(|new| new.connected && new.display_id == old.display_id
                && budget::output_key(old) == budget::output_key(new))
        }).map(|d| d.display_id.clone()).collect();
        self.stop_desktop_video_only(Some(&removed));
    }

    pub(super) async fn answer_desktop_start(&mut self, start: DeferredStart) -> anyhow::Result<()> {
        let DeferredStart { req, reply_req_id, channel } = start;
        let (result, applied) = match self.start_desktop_streaming(&req.streaming_params).await {
            Ok(applied) => (ok_result(), applied),
            Err(e) => {
                warn!(error = %e, "Desktop Start rejected");
                push_runtime_log(&self.status, format!("Desktop stream request failed: {e}"));
                self.release_idle_desktop();
                (err_result(-1, e.to_string()), Vec::new())
            }
        };
        let resp = StartDisplayStreamingResponse {
            request_id: req.request_id,
            result,
            streaming_params: applied,
        };
        self.reply_event(
            reply_req_id,
            channel,
            event_types::START_DISPLAY_STREAMING_RESP,
            &resp,
        )
        .await?;
        Ok(())
    }

    pub(super) async fn start_desktop_streaming(
        &mut self,
        requested: &[DisplayStreamingParam],
    ) -> anyhow::Result<Vec<DisplayStreamingParam>> {
        self.start_desktop_with_plan(requested, None).await
    }

    pub(super) async fn start_desktop_with_plan(
        &mut self,
        requested: &[DisplayStreamingParam],
        plan: Option<(Rates, Rates)>,
    ) -> anyhow::Result<Vec<DisplayStreamingParam>> {
        let mut owned_channels = Vec::new();
        let mut applied_params = Vec::new();
        let mut new_video_streams: Vec<(String, VideoStream)> = Vec::new();

        let mut pending_videos: Vec<PendingDesktopStream> = Vec::new();

        // On Wayland, trigger physical monitor ScreenCast portal in the background if not already
        // pre-warmed at server startup. NEVER await the user's KDE dialog inside PeerSession::run(),
        // or KeepAliveReq replies will stall and the headset will drop the TCP link!
        let use_wayland_portal = crate::desktop::capture::needs_physical_portal(
            self.cfg.capture_source,
            self.cfg.encoder_backend,
        ) || self.displays.iter().any(|d| {
            d.display_type
                == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical as i32
                && {
                    let (backend, _) = self.resolve_display_encoder(Some(&d.display_name));
                    crate::desktop::capture::needs_physical_portal(
                        self.cfg.capture_source,
                        backend,
                    )
                }
        });
        if use_wayland_portal {
            self.vdisp_mgr
                .ensure_physical_monitors_bg(self.displays.clone());
        }

        let params: Vec<DisplayStreamingParam> = if requested.is_empty() {
            vec![DisplayStreamingParam {
                display_id: self.displays_for_hmd(&self.displays)
                    .iter().find(|d| d.connected)
                    .map(|d| d.display_id.clone())
                    .unwrap_or_else(|| "1".to_string()),
                resolution: Some(Resolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: self.cfg.desktop_fps as i32,
                bitrate_kbps: self.cfg.desktop_bitrate_kbps as i32,
                reason: ok_result(),
                capture_resolution: None,
                rotation_clockwise_degree: 0,
            }]
        } else {
            requested.to_vec()
        };

        let conn_type = self.connection_type() as i32;

        // Stage replacement channels without touching old streams. A rejected
        // budget, failed channel reservation or failed RPC leaves them intact.
        let (demands, rates) = match plan {
            Some(plan) => plan,
            None => self.desktop_plan(&params)?,
        };

        let total_desktop_displays = rates.len();

        for p in &params {
            let vch = match self.alloc_channel() {
                Ok(ch) => ch,
                Err(e) => {
                    for ch in owned_channels {
                        self.channel_roles.remove(&ch);
                    }
                    return Err(e);
                }
            };
            owned_channels.push(vch);
            let (kf_tx, kf_rx) = mpsc::channel(1);
            self.channel_roles.insert(
                vch,
                ChannelRole::VideoKeyframeFeedback {
                    keyframe_tx: kf_tx.clone(),
                },
            );

            let physical_name = self.physical_display_name(&p.display_id);
            let (enc_backend, enc_device) = self.resolve_display_encoder(physical_name.as_deref());
            info!(
                display = %p.display_id,
                output = ?physical_name,
                routing = ?self.cfg.encoder_routing,
                ?enc_backend,
                ?enc_device,
                "{}",
                crate::i18n::tr("Resolved desktop stream encoder", "已解析桌面视频流编码器")
            );
            let (width, height, fps, bitrate, mut ap) = self
                .resolve_desktop_stream_params(
                    p,
                    total_desktop_displays,
                    rates[&p.display_id],
                    enc_backend,
                    enc_device.as_deref(),
                )
                .await;

            let desktop_codec = self.desktop_video_codec_for(enc_backend);
            if desktop_codec != self.cfg.codec {
                info!(
                    display = %p.display_id,
                    requested_codec = ?self.cfg.codec,
                    selected_codec = ?desktop_codec,
                    "{}",
                    crate::i18n::tr("downgrading desktop stream from HEVC to H.264 on Intel-only VA-API to avoid B-slice-only hevc_vaapi", "在纯 Intel VA-API 上将桌面流从 HEVC 降级为 H.264，以避免仅支持 B 帧的 hevc_vaapi")
                );
            }
            let geometry = self.desktop_stream_geometry_for(width, enc_backend, enc_device.as_deref());
            let pad_right = geometry.pad_right;
            let stream_width = geometry.coded_width;
            if let Some(res) = ap.resolution.as_mut() {
                res.width = geometry.render_width as f32;
            }
            debug!(display = %p.display_id, content_width = width, coded_width = stream_width,
                render_width = geometry.render_width, height, input_pad = geometry.input_pad,
                "{}", crate::i18n::tr("desktop stream geometry negotiated", "桌面串流几何尺寸协商完成"));

            let stream_id = Uuid::new_v4().to_string().into_bytes();
            let vs = VideoStream {
                stream_id: stream_id.clone(),
                description: p.display_id.as_bytes().to_vec(),
                video_codec_config: Some(self.cfg.protocol_profile(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())).wire_video_codec_config(VideoCodecConfig {
                    video_codec_type: desktop_codec as i32,
                    width: stream_width as i32,
                    height: height as i32,
                    bitrate_kbps: bitrate as i32,
                    fps: fps as i32,
                    slice_enabled: false,
                    gop: fps,
                    bit_depth: if !self.uses_legacy_protocol()
                        && desktop_codec == VideoCodecType::KH265
                        && (crate::desktop::capture::hdr_test_mode()
                            || self.desktop_qsv_10bit_for(enc_backend))
                    {
                        VideoBitDepth::K10Bit as i32
                    } else {
                        VideoBitDepth::K8Bit as i32
                    },
                })),
                connection_config: Some(ConnectionConfig {
                    connection_type: conn_type,
                    addr: Vec::new(),
                    port: 0,
                    direction: Direction::KSend as i32,
                    channel: vch as u32,
                }),
                package_config: Some(PackageConfig {
                    packet_type: self.cfg.headset_package_type(
                        self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
                    ) as i32,
                    rtp_param: None,
                }),
                render_width: geometry.render_width as i32,
                render_height: height as i32,
                effective_width: stream_width as i32,
                effective_height: height as i32,
                alpha_extension: false,
                depth_layout_mode: 0,
                alpha_transmission_mode: 0,
            };
            new_video_streams.push((p.display_id.clone(), vs));

            let enc_cfg = self.desktop_encoder_config_for(
                width,
                height,
                fps,
                bitrate,
                enc_backend,
                enc_device,
            );
            pending_videos.push(PendingDesktopStream {
                display_id: p.display_id.clone(),
                stream_id,
                vch,
                // Wait for HMD SetStreamingSessionParamResponse to bind remote_ch (prevents
                // spraying video onto colliding local channel IDs like 2/6/7 before ACK).
                tx_ch: Arc::new(AtomicU8::new(0)),
                kf_tx,
                enc_cfg,
                pad_right,
                input_pad: geometry.input_pad,
                kf_rx,
            });

            applied_params.push(ap);
        }

        // Reuse existing audio streams if already active (multi-display StartDisplayStreamingRequest!)
        let (pending_audio, audio_streams_for_param) = if !self.active_audio_streams.is_empty() {
            (None, self.active_audio_streams.clone())
        } else {
            let a = match self.prepare_audio_streams() {
                Ok(a) => a,
                Err(e) => {
                    for ch in owned_channels {
                        self.channel_roles.remove(&ch);
                    }
                    return Err(e);
                }
            };
            let streams = a.streams.clone();
            (Some(a), streams)
        };

        // Allocate (or reuse) desktop EventStream — PICO headsets require `event_streams.len() == 1`
        let (desktop_event_stream, newly_allocated_dev_ch) =
            if let Some(es) = self.desktop_event_stream.clone() {
                (es, None)
            } else {
                let ch = match self.alloc_channel() {
                    Ok(c) => c,
                    Err(e) => {
                        for c in owned_channels {
                            self.channel_roles.remove(&c);
                        }
                        if let Some(pa) = &pending_audio {
                            self.rollback_pending_audio(pa);
                        }
                        return Err(e);
                    }
                };
                self.channel_roles.insert(ch, ChannelRole::VrEventStream);

                let es = EventStream {
                    stream_id: Uuid::new_v4().to_string().into_bytes(),
                    connection_config: Some(ConnectionConfig {
                        connection_type: conn_type,
                        addr: Vec::new(),
                        port: 0,
                        direction: Direction::KSendAndReceive as i32,
                        channel: ch as u32,
                    }),
                };
                (es, Some(ch))
            };

        let session_id = self.desktop_session_id.clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string().into_bytes());

        // Build complete active desktop VideoStream list (existing + newly requested displays)
        let mut all_video_streams = Vec::new();
        for (id, vs) in &self.desktop_video_streams {
            if params.iter().any(|p| p.display_id == *id) { continue; }
            let mut vs = vs.clone();
            if let (Some(vcc), Some(&rate)) = (&mut vs.video_codec_config, rates.get(id)) {
                vcc.bitrate_kbps = rate as i32;
            }
            all_video_streams.push(vs);
        }
        for (_, vs) in &new_video_streams {
            all_video_streams.push(vs.clone());
        }
        sort_video_streams_by_display(&mut all_video_streams);

        let session_param = SessionParam {
            session_id,
            description: b"desktop".to_vec(),
            connection_type: conn_type,
            audio_streams: audio_streams_for_param,
            video_streams: all_video_streams,
            event_streams: vec![desktop_event_stream.clone()],
            // Local ABR uses the existing TCP transport; no companion UDP probe.
            udp_probe: None,
        };

        let set_req = SetStreamingSessionParamRequest {
            request_id: Uuid::new_v4().to_string().into_bytes(),
            content_type: StreamingContentType::KStreamingContentDesktop as i32,
            session_param: Some(session_param),
            config_json: self
                .cfg
                .connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()))
                .into_bytes(),
            audio_config: Vec::new(),
        };
        if let Err(e) = self
            .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
            .await
        {
            for ch in owned_channels {
                self.channel_roles.remove(&ch);
            }
            if let Some(dev_ch) = newly_allocated_dev_ch {
                self.channel_roles.remove(&dev_ch);
                self.desktop_event_channel = None;
            }
            if let Some(pa) = &pending_audio {
                self.rollback_pending_audio(pa);
            }
            return Err(e);
        }

        // The Start/Change reply acknowledges negotiation, not channel binding.
        // Keep serving the previous streams until the matching switch ACK.
        self.pending_desktop = Some(PendingDesktop {
            queued: Default::default(),
            request_id: set_req.request_id,
            proposal: set_req.session_param.unwrap(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(10),
            demands, rates, streams: new_video_streams, videos: pending_videos,
            audio: pending_audio, event_ch: newly_allocated_dev_ch, changes: Vec::new(),
        });
        Ok(applied_params)
    }

    pub(super) fn desktop_worker_failed(&mut self, stopped: watch::Receiver<bool>) {
        // A completion can race with a replacement for the very same display.
        let Some(id) = self.active_desktop.iter().find_map(|(id, group)| {
            group.stop_tx.subscribe().same_channel(&stopped).then(|| id.clone())
        }) else { return; };
        push_runtime_log(&self.status, format!("Desktop capture exited for {id}; releasing budget"));
        self.stop_desktop_video_only(Some(&[id]));
        self.release_idle_desktop();
    }

    pub(super) fn cancel_desktop_plan(&mut self, reason: &str) {
        let Some(plan) = self.pending_desktop.take() else { return; };
        warn!(reason, queued = plan.queued.len(), "Desktop negotiation cancelled");
        for start in plan.queued {
            let em = make_event_message(event_types::START_DISPLAY_STREAMING_RESP, &StartDisplayStreamingResponse {
                request_id: start.req.request_id,
                result: err_result(-1, reason.to_owned()),
                streaming_params: Vec::new(),
            });
            let (ch, bytes) = match start.reply_req_id {
                Some(id) => (start.channel, encode_response_proto(id, 0, &em)),
                None => (self.remote_switch_channel.unwrap_or(start.channel), Bytes::from(em.encode_to_vec())),
            };
            let _ = self.sender.try_send_ctrl(ch, bytes);
        }
        for video in plan.videos { self.channel_roles.remove(&video.vch); }
        if let Some(ch) = plan.event_ch { self.channel_roles.remove(&ch); }
        if let Some(audio) = plan.audio { self.rollback_pending_audio(&audio); }
        push_runtime_log(&self.status, reason);
        self.release_idle_desktop();
    }

    pub(super) async fn accept_desktop_ack(&mut self, resp: &SetStreamingSessionParamResponse) -> anyhow::Result<()> {
        let Some(plan) = &self.pending_desktop else { return Ok(()); };
        let compact = plan.compact_ack(self, resp);
        debug!(compact, request_match = resp.request_id == plan.request_id,
            session_match = resp.session_param.as_ref().is_some_and(|sp| sp.session_id == plan.proposal.session_id),
            version = self.cfg.reported_app_version(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())),
            usb = self.sender.is_usb(), expected_videos = plan.videos.len(),
            missing_videos = ?resp.session_param.as_ref().map(|sp| plan.missing_videos(sp)),
            video_routes = ?resp.session_param.as_ref().map(|sp| sp.video_streams.iter()
                .filter_map(|v| v.connection_config.as_ref().map(|c| (c.channel, c.direction))).collect::<Vec<_>>()),
            audio_routes = ?resp.session_param.as_ref().map(|sp| sp.audio_streams.iter()
                .filter_map(|v| v.connection_config.as_ref().map(|c| (c.channel, c.direction))).collect::<Vec<_>>()),
            event_routes = ?resp.session_param.as_ref().map(|sp| sp.event_streams.iter()
                .filter_map(|v| v.connection_config.as_ref().map(|c| (c.channel, c.direction))).collect::<Vec<_>>()),
            queued = plan.queued.len(), "Desktop Set reply correlation");
        if !compact && resp.request_id != plan.request_id {
            warn!("Ignoring unrelated desktop Set reply");
            return Ok(());
        }
        if !compact && resp.content_type == StreamingContentType::KStreamingContentUndef as i32 {
            warn!(
                content_type = resp.content_type,
                result = ?resp.result,
                request_match = resp.request_id == plan.request_id,
                session_match = resp.session_param.as_ref().is_some_and(|sp| sp.session_id == plan.proposal.session_id),
                usb = self.sender.is_usb(),
                description = ?resp.session_param.as_ref().map(|sp| String::from_utf8_lossy(&sp.description).into_owned()),
                "Rejected desktop Set reply details"
            );
            self.cancel_desktop_plan("Unrecognized or rejected desktop Set reply");
            return Ok(());
        }
        let channels = match plan.channels(self, resp, self.cfg.uses_experimental_1067_extension(
            self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
        )) {
            Ok(channels) => channels,
            Err(e) => {
                self.cancel_desktop_plan(&format!("Desktop negotiation rejected: {e}"));
                return Ok(());
            }
        };
        // Existing streams keep their remote channel throughout negotiation.
        // Reject a remap instead of letting a still-running producer target a
        // newly assigned screen, even for one frame.
        for (sid, &ch) in &channels {
            if let Some((tx, _)) = self.video_tx_channels.get(sid)
                && tx.load(Ordering::Relaxed) != ch
            {
                self.cancel_desktop_plan("Unexpected desktop channel reassignment");
                return Ok(());
            }
        }
        let mut plan = self.pending_desktop.take().unwrap();
        let mut queued = std::mem::take(&mut plan.queued);
        for video in &plan.videos {
            video.tx_ch.store(channels[&video.stream_id], Ordering::Relaxed);
        }
        self.commit_desktop(plan).await?;
        let sp = resp.session_param.as_ref().unwrap();
        for audio in &sp.audio_streams { self.bind_speaker_channel(audio); }
        if let Some(event) = sp.event_streams.first().and_then(|e| e.connection_config.as_ref()) {
            self.remote_event_channel = Some(event.channel as u8);
        }
        while let Some(start) = queued.pop_front() {
            self.answer_desktop_start(start).await?;
            if let Some(next) = &mut self.pending_desktop {
                next.queued = queued;
                break;
            }
        }
        Ok(())
    }

    pub(super) async fn commit_desktop(&mut self, plan: PendingDesktop) -> anyhow::Result<()> {
        let PendingDesktop { proposal, demands, rates, streams: new_video_streams,
            videos: pending_videos, audio: pending_audio, event_ch, changes, .. } = plan;
        self.desktop_session_id = Some(proposal.session_id);
        self.desktop_event_stream = proposal.event_streams.into_iter().next();
        if let Some(ch) = event_ch { self.desktop_event_channel = Some(ch); }
        if self.active_desktop.is_empty() { self.open_desktop_input(); }
        for p in &pending_videos {
            if let Some(prev) = self.active_desktop.remove(&p.display_id) {
                prev.stop_desktop();
                for ch in prev.channels { self.channel_roles.remove(&ch); }
            }
            if let Some(old) = self.desktop_video_streams.remove(&p.display_id) {
                if let Some((ch, _)) = self.video_tx_channels.remove(&old.stream_id) {
                    self.sender.clear_desktop_channel(ch.swap(0, Ordering::Relaxed));
                }
            }
        }
        self.apply_desktop_rates(&rates)?;
        for (id, width, height, fps) in changes {
            self.adaptive_resolutions.insert(id.clone(),
                crate::desktop::dynamic_resolution::AdaptiveResolution::new((width,height),Instant::now()));
            self.restart_active_desktop_stream(&id, width, height, fps, rates[&id]);
        }
        self.desktop_demands = demands;
        for (disp_id, vs) in new_video_streams {
            self.desktop_video_streams.insert(disp_id, vs);
        }

        // Spawn video & audio pipelines after SetStreamingSessionParamRequest succeeds
        for pv in pending_videos {
            self.adaptive_resolutions.insert(pv.display_id.clone(), crate::desktop::dynamic_resolution::AdaptiveResolution::new((pv.enc_cfg.width,pv.enc_cfg.height),Instant::now()));
            self.input.set_display_stream_x_scale(
                &pv.display_id,
                pv.enc_cfg.width,
                pv.input_pad,
            );
            self.video_tx_channels
                .insert(pv.stream_id, (Arc::clone(&pv.tx_ch), pv.kf_tx));
            let (d_stop_tx, d_stop_rx) = watch::channel(false);
            let package = self.cfg.media_package(
                self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
            );
            let encoder = crate::transport::tcp::DesktopEncoderObservation::new(package);
            let physical = self.physical_display_name(&pv.display_id);
            let display_id = pv.display_id.clone();
            let source = self.cfg.capture_source;
            let manager = self.vdisp_mgr.clone();
            let sender = self.sender.observing_desktop_encoder(encoder.clone());
            self.desktop_workers.launch(d_stop_rx.clone(), move || spawn_desktop_video_streamer(
                display_id, physical, pv.tx_ch, package, source, manager,
                pv.enc_cfg, pv.pad_right, sender, pv.kf_rx, d_stop_rx,
            ));
            if let Some(prev) = self.active_desktop.insert(
                pv.display_id,
                ActiveStreamGroup {
                    desktop_encoder: Some(encoder),
                    stop_tx: d_stop_tx,
                    channels: vec![pv.vch],
                },
            ) {
                prev.stop_desktop();
                for ch in prev.channels {
                    self.channel_roles.remove(&ch);
                }
            }
        }
        if let Some(pa) = pending_audio {
            self.activate_pending_audio(pa);
        }

        self.sync_stream_activity();
        let _ = self
            .send_mouse_cursor_style(MouseCursorStyle::KMouseCursorStyleDefault)
            .await;
        self.app_connected = true;
        self.update_connected_status();
        push_runtime_log(&self.status, "Desktop streaming started");
        Ok(())
    }

    pub(super) fn adapt_desktop_resolution(&mut self) {
        use crate::desktop::dynamic_resolution::{Pressure, ladder, network_pressure};
        if self.pending_desktop.is_some() || !self.cfg.desktop_dynamic_resolution || !self.app_connected || self.active_vr.is_some() {
            return;
        }
        let now=Instant::now();
        let gpu=crate::desktop::nvidia_budget::latest_unique();
        let gpu_busy=gpu.as_ref().is_some_and(|g|g.desktop_budget_percent<=70);
        let gpu_healthy=gpu.as_ref().is_some_and(|g|g.desktop_budget_percent>=90
            && g.gpu_percent.is_some_and(|v|v<=75) && g.encoder_percent.is_none_or(|v|v<=70));
        let mut candidates=Vec::new();
        for (id,state) in &mut self.adaptive_resolutions {
            if !self.active_desktop.contains_key(id){continue;}
            let Some(d)=self.displays.iter().find(|d|&d.display_id==id) else{continue;};
            let phys = (d.display_type
                == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical as i32)
                .then_some(d.display_name.as_str());
            let (enc_backend, enc_device) = resolve_display_encoder_with(
                &self.cfg,
                phys,
                crate::media::gpu::nearest_display_selection,
            );
            if !separate_desktop_geometry_for(
                &self.cfg,
                self.hmd_device_info.as_ref().map(|h| h.device_name.as_str()),
                enc_backend,
                enc_device.as_deref(),
            ) {
                continue;
            }
            let Some(vs)=self.desktop_video_streams.get(id) else{continue;};
            let Some(vcc)=vs.video_codec_config.as_ref() else{continue;};
            let Some((tx,_))=self.video_tx_channels.get(&vs.stream_id) else{continue;};
            let ch=tx.load(Ordering::Relaxed);
            if ch==0 {continue;}
            let modes=ladder(d,state.baseline);
            if modes.len()<2 {continue;}
            let net = network_pressure(self.sender.video_network_feedback(&[ch]), now, 30_000);
            let pressure=if gpu_busy || net == Pressure::Busy {Pressure::Busy}
                else if gpu_healthy && (self.sender.is_usb() || net == Pressure::Healthy) {Pressure::Healthy}
                else {Pressure::Unknown};
            if let Some(next)=state.observe(&modes,pressure,now){
                let pixels=u64::from(state.current.0)*u64::from(state.current.1);
                candidates.push((id.clone(),next,vcc.fps.max(15) as u32,vcc.bitrate_kbps.max(4000) as u32,pressure==Pressure::Busy,pixels));
            }
        }
        if self.adaptive_resolution_last_change.is_some_and(|t|now.saturating_duration_since(t)<Duration::from_secs(10)){return;}
        candidates.sort_by_key(|c|(!c.4,if c.4{u64::MAX-c.5}else{c.5},c.0.clone()));
        if let Some((id,(w,h),fps,bitrate,_,_))=candidates.into_iter().next(){
            if self.restart_active_desktop_stream(&id,w,h,fps,bitrate)==Some(true){
                if let Some(state)=self.adaptive_resolutions.get_mut(&id){state.applied((w,h),now);}
                self.adaptive_resolution_last_change=Some(now);
                push_runtime_log(&self.status,format!("Adaptive desktop resolution: {id} -> {w}x{h}"));
            }
        }
    }

    pub(super) fn sync_stream_activity(&mut self) {
        self.sync_audio_activity();
    }

    pub(super) async fn resolve_desktop_stream_params(
        &self,
        p: &DisplayStreamingParam,
        total_desktop_displays: usize,
        bitrate: u32,
        enc_backend: EncoderBackend,
        enc_device: Option<&str>,
    ) -> (u32, u32, u32, u32, DisplayStreamingParam) {
        let display = self.displays.iter().find(|d| d.display_id == p.display_id);
        // Aspect-preserving clamp to <= 4096 (and never upscale above actual PipeWire capture
        // resolution, which wastes GPU/CPU bandwidth and adds latency with zero detail gain).
        let (req_w, req_h) = p
            .resolution
            .as_ref()
            .filter(|r| {
                r.width.is_finite() && r.height.is_finite() && r.width > 0.0 && r.height > 0.0
            })
            .map(|r| (r.width as f64, r.height as f64))
            .unwrap_or((1920.0, 1080.0));
        let (mut width, mut height) = if let Some((cw, ch)) =
            self.vdisp_mgr.pipewire_capture_size(&p.display_id).await
        {
            (cw.clamp(320, 4096) & !1, ch.clamp(240, 4096) & !1)
        } else {
            let max_dim = 4096.0_f64;
            let mut downscale = (max_dim / req_w).min(max_dim / req_h).min(1.0);
            if let Some(r) = display
                .filter(|d| {
                    d.display_type
                        == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical
                            as i32
                })
                .and_then(|d| d.current_resolution.as_ref())
                .filter(|r| {
                    r.width.is_finite() && r.height.is_finite() && r.width > 0. && r.height > 0.
                })
            {
                downscale = downscale
                    .min(f64::from(r.width) / req_w)
                    .min(f64::from(r.height) / req_h);
            }
            (
                ((req_w * downscale).round().clamp(320.0, max_dim) as u32) & !1,
                ((req_h * downscale).round().clamp(240.0, max_dim) as u32) & !1,
            )
        };
        // Portal streams can scale to coding-block boundaries. Native
        // screencopy must keep its measured extent and separate right pad.
        if self.cfg.capture_source == CaptureSource::PipeWire
            || (self.cfg.capture_source == CaptureSource::Auto
                && self.vdisp_mgr.pipewire_node_id(&p.display_id).await.is_some()
                && !crate::desktop::capture::prefer_niri_screencopy())
        {
            (width, height) = crate::media::encoder::align_stream_size(
                self.desktop_video_codec_for(enc_backend), width, height);
        }
        if self.separate_desktop_geometry_for(enc_backend, enc_device) {
            // A previously echoed coded width (e.g. 1216) is a bound, not a
            // reason to shrink the active 1200x1920 desktop or change its aspect.
            if let Some(r) = display.and_then(|d| d.current_resolution.as_ref())
                .filter(|r| r.width.is_finite() && r.height.is_finite() && r.width > 0. && r.height > 0.)
            {
                (width, height) = fit_desktop_content(req_w, req_h, r.width as u32, r.height as u32);
            }
        }
        let refresh = display.map_or(0, |d| d.refresh_rate_khz);
        let fps_limit = crate::refresh_rate::effective_desktop_fps_limit(
            self.cfg.desktop_fps,
            total_desktop_displays,
        );
        let host_fps = desktop_stream_fps(refresh, p.frame_rate, fps_limit);
        let fps = if desktop_peer_limits_enabled() {
            desktop_peer_fps(host_fps, p.frame_rate)
        } else { host_fps };
        debug!(display = %p.display_id, peer_fps = p.frame_rate, peer_kbps = p.bitrate_kbps,
            host_fps, actual_fps = fps, actual_kbps = bitrate,
            peer_limits = desktop_peer_limits_enabled(), "desktop negotiated video cadence");
        let mut ap = p.clone();
        ap.frame_rate = if p.frame_rate > 1000 {
            (fps * 1000) as i32
        } else {
            fps as i32
        };
        ap.resolution = Some(Resolution {
            width: width as f32,
            height: height as f32,
            scale: 1.0,
        });
        ap.bitrate_kbps = bitrate as i32;
        ap.reason = ok_result();
        (width, height, fps, bitrate, ap)
    }

    pub(super) fn resolve_display_encoder(&self, physical_output: Option<&str>) -> (EncoderBackend, Option<String>) {
        let use_smart = std::env::var_os("PICO_SMART_GPU_ROUTING").is_none_or(|v| v != "0");
        resolve_display_encoder_with(
            &self.cfg,
            physical_output,
            move |name| {
                if use_smart {
                    crate::media::gpu::smart_desktop_selection(name)
                } else {
                    crate::media::gpu::nearest_display_selection(name)
                }
            },
        )
    }

    pub(super) fn resolve_vr_encoder(&self) -> (EncoderBackend, Option<String>) {
        if let Some(sel) = &self.cfg.vr_encoder {
            return normalize_selection(sel);
        }
        if self.cfg.encoder_routing == EncoderRouting::Nearest {
            return (EncoderBackend::Auto, None);
        }
        (self.cfg.encoder_backend, self.cfg.encoder_gpu.clone())
    }

    pub(super) fn separate_desktop_geometry_for(&self, backend: EncoderBackend, device: Option<&str>) -> bool {
        separate_desktop_geometry_for(
            &self.cfg,
            self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
            backend,
            device,
        )
    }

    pub(super) fn desktop_stream_geometry_for(
        &self,
        width: u32,
        backend: EncoderBackend,
        device: Option<&str>,
    ) -> DesktopStreamGeometry {
        DesktopStreamGeometry::new(
            width,
            nvenc_hevc_pad_right(width, self.desktop_video_codec_for(backend), backend),
            self.separate_desktop_geometry_for(backend, device),
            desktop_coded_input(std::env::var_os("PICO_DESKTOP_CODED_INPUT").as_deref()),
        )
    }

    pub(super) fn desktop_video_codec_for(&self, backend: EncoderBackend) -> VideoCodecType {
        desktop_video_codec_for(
            &self.cfg,
            self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
            backend,
        )
    }

    pub(super) fn desktop_qsv_10bit_for(&self, backend: EncoderBackend) -> bool {
        self.cfg.qsv_color.ten_bit(
            backend,
            self.desktop_video_codec_for(backend),
            !self.uses_legacy_protocol(),
        ) && matches!(self.cfg.capture_source, CaptureSource::Auto | CaptureSource::Screencopy)
    }

    #[cfg(test)]
    pub(super) fn desktop_qsv_10bit(&self) -> bool {
        let (backend, _) = self.resolve_display_encoder(None);
        self.desktop_qsv_10bit_for(backend)
    }

    pub(super) fn desktop_encoder_config_for(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        backend: EncoderBackend,
        device: Option<String>,
    ) -> VideoEncoderConfig {
        VideoEncoderConfig {
            width,
            height,
            fps,
            bitrate_kbps,
            codec: self.desktop_video_codec_for(backend),
            backend,
            device,
            gop: fps,
            bit_depth_10: self.desktop_qsv_10bit_for(backend),
            nvenc_vulkan_fallback: self.cfg.nvenc_vulkan_fallback,
            qsv_low_power: self.cfg.qsv_low_power,
            qsv_color: self.cfg.qsv_color,
        }
    }

    #[cfg(test)]
    pub(super) fn desktop_encoder_config(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> VideoEncoderConfig {
        let (backend, device) = self.resolve_display_encoder(None);
        self.desktop_encoder_config_for(width, height, fps, bitrate_kbps, backend, device)
    }

    pub(super) fn physical_display_name(&self, display_id: &str) -> Option<String> {
        self.displays
            .iter()
            .find(|d| {
                d.display_id == display_id
                    && d.display_type
                        == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical
                            as i32
            })
            .map(|d| d.display_name.clone())
    }

    pub(super) fn restart_active_desktop_stream(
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

        let profile = self.cfg.protocol_profile(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()));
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
        let package = self.cfg.media_package(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()));
        let source = self.cfg.capture_source;
        let manager = self.vdisp_mgr.clone();
        let sender = self.sender.observing_desktop_encoder(encoder);
        self.desktop_workers.launch(d_stop_rx.clone(), move || spawn_desktop_video_streamer(
            display_id, physical_name, new_tx_ch, package, source, manager,
            enc_cfg, pad_right, sender, kf_rx, d_stop_rx,
        ));
        Some(true)
    }

    pub(super) async fn handle_set_display_resolution(
        &mut self,
        req: SetDisplayResolutionRequest,
    ) -> SetDisplayResolutionResponse {
        self.handle_set_display_mode(req, None).await
    }

    pub(super) async fn handle_set_display_mode(&mut self, req: SetDisplayResolutionRequest, requested_fps: Option<u32>) -> SetDisplayResolutionResponse {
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
            let fps = (d.refresh_rate_khz.max(60_000) / 1000) as u32;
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
            let actual_hz = self.displays.iter().find(|d| d.display_id == req.display_id).map_or(fps, |d| ((d.refresh_rate_khz + 500)/1000).max(15) as u32);
            let stream_fps = fps.min(actual_hz);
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
    pub(super) async fn change_desktop_streaming_params(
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

    pub(super) async fn start_vr_streaming(
        &mut self,
        content_type: StreamingContentType,
    ) -> anyhow::Result<()> {
        self.cancel_desktop_plan("VR mode changed");
        self.input.reset_joystick_scroll();
        self.stop_vr_streaming();
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut owned_channels = Vec::new();
        let conn_type = self.connection_type() as i32;

        // Reuse persistent EventStream across Desktop <-> Undef <-> SteamVR transitions!
        // HMD StreamingSessionDevice::RebuildEventStreamParam() returns early when it already
        // has 1 local EventStream; changing stream_id later causes BindEventStream() to fail
        // with error 268436501 ("Invalid Stream ID").
        let (event_stream, newly_allocated_ev_ch) =
            if let Some(es) = self.desktop_event_stream.clone() {
                let local_ch = es
                    .connection_config
                    .as_ref()
                    .map(|c| c.channel as u8)
                    .unwrap_or(0);
                self.vr_event_channel = self.remote_event_channel.or(Some(local_ch));
                (es, None)
            } else {
                let ev_ch = self.alloc_channel()?;
                self.channel_roles.insert(ev_ch, ChannelRole::VrEventStream);
                self.desktop_event_channel = Some(ev_ch);
                self.vr_event_channel = self.remote_event_channel.or(Some(ev_ch));
                let es = EventStream {
                    stream_id: Uuid::new_v4().to_string().into_bytes(),
                    connection_config: Some(ConnectionConfig {
                        connection_type: conn_type,
                        addr: Vec::new(),
                        port: 0,
                        direction: Direction::KSendAndReceive as i32,
                        channel: ev_ch as u32,
                    }),
                };
                (es, Some(ev_ch))
            };
        let event_streams = vec![event_stream.clone()];
        let session_id = self
            .desktop_session_id
            .get_or_insert_with(|| Uuid::new_v4().to_string().into_bytes())
            .clone();

        // Official PICO DP-VR Direct Mode: zero video streams over USB/LAN!
        // Video travels directly over DisplayPort 1.4+DSC (5176x2804@90Hz) inside driver_pico_linux.so.
        if self.cfg.dpvr_mode {
            let (dp_w, dp_h) = self.cfg.effective_vr_resolution();
            let dp_mode = self.cfg.effective_dp_mode();
            self.vr_driver_width = dp_w;
            self.vr_driver_height = dp_h;
            self.vr_driver_fps = 90;
            self.vr_hub.set_render_resolution(dp_w, dp_h);
            self.vr_hub.set_refresh_rate(90.0);
            self.vr_hub.set_dp_mode(dp_mode, self.cfg.dpvr_rotation);
            let _ = write_driver_full_config(dp_w, dp_h, 90, dp_mode, self.cfg.dpvr_rotation);

            let (pending_audio, audio_streams_for_param) = if !self.active_audio_streams.is_empty()
            {
                (None, self.active_audio_streams.clone())
            } else {
                match self.prepare_audio_streams() {
                    Ok(a) => {
                        let streams = a.streams.clone();
                        (Some(a), streams)
                    }
                    Err(e) => {
                        self.vr_event_channel = None;
                        if let Some(ch) = newly_allocated_ev_ch {
                            self.channel_roles.remove(&ch);
                            self.desktop_event_channel = None;
                        }
                        for ch in owned_channels {
                            self.channel_roles.remove(&ch);
                        }
                        return Err(e);
                    }
                }
            };

            let session_param = SessionParam {
                session_id,
                description: b"steamvr".to_vec(),
                connection_type: conn_type,
                audio_streams: audio_streams_for_param,
                video_streams: Vec::new(), // DP session must not negotiate video streams
                event_streams,
                udp_probe: None,
            };
            // The PC side goes first: KDE gives up the DP output and the driver leases it. Only
            // then (`dpvr_step`) is the HMD told the DP mode and sent the session parameters,
            // so it re-muxes its DP-in onto a link that no longer changes under it.
            self.release_dp_output_for_vr().await;
            self.dpvr_session_param = Some((content_type as i32, session_param));
            self.dpvr_param_retries = 0;
            self.dpvr_param_retry_at = None;
            self.vr_hub.take_dp_reconnect_request();
            self.dpvr_switch = Some(DpvrSwitch::new(Instant::now()));

            self.desktop_event_stream = Some(event_stream);
            if let Some(pa) = pending_audio {
                self.activate_pending_audio(pa);
            }
            self.active_vr = Some(ActiveStreamGroup {
                desktop_encoder: None,
                stop_tx,
                channels: owned_channels,
            });
            self.vr_gpu_priority = Some(crate::desktop::nvidia_budget::VrPriority::acquire());
            self.sync_stream_activity();
            self.app_connected = true;
            self.update_connected_status();
            push_runtime_log(
                &self.status,
                format!(
                    "DP-VR Direct Mode started (dpMode={dp_mode}, render={}x{} -> DP 5176x2804@90Hz, video_streams=0)",
                    dp_w, dp_h
                ),
            );
            return Ok(());
        }

        // Non-DP-VR streaming mode: explicitly clear any prior DP-VR mode in hub & driver config.
        self.vr_hub.set_dp_mode(0, self.cfg.dpvr_rotation);
        self.vr_hub
            .set_render_resolution(self.vr_driver_width, self.vr_driver_height);
        self.vr_hub.set_refresh_rate(self.vr_driver_fps as f32);
        let _ = write_driver_full_config(
            self.vr_driver_width,
            self.vr_driver_height,
            self.vr_driver_fps,
            0,
            self.cfg.dpvr_rotation,
        );

        // Allocate dual-eye video channels: "left_eye" & "right_eye" (verified from BuildSteamVRVideoStreamParam!)
        let usb_speed = self.sender.usb_link_speed();
        let (per_eye_bitrate, per_eye_ceiling) =
            self.cfg.vr_eye_rates(self.hmd_uses_fixed_aadt_only(), usb_speed);
        if let Some(speed) = usb_speed {
            let requested_total = self.cfg.vr_bitrate_kbps.min(self.cfg.max_vr_bitrate_kbps());
            let start_total = per_eye_bitrate * 2;
            let capped_total = per_eye_ceiling * 2;
            if capped_total < requested_total || start_total < capped_total {
                let speed_label = speed.label();
                let start_mbps = start_total / 1_000;
                let capped_mbps = capped_total / 1_000;
                let requested_mbps = requested_total / 1_000;
                warn!(
                    usb_speed = speed_label,
                    requested_kbps = requested_total,
                    start_kbps = start_total,
                    capped_kbps = capped_total,
                    "{}",
                    crate::tr_fmt!(
                        "USB link protection set VR total bitrate to start at {start_mbps} Mbps (cap {capped_mbps} Mbps, requested {requested_mbps} Mbps) on {speed_label}",
                        "USB 链路保护已将 {speed_label} 上的 VR 总码率设为起步 {start_mbps} Mbps（上限 {capped_mbps} Mbps，请求 {requested_mbps} Mbps）"
                    )
                );
                push_runtime_log(
                    &self.status,
                    crate::tr_fmt!(
                        "USB link protection: VR total bitrate {start_mbps}->{capped_mbps} Mbps ({speed_label})",
                        "USB 链路保护：VR 总码率 {start_mbps}->{capped_mbps} Mbps（{speed_label}）"
                    ),
                );
            }
        }
        let encode_fps = if self.cfg.asw_enabled {
            (self.vr_driver_fps / 2).max(36)
        } else {
            self.vr_driver_fps
        };
        let is_10bit = !self.uses_legacy_protocol() && self.cfg.effective_bit_depth() == 10;
        let bit_depth_proto = if is_10bit {
            VideoBitDepth::K10Bit as i32
        } else {
            VideoBitDepth::K8Bit as i32
        };

        let left_ch = match self.alloc_channel() {
            Ok(ch) => ch,
            Err(e) => {
                self.vr_event_channel = None;
                for ch in owned_channels {
                    self.channel_roles.remove(&ch);
                }
                return Err(e);
            }
        };
        owned_channels.push(left_ch);
        let (left_kf_tx, left_kf_rx) = mpsc::channel(8);
        self.channel_roles.insert(
            left_ch,
            ChannelRole::VideoKeyframeFeedback {
                keyframe_tx: left_kf_tx.clone(),
            },
        );

        let right_ch = match self.alloc_channel() {
            Ok(ch) => ch,
            Err(e) => {
                self.vr_event_channel = None;
                for ch in owned_channels {
                    self.channel_roles.remove(&ch);
                }
                return Err(e);
            }
        };
        owned_channels.push(right_ch);
        let (right_kf_tx, right_kf_rx) = mpsc::channel(8);
        self.channel_roles.insert(
            right_ch,
            ChannelRole::VideoKeyframeFeedback {
                keyframe_tx: right_kf_tx.clone(),
            },
        );

        // Negotiate encoded VR dimensions:
        //   - Modern 20.6.7+ headsets (aadt_mode = 0): ET-AADT + Fixed-AADT Curve 1
        //   - PICO 4 Ultra 10.6.6 (aadt_mode = 1): Fixed-AADT Curve 1 (< 3000) or Curve 2 (>= 3000)
        self.apply_headset_render_resolution();
        let fixed_aadt_only = self.hmd_uses_fixed_aadt_only();
        let aadt_mode = if fixed_aadt_only { 1u32 } else { 0u32 };
        let (render_w, render_h) = self.session_vr_resolution();
        let aadt_large = render_w >= 3000;
        let (enc_w, enc_h) = if aadt_mode == 1 {
            (
                calc_fixed_aadt_dim(render_w, aadt_large),
                calc_fixed_aadt_dim(render_h, aadt_large),
            )
        } else {
            (
                calc_et_aadt_dim(render_w, aadt_large),
                calc_et_aadt_dim(render_h, aadt_large),
            )
        };
        self.vr_hub.set_stream_aadt_mode(aadt_mode);
        self.vr_driver_width = render_w;
        self.vr_driver_height = render_h;
        self.vr_hub.set_render_resolution(render_w, render_h);
        let peer_name = self.hmd_device_info.as_ref().map(|d| d.device_name.as_str());
        let vr_codec = self.cfg.effective_codec_for(peer_name);
        let enc_codec_id = match vr_codec {
            VideoCodecType::KH264 => 1u32,
            VideoCodecType::KH265 => 2u32,
            VideoCodecType::KAv1 => 3u32,
            _ => 2u32,
        };
        let (vr_backend, vr_device) = self.resolve_vr_encoder();
        let use_direct_nvenc = vr_device.is_none() && matches!(
            vr_backend,
            EncoderBackend::Auto | EncoderBackend::Nvenc
        );
        let hub_codec_id = if use_direct_nvenc { enc_codec_id } else { 4 };
        self.vr_hub.set_stream_encoder(hub_codec_id, per_eye_bitrate);
        self.vr_hub.request_vr_keyframe();
        info!(
            render_w,
            render_h,
            enc_w,
            enc_h,
            aadt_large,
            aadt_mode,
            codec = ?vr_codec,
            per_eye_bitrate_kbps = per_eye_bitrate,
            direct_nvenc = use_direct_nvenc,
            ?vr_backend,
            ?vr_device,
            "{}",
            crate::i18n::tr("negotiating VR stereo streams", "正在协商 VR 双目视频流")
        );

        // HMD VideoRenderOpenXR strictly validates SteamVR video stream_ids as "left_eye" & "right_eye";
        // random UUIDs cause SetStreamingSessionParamResponse error 268436501 ("Invalid Stream ID").
        let left_stream_id = b"left_eye".to_vec();
        let right_stream_id = b"right_eye".to_vec();
        // 0 = not bound yet: nothing is sent until SetStreamingSessionParamResponse gives each
        // eye the HMD's remote channel (see video_tx_channels). Frames sent on our local IDs
        // before that can land on a channel the headset uses for something else.
        let left_tx_ch = Arc::new(AtomicU8::new(0));
        let right_tx_ch = Arc::new(AtomicU8::new(0));

        let mut video_streams = Vec::with_capacity(2);
        for (eye_name, vch, stream_id) in [
            ("left_eye", left_ch, left_stream_id.clone()),
            ("right_eye", right_ch, right_stream_id.clone()),
        ] {
            video_streams.push(VideoStream {
                stream_id,
                description: eye_name.as_bytes().to_vec(),
                video_codec_config: Some(self.cfg.protocol_profile(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())).wire_video_codec_config(VideoCodecConfig {
                    video_codec_type: vr_codec as i32,
                    width: enc_w as i32,
                    height: enc_h as i32,
                    bitrate_kbps: per_eye_bitrate as i32,
                    fps: encode_fps as i32,
                    slice_enabled: false,
                    gop: encode_fps,
                    bit_depth: bit_depth_proto,
                })),
                connection_config: Some(ConnectionConfig {
                    connection_type: conn_type,
                    addr: Vec::new(),
                    port: 0,
                    direction: Direction::KSend as i32,
                    channel: vch as u32,
                }),
                package_config: Some(PackageConfig {
                    packet_type: self.cfg.headset_package_type(
                        self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
                    ) as i32,
                    rtp_param: None,
                }),
                // HMD `VideoPostProcessGLES` uses `render_width` (>= 3000 threshold) and `effective_width`
                // to configure `AADTModuleGLES` expansion (Curve 1 vs Curve 2 on 10.6.6, ET+Fixed on 20.6.7+).
                render_width: render_w as i32,
                render_height: render_h as i32,
                effective_width: enc_w as i32,
                effective_height: enc_h as i32,
                alpha_extension: false,
                depth_layout_mode: 0,
                alpha_transmission_mode: 0,
            });
        }

        let (pending_audio, audio_streams_for_param) = if !self.active_audio_streams.is_empty() {
            (None, self.active_audio_streams.clone())
        } else {
            match self.prepare_audio_streams() {
                Ok(a) => {
                    let streams = a.streams.clone();
                    (Some(a), streams)
                }
                Err(e) => {
                    self.vr_event_channel = None;
                    if let Some(ch) = newly_allocated_ev_ch {
                        self.channel_roles.remove(&ch);
                        self.desktop_event_channel = None;
                    }
                    for ch in owned_channels {
                        self.channel_roles.remove(&ch);
                    }
                    return Err(e);
                }
            }
        };

        let vr_video_codec_config = video_streams.first().and_then(|s| s.video_codec_config.clone());
        let session_param = SessionParam {
            session_id,
            description: b"steamvr".to_vec(),
            connection_type: conn_type,
            audio_streams: audio_streams_for_param,
            video_streams,
            event_streams,
            // Local ABR uses the existing TCP transport; no companion UDP probe.
            udp_probe: None,
        };

        let set_req = SetStreamingSessionParamRequest {
            request_id: Uuid::new_v4().to_string().into_bytes(),
            content_type: content_type as i32,
            session_param: Some(session_param),
            config_json: self
                .cfg
                .default_game_config_json_for(
                    self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
                )
                .into_bytes(),
            audio_config: Vec::new(),
        };
        if let Err(e) = self
            .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
            .await
        {
            self.vr_event_channel = None;
            if let Some(ch) = newly_allocated_ev_ch {
                self.channel_roles.remove(&ch);
                self.desktop_event_channel = None;
            }
            for ch in owned_channels {
                self.channel_roles.remove(&ch);
            }
            if let Some(pa) = &pending_audio {
                self.rollback_pending_audio(pa);
            }
            return Err(e);
        }

        self.desktop_event_stream = Some(event_stream);

        // Register VR eye stream_ids so SetStreamingSessionParamResponse retargets both eyes
        // to the HMD's allocated remote channels and triggers an immediate IDR!
        let unbound_fallback = [
            (Arc::clone(&left_tx_ch), left_ch, left_kf_tx.clone()),
            (Arc::clone(&right_tx_ch), right_ch, right_kf_tx.clone()),
        ];
        self.video_tx_channels.insert(
            left_stream_id.clone(),
            (Arc::clone(&left_tx_ch), left_kf_tx),
        );
        self.video_tx_channels.insert(
            right_stream_id.clone(),
            (Arc::clone(&right_tx_ch), right_kf_tx),
        );
        self.vr_video_stream_ids = vec![left_stream_id, right_stream_id];
        self.vr_video_codec_config = vr_video_codec_config;
        self.video_sample = None;

        // Only spawn encoders & audio after SetStreamingSessionParamRequest is transmitted
        let per_eye_enc_cfg = VideoEncoderConfig {
            width: enc_w,
            height: enc_h,
            fps: encode_fps,
            bitrate_kbps: per_eye_bitrate,
            codec: vr_codec,
            backend: vr_backend,
            device: vr_device,
            gop: encode_fps,
            bit_depth_10: is_10bit,
            nvenc_vulkan_fallback: true,
            qsv_low_power: self.cfg.qsv_low_power,
            qsv_color: Default::default(),
        };
        // The HMD normally binds both eyes within a few hundred ms. If it never answers, fall back
        // to our own channel ids (what the server sent before binding existed) instead of
        // sending nothing for the whole session.
        {
            let mut stop = stop_rx.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = tokio::time::sleep(VR_BIND_TIMEOUT) => {}
                    _ = stop.wait_for(|s| *s) => return,
                }
                for (tx_ch, local_ch, kf_tx) in unbound_fallback {
                    if tx_ch
                        .compare_exchange(0, local_ch, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        warn!(
                            channel = local_ch,
                            "{}", crate::tr_fmt!("HMD did not bind a VR eye stream within {VR_BIND_TIMEOUT:?}; \
                             sending on the local channel", "头显未在 {VR_BIND_TIMEOUT:?} 内绑定 VR 单眼视频流，改用本地通道发送")
                        );
                        let _ = kf_tx.try_send(());
                    }
                }
            });
        }
        if !self.sender.is_usb() {
            self.vr_abr = Some(VrBitrate {
                control: AdaptiveBitrate::stereo(per_eye_bitrate, per_eye_ceiling),
                initial: per_eye_bitrate,
                channels: [Arc::clone(&left_tx_ch), Arc::clone(&right_tx_ch)],
                bound: [0; 2],
            });
        } else {
            self.usb_vr_guard = Some(UsbVrBitrate {
                control: UsbBitrateGuard::stereo(per_eye_bitrate, per_eye_ceiling),
                channels: [Arc::clone(&left_tx_ch), Arc::clone(&right_tx_ch)],
                bound: [0; 2],
            });
        }
        spawn_vr_stereo_streamer(
            left_tx_ch,
            right_tx_ch,
            self.cfg
                .media_package(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())),
            self.cfg.vr_frame_source,
            per_eye_enc_cfg,
            Arc::clone(&self.vr_hub),
            self.sender.clone(),
            left_kf_rx,
            right_kf_rx,
            stop_rx.clone(),
        );
        if let Some(pa) = pending_audio {
            self.activate_pending_audio(pa);
        }

        self.active_vr = Some(ActiveStreamGroup {
            desktop_encoder: None,
            stop_tx,
            channels: owned_channels,
        });
        self.vr_gpu_priority = Some(crate::desktop::nvidia_budget::VrPriority::acquire());
        self.sync_stream_activity();
        let _ = self
            .send_mouse_cursor_style(MouseCursorStyle::KMouseCursorStyleDefault)
            .await;
        self.app_connected = true;
        self.update_connected_status();
        push_runtime_log(
            &self.status,
            format!(
                "VR streaming started ({}x{} @{}fps, face_tracking={}, eye_tracking={})",
                self.vr_driver_width,
                self.vr_driver_height,
                self.vr_driver_fps,
                self.cfg.enable_face_tracking,
                self.should_enable_eye_tracking()
            ),
        );
        Ok(())
    }

    pub(super) fn prepare_audio_streams(&mut self) -> anyhow::Result<PendingAudioStreams> {
        // Stop any existing audio pair first so desktop+VR switches never spawn duplicate pw-cat streams
        self.stop_audio_streams();

        let conn_type = self.connection_type() as i32;
        let codec_cfg = AudioCodecConfig {
            audio_codec_type: AudioCodecType::KPcm as i32,
            channels: AUDIO_CHANNELS,
            sample_depth: AUDIO_SAMPLE_DEPTH,
            sample_rate: AUDIO_SAMPLE_RATE,
        };

        let spk_ch = self.alloc_channel()?;
        self.channel_roles.insert(spk_ch, ChannelRole::AudioSpeaker);

        let mic_ch = match self.alloc_channel() {
            Ok(ch) => ch,
            Err(e) => {
                self.channel_roles.remove(&spk_ch);
                return Err(e);
            }
        };
        let (mic_tx, mic_rx) = mpsc::channel(crate::media::audio::MIC_INBOX_PACKETS);
        self.channel_roles
            .insert(mic_ch, ChannelRole::AudioMicReceiver { mic_tx });

        let streams = vec![
            AudioStream {
                stream_id: Uuid::new_v4().to_string().into_bytes(),
                audio_codec_config: Some(codec_cfg),
                connection_config: Some(ConnectionConfig {
                    connection_type: conn_type,
                    addr: Vec::new(),
                    port: 0,
                    direction: Direction::KSend as i32,
                    channel: spk_ch as u32,
                }),
                package_config: Some(PackageConfig {
                    packet_type: PackageType::KDynamic as i32,
                    rtp_param: None,
                }),
            },
            AudioStream {
                stream_id: Uuid::new_v4().to_string().into_bytes(),
                audio_codec_config: Some(codec_cfg),
                connection_config: Some(ConnectionConfig {
                    connection_type: conn_type,
                    addr: Vec::new(),
                    port: 0,
                    direction: Direction::KReceive as i32,
                    channel: mic_ch as u32,
                }),
                package_config: Some(PackageConfig {
                    packet_type: PackageType::KDynamic as i32,
                    rtp_param: None,
                }),
            },
        ];

        Ok(PendingAudioStreams {
            spk_ch,
            mic_ch,
            mic_rx,
            streams,
        })
    }

    pub(super) fn rollback_pending_audio(&mut self, pending: &PendingAudioStreams) {
        self.channel_roles.remove(&pending.spk_ch);
        self.channel_roles.remove(&pending.mic_ch);
    }

    pub(super) fn bind_speaker_channel(&mut self, stream: &AudioStream) {
        let Some(cc) = &stream.connection_config else { return };
        let Ok(remote_ch) = u8::try_from(cc.channel) else {
            warn!(channel = cc.channel, "{}", crate::i18n::tr("headset audio channel exceeds transport channel range", "头显音频通道超出传输通道范围"));
            return;
        };
        if remote_ch == 0 { return; }
        if self.active_audio_streams.iter().any(|a|
            a.stream_id == stream.stream_id && a.connection_config.as_ref()
                .is_some_and(|c| c.direction == Direction::KReceive as i32))
        {
            self.remote_mic_channel = Some((stream.stream_id.clone(), remote_ch));
        }
        if let Some(tx_ch) = self.audio_tx_channels.get(&stream.stream_id) {
            let prev_ch = tx_ch.swap(remote_ch, Ordering::Relaxed);
            if prev_ch != remote_ch {
                self.sender.reset_audio();
                self.sync_audio_activity();
                debug!(
                    prev_ch, remote_ch,
                    stream_id = %String::from_utf8_lossy(&stream.stream_id),
                    "{}", crate::i18n::tr("retargeted audio sender to HMD remote channel", "已将音频发送器重定向到头显远端通道")
                );
            }
        }
    }

    pub(super) fn set_audio_paused(&self, paused: bool) {
        if self.audio_paused.swap(paused, Ordering::Relaxed) != paused {
            self.sender.reset_audio();
            self.sync_audio_activity();
        }
    }

    pub(super) fn sync_audio_activity(&self) {
        let Some(audio) = &self.active_audio else {
            self.sender.set_audio_reservation_lanes(0);
            return;
        };
        let idle = self.closing || (self.active_desktop.is_empty() && self.active_vr.is_none());
        let muted = idle || self.audio_paused.load(Ordering::Relaxed)
            || !self.audio_tx_channels.values().any(|ch| ch.load(Ordering::Relaxed) != 0);
        // Count negotiated video lanes, not recently written packets: static
        // desktops and both stereo eyes must keep a stable share.
        let video_lanes = self.active_desktop.len() + self.vr_video_stream_ids.len();
        self.sender.set_audio_reservation_lanes(if muted { 0 } else { video_lanes as u32 });
        // Changing preferences while active affects the next start only.
        // Preserve negotiated channels across video-only transitions.
        let transition = |prev: &mut Option<bool>, suspended: bool, keep_pc| {
            if prev.is_none() == suspended { return false; }
            *prev = (!suspended).then_some(keep_pc);
            true
        };
        if audio.speaker_route.send_if_modified(|prev| transition(prev, muted, self.cfg.audio_keep_pc_output)) {
            self.sender.reset_audio();
        }
        audio.mic_route.send_if_modified(|prev| transition(prev, idle, self.cfg.audio_keep_pc_mic));
    }

    pub(super) fn activate_pending_audio(&mut self, pending: PendingAudioStreams) {
        let (speaker_route, speaker) = watch::channel(None);
        let (mic_route, mic) = watch::channel(None);
        // Wait for SetStreamingSessionParamResponse to assign HMD's remote RX channel.
        let spk_tx_ch = Arc::new(AtomicU8::new(0));
        if let Some(spk_stream) = pending.streams.first() {
            self.audio_tx_channels
                .insert(spk_stream.stream_id.clone(), Arc::clone(&spk_tx_ch));
        }
        self.active_audio_streams = pending.streams;
        spawn_audio_sender(
            self.sender.clone(),
            spk_tx_ch,
            Arc::clone(&self.audio_paused),
            speaker,
        );
        spawn_audio_receiver(pending.mic_rx, mic, self.sender.is_usb());
        self.active_audio = Some(ActiveAudio {
            speaker_route,
            mic_route,
            channels: [pending.spk_ch, pending.mic_ch],
        });
    }

    /// Displays as reported to the headset: the refresh rate is capped at the desktop frame rate
    /// set in the GUI, so the headset asks for exactly that many frames per second and the
    /// capture, the encoder and the headset run at one rate.
    /// The display list for the headset: monitors not shared in the ScreenCast dialog are
    /// left out (they could only show a placeholder), and refresh rates are capped.
    /// APK forwards these notifications from PC to headset. Only emit changes,
    /// retaining the canonical managed display ID instead of trusting an OS alias.
    pub(super) async fn notify_display_changes(&mut self, old: &[DisplayInfo], new: &[DisplayInfo]) {
        use crate::proto::ps_rpc::pico_connect::{UpdateDisplayConnectedStateEvent, UpdateDisplayEvent, UpdateMainDisplayEvent};
        let (removed, added, connection_changes) = display_change_sets(old, new);
        for mut d in removed {
            d.connected = false;
            let _ = self.send_switch_notify(event_types::UPDATE_DISPLAY, &UpdateDisplayEvent { add_flag: false, display_info: Some(d.clone()) }).await;
            let _ = self.send_switch_notify(event_types::UPDATE_DISPLAY_CONNECTED_STATE, &UpdateDisplayConnectedStateEvent { display_info: Some(d) }).await;
        }
        for d in added {
            let _ = self.send_switch_notify(event_types::UPDATE_DISPLAY, &UpdateDisplayEvent { add_flag: true, display_info: Some(d.clone()) }).await;
            let _ = self.send_switch_notify(event_types::UPDATE_DISPLAY_CONNECTED_STATE, &UpdateDisplayConnectedStateEvent { display_info: Some(d) }).await;
        }
        for d in connection_changes {
            let _ = self.send_switch_notify(event_types::UPDATE_DISPLAY_CONNECTED_STATE, &UpdateDisplayConnectedStateEvent { display_info: Some(d) }).await;
        }
        let primary = |ds: &[DisplayInfo]| ds.iter().find(|d| d.main_display && d.connected).map(|d| d.display_id.clone());
        if primary(old) != primary(new) {
            let _ = self.send_switch_notify(event_types::UPDATE_MAIN_DISPLAY, &UpdateMainDisplayEvent { display_info: new.to_vec() }).await;
        }
    }

    pub(super) fn displays_for_hmd(&self, displays: &[DisplayInfo]) -> Vec<DisplayInfo> {
        let shared = self.vdisp_mgr.shared_physical();
        let visible: Vec<DisplayInfo> = displays
            .iter()
            .filter(|d| {
                d.display_type
                    != crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical as i32
                    || shared
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&d.display_id))
            })
            .cloned()
            .collect();
        cap_refresh_rates(&visible, self.cfg.desktop_fps)
    }

    pub(super) async fn publish_display_layout(&mut self) -> anyhow::Result<()> {
        let event = UpdateDisplayLayoutEvent {
            display_info: self.displays_for_hmd(&self.displays),
        };
        self.send_switch_notify(event_types::UPDATE_DISPLAY_LAYOUT, &event)
            .await?;
        self.sync_pch_window_maps(&event.display_info, false).await
    }

    pub(super) fn pch_window_map(display: &DisplayInfo) -> PchWindowMapEvent {
        let (width, height) = display
            .current_resolution
            .as_ref()
            .map(|r| (r.width, r.height))
            .unwrap_or((1920.0, 1080.0));
        PchWindowMapEvent {
            container_id: display.display_id.clone(),
            display_id: display.display_id.clone(),
            delete: false,
            desktop_origin_x: display.origin_x,
            desktop_origin_y: display.origin_y,
            desktop_width: width,
            desktop_height: height,
        }
    }

    pub(super) async fn send_pch_window_map(&mut self, map: PchWindowMapEvent) -> anyhow::Result<()> {
        if self.uses_legacy_protocol() {
            return Ok(());
        }
        let target = match &self.pending_pch_activation {
            Some(pending) => Some(pending.display_id),
            None => self.pch_activated_at.and(self.pch_active_display),
        };
        if map.delete && target.is_some_and(|id| map.display_id.parse::<u64>() == Ok(id)) {
            self.force_release_pch_to_pc().await;
        }
        self.send_switch_notify(event_types::PCH_WINDOW_MAP, &map)
            .await?;
        if map.delete {
            self.pch_window_maps.remove(&map.display_id);
        } else {
            self.pch_window_maps.insert(map.display_id.clone(), map);
            self.pch_maps_sent = true;
        }
        Ok(())
    }

    pub(super) async fn sync_pch_window_maps(
        &mut self,
        visible: &[DisplayInfo],
        refresh: bool,
    ) -> anyhow::Result<()> {
        let removed: Vec<_> = self
            .pch_window_maps
            .values()
            .filter(|map| {
                !visible
                    .iter()
                    .any(|display| display.display_id == map.display_id)
            })
            .map(|map| PchWindowMapEvent {
                delete: true,
                ..map.clone()
            })
            .collect();
        for map in removed {
            self.send_pch_window_map(map).await?;
        }
        for display in visible {
            let map = Self::pch_window_map(display);
            if refresh || self.pch_window_maps.get(&display.display_id) != Some(&map) {
                self.send_pch_window_map(map).await?;
            }
        }
        Ok(())
    }

    pub(super) fn primary_pch_display(&self) -> Option<u64> {
        let visible = self.displays_for_hmd(&self.displays);
        let mut mapped = visible.iter().filter_map(|display| {
            let id = display.display_id.parse::<u64>().ok()?;
            (!self.pch_maps_sent || self.pch_window_maps.contains_key(&display.display_id))
                .then_some((display, id))
        });
        let (first, first_id) = mapped.next()?;
        if first.main_display {
            return Some(first_id);
        }
        mapped
            .find(|(display, _)| display.main_display)
            .map(|(_, id)| id)
            .or(Some(first_id))
    }

    pub(super) fn pch_display_is_visible(&self, id: u64) -> bool {
        !self.pch_maps_sent
            || self.displays_for_hmd(&self.displays).iter().any(|display| {
                display.display_id.parse::<u64>() == Ok(id)
                    && self.pch_window_maps.contains_key(&display.display_id)
            })
    }

    pub(super) fn stop_audio_streams(&mut self) {
        self.sender.set_audio_reservation_lanes(0);
        self.remote_mic_channel = None;
        for s in self.active_audio_streams.drain(..) {
            self.audio_tx_channels.remove(&s.stream_id);
        }
        if let Some(grp) = self.active_audio.take() {
            grp.speaker_route.send_replace(None);
            grp.mic_route.send_replace(None);
            self.sender.reset_audio();
            for ch in grp.channels {
                self.channel_roles.remove(&ch);
            }
        }
    }

    /// Stop requested desktop video stream(s) (or all desktop video streams if `display_ids` is
    /// `None`) while preserving the desktop `session_id`, `audio_streams`, and `event_stream` so
    /// subsequent `StartDisplayStreamingRequest` calls within the same headset connection never
    /// fail with `268436501: Invalid Stream ID`.
    pub(super) fn retire_desktop_channel(&mut self, id: &str) {
        if let Some(encoder) = self.active_desktop.get(id).and_then(|g| g.desktop_encoder.as_ref()) {
            encoder.retire();
        }
        if let Some(vs) = self.desktop_video_streams.remove(id)
            && let Some((ch, _)) = self.video_tx_channels.remove(&vs.stream_id)
        {
            self.sender.clear_desktop_channel(ch.swap(0, Ordering::Relaxed));
        }
    }

    pub(super) fn stop_desktop_video_only(&mut self, display_ids: Option<&[String]>) {
        self.cancel_desktop_plan("Desktop topology or mode changed");
        let mut stopped_any = false;
        match display_ids {
            Some(ids) => {
                for id in ids {
                    self.desktop_demands.remove(id);
                    self.adaptive_resolutions.remove(id);
                    self.input.clear_display_stream_x_scale(id);
                    self.retire_desktop_channel(id);
                    if let Some(grp) = self.active_desktop.remove(id) {
                        grp.stop_desktop();
                        for ch in grp.channels {
                            self.channel_roles.remove(&ch);
                        }
                        stopped_any = true;
                    }
                }
            }
            None => {
                self.desktop_demands.clear();
                self.adaptive_resolutions.clear();
                self.input.clear_all_display_stream_x_scales();
                for id in self.desktop_video_streams.keys().cloned().collect::<Vec<_>>() {
                    self.retire_desktop_channel(&id);
                }
                for (_, grp) in self.active_desktop.drain() {
                    grp.stop_desktop();
                    for ch in grp.channels {
                        self.channel_roles.remove(&ch);
                    }
                    stopped_any = true;
                }
            }
        }
        if stopped_any && !self.desktop_demands.is_empty() {
            if let Err(e) = budget::allocate(self.desktop_demands.clone(), self.cfg.desktop_cap_kbps())
                .and_then(|rates| self.apply_desktop_rates(&rates))
            {
                push_runtime_log(&self.status, format!("Desktop bitrate rebalance failed: {e}"));
            }
        }
        if stopped_any && self.active_desktop.is_empty() {
            // With no desktop left the input timer stops. Release any grab
            // now; retiring just one output does not recreate the pointer.
            self.input.pause_desktop_pointer();
            self.pch_keyboard_pending.clear();
            self.keyboard_sources.clear();
            self.input.release_headset_keys();
            self.record_desktop_telemetry(|st| {
                st.desktop_telemetry = None;
                st.host_desktop_encoders.clear();
            });
        }
        if stopped_any && self.app_connected {
            self.update_connected_status();
        }
        if stopped_any {
            self.sync_stream_activity();
        }
    }

    pub(super) fn stop_desktop_streaming(&mut self) {
        self.cancel_desktop_plan("Desktop topology or mode changed");
        self.desktop_demands.clear();
        self.adaptive_resolutions.clear();
        self.adaptive_resolution_last_change=None;
        self.record_desktop_telemetry(|st| {
            st.desktop_telemetry = None;
            st.host_desktop_encoders.clear();
        });
        self.input.pause_desktop_pointer();
        self.input.clear_all_display_stream_x_scales();
        if let Some(ch) = self.desktop_event_channel.take() {
            self.channel_roles.remove(&ch);
        }
        self.desktop_event_stream = None;
        self.desktop_session_id = None;
        for id in self.desktop_video_streams.keys().cloned().collect::<Vec<_>>() {
            self.retire_desktop_channel(&id);
        }
        if !self.active_desktop.is_empty() {
            for (_, grp) in self.active_desktop.drain() {
                grp.stop_desktop();
                for ch in grp.channels {
                    self.channel_roles.remove(&ch);
                }
            }
            if self.active_vr.is_none() {
                self.stop_audio_streams();
            }
            if self.app_connected {
                self.update_connected_status();
            }
        }
        self.sync_stream_activity();
    }

    pub(super) fn stop_vr_streaming(&mut self) {
        self.stop_vr_streaming_keep_audio(false);
    }

    pub(super) fn stop_vr_streaming_keep_audio(&mut self, keep_audio: bool) {
        self.vr_gpu_priority = None;
        self.record_telemetry(|st| {
            st.stream_telemetry = None;
            st.motion_tracker_locations.clear();
        });
        if self.dpvr_session_param.is_some() {
            release_dpvr_output_owner(self.session_id);
        }
        self.dp_watch_stop.store(true, Ordering::Relaxed);
        self.vr_event_channel = None;
        self.dpvr_session_param = None;
        self.dpvr_param_retry_at = None;
        self.dpvr_param_retries = 0;
        self.vr_video_codec_config = None;
        self.video_sample = None;
        self.dpvr_switch = None;
        for sid in self.vr_video_stream_ids.drain(..) {
            self.video_tx_channels.remove(&sid);
        }
        if self.vr_control.is_some() || (self.status.is_none() && self.vr_hub.held_by(self.session_id)) {
            self.vr_hub.set_stream_encoder(0, 0);
            self.vr_hub.reset_tracking_inputs();
        }
        self.vr_abr = None;
        self.usb_vr_guard = None;
        if let Some(grp) = self.active_vr.take() {
            let _ = grp.stop_tx.send(true);
            for ch in grp.channels {
                self.channel_roles.remove(&ch);
            }
            if self.active_desktop.is_empty() && !keep_audio {
                self.stop_audio_streams();
            }
            if self.app_connected {
                self.update_connected_status();
            }
        }
        self.sync_stream_activity();
        if self.vr_config_dirty {
            self.apply_cfg_to_vr_driver();
        }
    }
}

// The negotiated stream IDs outlive the audio devices' routing leases. None
// suspends a local pipeline; Some(keep_pc) snapshots the current preference
// on each activation; closing the watch channel ends it permanently.
pub(super) struct ActiveAudio {
    pub(super) speaker_route: watch::Sender<Option<bool>>,
    pub(super) mic_route: watch::Sender<Option<bool>>,
    pub(super) channels: [u8; 2],
}

pub(super) struct PendingAudioStreams {
    pub(super) spk_ch: u8,
    pub(super) mic_ch: u8,
    pub(super) mic_rx: mpsc::Receiver<Bytes>,
    pub(super) streams: Vec<AudioStream>,
}

