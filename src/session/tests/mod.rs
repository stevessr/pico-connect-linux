use super::*;

mod desktop_negotiation;
mod desktop_wire;
mod media_and_input;
mod pch;
mod protocol_and_stats;
mod vr_and_routing;

async fn loopback_stereo() -> (PeerSession, tokio::net::TcpStream, mpsc::Receiver<TransportPacket>) {
    use tokio::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (stream, addr) = listener.accept().await.unwrap();
    let (sender, rx) = crate::transport::tcp::spawn_tcp_transport(stream, addr);
    let hub = VrTrackingHub::new();
    let mut session = PeerSession::new(ServerConfig::default(), sender, hub.clone());
    hub.claim(session.session_id);
    hub.set_stream_encoder(2, 60_000);
    session.vr_abr = Some(VrBitrate {
        control: AdaptiveBitrate::stereo(60_000, 100_000),
        initial: 60_000,
        channels: [Arc::new(AtomicU8::new(7)), Arc::new(AtomicU8::new(8))],
        bound: [0; 2],
    });
    session.adapt_vr_bitrate();
    (session, client, rx)
}

fn desktop_ack(s: &PeerSession) -> SetStreamingSessionParamResponse {
    let plan = s.pending_desktop.as_ref().unwrap();
    let mut sp = plan.proposal.clone();
    for (i, stream) in sp.video_streams.iter_mut().enumerate() {
        let cc = stream.connection_config.as_mut().unwrap();
        cc.direction = Direction::KReceive as i32;
        cc.channel = s.video_tx_channels.get(&stream.stream_id)
            .map_or(20 + i as u32, |(ch, _)| ch.load(Ordering::Relaxed) as u32);
    }
    for (i, stream) in sp.audio_streams.iter_mut().enumerate() {
        if let Some(cc) = &mut stream.connection_config {
            cc.channel = 50 + i as u32;
            cc.direction = if cc.direction == Direction::KSend as i32 {
                Direction::KReceive as i32
            } else { Direction::KSend as i32 };
        }
    }
    sp.audio_streams.retain(|a| a.connection_config.is_some());
    sp.event_streams[0].connection_config.as_mut().unwrap().channel = 60;
    SetStreamingSessionParamResponse {
        request_id: plan.request_id.clone(),
        result: ok_result(),
        session_param: Some(sp),
        content_type: StreamingContentType::KStreamingContentDesktop as i32,
    }
}

async fn deliver_ack(s: &mut PeerSession, ack: &SetStreamingSessionParamResponse) {
    let kind = event_types::SET_STREAMING_SESSION_PARAM_RESP;
    s.dispatch_switch_event(kind, &make_event_message(kind, ack), None, 1).await.unwrap();
}

async fn start_burst(s: &mut PeerSession) {
    s.cfg.app_version_name = Some("10.6.6".into());
    s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
    s.cfg.encoder_backend = EncoderBackend::Software;
    s.cfg.codec = VideoCodecType::KH264;
    s.cfg.package_type = PackageType::KDynamic;
    s.remote_switch_channel = Some(1);
    s.app_connected = true;
    s.active_audio_streams.push(Default::default());
    let kind = event_types::START_DISPLAY_STREAMING_REQ;
    for (id, w, h, fps, rate) in [
        ("3", 1728., 1080., 60, 9216), ("1", 900., 1440., 30, 3200), ("2", 1728., 1080., 30, 4608),
    ] {
        if id == "1" { tokio::time::sleep(Duration::from_millis(300)).await; }
        s.displays.push(DisplayInfo {
            display_id: id.into(), display_name: format!("DP-{id}"), connected: true,
            display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
        });
        let start = StartDisplayStreamingRequest {
            request_id: id.into(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: id.into(), bitrate_kbps: rate, frame_rate: fps,
                resolution: Some(Resolution { width: w, height: h, scale: 1.0 }),
                ..Default::default()
            }],
        };
        s.handle_pico_connect_event(make_event_message(kind, &start), None, 1).await.unwrap();
    }
    assert_eq!(s.pending_desktop.as_ref().unwrap().queued.len(), 2);
    assert!(s.active_desktop.is_empty());
}

fn compact_reply(s: &PeerSession, channel: u32) -> SetStreamingSessionParamResponse {
    let mut ack = desktop_ack(s);
    ack.request_id.clear();
    ack.content_type = 0;
    ack.result = None;
    let sp = ack.session_param.as_mut().unwrap();
    sp.session_id.clear();
    sp.video_streams.retain(|v| !s.video_tx_channels.contains_key(&v.stream_id));
    assert_eq!(sp.video_streams.len(), 1);
    let cc = sp.video_streams[0].connection_config.as_mut().unwrap();
    cc.direction = 0;
    cc.channel = channel;
    sp.event_streams.clear();
    ack
}
