use super::super::*;

impl PeerSession {
    pub(in crate::session) async fn answer_desktop_start(&mut self, start: DeferredStart) -> anyhow::Result<()> {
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

    pub(in crate::session) async fn start_desktop_streaming(
        &mut self,
        requested: &[DisplayStreamingParam],
    ) -> anyhow::Result<Vec<DisplayStreamingParam>> {
        self.start_desktop_with_plan(requested, None).await
    }

    pub(in crate::session) async fn start_desktop_with_plan(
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
}
