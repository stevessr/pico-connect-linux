//! A simulated headset on loopback, with a real X11 capture and pointer.
use super::*;
use pico_connect_linux::{
    media::encoder::{CaptureSource, EncoderBackend},
    proto::{
        event_types as ev, make_event_message,
        ps_rpc::{self as rpc, pico_connect::*},
    },
    rpc::wire::{encode_request_proto, streaming_cmd},
    session::{PeerSession, ServerConfig},
    transport::{
        TransportPacket,
        tcp::{PeerSender, spawn_tcp_transport},
    },
    vr::session::VrTrackingHub,
};
use prost::Message;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::timeout,
};

struct Headset {
    tx: PeerSender,
    rx: mpsc::Receiver<TransportPacket>,
}

impl Headset {
    async fn send(&self, name: &str, body: &impl Message) -> anyhow::Result<()> {
        self.tx
            .send(1, make_event_message(name, body).encode_to_vec().into())
            .await
    }
    async fn next<M: Message + Default>(&mut self, name: &str) -> anyhow::Result<M> {
        timeout(Duration::from_secs(5), async {
            while let Some(p) = self.rx.recv().await {
                if p.channel != 1 {
                    continue;
                }
                let msg = rpc::EventMessage::decode(p.payload)?;
                if msg.event_type == b"PCHWindowMapEvent" {
                    continue;
                }
                assert_eq!(String::from_utf8_lossy(&msg.event_type), name);
                return Ok(M::decode(msg.contents.as_slice())?);
            }
            anyhow::bail!("disconnected waiting for {name}")
        })
        .await?
    }
    async fn params(&mut self, n: usize) -> anyhow::Result<rpc::SessionParam> {
        let req: SetStreamingSessionParamRequest =
            self.next(ev::SET_STREAMING_SESSION_PARAM_REQ).await?;
        let p = req.session_param.unwrap();
        assert_eq!(p.video_streams.len(), n);
        assert_eq!(p.audio_streams.len(), 2);
        assert_eq!(p.event_streams.len(), 1);
        Ok(p)
    }
}

#[tokio::test]
#[ignore = "requires disposable Xvfb and isolated PipeWire"]
async fn pico4_tcp_pause_resume_resize_and_disconnect() -> anyhow::Result<()> {
    let (x, root) = isolated_display()?;
    assert_eq!(std::env::var("PIPEWIRE_REMOTE")?, "pico-test-isolated");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let client = TcpStream::connect(addr).await?;
    let (s, peer) = listener.accept().await?;
    let (sender, rx) = spawn_tcp_transport(s, peer);
    let config = ServerConfig {
        capture_source: CaptureSource::X11,
        encoder_backend: EncoderBackend::Software,
        desktop_fps: 60,
        audio_keep_pc_output: true,
        audio_keep_pc_mic: true,
        osc_enabled: false,
        pch_enabled: false,
        ..ServerConfig::default()
    };
    let session = PeerSession::new(config, sender, VrTrackingHub::new());
    let task = tokio::spawn(session.run(rx, false));
    let (tx, rx) = spawn_tcp_transport(client, addr);
    let mut h = Headset { tx, rx };
    h.tx.send(
        0,
        encode_request_proto(
            streaming_cmd::CONNECT_PEER_SERVICE,
            1,
            &rpc::ConnectPeerServiceReq {
                device_info: Some(rpc::DeviceInfo {
                    device_id: "test".into(),
                    device_name: "PICO 4".into(),
                    ..Default::default()
                }),
                service_info: Some(rpc::ServiceInfo {
                    service_id: "test-hmd".into(),
                    ..Default::default()
                }),
                connection_id: "1".into(),
                ..Default::default()
            },
        ),
    )
    .await?;
    h.tx.send(
        0,
        encode_request_proto(
            streaming_cmd::PROCESS_SERVICE_REQUEST,
            2,
            &make_event_message(
                ev::ALLOCATE_SWITCH_CHANNEL,
                &rpc::AllocateSwitchChannelEvent {
                    switch_type: "PICOConnect".into(),
                    channel_id: 1,
                },
            ),
        ),
    )
    .await?;
    let _: ResetConnectPermissionEvent = h.next(ev::RESET_CONNECT_PERMISSION).await?;
    h.send(
        ev::APPLY_CONNECT_PERMISSION_REQ,
        &ApplyConnectPermissionRequest::default(),
    )
    .await?;
    let permit: ApplyConnectPermissionResponse = h.next(ev::APPLY_CONNECT_PERMISSION_RESP).await?;
    assert_eq!(permit.result.unwrap().result_code, 0);
    h.send(
        ev::CONNECT_TO_EXTERNAL_DEVICE_REQ,
        &ConnectToExternalDeviceRequest::default(),
    )
    .await?;
    let _: ConnectToExternalDeviceResponse = h.next(ev::CONNECT_TO_EXTERNAL_DEVICE_RESP).await?;
    h.send(
        ev::START_DISPLAY_DETECT_REQ,
        &StartDisplayDetectRequest::default(),
    )
    .await?;
    let list: StartDisplayDetectResponse = h.next(ev::START_DISPLAY_DETECT_RESP).await?;
    let display = &list.display_infos[0];
    assert_eq!(display.current_resolution.as_ref().unwrap().width, 3840.);
    let param = |w, h| DisplayStreamingParam {
        display_id: display.display_id.clone(),
        resolution: Some(Resolution {
            width: w,
            height: h,
            scale: 1.,
        }),
        frame_rate: 60000,
        bitrate_kbps: 1024,
        ..Default::default()
    };
    let mut saved = None;
    for turn in 0..3 {
        h.send(
            ev::START_DISPLAY_STREAMING_REQ,
            &StartDisplayStreamingRequest {
                request_id: turn.to_string(),
                streaming_params: vec![param(1920., 1080.)],
            },
        )
        .await?;
        let p = h.params(1).await?;
        if let Some(old) = &saved {
            assert_eq!(old, &p.session_id);
        }
        saved = Some(p.session_id.clone());
        let v = &p.video_streams[0];
        let c = v.video_codec_config.as_ref().unwrap();
        assert_eq!(
            (c.width, c.height, c.fps, c.bitrate_kbps),
            (1920, 1088, 60, 4000)
        );
        assert_eq!(v.package_config.as_ref().unwrap().packet_type, 3);
        let resp: StartDisplayStreamingResponse = h.next(ev::START_DISPLAY_STREAMING_RESP).await?;
        assert_eq!(resp.request_id, turn.to_string());
        h.send(
            ev::CHANGE_DISPLAY_STREAMING_PARAM_REQ,
            &ChangeDisplayStreamingParamRequest {
                request_id: "change".into(),
                streaming_params: vec![param(1280., 720.)],
            },
        )
        .await?;
        let changed = h.params(1).await?;
        assert_eq!(changed.session_id, p.session_id);
        assert_eq!(changed.event_streams, p.event_streams);
        assert_eq!(changed.audio_streams, p.audio_streams);
        let r: ChangeDisplayStreamingParamResponse =
            h.next(ev::CHANGE_DISPLAY_STREAMING_PARAM_RESP).await?;
        assert_eq!(
            r.streaming_params[0].resolution.as_ref().unwrap().width,
            1280.
        );
        for (action, coord) in [(0, 0.25), (2, 0.75)] {
            h.send(
                ev::MOTION_EVENT,
                &MotionEvent {
                    display_id: display.display_id.clone(),
                    action_event: action,
                    normalized_x: coord,
                    normalized_y: coord,
                    ..Default::default()
                },
            )
            .await?;
        }
        let held = || -> anyhow::Result<bool> {
            Ok(x.query_pointer(root)?
                .reply()?
                .mask
                .contains(KeyButMask::BUTTON1))
        };
        for _ in 0..100 {
            if held()? {
                break;
            }
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        assert!(held()?);
        if turn == 2 {
            break;
        }
        h.send(
            ev::STOP_DISPLAY_STREAMING_REQ,
            &StopDisplayStreamingRequest {
                request_id: "stop".into(),
                display_ids: vec![display.display_id.clone()],
                stop_all_flag: turn == 1,
            },
        )
        .await?;
        let stopped = h.params(0).await?;
        assert_eq!(stopped.session_id, p.session_id);
        let r: StopDisplayStreamingResponse = h.next(ev::STOP_DISPLAY_STREAMING_RESP).await?;
        assert_eq!(r.result.unwrap().result_code, 0);
        for _ in 0..100 {
            if !held()? {
                break;
            }
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        assert!(!held()?, "drag left pressed after display stopped");
    }
    drop(h);
    timeout(Duration::from_secs(4), task).await??;
    assert!(
        !x.query_pointer(root)?
            .reply()?
            .mask
            .contains(KeyButMask::BUTTON1)
    );
    Ok(())
}
