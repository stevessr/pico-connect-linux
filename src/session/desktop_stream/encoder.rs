use super::super::*;

impl PeerSession {
    pub(in crate::session) fn adapt_desktop_resolution(&mut self) {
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

    pub(in crate::session) fn sync_stream_activity(&mut self) {
        self.sync_audio_activity();
    }

    pub(in crate::session) async fn resolve_desktop_stream_params(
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

    pub(in crate::session) fn resolve_display_encoder(&self, physical_output: Option<&str>) -> (EncoderBackend, Option<String>) {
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

    pub(in crate::session) fn resolve_vr_encoder(&self) -> (EncoderBackend, Option<String>) {
        if let Some(sel) = &self.cfg.vr_encoder {
            return normalize_selection(sel);
        }
        if self.cfg.encoder_routing == EncoderRouting::Nearest {
            return (EncoderBackend::Auto, None);
        }
        (self.cfg.encoder_backend, self.cfg.encoder_gpu.clone())
    }

    pub(in crate::session) fn separate_desktop_geometry_for(&self, backend: EncoderBackend, device: Option<&str>) -> bool {
        separate_desktop_geometry_for(
            &self.cfg,
            self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
            backend,
            device,
        )
    }

    pub(in crate::session) fn desktop_stream_geometry_for(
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

    pub(in crate::session) fn desktop_video_codec_for(&self, backend: EncoderBackend) -> VideoCodecType {
        desktop_video_codec_for(
            &self.cfg,
            self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
            backend,
        )
    }

    pub(in crate::session) fn desktop_qsv_10bit_for(&self, backend: EncoderBackend) -> bool {
        self.cfg.qsv_color.ten_bit(
            backend,
            self.desktop_video_codec_for(backend),
            !self.uses_legacy_protocol(),
        ) && matches!(self.cfg.capture_source, CaptureSource::Auto | CaptureSource::Screencopy)
    }

    #[cfg(test)]
    pub(in crate::session) fn desktop_qsv_10bit(&self) -> bool {
        let (backend, _) = self.resolve_display_encoder(None);
        self.desktop_qsv_10bit_for(backend)
    }

    pub(in crate::session) fn desktop_encoder_config_for(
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
            tuning: self.cfg.tuning,
        }
    }

    #[cfg(test)]
    pub(in crate::session) fn desktop_encoder_config(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> VideoEncoderConfig {
        let (backend, device) = self.resolve_display_encoder(None);
        self.desktop_encoder_config_for(width, height, fps, bitrate_kbps, backend, device)
    }

    pub(in crate::session) fn physical_display_name(&self, display_id: &str) -> Option<String> {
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
}
