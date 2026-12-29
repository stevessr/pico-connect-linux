use super::*;

impl PeerSession {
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
        let official_ref_total_kbps = match vr_codec {
            VideoCodecType::KH264 => 1_000_000u32,
            _ => 600_000u32,
        };
        if fixed_aadt_only && per_eye_ceiling.saturating_mul(2) > official_ref_total_kbps {
            let cap_mbps = per_eye_ceiling.saturating_mul(2) / 1_000;
            let ref_mbps = official_ref_total_kbps / 1_000;
            warn!(
                codec = ?vr_codec,
                cap_kbps = per_eye_ceiling.saturating_mul(2),
                ref_kbps = official_ref_total_kbps,
                "{}",
                crate::tr_fmt!(
                    "PICO 4 Ultra VR bitrate ceiling {cap_mbps} Mbps exceeds official {ref_mbps} Mbps reference for {vr_codec:?}; high decode latency, rwnd stalls, and queue overflows are likely",
                    "PICO 4 Ultra VR 码率上限 {cap_mbps} Mbps 超过官方 {vr_codec:?} 参考上限 {ref_mbps} Mbps；可能导致高解码延迟、接收窗口阻塞和视频队列溢出"
                )
            );
            push_runtime_log(
                &self.status,
                crate::tr_fmt!(
                    "Warning: VR bitrate ceiling {cap_mbps} Mbps exceeds {ref_mbps} Mbps reference for {vr_codec:?}; consider lowering to 200-350 Mbps",
                    "警告：VR 码率上限 {cap_mbps} Mbps 超过 {vr_codec:?} 参考上限 {ref_mbps} Mbps，建议降到 200-350 Mbps"
                ),
            );
        }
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
            tuning: self.cfg.tuning,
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
