use super::*;

impl PeerSession {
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

