use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::Bytes;
use prost::Message;
use tokio::net::{TcpListener, TcpStream};

use pico_connect_linux::media::encoder::{CaptureSource, EncoderBackend};
use pico_connect_linux::proto::ps_rpc::package_config::PackageType;
use pico_connect_linux::proto::ps_rpc::pico_connect::{
    ApplyConnectPermissionRequest, ApplyConnectPermissionResponse, ChangeConfigEvent,
    ChangeHalfFrameRateFlagEvent, ConnectToExternalDeviceRequest, ConnectToExternalDeviceResponse,
    GetSteamVrStateRequest, GetSteamVrStateResponse, InitializeSteamVrDriverRequest,
    InitializeSteamVrDriverResponse, PchActiveEvent, PchEnableEvent, PchRequestEvent,
    PchWindowMapEvent, PicoConnectStateType, ResetConnectPermissionEvent, Resolution,
    SetDisplayResolutionRequest, SetDisplayResolutionResponse, SetStreamingSessionParamRequest,
    SetStreamingSessionParamResponse, StartDisplayDetectRequest, StartDisplayDetectResponse,
    StartDisplayStreamingRequest, StartDisplayStreamingResponse, StartSteamVrStreamingRequest,
    StartSteamVrStreamingResponse, SteamVrState, StreamingContentType,
};
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use pico_connect_linux::proto::ps_rpc::{
    AllocateSwitchChannelEvent, ChangeEyeTrackingStateEvent, ChangeFaceTrackingStateEvent,
    ClockSyncReq, ClockSyncResp, ConnectPeerServiceReq, ConnectPeerServiceResp, ConnectionType,
    ControllerButtonEvent, ControllerVibrationEvent, DeviceInfo, DevicePose, DevicePoseEvent,
    DeviceType, Direction, EventMessage, EyeGazeData2D, EyeTrackingDataEvent, EyeTrackingDataPico,
    FacialSimulationDataEvent, HandAimState, HandInteractionInputState, HandInteractionState,
    HandJointLocation, HandJointLocations, HandJointLocationsEvent, KeepAliveReq, KeepAliveResp,
    Pose, Quaternion, ServiceInfo, SideType, Vector,
};
use pico_connect_linux::proto::{controller_buttons, event_types, make_event_message};
use pico_connect_linux::rpc::wire::{
    RpcMessage, decode_rpc, encode_notify_proto, encode_request_proto, event_cmd, streaming_cmd,
};
use pico_connect_linux::runtime::{RuntimeState, TrackingControlCmd};
use pico_connect_linux::session::{PeerSession, ServerConfig};
use pico_connect_linux::transport::CHANNEL_RPC_MAIN;
use pico_connect_linux::transport::tcp::spawn_tcp_transport;
use pico_connect_linux::vr::face_tracking::FaceTrackingMode;
use pico_connect_linux::vr::session::{VrFrameSource, VrTrackingHub};

#[tokio::test]
async fn full_pico_connect_desktop_and_vr_handshake_e2e() {
    // The full scenario requires modern 10-bit, eye/face tracking and PCH.
    run_handshake("PICO Space Pro").await;
}

#[tokio::test]
async fn pico4_ultra_negotiates_fixed_aadt_starting_rate_below_target() {
    run_handshake("PICO 4 Ultra").await;
}

async fn run_handshake(device_name: &str) {
    let p4u = device_name == "PICO 4 Ultra";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let vr_hub = VrTrackingHub::new();
    let server_hub = Arc::clone(&vr_hub);
    let runtime_status = Arc::new(RwLock::new(RuntimeState::default()));
    let server_status = Arc::clone(&runtime_status);
    let (haptic_tx, haptic_rx) = tokio::sync::broadcast::channel::<ControllerVibrationEvent>(16);
    let (ctrl_tx, ctrl_rx) = tokio::sync::broadcast::channel::<TrackingControlCmd>(16);

    // Spawn server session
    tokio::spawn(async move {
        let (stream, peer) = listener.accept().await.unwrap();
        let (sender, rx) = spawn_tcp_transport(stream, peer);
        let cfg = ServerConfig {
            service_id: "test-pc-svc".into(),
            device_id: "test-pc-dev".into(),
            device_name: "Linux-Test-PC".into(),
            device_os_type: "Windows".into(),
            codec: VideoCodecType::KH265,
            encoder_backend: EncoderBackend::Software,
            capture_source: CaptureSource::TestPattern,
            desktop_fps: 30,
            desktop_bitrate_kbps: 10_000,
            vr_width: 640,
            vr_height: 640,
            vr_fps: 72,
            vr_bitrate_kbps: 500_000, // 500 Mbps (aligned up to 600 Mbps HEVC / 1000 Mbps AVC)
            bit_depth_10: true,
            asw_enabled: false,
            super_resolution: true,
            sharpen_rate: 80,
            gamma: 1.1,
            color_mode: "vivid".into(),
            pch_enabled: false,
            package_type: PackageType::KDynamicExtension,
            vr_frame_source: VrFrameSource::TestScene,
            enable_face_tracking: true,
            face_tracking_mode: FaceTrackingMode::HybridFaceAndLips,
            enable_eye_tracking: true,
            enable_hand_tracking: false,
            osc_enabled: false,
            // Never switch the developer's real default audio devices from a test.
            audio_keep_pc_output: true,
            audio_keep_pc_mic: true,
            ..ServerConfig::default()
        };
        let session = PeerSession::with_runtime(
            cfg,
            sender,
            server_hub,
            Some(server_status),
            Some(haptic_rx),
            Some(ctrl_rx),
            None,
        );
        session.run(rx, false).await;
    });

    // Connect simulated PICO XR headset
    let client_stream = TcpStream::connect(addr).await.unwrap();
    let (hmd_tx, mut hmd_rx) = spawn_tcp_transport(client_stream, addr);

    // 1. Channel 0: ConnectPeerServiceReq
    let conn_req = ConnectPeerServiceReq {
        device_info: Some(DeviceInfo {
            device_id: "test-hmd-01".into(),
            device_name: device_name.into(),
            device_os_type: "Android".into(),
            device_version: "5.12.0".into(),
        }),
        service_info: Some(ServiceInfo {
            service_id: "hmd-svc".into(),
            service_name: "PICO HMD".into(),
            service_version: "2.5.6.7".into(),
            service_type: 0,
        }),
        connection_id: "conn-1".into(),
        telemetry_trace_id: "trace-1".into(),
    };
    hmd_tx
        .send(
            CHANNEL_RPC_MAIN,
            encode_request_proto(streaming_cmd::CONNECT_PEER_SERVICE, 1, &conn_req),
        )
        .await
        .unwrap();

    // Expect ConnectPeerServiceResp + AllocateSwitchChannelEvent on Channel 0
    let mut switch_channel = None;
    let mut got_connect_resp = false;
    for _ in 0..2 {
        let pkt = tokio::time::timeout(Duration::from_secs(3), hmd_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pkt.channel, CHANNEL_RPC_MAIN);
        match decode_rpc(pkt.payload).unwrap() {
            RpcMessage::Response(resp) => {
                assert_eq!(resp.request_id, 1);
                let cr = ConnectPeerServiceResp::decode(resp.body.as_slice()).unwrap();
                assert_eq!(cr.result.unwrap().result_code, 0);
                assert_eq!(cr.device_info.unwrap().device_name, "Linux-Test-PC");
                assert_eq!(cr.service_info.unwrap().service_version, "2.5.6.7");
                got_connect_resp = true;
            }
            RpcMessage::Request(req) => {
                assert_eq!(req.cmd_id, streaming_cmd::PROCESS_SERVICE_REQUEST);
                let em = EventMessage::decode(req.body.as_slice()).unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&em.event_type),
                    event_types::ALLOCATE_SWITCH_CHANNEL
                );
                let alloc = AllocateSwitchChannelEvent::decode(em.contents.as_slice()).unwrap();
                assert_eq!(alloc.switch_type, "PICOConnect");
                switch_channel = Some(alloc.channel_id as u8);
            }
            RpcMessage::Notify { cmd_id, body } => {
                assert_eq!(cmd_id, streaming_cmd::PROCESS_SERVICE_NOTIFY);
                let em = EventMessage::decode(body.as_ref()).unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&em.event_type),
                    event_types::ALLOCATE_SWITCH_CHANNEL
                );
                let alloc = AllocateSwitchChannelEvent::decode(em.contents.as_slice()).unwrap();
                assert_eq!(alloc.switch_type, "PICOConnect");
                switch_channel = Some(alloc.channel_id as u8);
            }
            other => panic!("unexpected msg: {other:?}"),
        }
    }
    assert!(got_connect_resp);
    let sw_ch = switch_channel.expect("switch channel allocated");
    // Stage 1 (ConnectPeerService discovery standby) must NOT prematurely mark HMD as connected!
    assert!(runtime_status.read().unwrap().connected_peer.is_none());

    // 2. Channel 0: KeepAlive + ClockSync
    hmd_tx
        .send(
            CHANNEL_RPC_MAIN,
            encode_request_proto(
                streaming_cmd::KEEP_ALIVE,
                2,
                &KeepAliveReq {
                    timestamp: 123456,
                    service_id: "hmd-svc".into(),
                    connection_id: "conn-1".into(),
                    service_version: "2.5.6.7".into(),
                },
            ),
        )
        .await
        .unwrap();
    let pkt = hmd_rx.recv().await.unwrap();
    let RpcMessage::Response(resp) = decode_rpc(pkt.payload).unwrap() else {
        panic!("expected KeepAliveResp");
    };
    let ka = KeepAliveResp::decode(resp.body.as_slice()).unwrap();
    assert_eq!(ka.timestamp, 123456);

    hmd_tx
        .send(
            CHANNEL_RPC_MAIN,
            encode_request_proto(
                streaming_cmd::CLOCK_SYNC,
                3,
                &ClockSyncReq {
                    sequence: 7,
                    t1_us: 999_000,
                },
            ),
        )
        .await
        .unwrap();
    let pkt = hmd_rx.recv().await.unwrap();
    let RpcMessage::Response(resp) = decode_rpc(pkt.payload).unwrap() else {
        panic!("expected ClockSyncResp");
    };
    let cs = ClockSyncResp::decode(resp.body.as_slice()).unwrap();
    assert_eq!(cs.sequence, 7);
    assert_eq!(cs.t1_us, 999_000);
    assert!(cs.t2_us > 0 && cs.t3_us >= cs.t2_us);

    // 2b. Channel 0: HMD allocates its remote PICOConnect switch channel (1), just like live swan.
    // PC MUST reply Result("Success") AND immediately send raw ResetConnectPermissionEvent on ch 1!
    let hmd_alloc_em = make_event_message(
        event_types::ALLOCATE_SWITCH_CHANNEL,
        &AllocateSwitchChannelEvent {
            switch_type: event_types::SWITCH_TYPE_PICO_CONNECT.into(),
            channel_id: 1,
        },
    );
    hmd_tx
        .send(
            CHANNEL_RPC_MAIN,
            encode_request_proto(streaming_cmd::PROCESS_SERVICE_REQUEST, 4, &hmd_alloc_em),
        )
        .await
        .unwrap();
    let mut got_alloc_resp = false;
    let mut got_reset_perm = false;
    for _ in 0..2 {
        let pkt = tokio::time::timeout(Duration::from_secs(3), hmd_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if pkt.channel == CHANNEL_RPC_MAIN {
            let RpcMessage::Response(resp) = decode_rpc(pkt.payload).unwrap() else {
                panic!("expected AllocateSwitchChannelEvent Response");
            };
            assert_eq!(resp.request_id, 4);
            let em = EventMessage::decode(resp.body.as_slice()).unwrap();
            let res =
                pico_connect_linux::proto::ps_rpc::Result::decode(em.contents.as_slice()).unwrap();
            assert_eq!(res.result_code, 0);
            assert_eq!(res.description, "Success");
            got_alloc_resp = true;
        } else if pkt.channel == 1 {
            // Raw ps_rpc::EventMessage (NO 0x20C9 EventServer header!)
            let em = EventMessage::decode(pkt.payload.as_ref()).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&em.event_type),
                event_types::RESET_CONNECT_PERMISSION
            );
            let rcp = ResetConnectPermissionEvent::decode(em.contents.as_slice()).unwrap();
            assert_eq!(rcp.reason.unwrap().result_code, 0x1000_03FD);
            assert_eq!(
                rcp.state_type,
                PicoConnectStateType::KPicoConnectStateIdle as i32
            );
            got_reset_perm = true;
        }
    }
    assert!(got_alloc_resp && got_reset_perm);

    // 3. Switch channel (RAW EventMessage, matching SwitchConnectionManager::SendToConnection):
    // ApplyConnectPermission + ConnectToExternalDevice
    let perm_em = make_event_message(
        event_types::APPLY_CONNECT_PERMISSION_REQ,
        &ApplyConnectPermissionRequest {
            device_info: None,
            connection_type: ConnectionType::KConnectionTcp as i32,
            token: String::new(),
        },
    );
    hmd_tx
        .send(sw_ch, Bytes::from(perm_em.encode_to_vec()))
        .await
        .unwrap();
    let pkt = hmd_rx.recv().await.unwrap();
    assert_eq!(pkt.channel, 1);
    let em = EventMessage::decode(pkt.payload.as_ref()).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&em.event_type),
        event_types::APPLY_CONNECT_PERMISSION_RESP
    );
    let pr = ApplyConnectPermissionResponse::decode(em.contents.as_slice()).unwrap();
    assert_eq!(pr.result.unwrap().result_code, 0);
    assert_eq!(pr.app_info.as_ref().unwrap().app_version_code, 10);
    assert_eq!(pr.app_info.as_ref().unwrap().app_version_name, if p4u { "10.6.6" } else { pico_connect_linux::session::DEFAULT_APP_VERSION });
    assert_eq!(pr.app_info.as_ref().unwrap().platform_type, "win32");
    // Verify official wire config_json_string schema (matches Electron InitializePICOConnectInfoEvent)
    let cfg_json: serde_json::Value = serde_json::from_str(&pr.config_json_string).unwrap();
    assert_eq!(cfg_json["game"]["resolution"]["width"], 640);
    assert_eq!(cfg_json["game"]["resolution"]["height"], 640);
    assert_eq!(cfg_json["game"]["codec"], "hevc");
    assert_eq!(cfg_json["game"]["bitDepth"], if p4u { 8 } else { 10 });
    assert_eq!(cfg_json["game"]["superResolution"], true);
    assert!((cfg_json["game"]["sharpenRate"].as_f64().unwrap() - 0.80).abs() < 1e-6);
    assert_eq!(cfg_json["game"]["bitrateMbps"], 500);
    assert_eq!(cfg_json["game"]["autoBitrate"], true);
    assert_eq!(cfg_json["game"]["faceTrackingMode"], if p4u { 0 } else { 2 });
    assert_eq!(cfg_json["connect"]["autoKmReverseControl"], false);
    assert_eq!(cfg_json["audio"]["output"], "both");
    // Still in scanning/permission stage — not connected yet!
    assert!(runtime_status.read().unwrap().connected_peer.is_none());

    let conn_ext_em = make_event_message(
        event_types::CONNECT_TO_EXTERNAL_DEVICE_REQ,
        &ConnectToExternalDeviceRequest::default(),
    );
    hmd_tx
        .send(sw_ch, Bytes::from(conn_ext_em.encode_to_vec()))
        .await
        .unwrap();
    let pkt = hmd_rx.recv().await.unwrap();
    assert_eq!(pkt.channel, 1);
    let em = EventMessage::decode(pkt.payload.as_ref()).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&em.event_type),
        event_types::CONNECT_TO_EXTERNAL_DEVICE_RESP
    );
    let cer = ConnectToExternalDeviceResponse::decode(em.contents.as_slice()).unwrap();
    assert_eq!(
        cer.state_type,
        PicoConnectStateType::KPicoConnectStateConnected as i32
    );
    // Stage 2 (ConnectToExternalDeviceRequest) marks the headset as actually connected!
    assert!(runtime_status.read().unwrap().connected_peer.is_some());
    let conn_cfg: serde_json::Value = serde_json::from_str(&cer.config_json_str).unwrap();
    assert!(conn_cfg["virtualDisplays"].is_array());

    // 4. Desktop Streaming: StartDisplayDetect + StartDisplayStreaming (RAW EventMessage on switch ch)
    let det_em = make_event_message(
        event_types::START_DISPLAY_DETECT_REQ,
        &StartDisplayDetectRequest {
            request_id: "det-1".into(),
        },
    );
    hmd_tx
        .send(sw_ch, Bytes::from(det_em.encode_to_vec()))
        .await
        .unwrap();
    let pkt = hmd_rx.recv().await.unwrap();
    let em = EventMessage::decode(pkt.payload.as_ref()).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&em.event_type),
        event_types::START_DISPLAY_DETECT_RESP
    );
    let dr = StartDisplayDetectResponse::decode(em.contents.as_slice()).unwrap();
    assert!(!dr.display_infos.is_empty());

    if !p4u {
        for display in &dr.display_infos {
            let pkt = hmd_rx.recv().await.unwrap();
            assert_eq!(pkt.channel, 1);
            let em = EventMessage::decode(pkt.payload.as_ref()).unwrap();
            assert_eq!(em.event_type, event_types::PCH_WINDOW_MAP.as_bytes());
            let map = PchWindowMapEvent::decode(em.contents.as_slice()).unwrap();
            assert_eq!(map.container_id, display.display_id);
            assert_eq!(map.display_id, display.display_id);
            assert!(!map.delete);
            assert_eq!(map.desktop_origin_x, display.origin_x);
            assert_eq!(map.desktop_origin_y, display.origin_y);
            if let Some(resolution) = &display.current_resolution {
                assert_eq!(map.desktop_width, resolution.width);
                assert_eq!(map.desktop_height, resolution.height);
            }
        }

        let pkt = hmd_rx.recv().await.unwrap();
        assert_eq!(pkt.channel, 1);
        let em = EventMessage::decode(pkt.payload.as_ref()).unwrap();
        assert_eq!(em.event_type, event_types::PCH_ENABLE.as_bytes());
        assert!(
            !PchEnableEvent::decode(em.contents.as_slice())
                .unwrap()
                .enable
        );
    }

    let start_desk_em = make_event_message(
        event_types::START_DISPLAY_STREAMING_REQ,
        &StartDisplayStreamingRequest {
            request_id: "desk-1".into(),
            streaming_params: Vec::new(),
        },
    );
    hmd_tx
        .send(sw_ch, Bytes::from(start_desk_em.encode_to_vec()))
        .await
        .unwrap();

    // Expect SetStreamingSessionParamRequest (desktop) + StartDisplayStreamingResponse (RAW EventMessage)
    let mut got_desktop_param = false;
    let mut got_desktop_resp = false;
    let desk_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(got_desktop_param && got_desktop_resp) {
        let rem = desk_deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for desktop SetStreamingSessionParamRequest + response"
        );
        let pkt = tokio::time::timeout(rem, hmd_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if pkt.channel != 1 {
            continue;
        }
        let em = EventMessage::decode(pkt.payload.as_ref()).unwrap();
        match String::from_utf8_lossy(&em.event_type).as_ref() {
            event_types::SET_STREAMING_SESSION_PARAM_REQ => {
                let sp = SetStreamingSessionParamRequest::decode(em.contents.as_slice()).unwrap();
                assert_eq!(
                    sp.content_type,
                    StreamingContentType::KStreamingContentDesktop as i32
                );
                let mut param = sp.session_param.unwrap();
                assert_eq!(param.video_streams.len(), 1);
                assert_eq!(param.audio_streams.len(), 2);
                assert_eq!(param.event_streams.len(), 1);
                // Respond as the headset: only the ACK binds the desktop.
                // Mirror the bidirectional event channel for later VR/PCH checks.
                let video = param.video_streams[0].connection_config.as_mut().unwrap();
                assert_eq!(video.direction, Direction::KSend as i32);
                video.direction = Direction::KReceive as i32;
                video.channel = 90;
                for (i, audio) in param.audio_streams.iter_mut().enumerate() {
                    let cc = audio.connection_config.as_mut().unwrap();
                    cc.direction = if cc.direction == Direction::KSend as i32 {
                        Direction::KReceive as i32
                    } else {
                        Direction::KSend as i32
                    };
                    cc.channel = 91 + i as u32;
                }
                // Exercise omitted proto3 metadata only on 10.6.6 TCP. The
                // fresh stream UUID remains mandatory for correlation.
                if p4u {
                    param.session_id.clear();
                    param.video_streams[0].connection_config.as_mut().unwrap().direction = 0;
                }
                let ack = make_event_message(
                    event_types::SET_STREAMING_SESSION_PARAM_RESP,
                    &SetStreamingSessionParamResponse {
                        request_id: if p4u { Vec::new() } else { sp.request_id },
                        result: (!p4u).then(Default::default),
                        content_type: if p4u { 0 } else { sp.content_type },
                        session_param: Some(param),
                    },
                );
                hmd_tx.send(sw_ch, Bytes::from(ack.encode_to_vec())).await.unwrap();
                got_desktop_param = true;
            }
            event_types::START_DISPLAY_STREAMING_RESP => {
                let r = StartDisplayStreamingResponse::decode(em.contents.as_slice()).unwrap();
                assert_eq!(r.result.unwrap().result_code, 0);
                got_desktop_resp = true;
            }
            _ => {}
        }
    }

    // 5. VR Streaming: GetSteamVRState + InitializeSteamVRDriver + StartSteamVRStreaming
    let st_em = make_event_message(
        event_types::GET_STEAMVR_STATE_REQ,
        &GetSteamVrStateRequest {
            request_id: "vr-state".into(),
        },
    );
    hmd_tx
        .send(sw_ch, Bytes::from(st_em.encode_to_vec()))
        .await
        .unwrap();
    loop {
        let pkt = hmd_rx.recv().await.unwrap();
        if pkt.channel == 1
            && let Ok(em) = EventMessage::decode(pkt.payload.as_ref())
            && String::from_utf8_lossy(&em.event_type) == event_types::GET_STEAMVR_STATE_RESP
        {
            let sr = GetSteamVrStateResponse::decode(em.contents.as_slice()).unwrap();
            assert_eq!(sr.state, SteamVrState::KSteamVrStateInstalled as i32);
            break;
        }
    }

    let init_vr_em = make_event_message(
        event_types::INITIALIZE_STEAMVR_DRIVER_REQ,
        &InitializeSteamVrDriverRequest {
            request_id: "vr-init".into(),
            hmd_device_info: None,
            width: 1280,
            height: 1280,
            frame_rate: 90,
            half_frame_rate_flag: false,
        },
    );
    hmd_tx
        .send(sw_ch, Bytes::from(init_vr_em.encode_to_vec()))
        .await
        .unwrap();
    loop {
        let pkt = hmd_rx.recv().await.unwrap();
        if pkt.channel == 1
            && let Ok(em) = EventMessage::decode(pkt.payload.as_ref())
            && String::from_utf8_lossy(&em.event_type)
                == event_types::INITIALIZE_STEAMVR_DRIVER_RESP
        {
            let ir = InitializeSteamVrDriverResponse::decode(em.contents.as_slice()).unwrap();
            assert_eq!(ir.width, 1280);
            assert_eq!(ir.frame_rate, 90);
            break;
        }
    }

    let start_vr_em = make_event_message(
        event_types::START_STEAMVR_STREAMING_REQ,
        &StartSteamVrStreamingRequest {
            request_id: "vr-start".into(),
        },
    );
    hmd_tx
        .send(sw_ch, Bytes::from(start_vr_em.encode_to_vec()))
        .await
        .unwrap();

    let mut vr_event_channel = None;
    let expected_eye_kbps = if p4u { 60_000 } else { 250_000 };
    let mut got_vr_resp = false;
    let vr_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(vr_event_channel.is_some() && got_vr_resp) {
        let rem = vr_deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for VR SetStreamingSessionParamRequest + response"
        );
        let pkt = tokio::time::timeout(rem, hmd_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if pkt.channel != 1 {
            continue;
        }
        let em = EventMessage::decode(pkt.payload.as_ref()).unwrap();
        match String::from_utf8_lossy(&em.event_type).as_ref() {
            event_types::SET_STREAMING_SESSION_PARAM_REQ => {
                let sp = SetStreamingSessionParamRequest::decode(em.contents.as_slice()).unwrap();
                assert_eq!(
                    sp.content_type,
                    StreamingContentType::KStreamingContentSteamVrApp as i32
                );
                let param = sp.session_param.unwrap();
                assert_eq!(param.video_streams.len(), 2);
                assert_eq!(param.video_streams[0].description, b"left_eye");
                assert_eq!(param.video_streams[1].description, b"right_eye");
                for eye in &param.video_streams {
                    assert_eq!(eye.video_codec_config.as_ref().unwrap().bitrate_kbps, expected_eye_kbps);
                }
                assert_eq!(param.event_streams.len(), 1);
                vr_event_channel = Some(
                    param.event_streams[0]
                        .connection_config
                        .as_ref()
                        .unwrap()
                        .channel as u8,
                );
            }
            event_types::START_STEAMVR_STREAMING_RESP => {
                let r = StartSteamVrStreamingResponse::decode(em.contents.as_slice()).unwrap();
                assert_eq!(r.result.unwrap().result_code, 0);
                got_vr_resp = true;
            }
            _ => {}
        }
    }

    assert_eq!(vr_hub.snapshot().enc_bitrate_kbps, expected_eye_kbps as u32);
    if p4u {
        // The remainder exercises capabilities not present on this headset.
        assert_eq!(pr.app_info.unwrap().app_version_name, "10.6.6");
        return;
    }

    // 6. Send live 6DoF HMD pose + controller buttons over VR EventStream channel
    let ev_ch = vr_event_channel.unwrap();
    let pose_ev = make_event_message(
        event_types::DEVICE_POSE,
        &DevicePoseEvent {
            pose_arr: vec![DevicePose {
                device_type: DeviceType::KDeviceTypeHead as i32,
                hand_side: None,
                active: true,
                timestamp_ns: 42_000_000,
                position: Some(Vector {
                    x: 0.25,
                    y: 1.65,
                    z: -0.4,
                }),
                rotation: Some(Quaternion {
                    x: 0.0,
                    y: std::f32::consts::FRAC_1_SQRT_2,
                    z: 0.0,
                    w: std::f32::consts::FRAC_1_SQRT_2,
                }),
                linear: None,
                angular: None,
                location_flags: 0x0F,
            }],
            timestamp_ns: 42_000_000,
        },
    );
    hmd_tx
        .send(
            ev_ch,
            encode_notify_proto(event_cmd::NOTIFY_EVENT, &pose_ev),
        )
        .await
        .unwrap();

    let btn_ev = make_event_message(
        event_types::CONTROLLER_BUTTON,
        &ControllerButtonEvent {
            timestamp_ms: 1000,
            hand_side: SideType::KSideRight as i32,
            active: true,
            state: controller_buttons::AX_CLICK | controller_buttons::TRIGGER_CLICK,
            joystick_x: 0.5,
            joystick_y: -0.25,
            trigger_value: 0.95,
            grip_value: 0.1,
        },
    );
    hmd_tx
        .send(ev_ch, encode_notify_proto(event_cmd::NOTIFY_EVENT, &btn_ev))
        .await
        .unwrap();

    // 7. Send PICO Face Tracking (52 blendshapes) & Eye Tracking data over VR EventStream
    let mut weights = vec![0.0f32; 52];
    weights[7] = 0.82; // JawOpen
    weights[19] = 0.65; // MouthSmileLeft
    let face_ev = make_event_message(
        event_types::FACIAL_SIMULATION_DATA,
        &FacialSimulationDataEvent {
            timestamp_ns: 43_000_000,
            is_active: true,
            upper_face_data_valid: true,
            lower_face_data_valid: true,
            face_expression_weight: weights,
            lip_expression_data: vec![0.3; 20],
        },
    );
    hmd_tx
        .send(
            ev_ch,
            encode_notify_proto(event_cmd::NOTIFY_EVENT, &face_ev),
        )
        .await
        .unwrap();

    let eye_ev = make_event_message(
        event_types::EYE_TRACKING_DATA,
        &EyeTrackingDataEvent {
            timestamp_ns: 44_000_000,
            et_khr_available: false,
            et_khr: None,
            et_pico_available: true,
            et_pico: Some(EyeTrackingDataPico {
                left_eye_openness: 0.75,
                right_eye_openness: 0.80,
                left_eye_gaze_vector: Some(Vector {
                    x: 0.1,
                    y: 0.0,
                    z: -0.995,
                }),
                right_eye_gaze_vector: Some(Vector {
                    x: 0.1,
                    y: 0.0,
                    z: -0.995,
                }),
                ..Default::default()
            }),
            gaze_data: Some(EyeGazeData2D {
                // HMD OpenGL NDC [-1, +1] (Y-up): (-0.16, -0.16) -> UV (0.42, 0.58)
                left_eye_gaze_x: -0.16,
                left_eye_gaze_y: -0.16,
                right_eye_gaze_x: -0.12,
                right_eye_gaze_y: -0.14,
            }),
        },
    );
    hmd_tx
        .send(ev_ch, encode_notify_proto(event_cmd::NOTIFY_EVENT, &eye_ev))
        .await
        .unwrap();

    // 7b. Send PICO Hand Tracking 26-joint skeleton + Space Pro pinch/grasp state over VR EventStream
    let make_test_hand = |side: SideType, pinch_idx: f32, grasp: f32| {
        let joints: Vec<HandJointLocation> = (0..26)
            .map(|i| HandJointLocation {
                location_flags: 0x0F,
                pose: Some(Pose {
                    position: Some(Vector {
                        x: if side == SideType::KSideLeft {
                            -0.2
                        } else {
                            0.2
                        },
                        y: 1.3 + i as f32 * 0.005,
                        z: -0.35 - i as f32 * 0.004,
                    }),
                    orientation: Some(Quaternion {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    }),
                }),
                radius: 0.01,
            })
            .collect();
        HandJointLocations {
            side_type: side as i32,
            timestamp_ns: 45_000_000,
            is_active: true,
            joint_locations: joints,
            joint_velocities: Vec::new(),
            aim_state: Some(HandAimState {
                status: 0x3,
                aim_pose: Some(Pose {
                    position: Some(Vector {
                        x: 0.2,
                        y: 1.35,
                        z: -0.4,
                    }),
                    orientation: Some(Quaternion {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    }),
                }),
                pinch_strength_index: pinch_idx,
                pinch_strength_middle: 0.2,
                pinch_strength_ring: 0.0,
                pinch_strength_little: 0.0,
                click_strength: pinch_idx,
            }),
            interaction_state: Some(HandInteractionState {
                pinch: None,
                poke: None,
                aim_activate: None,
                grasp: Some(HandInteractionInputState {
                    active: true,
                    ready: true,
                    pose_valid: false,
                    value: grasp,
                    pose: None,
                }),
            }),
        }
    };
    let hand_ev = make_event_message(
        event_types::HAND_TRACKING_DATA,
        &HandJointLocationsEvent {
            hand_joints: vec![
                make_test_hand(SideType::KSideLeft, 0.15, 0.85),
                make_test_hand(SideType::KSideRight, 0.92, 0.10),
            ],
        },
    );
    hmd_tx
        .send(
            ev_ch,
            encode_notify_proto(event_cmd::NOTIFY_EVENT, &hand_ev),
        )
        .await
        .unwrap();

    // 8. Trigger live SSW (half frame rate), ChangeConfigEvent, PCH enable/active, and haptics
    ctrl_tx
        .send(TrackingControlCmd::SetHalfFrameRate(true))
        .unwrap();
    ctrl_tx
        .send(TrackingControlCmd::PushConfigJson(
            r#"{"game":{"superResolution":true,"asw":true,"autoBitrate":false}}"#.into(),
        ))
        .unwrap();
    ctrl_tx
        .send(TrackingControlCmd::SetPchEnabled(true))
        .unwrap();
    ctrl_tx
        .send(TrackingControlCmd::SetPchActive {
            active: true,
            show_cursor: true,
        })
        .unwrap();
    haptic_tx
        .send(ControllerVibrationEvent {
            side_type: SideType::KSideRight as i32,
            amplitude: 0.85,
            duration: 0.2,
            frequency: 160.0,
        })
        .unwrap();

    let mut got_ft_enable = false;
    let mut got_et_enable = false;
    let mut got_haptic = false;
    let mut got_asw = false;
    let mut got_cfg_change = false;
    let mut got_pch_enable = false;
    let mut got_pch_request = false;
    let mut got_pch_active = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !(got_ft_enable
        && got_et_enable
        && got_haptic
        && got_asw
        && got_cfg_change
        && got_pch_enable
        && got_pch_request
        && got_pch_active)
        && tokio::time::Instant::now() < deadline
    {
        if let Ok(Some(pkt)) = tokio::time::timeout(Duration::from_millis(200), hmd_rx.recv()).await
        {
            if pkt.channel != ev_ch && pkt.channel != 1 {
                continue;
            }
            let decoded_em = if pkt.channel == 1 {
                EventMessage::decode(pkt.payload.as_ref()).ok()
            } else if let Ok(RpcMessage::Notify { body, .. }) = decode_rpc(pkt.payload) {
                EventMessage::decode(body.as_ref()).ok()
            } else {
                None
            };
            if let Some(em) = decoded_em {
                match String::from_utf8_lossy(&em.event_type).as_ref() {
                    event_types::CHANGE_FACE_TRACKING_STATE => {
                        let ev =
                            ChangeFaceTrackingStateEvent::decode(em.contents.as_slice()).unwrap();
                        assert!(ev.enable_flag);
                        assert_eq!(ev.facial_simulation_mode, 2);
                        got_ft_enable = true;
                    }
                    event_types::CHANGE_EYE_TRACKING_STATE => {
                        let ev =
                            ChangeEyeTrackingStateEvent::decode(em.contents.as_slice()).unwrap();
                        assert!(ev.enable_flag);
                        got_et_enable = true;
                    }
                    event_types::CONTROLLER_VIBRATION => {
                        let ev = ControllerVibrationEvent::decode(em.contents.as_slice()).unwrap();
                        assert_eq!(ev.side_type, SideType::KSideRight as i32);
                        assert!((ev.amplitude - 0.85).abs() < 1e-4);
                        got_haptic = true;
                    }
                    event_types::CHANGE_HALF_FRAME_RATE_FLAG => {
                        let ev =
                            ChangeHalfFrameRateFlagEvent::decode(em.contents.as_slice()).unwrap();
                        assert!(ev.half_frame_rate_flag);
                        got_asw = true;
                    }
                    event_types::CHANGE_CONFIG => {
                        let ev = ChangeConfigEvent::decode(em.contents.as_slice()).unwrap();
                        assert!(ev.contents.contains("superResolution"));
                        let cfg: serde_json::Value = serde_json::from_str(&ev.contents).unwrap();
                        assert_eq!(cfg["game"]["autoBitrate"], false);
                        got_cfg_change = true;
                    }
                    event_types::PCH_ENABLE => {
                        let ev = PchEnableEvent::decode(em.contents.as_slice()).unwrap();
                        assert!(ev.enable);
                        got_pch_enable = true;
                    }
                    event_types::PCH_REQUEST => {
                        let ev = PchRequestEvent::decode(em.contents.as_slice()).unwrap();
                        assert!(ev.active);
                        got_pch_request = true;
                        // Complete the 3-way PCH handshake as HMD (PREPARE -> PCHActiveEvent)
                        let hmd_ack = make_event_message(
                            event_types::PCH_ACTIVE,
                            &PchActiveEvent {
                                active: true,
                                show_cursor: false,
                            },
                        );
                        hmd_tx
                            .send(1, Bytes::from(hmd_ack.encode_to_vec()))
                            .await
                            .unwrap();
                    }
                    event_types::PCH_ACTIVE => {
                        let ev = PchActiveEvent::decode(em.contents.as_slice()).unwrap();
                        assert!(ev.active);
                        got_pch_active = true;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(got_ft_enable, "expected ChangeFaceTrackingStateEvent");
    assert!(got_et_enable, "expected ChangeEyeTrackingStateEvent");
    assert!(got_haptic, "expected ControllerVibrationEvent");
    assert!(got_asw, "expected ChangeHalfFrameRateFlagEvent");
    assert!(got_cfg_change, "expected ChangeConfigEvent");
    assert!(got_pch_enable, "expected PCHEnableEvent");
    assert!(got_pch_request, "expected PCHRequestEvent");
    assert!(got_pch_active, "expected PCHActiveEvent");

    // Verify VrTrackingHub state updated for 6DoF, buttons, face & eye tracking
    tokio::time::sleep(Duration::from_millis(100)).await;
    let snap = vr_hub.snapshot();
    assert!(snap.hmd.active);
    assert!((snap.hmd.position[1] - 1.65).abs() < 1e-4);
    assert!((snap.hmd.orientation[1] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3);
    assert_eq!(
        snap.right_controller.state_bitmask,
        controller_buttons::AX_CLICK | controller_buttons::TRIGGER_CLICK
    );
    assert!((snap.right_controller.trigger - 0.95).abs() < 1e-4);
    assert!(snap.face.active);
    assert!((snap.face.weight(7) - 0.82).abs() < 1e-4);
    assert!((snap.face.weight(19) - 0.65).abs() < 1e-4);
    assert!(snap.eye.active);
    assert!((snap.eye.left_openness - 0.75).abs() < 1e-4);
    assert!((snap.eye.left_gaze_2d[0] - 0.42).abs() < 1e-4);
    assert!(snap.hand_tracking_active);
    assert!(snap.left_hand.active && snap.right_hand.active);
    assert_eq!(snap.left_hand.valid_joint_count(), 26);
    assert_eq!(snap.right_hand.valid_joint_count(), 26);
    assert!((snap.left_hand.grasp_value - 0.85).abs() < 1e-4);
    assert!((snap.right_hand.pinch_index - 0.92).abs() < 1e-4);
    assert!(snap.right_hand.aim_valid);

    // 10. SetDisplayResolutionRequest rejects invalid resolution and unknown display_id
    for (req_id, display_id, w, h) in [
        ("res-bad-size", "1", 100.0, 100.0),
        ("res-bad-id", "nonexistent-9999", 1280.0, 720.0),
    ] {
        let em = make_event_message(
            event_types::SET_DISPLAY_RESOLUTION_REQ,
            &SetDisplayResolutionRequest {
                request_id: req_id.into(),
                display_id: display_id.into(),
                resolution: Some(Resolution {
                    width: w,
                    height: h,
                    scale: 1.0,
                }),
            },
        );
        hmd_tx
            .send(sw_ch, Bytes::from(em.encode_to_vec()))
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut got_resp = false;
        while tokio::time::Instant::now() < deadline && !got_resp {
            if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(500), hmd_rx.recv()).await
                && msg.channel == sw_ch
                && let Ok(resp_em) = EventMessage::decode(msg.payload.as_ref())
                && String::from_utf8_lossy(&resp_em.event_type)
                    == event_types::SET_DISPLAY_RESOLUTION_RESP
            {
                let resp = SetDisplayResolutionResponse::decode(resp_em.contents.as_slice()).unwrap();
                assert_eq!(resp.request_id, req_id);
                assert_ne!(resp.result.as_ref().map(|x| x.result_code).unwrap_or(0), 0);
                got_resp = true;
            }
        }
        assert!(got_resp, "expected SetDisplayResolutionResponse for {req_id}");
    }
}

#[tokio::test]
async fn connect_20_7_5_handshake_matches_service_version() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let cfg = ServerConfig {
        device_name: "Linux-Test-PC".to_string(),
        audio_keep_pc_output: true,
        audio_keep_pc_mic: true,
        ..Default::default()
    };
    let vr_hub = VrTrackingHub::new();
    let server_hub = vr_hub.clone();
    tokio::spawn(async move {
        let (stream, peer) = listener.accept().await.unwrap();
        let (tx, rx) = spawn_tcp_transport(stream, peer);
        let session = PeerSession::new(cfg, tx, server_hub);
        session.run(rx, false).await;
    });

    let client_stream = TcpStream::connect(addr).await.unwrap();
    let (hmd_tx, mut hmd_rx) = spawn_tcp_transport(client_stream, addr);

    let conn_req = ConnectPeerServiceReq {
        device_info: Some(DeviceInfo {
            device_id: "space-pro-20-7".into(),
            device_name: "swan".into(),
            device_os_type: "Android".into(),
            device_version: "6.4.0".into(),
        }),
        service_info: Some(ServiceInfo {
            service_id: "hmd-svc".into(),
            service_name: "PICO HMD".into(),
            service_version: "2.5.7.5".into(),
            service_type: 0,
        }),
        connection_id: "conn-20-7".into(),
        telemetry_trace_id: "trace-20-7".into(),
    };
    hmd_tx
        .send(
            CHANNEL_RPC_MAIN,
            encode_request_proto(streaming_cmd::CONNECT_PEER_SERVICE, 1, &conn_req),
        )
        .await
        .unwrap();

    let mut switch_channel = None;
    let mut got_connect_resp = false;
    for _ in 0..2 {
        let pkt = tokio::time::timeout(Duration::from_secs(3), hmd_rx.recv())
            .await
            .unwrap()
            .unwrap();
        match decode_rpc(pkt.payload).unwrap() {
            RpcMessage::Response(resp) => {
                let cr = ConnectPeerServiceResp::decode(resp.body.as_slice()).unwrap();
                assert_eq!(cr.result.unwrap().result_code, 0);
                assert_eq!(cr.service_info.unwrap().service_version, "2.5.7.5");
                got_connect_resp = true;
            }
            RpcMessage::Request(req) => {
                let em = EventMessage::decode(req.body.as_slice()).unwrap();
                let alloc = AllocateSwitchChannelEvent::decode(em.contents.as_slice()).unwrap();
                switch_channel = Some(alloc.channel_id as u8);
            }
            RpcMessage::Notify { body, .. } => {
                let em = EventMessage::decode(body.as_ref()).unwrap();
                let alloc = AllocateSwitchChannelEvent::decode(em.contents.as_slice()).unwrap();
                switch_channel = Some(alloc.channel_id as u8);
            }
            other => panic!("unexpected msg: {other:?}"),
        }
    }
    assert!(got_connect_resp);
    let sw_ch = switch_channel.expect("switch channel allocated");

    let perm_em = make_event_message(
        event_types::APPLY_CONNECT_PERMISSION_REQ,
        &ApplyConnectPermissionRequest {
            device_info: None,
            connection_type: ConnectionType::KConnectionTcp as i32,
            token: String::new(),
        },
    );
    hmd_tx
        .send(sw_ch, Bytes::from(perm_em.encode_to_vec()))
        .await
        .unwrap();

    let pkt = tokio::time::timeout(Duration::from_secs(3), hmd_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let em = EventMessage::decode(pkt.payload.as_ref()).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&em.event_type),
        event_types::APPLY_CONNECT_PERMISSION_RESP
    );
    let pr = ApplyConnectPermissionResponse::decode(em.contents.as_slice()).unwrap();
    assert_eq!(pr.app_info.as_ref().unwrap().app_version_name, "20.7.5.1");
}
