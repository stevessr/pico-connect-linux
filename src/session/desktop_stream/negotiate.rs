use super::super::*;

impl PeerSession {
    pub(in crate::session) fn desktop_worker_failed(&mut self, stopped: watch::Receiver<bool>) {
        // A completion can race with a replacement for the very same display.
        let Some(id) = self.active_desktop.iter().find_map(|(id, group)| {
            group.stop_tx.subscribe().same_channel(&stopped).then(|| id.clone())
        }) else { return; };
        push_runtime_log(&self.status, format!("Desktop capture exited for {id}; releasing budget"));
        self.stop_desktop_video_only(Some(&[id]));
        self.release_idle_desktop();
    }

    pub(in crate::session) fn cancel_desktop_plan(&mut self, reason: &str) {
        let Some(plan) = self.pending_desktop.take() else { return; };
        warn!(reason, queued = plan.queued.len(), "Desktop negotiation cancelled");
        for start in plan.queued {
            let (ch, bytes) = match start.reply_req_id {
                Some(id) => {
                    let em = make_event_message(
                        event_types::START_DISPLAY_STREAMING_RESP,
                        &StartDisplayStreamingResponse {
                            request_id: start.req.request_id,
                            result: err_result(-1, reason.to_owned()),
                            streaming_params: Vec::new(),
                        },
                    );
                    (start.channel, encode_response_proto(id, 0, &em))
                }
                None => (
                    self.remote_switch_channel.unwrap_or(start.channel),
                    encode_event_message_into(
                        &mut self.tx_slab,
                        event_types::START_DISPLAY_STREAMING_RESP,
                        &StartDisplayStreamingResponse {
                            request_id: start.req.request_id,
                            result: err_result(-1, reason.to_owned()),
                            streaming_params: Vec::new(),
                        },
                    ),
                ),
            };
            let _ = self.sender.try_send_ctrl(ch, bytes);
        }
        for video in plan.videos { self.channel_roles.remove(&video.vch); }
        if let Some(ch) = plan.event_ch { self.channel_roles.remove(&ch); }
        if let Some(audio) = plan.audio { self.rollback_pending_audio(&audio); }
        push_runtime_log(&self.status, reason);
        self.release_idle_desktop();
    }

    pub(in crate::session) async fn accept_desktop_ack(&mut self, resp: &SetStreamingSessionParamResponse) -> anyhow::Result<()> {
        let Some(plan) = &self.pending_desktop else { return Ok(()); };
        let compact = plan.compact_ack(self, resp);
        debug!(compact, request_match = resp.request_id == plan.request_id,
            session_match = resp.session_param.as_ref().is_some_and(|sp| sp.session_id == plan.proposal.session_id),
            version = %self.session_app_version(),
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
        let channels = match plan.channels(self, resp, self.session_wire_cfg().uses_experimental_1067_extension(self.peer_name())) {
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

    pub(in crate::session) async fn commit_desktop(&mut self, plan: PendingDesktop) -> anyhow::Result<()> {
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
            let package = self.session_wire_cfg().media_package(self.peer_name());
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
}
