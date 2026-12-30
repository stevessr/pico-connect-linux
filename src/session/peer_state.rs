use super::*;

impl PeerSession {
    pub(super) fn tracking_focus(&self) -> bool {
        self.app_connected && self.vr_hub.held_by(self.session_id)
    }

    pub(super) fn try_control(&mut self, role: Control) -> bool {
        if !self.app_connected || self.closing {
            return false;
        }
        let Some(status) = &self.status else {
            return true;
        };
        if role == Control::SteamVr {
            if self.vr_control.is_none() {
                let Ok(st) = status.read() else { return false };
                let Ok(permit) = st.vr_slot.clone().try_acquire_owned() else {
                    return false;
                };
                self.vr_control = Some(permit);
                drop(st);
                self.update_connected_status();
                self.sync_controller_model();
                self.apply_headset_render_resolution();
            }
            // Launch/initialize can precede the first frame. Do not leave
            // the driver reserved forever if the client abandons setup.
            self.vr_setup_until = Some(Instant::now() + Duration::from_secs(45));
        } else if self.desktop_control.is_none() {
            let Ok(st) = status.read() else { return false };
            let Ok(permit) = st.desktop_slot.clone().try_acquire_owned() else {
                return false;
            };
            self.desktop_control = Some(Arc::new(permit));
        }
        true
    }

    pub(super) fn release_vr_control(&mut self) {
        self.vr_setup_until = None;
        if let Some(_permit) = self.vr_control.take() {
            self.update_connected_status();
        }
    }

    pub(super) fn release_idle_desktop(&mut self) {
        if self.pending_desktop.is_none() && self.active_desktop.is_empty() && self.desktop_control.is_some() {
            self.release_pch_on_disconnect();
            self.input = VirtualInputDevice::inactive();
            self.cursor_observer = None;
            self.desktop_control = None;
        }
    }

    pub(super) fn update_connected_status(&self) {
        if !self.app_connected || self.closing {
            return;
        }
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            let (hmd_name, hmd_os) = self
                .hmd_device_info
                .as_ref()
                .map(|d| (d.device_name.clone(), d.device_os_type.clone()))
                .unwrap_or_else(|| ("PICO HMD".to_string(), "Android".to_string()));
            let hmd_model = crate::headset::HeadsetModel::from_device_name(&hmd_name);
            if self.vr_control.is_some() {
                guard.vr_reservation = Some(self.session_id);
            } else if guard.vr_reservation == Some(self.session_id) {
                guard.vr_reservation = None;
            }
            guard.connected_peers.insert(
                self.session_id,
                ConnectedPeerInfo {
                    session_id: self.session_id,
                    protocol_version: self.session_app_version(),
                    protocol: if self.uses_legacy_protocol() {
                        crate::headset::PeerProtocol::Connect10
                    } else {
                        crate::headset::PeerProtocol::Modern
                    },
                    mod_clipboard: self.mod_caps.clipboard,
                    mod_pch: self.mod_caps.pch,
                    hmd_name,
                    hmd_model,
                    hmd_os,
                    peer_addr: self.sender.peer_addr().to_string(),
                    is_usb: self.sender.is_usb(),
                    lan_link: (!self.sender.is_usb())
                        .then(|| crate::transport::lan::wired_link_info(self.sender.local_addr()))
                        .flatten(),
                    desktop_streaming: !self.active_desktop.is_empty(),
                    vr_streaming: self.active_vr.is_some(),
                },
            );
            self.refresh_tracking_focus(&mut guard);
            guard.mark_changed();
        } else if self.status.is_none() {
            self.vr_hub.claim(self.session_id);
        }
    }

    pub(super) fn refresh_tracking_focus(&self, st: &mut RuntimeState) {
        let old = st.connected_peer.as_ref().map(|p| p.session_id);
        st.refresh_focus();
        let next = st.connected_peer.as_ref();
        if old == next.map(|p| p.session_id) {
            return;
        }
        if let Some(id) = old {
            self.vr_hub.release(id);
            self.vr_hub.reset_tracking_inputs();
            self.vr_hub.reset_device_batteries();
        }
        if let Some(peer) = next {
            self.vr_hub.claim(peer.session_id);
            self.vr_hub.set_hmd_device_name(&peer.hmd_name);
        }
    }

    pub(super) fn is_wired_cached(&mut self) -> bool {
        let is_usb = self.sender.is_usb();
        if is_usb {
            return true;
        }
        let local = self.sender.local_addr();
        if let Some((cached_usb, cached_addr, cached_wired)) = self.wired_cache
            && cached_usb == is_usb
            && cached_addr == local
        {
            return cached_wired;
        }
        let wired = crate::transport::lan::is_wired(local);
        self.wired_cache = Some((is_usb, local, wired));
        wired
    }

    pub(super) fn publish_stream_statistics(&mut self) -> anyhow::Result<()> {
        use crate::proto::ps_rpc::pico_connect::VideoStreamStatisticData;
        let now = Instant::now();
        let mut desktop_encoders = self.active_desktop.iter().filter_map(|(id, active)| {
            let device = active.desktop_encoder.as_ref()?.current()?;
            let output = self.displays.iter().find(|d| &d.display_id == id)
                .map_or_else(|| id.clone(), |d| d.display_name.clone());
            Some(crate::runtime::DesktopEncoderStatus { output, device })
        }).collect::<Vec<_>>();
        desktop_encoders.sort_by(|a, b| a.output.cmp(&b.output));
        if !self.app_connected || (self.active_vr.is_none() && self.active_desktop.is_empty()) {
            self.video_sample = None;
            self.video_sample_scratch.clear();
            self.session_gpu_monitor = None;
            self.modern_panel_wire_sent_at = None;
            if let Some(st) = &self.status
                && let Ok(mut guard) = st.write()
            {
                let mut changed = false;
                if guard
                    .desktop_peer()
                    .or(guard.connected_peer.as_ref())
                    .map(|p| p.session_id)
                    == Some(self.session_id)
                    && guard.host_desktop_encoders != desktop_encoders
                {
                    guard.host_desktop_encoders.clone_from(&desktop_encoders);
                    changed = true;
                }
                if guard.connected_peer.as_ref().map(|p| p.session_id) == Some(self.session_id)
                    && (guard.host_stream_telemetry.is_some()
                        || guard.host_gpu_telemetry.is_some()
                        || guard.host_tcp_link.is_some())
                {
                    guard.host_stream_telemetry = None;
                    guard.host_gpu_telemetry = None;
                    guard.host_tcp_link = None;
                    changed = true;
                }
                if changed {
                    guard.mark_changed();
                }
            }
            return Ok(());
        }
        if self.active_vr.is_none() {
            self.modern_panel_wire_sent_at = None;
        }
        if self.session_gpu_monitor.is_none() && crate::desktop::nvidia_budget::latest_unique().is_none() {
            self.session_gpu_monitor = crate::desktop::nvidia_budget::Monitor::for_sole_nvidia_gpu();
        }
        let gpu = crate::desktop::nvidia_budget::latest_unique();
        let tcp_link = if self.sender.is_usb() {
            None
        } else {
            self.sender
                .video_network_feedback(&[])
                .and_then(|f| {
                    let sampled_at = f.link.sampled_at?;
                    (f.link.is_fresh(now) && f.link.rtt_us > 0).then_some(
                        crate::runtime::HostTcpLinkTelemetry {
                            sampled_at,
                            rtt_us: f.link.rtt_us,
                            unsent_bytes: f.link.unsent_bytes,
                            retrans: f.link.retrans,
                        },
                    )
                })
        };
        let mut current = std::mem::take(&mut self.video_sample_scratch);
        for (id, (ch, _)) in &self.video_tx_channels {
            let ch = ch.load(Ordering::Relaxed);
            if ch == 0 { continue; }
            let (frames, bytes) = self.sender.video_counts(ch);
            if let Some(slot) = current.get_mut(id) {
                *slot = (ch, frames, bytes);
            } else {
                current.insert(id.clone(), (ch, frames, bytes));
            }
        }
        current.retain(|id, _| {
            self.video_tx_channels
                .get(id)
                .is_some_and(|(ch, _)| ch.load(Ordering::Relaxed) != 0)
        });
        let mut reports = Vec::new();
        let previous_sample = self.video_sample.replace((now, current));
        if let Some((previous_at, previous)) = previous_sample {
            let seconds = now.saturating_duration_since(previous_at).as_secs_f64();
            if (0.25..=5.0).contains(&seconds)
                && let Some((_, cur)) = self.video_sample.as_ref()
            {
                for (id, &(ch, frames, bytes)) in cur {
                    let Some(&(old_ch, old_frames, old_bytes)) = previous.get(id) else { continue; };
                    if old_ch != ch { continue; }
                    let (fps, kbps) = sampled_video_rate(old_frames, old_bytes, frames, bytes, seconds);
                    let (description, codec) = if let Some((name, stream)) = self.desktop_video_streams.iter().find(|(_, v)| &v.stream_id == id) {
                        (format!("Desktop {name}"), stream.video_codec_config.as_ref())
                    } else if let Some(i) = self.vr_video_stream_ids.iter().position(|v| v == id) {
                        (format!("VR eye {}", i + 1), self.vr_video_codec_config.as_ref())
                    } else {
                        (format!("Video channel {ch}"), None)
                    };
                    let mut report = VideoStreamStatisticData { description: description.into_bytes(), frame_rate: fps, bitrate_kbps: kbps, ..Default::default() };
                    let encode_us = self.sender.desktop_encode_us(ch);
                    if encode_us > 0 {
                        report.encode_time_cost = encode_us.div_ceil(1000) as i64;
                    }
                    let transport_ms = self
                        .sender
                        .video_network_feedback(&[ch])
                        .and_then(|f| (f.link.rtt_us > 0).then(|| (f.link.rtt_us / 2).div_ceil(1000) as i64))
                        .or_else(|| {
                            self.sender
                                .usb_video_feedback()
                                .and_then(|f| (f.last_write_us > 0).then(|| f.last_write_us.div_ceil(1000) as i64))
                        })
                        .unwrap_or(0);
                    if transport_ms > 0 {
                        report.transport_delay = transport_ms;
                    }
                    if report.encode_time_cost > 0 || report.transport_delay > 0 {
                        report.total_delay = report.encode_time_cost + report.transport_delay;
                    }
                    apply_stream_codec_statistics(&mut report, codec);
                    reports.push(report);
                }
                reports.sort_by(|a, b| a.description.cmp(&b.description));
            }
            self.video_sample_scratch = previous;
        }
        let legacy = self.uses_legacy_protocol();
        let send_modern_wire = !legacy
            && self.active_vr.is_some()
            && self.modern_panel_wire_sent_at.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(2))
            && self.remote_switch_channel.is_some();
        let mut host_payload_opt = None;
        let wired = (!reports.is_empty() || send_modern_wire).then(|| self.is_wired_cached()).unwrap_or(false);
        let ac_power = (!reports.is_empty() || send_modern_wire).then(host_ac_power_connected).unwrap_or(false);
        if !reports.is_empty() {
            let mut devices = desktop_encoders.iter().filter_map(|e| e.device.label.as_deref()).collect::<Vec<_>>();
            devices.sort_unstable();
            devices.dedup();
            let has_nvidia_encoder = desktop_encoders.iter().any(|e| e.device.is_nvidia());
            let desktop_active = !self.active_desktop.is_empty();
            let encoder_nvml = gpu.as_ref().filter(|_| !desktop_active || has_nvidia_encoder);
            let host_payload = UpdateStreamingStatisticsEvent {
                timestamp_ms: now_ms(),
                auto_bitrate: self.cfg.auto_bitrate,
                enable_interpolated_frame: self.cfg.asw_enabled,
                use_wire_network_flag: wired,
                power_cable_plug_flag: ac_power,
                video_stream_stats: reports,
                gpu_total_usage: encoder_nvml.and_then(|g| g.gpu_percent).unwrap_or(0) as i32,
                gpu_encode_usage: encoder_nvml.and_then(|g| g.encoder_percent).unwrap_or(0) as i32,
                gpu_memory_usage: encoder_nvml.and_then(|g| g.vram_percent).unwrap_or(0) as i32,
                gpu_device_type: if desktop_active { devices.join(" / ") } else {
                    encoder_nvml.map(|g| g.name.clone()).unwrap_or_default()
                },
                ..Default::default()
            };
            host_payload_opt = Some(host_payload);
        }
        // Single status write lock per statistics tick.
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            let mut changed = false;
            if guard
                .desktop_peer()
                .or(guard.connected_peer.as_ref())
                .map(|p| p.session_id)
                == Some(self.session_id)
                && guard.host_desktop_encoders != desktop_encoders
            {
                guard.host_desktop_encoders.clone_from(&desktop_encoders);
                changed = true;
            }
            if guard.connected_peer.as_ref().map(|p| p.session_id) == Some(self.session_id) {
                let gpu_changed = guard.host_gpu_telemetry.is_some() != gpu.is_some()
                    || gpu.is_some();
                if gpu_changed {
                    guard.host_gpu_telemetry = gpu.clone();
                    changed = true;
                }
                if guard.host_tcp_link != tcp_link {
                    guard.host_tcp_link = tcp_link;
                    changed = true;
                }
                if host_payload_opt.is_some() {
                    let stored = if legacy {
                        host_payload_opt.clone()
                    } else {
                        host_payload_opt.take()
                    };
                    if let Some(payload) = stored {
                        guard.host_stream_telemetry = Some((now, payload));
                        changed = true;
                    }
                }
            }
            if changed {
                guard.mark_changed();
            }
        }
        if let Some(host_payload) = host_payload_opt
            && legacy
            && let Some(ch) = self.remote_switch_channel
        {
            // APK ProcessPeerUpdateStreamingStatisticsEvent is the verified network handler.
            // UpdatePerformancePanelDataEvent is handled by a local client interface instead.
            let wire = encode_event_message_into(
                &mut self.tx_slab,
                event_types::UPDATE_STREAMING_STATISTICS,
                &host_payload,
            );
            let _ = self.sender.try_send_ctrl(ch, wire)?;
        }
        // Official PICO Connect 20.6.7.8 only sends UpdateStreamingStatisticsEvent every 2 s
        // while SteamVR is streaming, with GPU, power and network fields (empty video_stream_stats).
        if send_modern_wire && let Some(ch) = self.remote_switch_channel {
            let wire_payload = UpdateStreamingStatisticsEvent {
                timestamp_ms: now_ms(),
                use_wire_network_flag: wired,
                power_cable_plug_flag: ac_power,
                gpu_total_usage: gpu.as_ref().and_then(|g| g.gpu_percent).unwrap_or(0) as i32,
                gpu_encode_usage: gpu.as_ref().and_then(|g| g.encoder_percent).unwrap_or(0) as i32,
                gpu_memory_usage: gpu.as_ref().and_then(|g| g.vram_percent).unwrap_or(0) as i32,
                gpu_device_type: gpu.as_ref().map(|g| g.name.clone()).unwrap_or_default(),
                ..Default::default()
            };
            let wire = encode_event_message_into(
                &mut self.tx_slab,
                event_types::UPDATE_STREAMING_STATISTICS,
                &wire_payload,
            );
            let _ = self.sender.try_send_ctrl(ch, wire)?;
            self.modern_panel_wire_sent_at = Some(now);
        }
        Ok(())
    }

    pub(super) fn record_telemetry(&self, update: impl FnOnce(&mut crate::runtime::RuntimeState)) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard.connected_peer.as_ref().map(|p| p.session_id) == Some(self.session_id)
        {
            update(&mut guard);
            guard.mark_changed();
        }
    }

    pub(super) fn record_telemetry_if(&self, update: impl FnOnce(&mut crate::runtime::RuntimeState) -> bool) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard.connected_peer.as_ref().map(|p| p.session_id) == Some(self.session_id)
            && update(&mut guard)
        {
            guard.mark_changed();
        }
    }

    pub(super) fn record_desktop_telemetry(&self, update: impl FnOnce(&mut RuntimeState)) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard
                .desktop_peer()
                .or(guard.connected_peer.as_ref())
                .map(|p| p.session_id)
                == Some(self.session_id)
        {
            update(&mut guard);
            guard.mark_changed();
        }
    }

    pub(super) fn clear_connected_status(&mut self) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            guard.connected_peers.remove(&self.session_id);
            if guard.vr_reservation == Some(self.session_id) {
                guard.vr_reservation = None;
            }
            self.refresh_tracking_focus(&mut guard);
            guard.mark_changed();
        } else if self.status.is_none() && self.vr_hub.release(self.session_id) {
            self.vr_hub.reset_tracking_inputs();
            self.vr_hub.reset_device_batteries();
        }
        self.input = VirtualInputDevice::inactive();
        self.cursor_observer = None;
        self.desktop_control = None;
        self.vr_control = None;
        self.vr_setup_until = None;
    }

    pub(super) fn adapt_vr_bitrate(&mut self) {
        if let Some(abr) = &mut self.vr_abr {
            let channels = abr.channels.each_ref().map(|ch| ch.load(Ordering::Acquire));
            if channels != abr.bound {
                abr.bound = channels;
                abr.control.reset_feedback();
            }
            if channels.contains(&0) || channels[0] == channels[1] {
                return;
            }
            let Some(f) = self.sender.video_network_feedback(&channels) else { return };
            let previous = abr.control.current;
            let next = if self.cfg.auto_bitrate {
                abr.control.update(f, 0, Instant::now())
            } else {
                abr.control.update_fixed(abr.initial, f)
            };
            if let Some(next) = next {
                self.vr_hub.set_stream_bitrate(self.session_id, next);
                debug!(previous_per_eye_kbps = previous, per_eye_kbps = next, total_kbps = next * 2,
                    rtt_us = f.link.rtt_us, unsent_bytes = f.link.unsent_bytes,
                    audio_reserve_kbps = f.audio_reserve_kbps,
                    dropped = f.dropped, delayed = f.delayed, queue_us = f.queue_age_us,
                    "{}", crate::i18n::tr("SteamVR TCP adaptive bitrate", "SteamVR TCP 动态码率调整"));
            }
            return;
        }
        let Some(guard) = &mut self.usb_vr_guard else { return };
        let channels = guard.channels.each_ref().map(|ch| ch.load(Ordering::Acquire));
        if channels != guard.bound {
            guard.bound = channels;
            guard.control.reset_feedback();
        }
        if channels.contains(&0) || channels[0] == channels[1] {
            return;
        }
        let Some(f) = self.sender.usb_video_feedback() else { return };
        let previous = guard.control.current;
        if let Some(next) = guard.control.update(f) {
            self.vr_hub.set_stream_bitrate(self.session_id, next);
            if next < previous {
                warn!(
                    previous_per_eye_kbps = previous,
                    per_eye_kbps = next,
                    total_kbps = next * 2,
                    dropped = f.dropped,
                    slow_writes = f.slow_writes,
                    audio_dropped = f.audio_dropped,
                    audio_late_writes = f.audio_late_writes,
                    audio_queue_age_us = f.audio_queue_age_us,
                    "{}",
                    crate::i18n::tr(
                        "SteamVR USB bitrate reduced due to link or audio pressure",
                        "USB 链路或音频压力过高，已降低 SteamVR USB 码率"
                    )
                );
            } else {
                debug!(
                    previous_per_eye_kbps = previous,
                    per_eye_kbps = next,
                    total_kbps = next * 2,
                    dropped = f.dropped,
                    slow_writes = f.slow_writes,
                    "{}",
                    crate::i18n::tr(
                        "SteamVR USB bitrate recovered",
                        "SteamVR USB 码率已恢复"
                    )
                );
            }
        }
    }

    pub(super) fn set_auto_bitrate(&mut self, enabled: bool) {
        if self.cfg.auto_bitrate == enabled { return; }
        self.cfg.auto_bitrate = enabled;
        if let Some(abr) = &mut self.vr_abr {
            abr.control.reset_feedback();
            if !enabled {
                let channels = abr.channels.each_ref().map(|ch| ch.load(Ordering::Acquire));
                let feedback = self.sender.video_network_feedback(&channels).unwrap_or_default();
                if let Some(next) = abr.control.update_fixed(abr.initial, feedback) {
                    self.vr_hub.set_stream_bitrate(self.session_id, next);
                }
            }
        }
    }
}
