use super::*;

mod encoder;
mod negotiate;
mod reconfigure;
mod start;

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
        if removed.is_empty() { return; }
        self.stop_desktop_video_only(Some(&removed));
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
        match display_ids {
            Some(ids) => {
                if ids.is_empty() {
                    return;
                }
                let affects_pending = self.pending_desktop.as_ref().is_some_and(|plan| {
                    ids.iter().any(|id| {
                        plan.demands.contains_key(id)
                            || plan.videos.iter().any(|v| v.display_id == *id)
                            || plan.changes.iter().any(|c| c.0 == *id)
                            || plan.queued.iter().any(|q| {
                                q.req.streaming_params.iter().any(|p| p.display_id == *id)
                            })
                    })
                });
                let affects_active = ids.iter().any(|id| {
                    self.active_desktop.contains_key(id) || self.desktop_demands.contains_key(id)
                });
                if affects_pending || affects_active {
                    self.cancel_desktop_plan("Desktop topology or mode changed");
                }
            }
            None => self.cancel_desktop_plan("Desktop topology or mode changed"),
        }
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
}
