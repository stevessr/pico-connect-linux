use tokio::io::AsyncReadExt;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use tokio::sync::{mpsc, watch};

use super::hub::{PoseArrival, eye_pair_ipd, normalize_ipd, rescale_eye_pair};
use super::streamer::{
    DriverOrder, EncodedStereoGate, FramePoseMeta, StereoWire, fallback_rate_due,
    package_shm_eye, package_shm_eye_slice, read_exact_into_bytes_mut, render_vr_horizon_frame,
    spawn_vr_stereo_streamer_at,
};
use super::types::now_ms;
use super::*;
use crate::media::dynamic_packet::VideoPacketFormat;
use crate::media::encoder::{VideoEncoderConfig, is_vr_keyframe_au, spawn_rate_controlled_encoder};
use crate::proto::ps_rpc::package_config::PackageType;
use crate::proto::ps_rpc::pico_connect::{DevicePoseAdjustment, DevicePoseAdjustmentEvent};
use crate::proto::ps_rpc::{
    BodyJointLocationsEvent, ControllerButtonEvent, DeviceBatteryVolumesEvent, DevicePose,
    DevicePoseEvent, DeviceTrackingOriginEvent, DeviceType, HandJointLocations,
    HandJointLocationsEvent, IpdChangedEvent, SideType, UpdateBodyTrackerStateEvent,
    UpdateLocalSpaceHeightEvent,
};
use crate::transport::tcp::PeerSender;
use crate::vr::steamvr_bridge::{
    BRIDGE_MAGIC, BRIDGE_VERSION, BridgeBodyTrackerData, BridgeHandData, BridgeTrackingPacket,
    ENCODED_MAGIC, battery_fraction,
};

#[cfg(test)]
#[test]
fn stereo_handoff_owns_both_wire_indices_even_when_driver_resets() {
    let mut wire = StereoWire::default();
    let kind = PackageType::KDynamicExtension;
    let pair = |n: u32| [1u8, 2].map(|eye| {
        let mut packet = n.to_be_bytes().to_vec();
        packet.push(eye);
        Bytes::from(packet)
    });
    let mut delivered = vec![];
    let mut enqueue = |eyes| { delivered.push(eyes); true };
    assert!(wire.submit(false, true, kind, pair(41), &mut enqueue));
    assert!(wire.submit(false, false, kind, pair(42), &mut enqueue));
    assert!(!wire.submit(true, false, kind, pair(9), &mut enqueue));
    assert!(!wire.submit(true, true, kind, pair(10), |_| false));
    assert!(wire.submit(true, true, kind, pair(11), &mut enqueue));
    assert!(!wire.submit(false, true, kind, pair(43), &mut enqueue));
    assert!(wire.submit(true, true, kind, pair(0), &mut enqueue));
    assert!(wire.submit(true, false, kind, pair(1), &mut enqueue));
    assert_eq!(delivered, (1..=5).map(pair).collect::<Vec<_>>());
    assert!(wire.submit(true, true, PackageType::KRaw, pair(99), |p| p == pair(99)));
    wire.last = u32::MAX;
    assert!(wire.submit(true, true, kind, pair(777), |p| p == pair(1)));
    let mut order = DriverOrder::default();
    assert!(order.accept(97,true));
    assert!(!order.accept(97,false));
    assert!(!order.accept(96,false));
    assert!(!order.accept(99,false));
    assert!(order.accept(0,true));
    assert!(order.accept(1,false));
}

#[cfg(test)]
#[test]
fn stereo_reconnect_only_updates_the_serial_of_dynamic_headers() {
    let hub = VrTrackingHub::new();
    for legacy_dynamic in [false,true] {
        for kind in [PackageType::KDynamic,PackageType::KDynamicExtension,PackageType::KRaw] {
            let format = VideoPacketFormat {kind,legacy_dynamic};
            let meta = FramePoseMeta {frame_index:1,pose:Default::default(),pose_ts:123,capture_ns:456,capture_ms:456,captured_at:None,gaze:[0.4,0.6]};
            let packet = package_shm_eye(format,&hub,meta,Bytes::from_static(b"raw-picture"),9);
            assert_eq!(
                package_shm_eye_slice(format, &hub, meta, b"raw-picture", 9),
                packet
            );
            let mut wire = StereoWire {direct:true,last:77};
            let mut gate = EncodedStereoGate::default();
            let mut order = DriverOrder::default();
            let channels = [4,5];
            assert!(!gate.admit(channels,channels,false));
            assert!(order.accept(1,true) && gate.admit(channels,channels,true));
            assert!(wire.submit(true,true,kind,[packet.clone(),packet.clone()],|eyes| {
                for eye in eyes {
                    if kind == PackageType::KRaw {
                        assert_eq!(eye.as_ref(),b"raw-picture");
                    } else {
                        assert_eq!(eye[..4],78u32.to_be_bytes());
                        assert_eq!(eye[4..],packet[4..]);
                    }
                }
                true
            }));
        }
    }
    hub.shutdown();
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires FFmpeg with libx265"]
async fn shm_fallback_pipeline_produces_hevc_access_units_in_wire_order() {
    let (tx, mut rx) = mpsc::channel(16);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
    let (stop, stop_rx) = watch::channel(false);
    let (lk, lkr) = mpsc::channel(1);
    let (_rk, rkr) = mpsc::channel(1);
    let fmt = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
    let cfg = VideoEncoderConfig {
        backend: crate::media::encoder::EncoderBackend::Software,
        codec: crate::proto::ps_rpc::video_codec_config::VideoCodecType::KH265,
        width: 320, height: 320, fps: 60, gop: 120, ..Default::default()
    };
    let hub = VrTrackingHub::new();

    spawn_vr_stereo_streamer(Arc::new(AtomicU8::new(5)), Arc::new(AtomicU8::new(7)),
        fmt, VrFrameSource::TestScene, cfg, hub.clone(), peer, lkr, rkr, stop_rx);
    tokio::time::timeout(Duration::from_secs(12), async {
        let mut ids = vec![];
        let mut order = vec![];
        for n in 1..=36 {
            let mut eyes = [None; 2];
            for _ in 0..2 {
                let pkt = rx.recv().await.unwrap();
                let (index, _, au) = crate::media::dynamic_packet::parse_dynamic_extension_packet(&pkt.payload).unwrap();
                let key = is_vr_keyframe_au(crate::proto::ps_rpc::video_codec_config::VideoCodecType::KH265, au);
                let eye = match pkt.channel {5=>0, 7=>1, _=>panic!("bad channel")};
                order.push((pkt.channel,index));
                eyes[eye] = Some((index, key));
            }
            assert_eq!(eyes[0], eyes[1], "unpaired at {n}: {order:?}");
            let (idx, key) = eyes[0].unwrap();
            assert_eq!(idx,n);
            if key { ids.push(n); }
            if n==18 { lk.send(()).await.unwrap(); }
        }
        assert!(ids[0] == 1 && ids.iter().any(|n| *n > 18), "missing joint recovery IDR: {ids:?}");
        assert!(order.chunks_exact(2).all(|pair| pair[0].0 == 5 && pair[1].0 == 7));
    }).await.expect("stereo fallback stalled");
    stop.send_replace(true);
    hub.shutdown();
}

#[cfg(test)]
#[test]
fn encoded_stereo_requires_a_joint_idr_after_reconnect_rebind_or_drop() {
    let mut gate = EncodedStereoGate::default();
    let a = [7, 8];
    let b = [7, 9];
    assert!(!gate.admit(a, a, false));
    assert!(gate.admit(a, a, true));
    assert!(gate.admit(a, a, false));
    assert!(!gate.admit(a, b, true));
    assert!(!gate.admit(b, b, false));
    assert!(gate.admit(b, b, true));
    assert!(!gate.admit([0, 9], [0, 9], true));
    assert!(!gate.admit(b, b, false));
    assert!(gate.admit(b, b, true));

    let now = Instant::now();
    assert!(gate.request_due(now));
    assert!(!gate.admit(b, b, false));
    assert!(!gate.request_due(now + Duration::from_millis(30)));
    assert!(gate.request_due(now + Duration::from_millis(150)));
    assert!(gate.admit(b, b, true));
    assert!(!EncodedStereoGate::default().admit(b, b, false));
}

#[cfg(test)]
#[tokio::test]
async fn direct_socket_reconnect_keeps_pair_order_and_rejects_retired_fallback() {
    use tokio::{io::AsyncWriteExt, net::UnixStream};
    async fn send(s: &mut UnixStream, index: u32, key: [bool; 2], marker: u8, count: usize) {
        for (eye, idr) in key.into_iter().take(count).enumerate() {
            let mut packet = [0u8; 106];
            let words = [ENCODED_MAGIC, eye as u32, index, 2, 320, 320, 2, u32::from(idr)];
            for (dst, word) in packet[..32].chunks_exact_mut(4).zip(words) {
                dst.copy_from_slice(&word.to_ne_bytes());
            }
            packet[104..].copy_from_slice(&[eye as u8, marker]);
            s.write_all(&packet).await.unwrap();
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vr.sock");
    let wire = Arc::new(std::sync::Mutex::new(StereoWire { direct: false, last: 40 }));
    let hub = VrTrackingHub::new();
    let (tx, mut rx) = mpsc::channel(32);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
    let (stop, stop_rx) = watch::channel(false);
    let (_lk, left) = mpsc::channel(1);
    let (_rk, right) = mpsc::channel(1);
    let fmt = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
    let cfg = VideoEncoderConfig {
        backend: crate::media::encoder::EncoderBackend::Nvenc, ..Default::default()
    };
    spawn_vr_stereo_streamer_at(
        Arc::new(AtomicU8::new(5)), Arc::new(AtomicU8::new(7)), fmt,
        VrFrameSource::SteamVrOnly, cfg, hub.clone(), peer, left, right, stop_rx,
        Some(path.clone()), wire.clone(),
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while !path.exists() { tokio::task::yield_now().await; }
        let mut s = UnixStream::connect(&path).await.unwrap();
        send(&mut s, 98, [true; 2], 1, 2).await;
        send(&mut s, 99, [false; 2], 2, 2).await;
        send(&mut s, 100, [false; 2], 3, 1).await; // EOF between eyes
        drop(s);
        let mut s = UnixStream::connect(&path).await.unwrap();
        send(&mut s, 1, [false; 2], 4, 2).await;
        send(&mut s, 2, [true, false], 5, 2).await;
        send(&mut s, 3, [true; 2], 6, 2).await;
        send(&mut s, 4, [false; 2], 7, 2).await;
        for (serial, marker) in [(41, 1), (42, 2), (43, 6), (44, 7)] {
            for (channel, eye) in [(5, 0), (7, 1)] {
                let pkt = rx.recv().await.unwrap();
                let (idx, _, au) = crate::media::dynamic_packet::parse_dynamic_extension_packet(&pkt.payload).unwrap();
                assert_eq!((pkt.channel, idx, au), (channel, serial, &[eye, marker][..]));
            }
            assert!(!wire.lock().unwrap().submit(
                false, true, PackageType::KRaw, [Bytes::new(), Bytes::new()],
                |_| panic!("retired encoder took over"),
            ));
        }
    }).await.unwrap();
    stop.send_replace(true);
    hub.stop_encoded_receiver().await.unwrap();
    hub.shutdown();
}


#[test]
fn synthetic_rgba_fully_overwrites_reused_shm_buffer() {
    let mut pooled = vec![13; 4*8*8];
    let ptr = pooled.as_ptr();
    let mut fresh = Vec::new();
    render_vr_horizon_frame(8, 8, &[0.0, 0.0, 0.0, 1.0], -0.5, 5, &mut pooled);
    render_vr_horizon_frame(8, 8, &[0.0, 0.0, 0.0, 1.0], -0.5, 5, &mut fresh);
    assert_eq!(pooled, fresh);
    assert_eq!(ptr, pooled.as_ptr());
    assert!(pooled.chunks_exact(4).all(|p| p[3] == 255));
}

use crate::proto::ps_rpc::{HandAimState, HandJointLocation, Pose, Quaternion, Vector};

#[tokio::test]
async fn restart_encoded_socket_retires_stalled_client_and_preserves_replacement() {
    use tokio::net::UnixStream;
    let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let hub = VrTrackingHub::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        let (stop, rx) = watch::channel(false);
        let (ready, bound) = tokio::sync::oneshot::channel();
        let (accepted, reading) = tokio::sync::oneshot::channel();
        hub.spawn_encoded_receiver(path.clone(), rx, move |listener| async move {
            ready.send(()).unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            accepted.send(()).unwrap();
            stream.read_exact(&mut [0; 32]).await.unwrap();
        });
        bound.await.unwrap();
        let _stalled = UnixStream::connect(&path).await.unwrap();
        reading.await.unwrap();
        // The session stop alone must end the read, even with a live sender.
        stop.send(true).unwrap();
        let receiver = hub.encoded_receiver.lock().unwrap().take().unwrap();
        receiver.task.await.unwrap();
        assert!(!path.exists());

        let (_stop, rx) = watch::channel(false);
        for _ in 0..2 {
            let (ready, bound) = tokio::sync::oneshot::channel();
            hub.spawn_encoded_receiver(path.clone(), rx.clone(), move |listener| async move {
                ready.send(()).unwrap();
                let _client = listener.accept().await.unwrap();
                std::future::pending::<()>().await;
            });
            bound.await.unwrap();
            let _client = UnixStream::connect(&path).await.unwrap();
        }
        hub.stop_encoded_receiver().await.unwrap();
        assert!(!path.exists());
    }).await.unwrap();
    hub.shutdown();
}

#[test]
fn rate_updates_cannot_revive_a_stopped_or_replaced_session() {
    let hub = VrTrackingHub::new();
    hub.claim(2);
    hub.set_stream_encoder(1, 60_000);
    hub.set_stream_bitrate(1, 10_000);
    assert_eq!(hub.snapshot().enc_bitrate_kbps, 60_000);
    hub.set_stream_encoder(0, 0);
    hub.set_stream_bitrate(2, 30_000);
    let snap = hub.snapshot();
    assert_eq!((snap.enc_codec, snap.enc_bitrate_kbps), (0, 60_000));
}

#[test]
fn ffmpeg_coalesces_rate_changes_and_recovers_slower_than_backoff() {
    assert!(!fallback_rate_due(50_000, 40_000, Duration::from_millis(999)));
    assert!(fallback_rate_due(50_000, 40_000, Duration::from_secs(1)));
    assert!(!fallback_rate_due(40_000, 50_000, Duration::from_secs(3)));
    assert!(fallback_rate_due(40_000, 50_000, Duration::from_secs(4)));
    assert!(!fallback_rate_due(40_000, 40_000, Duration::from_secs(10)));
}

#[test]
fn ipd_only_updates_both_eye_transforms_and_rejects_invalid_values(){
    let hub=VrTrackingHub::new();
    hub.on_ipd_changed(&IpdChangedEvent{ipd:68.0,..Default::default()});
    let snap=hub.snapshot();
    assert!(snap.eye_to_head_valid);
    assert!((snap.ipd-0.068).abs()<1e-6);
    assert!((snap.left_eye_pos[0]+0.034).abs()<1e-6);
    assert!((snap.right_eye_pos[0]-0.034).abs()<1e-6);
    hub.on_ipd_changed(&IpdChangedEvent{ipd:f32::NAN,..Default::default()});
    assert!((hub.snapshot().ipd-0.068).abs()<1e-6);
    assert_eq!(normalize_ipd(0.0),None);
    assert_eq!(eye_pair_ipd([0.;3],[0.;3]),None);
    assert_eq!(eye_pair_ipd([1.,0.,0.],[1.064,0.,0.]),None);
    let (l,r)=rescale_eye_pair([-0.030,0.01,0.02],[0.034,0.01,0.02],0.070);
    assert!((eye_pair_ipd(l,r).unwrap()-0.070).abs()<1e-6);
    assert!(((l[0]+r[0])*0.5-0.002).abs()<1e-6);
    assert_eq!(l[1],0.01);
}

#[test]
fn desktop_input_survives_a_stale_vr_pose_without_reviving_tracking() {
    let hub = VrTrackingHub::new();
    {
        let mut state = hub.state.write().unwrap();
        state.left_controller_pose.active = true;
        state.left_controller_pose.last_updated = Some(Instant::now() - Duration::from_secs(1));
    }
    hub.on_controller_button(&ControllerButtonEvent {
        hand_side: SideType::KSideLeft as i32,
        active: true,
        trigger_value: 0.8,
        ..Default::default()
    });
    let snap = hub.snapshot();
    assert!(!snap.left_controller_pose.active);
    assert!(snap.left_controller.active);
    assert_eq!(snap.left_controller.trigger, 0.8);
}

#[test]
fn seamless_controller_to_hand_and_back_switch() {
    let hub = VrTrackingHub::new();

    // 1. Both physical controllers active
    hub.on_device_pose(&DevicePoseEvent {
        timestamp_ns: 1,
        pose_arr: vec![
            DevicePose {
                device_type: DeviceType::KDeviceTypeHandController as i32,
                hand_side: Some(SideType::KSideLeft as i32),
                active: true,
                ..Default::default()
            },
            DevicePose {
                device_type: DeviceType::KDeviceTypeHandController as i32,
                hand_side: Some(SideType::KSideRight as i32),
                active: true,
                ..Default::default()
            },
        ],
    });
    hub.on_controller_button(&ControllerButtonEvent {
        hand_side: SideType::KSideLeft as i32,
        active: true,
        trigger_value: 0.9,
        ..Default::default()
    });
    let s1 = hub.snapshot();
    assert!(s1.left_controller_pose.active && s1.right_controller_pose.active);
    assert!((s1.left_controller.trigger - 0.9).abs() < 1e-4);

    // 2. Left controller reports active=false via button event while left bare hand arrives ->
    //    Left switches seamlessly to hand, Right stays physical controller!
    hub.on_controller_button(&ControllerButtonEvent {
        hand_side: SideType::KSideLeft as i32,
        active: false,
        trigger_value: 0.9,
        ..Default::default()
    });
    hub.on_hand_tracking(&HandJointLocationsEvent {
        hand_joints: vec![HandJointLocations {
            side_type: SideType::KSideLeft as i32,
            timestamp_ns: 2,
            is_active: true,
            joint_locations: vec![HandJointLocation {
                location_flags: 0x3,
                pose: Some(Pose {
                    position: Some(Vector {
                        x: -0.2,
                        y: 1.2,
                        z: -0.3,
                    }),
                    orientation: Some(Quaternion {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    }),
                }),
                radius: 0.01,
            }],
            joint_velocities: Vec::new(),
            aim_state: Some(HandAimState {
                status: 0x3,
                aim_pose: Some(Pose {
                    position: Some(Vector {
                        x: -0.2,
                        y: 1.2,
                        z: -0.3,
                    }),
                    orientation: Some(Quaternion {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    }),
                }),
                pinch_strength_index: 0.8,
                ..Default::default()
            }),
            interaction_state: None,
        }],
    });
    let s2 = hub.snapshot();
    assert!(!s2.left_controller_pose.active);
    assert_eq!(s2.left_controller.trigger, 0.0);
    assert!(s2.left_hand.active && s2.left_hand.aim_valid);
    assert!(s2.right_controller_pose.active);

    // 3. Simulate right controller set down on desk without active=false (stale > 500ms) ->
    //    Right controller auto-expires so bare hand can take over seamlessly!
    {
        let mut st = hub.state.write().unwrap();
        st.right_controller_pose.last_updated =
            Some(Instant::now() - Duration::from_millis(600));
        st.right_controller.trigger = 0.5;
    }
    let s3 = hub.snapshot();
    assert!(!s3.right_controller_pose.active);
    assert_eq!(s3.right_controller.trigger, 0.0);

    // 4. Pick left controller back up -> immediately switches back to physical controller
    hub.on_device_pose(&DevicePoseEvent {
        timestamp_ns: 3,
        pose_arr: vec![DevicePose {
            device_type: DeviceType::KDeviceTypeHandController as i32,
            hand_side: Some(SideType::KSideLeft as i32),
            active: true,
            ..Default::default()
        }],
    });
    let s4 = hub.snapshot();
    assert!(s4.left_controller_pose.active);
}

#[test]
fn body_tracking_origin_height_and_pose_calibration() {
    let hub = VrTrackingHub::new();

    // 1. Body tracking 24 joints
    let mut joints = Vec::with_capacity(BODY_JOINT_COUNT);
    for i in 0..BODY_JOINT_COUNT {
        joints.push(crate::proto::ps_rpc::BodyJointLocation {
            location_flags: 0x3,
            pose: Some(Pose {
                position: Some(Vector {
                    x: i as f32 * 0.01,
                    y: 1.0,
                    z: 0.0,
                }),
                orientation: Some(Quaternion {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                }),
            }),
            radius: 0.05,
        });
    }
    hub.on_body_tracking(&BodyJointLocationsEvent {
        timestamp_ns: 100,
        is_active: true,
        joint_locations: joints,
        ..Default::default()
    });
    hub.on_body_tracker_state(&UpdateBodyTrackerStateEvent {
        calibrate_flag: true,
        motion_tracker_mode: 1,
        connected_tracker_id: vec![1, 2, 3],
        connected_tracker_sn: vec!["SN1".into()],
    });

    let s1 = hub.snapshot();
    assert!(s1.body_tracking.active);
    assert!(s1.body_tracking.calibrated);
    assert_eq!(s1.body_tracking.connected_tracker_ids, vec![1, 2, 3]);
    hub.on_body_tracker_state(&UpdateBodyTrackerStateEvent {
        calibrate_flag: false, motion_tracker_mode: 2,
        connected_tracker_id: vec![3, 1, 3, 2],
        connected_tracker_sn: vec!["SN1".into()],
    });
    assert_eq!(hub.snapshot().body_tracking.connected_tracker_ids, vec![1, 2, 3]);
    hub.on_body_tracker_state(&UpdateBodyTrackerStateEvent {
        connected_tracker_id: vec![0; 65], ..Default::default()
    });
    assert_eq!(hub.snapshot().body_tracking.connected_tracker_ids, vec![1, 2, 3]);
    // Restore calibrated state for the subsequent origin/recenter assertions.
    hub.on_body_tracker_state(&UpdateBodyTrackerStateEvent {
        calibrate_flag: true, motion_tracker_mode: 1,
        connected_tracker_id: vec![1, 2, 3], connected_tracker_sn: vec!["SN1".into()],
    });
    assert!((s1.body_tracking.joints[10].pos[0] - 0.10).abs() < 1e-5);

    // 2. Tracking origin EyeLevel + LocalSpaceHeight lifts poses
    hub.on_tracking_origin(&DeviceTrackingOriginEvent {
        level: TrackingOriginLevel::EyeLevel as i32,
    });
    hub.on_local_space_height(&UpdateLocalSpaceHeightEvent { height: 1.65 });
    hub.on_device_pose(&DevicePoseEvent {
        timestamp_ns: 200,
        pose_arr: vec![DevicePose {
            device_type: DeviceType::KDeviceTypeHead as i32,
            active: true,
            position: Some(Vector {
                x: 1.0,
                y: 0.0,
                z: 2.0,
            }),
            rotation: Some(Quaternion {
                x: 0.0,
                y: std::f32::consts::FRAC_1_SQRT_2,
                z: 0.0,
                w: std::f32::consts::FRAC_1_SQRT_2,
            }),
            ..Default::default()
        }],
    });

    let s2 = hub.snapshot();
    assert_eq!(s2.tracking_origin, TrackingOriginLevel::EyeLevel);
    assert!((s2.hmd.position[1] - 1.65).abs() < 1e-4);

    // 3. Per-device pose adjustment + space recenter
    hub.on_device_pose_adjustment(&DevicePoseAdjustmentEvent {
        data_arr: vec![DevicePoseAdjustment {
            device_type: DeviceType::KDeviceTypeHead as i32,
            hand_side: None,
            x: 0.0,
            y: 0.1,
            z: 0.0,
            pitch: 0.0,
            yaw: 0.0,
            roll: 0.0,
        }],
    });
    hub.recenter_vr_space();
    let s3 = hub.snapshot();
    assert!(s3.hmd.position[0].abs() < 1e-4);
    assert!(s3.hmd.position[2].abs() < 1e-4);
    assert!((s3.hmd.position[1] - 1.75).abs() < 1e-4);

    hub.reset_space_calibration();
    let s4 = hub.snapshot();
    assert!((s4.hmd.position[0] - 1.0).abs() < 1e-4);
    assert!((s4.hmd.position[2] - 2.0).abs() < 1e-4);
}

#[cfg(test)]
#[test]
fn apk_battery_volumes_route_by_device_and_side() {
    use crate::proto::ps_rpc::DeviceBatteryVolume;
    let hub = VrTrackingHub::new();
    let entry = |device_type: DeviceType, hand_side: Option<SideType>, active: bool, battery_percent| DeviceBatteryVolume {
        device_type: device_type as i32, hand_side: hand_side.map(|v| v as i32), active, battery_percent,
    };
    hub.on_battery_volumes(&DeviceBatteryVolumesEvent { device_battery_volume: vec![
        entry(DeviceType::KDeviceTypeHandController, Some(SideType::KSideRight), true, 43),
        entry(DeviceType::KDeviceTypeHead, None, true, 87),
        entry(DeviceType::KDeviceTypeHandController, Some(SideType::KSideLeft), true, 0),
        entry(DeviceType::KDeviceTypeHandController, None, true, 99),
    ] });
    let snap = hub.snapshot();
    assert_eq!(snap.hmd_battery_percent, 87);
    assert_eq!(snap.left_controller.battery_percent, 0);
    assert_eq!(snap.right_controller.battery_percent, 43);
    hub.reset_tracking_inputs();
    assert_eq!(hub.snapshot().right_controller.battery_percent, 43);
    hub.on_battery_volumes(&DeviceBatteryVolumesEvent { device_battery_volume: vec![
        entry(DeviceType::KDeviceTypeHandController, Some(SideType::KSideRight), false, 100),
    ] });
    assert_eq!(hub.snapshot().right_controller.battery_percent, -1);
    assert_eq!(hub.snapshot().right_controller.battery_active, Some(false));
    assert_eq!(hub.snapshot().left_controller.battery_percent, 0);
    hub.reset_device_batteries();
    assert_eq!(hub.snapshot().hmd_battery_percent, -1);
    assert_eq!(hub.snapshot().left_controller.battery_active, None);
}

#[cfg(test)]
#[test]
fn explicit_motion_tracker_roles_and_stale_pose_invalidation() {
    use crate::proto::ps_rpc::{LocateMotionTrackerData, MotionTrackerSpaceLocation, Pose, Quaternion, Vector};
    let mut state = MotionTrackerSnapshot::default();
    let now = Instant::now();
    let mut loc = MotionTrackerSpaceLocation { tracker_id: 17, location_flags: 3,
        pose: Some(Pose { position: Some(Vector { x: 1., y: 2., z: 3. }), orientation: Some(Quaternion { x: 0., y: 0., z: 0., w: 1. }) }),
        ..Default::default() };
    state.assign(0, Some(17)); state.assign(2, Some(17));
    assert_eq!(state.roles[0], None); assert_eq!(state.roles[2], Some(17));
    state.update(&LocateMotionTrackerData { timestamp_ns: 1, tracker_locations: vec![loc.clone()] }, now);
    assert!(state.poses[&17].valid);
    state.expire(now + Duration::from_millis(501));
    assert!(state.poses.is_empty());
    loc.location_flags = 1;
    state.update(&LocateMotionTrackerData { timestamp_ns: 2, tracker_locations: vec![loc.clone()] }, now);
    assert!(state.poses.is_empty());
    loc.location_flags = 3;
    state.connection(17,false);
    state.update(&LocateMotionTrackerData { timestamp_ns: 3, tracker_locations: vec![loc] }, now);
    assert!(state.poses.is_empty());
}

#[cfg(test)]
#[test]
fn vr_render_time_measures_pose_arrival_to_encode_start() {
    let hub = VrTrackingHub::new();
    hub.record_pose_arrival(100_000_000_000);
    hub.record_pose_arrival(100_011_000_000);
    let (first_wall, second_wall) = {
        let q = hub.pose_arrivals.lock().unwrap();
        (q[0].wall_ms, q[1].wall_ms)
    };
    assert_eq!(
        hub.measure_render_time_ms(100_000_000_000, first_wall + 18),
        18
    );
    assert_eq!(
        hub.measure_render_time_ms(100_011_000_000, second_wall + 43),
        43
    );
    // Slightly shifted timestamp within 25 ms matches the nearest prior pose.
    assert_eq!(
        hub.measure_render_time_ms(100_015_000_000, second_wall + 19),
        19
    );
    // Missing or invalid timestamps stay at the 10.6.6 >= 1 floor.
    assert_eq!(hub.measure_render_time_ms(0, second_wall + 19), 1);
    assert_eq!(
        hub.measure_render_time_ms(50_000_000_000, second_wall + 19),
        1
    );
}

#[cfg(test)]
#[test]
fn vr_render_time_uses_greatest_prior_pose_out_of_order() {
    let hub = VrTrackingHub::new();
    let now = now_ms();
    let mono = Instant::now();
    {
        let mut q = hub.pose_arrivals.lock().unwrap();
        // Newer pose processed first, older pose second.
        q.push_back(PoseArrival {
            pose_ts_ns: 100_011_000_000,
            wall_ms: now - 10,
            monotonic: mono,
        });
        q.push_back(PoseArrival {
            pose_ts_ns: 100_000_000_000,
            wall_ms: now - 1,
            monotonic: mono,
        });
    }
    // No exact match: the greatest pose timestamp <= 100_015 is 100_011.
    assert_eq!(hub.measure_render_time_ms(100_015_000_000, now + 10), 20);
}

#[cfg(test)]
#[test]
fn vr_render_time_rejects_wall_clock_step() {
    for wall_offset_ms in [5_000i64, -5_000] {
        let hub = VrTrackingHub::new();
        let now = now_ms();
        hub.record_pose_arrival(100_000_000_000);
        hub.pose_arrivals.lock().unwrap()[0].wall_ms = now - wall_offset_ms;
        assert_eq!(hub.measure_render_time_ms(100_000_000_000, now + 10), 1);
    }
}

#[cfg(test)]
#[test]
fn battery_volumes_route_by_device_and_side() {
    use crate::proto::ps_rpc::DeviceBatteryVolume;
    let hub = VrTrackingHub::new();
    let entry =
        |device_type: DeviceType, hand_side: Option<SideType>, active: bool, battery_percent| {
            DeviceBatteryVolume {
                device_type: device_type as i32,
                hand_side: hand_side.map(|v| v as i32),
                active,
                battery_percent,
            }
        };
    assert_eq!(hub.snapshot().hmd_battery_percent, -1);
    assert_eq!(hub.snapshot().left_controller.battery_percent, -1);
    hub.on_battery_volumes(&DeviceBatteryVolumesEvent {
        device_battery_volume: vec![
            entry(
                DeviceType::KDeviceTypeHandController,
                Some(SideType::KSideRight),
                true,
                43,
            ),
            entry(DeviceType::KDeviceTypeHead, None, true, 87),
            entry(
                DeviceType::KDeviceTypeHandController,
                Some(SideType::KSideLeft),
                true,
                0,
            ),
            entry(DeviceType::KDeviceTypeHandController, None, true, 99),
        ],
    });
    let snap = hub.snapshot();
    assert_eq!(snap.hmd_battery_percent, 87);
    assert_eq!(snap.left_controller.battery_percent, 0);
    assert_eq!(snap.right_controller.battery_percent, 43);
    // A VR stop clears inputs but keeps the readings.
    hub.reset_tracking_inputs();
    assert_eq!(hub.snapshot().right_controller.battery_percent, 43);
    hub.on_battery_volumes(&DeviceBatteryVolumesEvent {
        device_battery_volume: vec![entry(
            DeviceType::KDeviceTypeHandController,
            Some(SideType::KSideRight),
            false,
            100,
        )],
    });
    assert_eq!(hub.snapshot().right_controller.battery_percent, -1);
    assert_eq!(hub.snapshot().left_controller.battery_percent, 0);
    hub.reset_device_batteries();
    assert_eq!(hub.snapshot().hmd_battery_percent, -1);
    assert_eq!(hub.snapshot().left_controller.battery_percent, -1);
}

#[test]
fn hub_ownership_survives_a_stale_session_teardown() {
    let hub = VrTrackingHub::new();
    assert!(hub.held_by(1) && hub.release(1)); // unowned: anyone may reset
    hub.claim(1);
    hub.claim(2); // a reconnect took over before session 1 finished closing
    assert!(!hub.held_by(1));
    assert!(!hub.release(1));
    assert!(hub.held_by(2));
    assert!(hub.release(2));
    assert!(hub.held_by(1));
}


/// Use a private file, not the active SteamVR session's shared-memory path.
#[tokio::test]
#[ignore = "requires FFmpeg with libx265; run explicitly in desktop CI"]
async fn shm_fallback_pipeline_produces_hevc_access_units() {
    use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
    use crate::media::encoder::EncoderBackend;
    use crate::vr::steamvr_bridge::{SteamVrShmReader, SHM_HEADER_SIZE, SHM_MAGIC};
    use std::os::unix::fs::{DirBuilderExt, FileExt};

    struct TestDir(std::path::PathBuf);
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const EYE: usize = 128;
    const WIDTH: usize = EYE * 2;
    const STRIDE: usize = WIDTH * 4;
    let dir = std::env::temp_dir().join(format!("pico-shm-test-{}", uuid::Uuid::new_v4()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let dir = TestDir(dir);
    let path = dir.0.join("vr-frames.shm");
    let mut reader = SteamVrShmReader::open_path(&path).unwrap();
    let writer = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    for (offset, value) in [
        (0, SHM_MAGIC), (4, 1), (16, WIDTH as u32), (20, EYE as u32),
        (24, STRIDE as u32), (28, 1),
    ] {
        writer.write_all_at(&value.to_ne_bytes(), offset).unwrap();
    }

    let cfg = VideoEncoderConfig {
        width: EYE as u32,
        height: EYE as u32,
        fps: 60,
        codec: VideoCodecType::KH265,
        backend: EncoderBackend::Software,
        gop: 60,
        ..Default::default()
    };
    let (stop, stop_rx) = watch::channel(false);
    let (_rate_tx, rate_rx) = watch::channel(cfg.bitrate_kbps);
    let mut eyes = std::array::from_fn::<_, 2, _>(|_| {
        let (raw, raw_rx) = mpsc::channel(2);
        let (encoded, output) = mpsc::channel(32);
        let (request, keyframes) = mpsc::channel(1);
        spawn_rate_controlled_encoder(
            cfg.clone(), "rgb0", raw_rx, encoded, keyframes, stop_rx.clone(), rate_rx.clone(),
        );
        (raw, output, request)
    });
    let mut rgba = vec![0u8; STRIDE * EYE];
    tokio::time::timeout(Duration::from_secs(12), async {
        for n in 1..=16u64 {
            for row in rgba.chunks_exact_mut(STRIDE) {
                row[..EYE * 4].fill(n as u8);
                row[EYE * 4..].fill(128 + n as u8);
            }
            writer.write_all_at(&(2 * n - 1).to_ne_bytes(), 8).unwrap();
            writer.write_all_at(&rgba, SHM_HEADER_SIZE as u64).unwrap();
            writer.write_all_at(&(2 * n).to_ne_bytes(), 8).unwrap();
            let (left, right, ..) = reader.try_read_stereo_rgba(EYE, EYE).unwrap();
            assert_eq!((left[0], right[0]), (n as u8, 128 + n as u8));
            eyes[0].0.send((left, n)).await.unwrap();
            eyes[1].0.send((right, n)).await.unwrap();
        }
        for (_, output, _) in &mut eyes {
            for n in 1..=3 {
                let (au, pose) = output.recv().await.expect("SHM encoder exited");
                assert_eq!(pose, Some(n));
                assert_eq!(is_vr_keyframe_au(VideoCodecType::KH265, &au), n == 1);
            }
        }
    }).await.expect("software SHM-to-HEVC pipeline stalled");
    stop.send_replace(true);
    for (_, output, _) in &mut eyes {
        while output.recv().await.is_some() {}
    }
}

#[tokio::test]
async fn read_exact_into_bytes_mut_handles_chunks_boundaries_and_eof() {
    use tokio::io::AsyncWriteExt;

    let (mut client, mut server) = tokio::io::duplex(32);
    let writer = tokio::spawn(async move {
        for chunk in [b"abc".as_slice(), b"defg".as_slice(), b"NEXT!".as_slice()] {
            server.write_all(chunk).await.unwrap();
            tokio::task::yield_now().await;
        }
    });

    let mut buf = BytesMut::with_capacity(11);
    buf.extend_from_slice(b"HDR:");
    read_exact_into_bytes_mut(&mut client, &mut buf, 7).await.unwrap();
    assert_eq!(&buf[..], b"HDR:abcdefg");

    let mut tail = BytesMut::with_capacity(5);
    read_exact_into_bytes_mut(&mut client, &mut tail, 5).await.unwrap();
    assert_eq!(&tail[..], b"NEXT!");

    writer.await.unwrap();

    // Unexpected EOF when fewer bytes than requested remain.
    let mut short = std::io::Cursor::new(b"xy".as_slice());
    let mut out = BytesMut::with_capacity(4);
    let err = read_exact_into_bytes_mut(&mut short, &mut out, 4)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
}

#[test]
fn build_bridge_packet_matches_snapshot_byte_for_byte() {
    let hub = VrTrackingHub::new();
    let now = Instant::now();
    let fresh = now - Duration::from_millis(50);
    let stale = now - Duration::from_millis(650);

    {
        let mut st = hub.state.write().unwrap();
        st.hmd = PoseSnapshot {
            active: true,
            timestamp_ns: 123_456_789,
            last_updated: Some(fresh),
            position: [0.2, 1.65, -0.3],
            orientation: [0.0, 0.38268343, 0.0, 0.92387953],
            linear_velocity: [0.1, 0.2, 0.3],
            linear_acceleration: [0.4, 0.5, 0.6],
            angular_velocity: [0.7, 0.8, 0.9],
            location_flags: 3,
        };
        st.hmd_adjustment = PoseAdjustment {
            x: 0.01,
            y: -0.02,
            z: 0.03,
            pitch: 1.5,
            yaw: -2.0,
            roll: 0.5,
        };
        st.left_ctrl_adjustment = PoseAdjustment {
            x: 0.02,
            y: 0.01,
            z: -0.01,
            pitch: -1.0,
            yaw: 2.0,
            roll: 0.0,
        };
        st.right_ctrl_adjustment = PoseAdjustment {
            x: -0.02,
            y: 0.03,
            z: 0.01,
            pitch: 0.5,
            yaw: -0.5,
            roll: 1.0,
        };
        st.tracking_origin = TrackingOriginLevel::EyeLevel;
        st.local_space_height = 1.5;
        st.space_calibration = SpaceCalibration {
            yaw_offset_rad: 0.7,
            pos_offset: [0.4, -0.1, 0.2],
            height_offset_m: 0.15,
        };
        st.left_controller_pose = PoseSnapshot {
            active: true,
            timestamp_ns: 111,
            last_updated: Some(fresh),
            position: [-0.2, 1.2, -0.4],
            orientation: [0.0, 0.0, 0.0, 1.0],
            linear_velocity: [1.0, 0.0, 0.0],
            linear_acceleration: [0.1, 0.0, 0.0],
            angular_velocity: [0.0, 1.0, 0.0],
            location_flags: 3,
        };
        st.left_controller = ControllerSnapshot {
            active: true,
            state_bitmask: 0x15,
            joystick_x: 0.4,
            joystick_y: -0.6,
            trigger: 0.8,
            grip: 0.3,
            battery_percent: 72,
            battery_active: Some(true),
        };
        st.right_controller_pose = PoseSnapshot {
            active: true,
            timestamp_ns: 222,
            last_updated: Some(stale),
            position: [0.3, 1.1, -0.5],
            orientation: [0.0, 0.0, 0.0, 1.0],
            linear_velocity: [0.0, 2.0, 0.0],
            linear_acceleration: [0.0, 0.2, 0.0],
            angular_velocity: [0.0, 0.0, 1.0],
            location_flags: 3,
        };
        st.right_controller = ControllerSnapshot {
            active: true,
            state_bitmask: 0xFF,
            joystick_x: 0.9,
            joystick_y: 0.9,
            trigger: 1.0,
            grip: 1.0,
            battery_percent: -1,
            battery_active: Some(false),
        };
        st.hmd_battery_percent = 85;
        st.eye.active = true;
        st.eye.left_gaze_2d = [0.42, 0.55];
        st.eye.right_gaze_2d = [0.58, 0.54];
        st.eye.left_gaze_dir = [0.1, -0.05, -0.99];
        st.eye.right_gaze_dir = [0.1, -0.05, -0.99];

        st.left_hand.active = true;
        st.left_hand.last_updated = Some(fresh);
        st.left_hand.aim_valid = true;
        st.left_hand.menu_pressed = true;
        st.left_hand.aim_pos = [-0.15, 1.3, -0.35];
        st.left_hand.aim_rot = [0.0, 0.0, 0.0, 1.0];
        st.left_hand.pinch_index = 0.75;
        st.left_hand.joints[0] = HandJointPose {
            valid: true,
            pos: [-0.1, 1.2, -0.3],
            rot: [0.0, 0.0, 0.0, 1.0],
            radius: 0.01,
        };
        st.left_hand.joints[5] = HandJointPose {
            valid: true,
            pos: [-0.12, 1.25, -0.32],
            rot: [0.0, 0.70710677, 0.0, 0.70710677],
            radius: 0.008,
        };

        st.right_hand.active = true;
        st.right_hand.last_updated = Some(stale);
        st.right_hand.aim_valid = true;
        st.right_hand.aim_pos = [0.15, 1.3, -0.35];
        st.right_hand.joints[0].valid = true;

        st.body_tracking.active = true;
        st.body_tracking.last_updated = Some(fresh);
        st.body_tracking.enabled_tracker_mask = 0xFD;
        st.body_tracking.joints[BODY_TRACKER_JOINTS[0]] = BodyJointSnapshot {
            valid: true,
            pos: [0.0, 1.0, 0.0],
            rot: [0.0, 0.0, 0.0, 1.0],
            lin_vel: [0.1, 0.0, 0.0],
            ang_vel: [0.0, 0.1, 0.0],
        };
        st.body_tracking.joints[BODY_TRACKER_JOINTS[2]] = BodyJointSnapshot {
            valid: true,
            pos: [-0.1, 0.1, 0.0],
            rot: [0.0, 0.0, 0.0, 1.0],
            lin_vel: [0.0, 0.2, 0.0],
            ang_vel: [0.0, 0.0, 0.2],
        };
        st.motion_trackers.roles[3] = Some(10);
        st.motion_trackers.roles[4] = Some(11);
        st.motion_trackers.poses.insert(
            10,
            BodyJointSnapshot {
                valid: true,
                pos: [0.1, 0.1, 0.05],
                rot: [0.0, 0.0, 0.0, 1.0],
                lin_vel: [0.0, 0.0, 0.3],
                ang_vel: [0.3, 0.0, 0.0],
            },
        );
        st.motion_trackers.updated.insert(10, fresh);
        st.motion_trackers.poses.insert(
            11,
            BodyJointSnapshot {
                valid: true,
                pos: [-0.1, 0.5, 0.05],
                rot: [0.0, 0.0, 0.0, 1.0],
                lin_vel: [0.0, 0.0, 0.0],
                ang_vel: [0.0, 0.0, 0.0],
            },
        );
        st.motion_trackers.updated.insert(11, stale);
    }

    let check_at = |t: Instant| {
        let snap = hub.snapshot_at(t);
        let model = hub.controller_model();
        let (mut left_pos, mut left_rot) = (
            snap.left_controller_pose.position,
            snap.left_controller_pose.orientation,
        );
        let (mut right_pos, mut right_rot) = (
            snap.right_controller_pose.position,
            snap.right_controller_pose.orientation,
        );
        crate::vr::controller_offset::apply(&model.offset(true), &mut left_pos, &mut left_rot);
        crate::vr::controller_offset::apply(&model.offset(false), &mut right_pos, &mut right_rot);
        let steamvr_gaze = snap.eye.steamvr_gaze_dir();
        let expected = BridgeTrackingPacket {
            magic: BRIDGE_MAGIC,
            version: BRIDGE_VERSION,
            timestamp_ns: snap.hmd.timestamp_ns,
            hmd_active: u32::from(snap.hmd.active),
            hmd_pos: snap.hmd.position,
            hmd_rot: snap.hmd.orientation,
            hmd_lin_vel: snap.hmd.linear_velocity,
            hmd_ang_vel: snap.hmd.angular_velocity,
            ipd: snap.ipd,
            refresh_rate: snap.refresh_rate.clamp(30.0, 144.0),
            eye_width: snap.render_eye_width.clamp(320, 8192) & !1,
            eye_height: snap.render_eye_height.clamp(320, 8192) & !1,
            dp_mode: snap.dp_mode,
            dp_rotation: snap.dp_rotation,
            enc_codec: snap.enc_codec,
            enc_bitrate_kbps: snap.enc_bitrate_kbps,
            enc_force_idr_seq: snap.enc_force_idr_seq,
            enc_aadt_mode: snap.enc_aadt_mode,
            dp_relink_seq: snap.dp_relink_seq,
            left_gaze: snap.eye.left_gaze_2d,
            right_gaze: snap.eye.right_gaze_2d,
            left_fov: [
                snap.left_fov.left,
                snap.left_fov.right,
                snap.left_fov.up,
                snap.left_fov.down,
            ],
            right_fov: [
                snap.right_fov.left,
                snap.right_fov.right,
                snap.right_fov.up,
                snap.right_fov.down,
            ],
            left_active: u32::from(snap.left_controller_pose.active),
            left_pos,
            left_rot,
            left_lin_vel: snap.left_controller_pose.linear_velocity,
            left_ang_vel: snap.left_controller_pose.angular_velocity,
            left_buttons: snap.left_controller.state_bitmask,
            left_joy_x: snap.left_controller.joystick_x,
            left_joy_y: snap.left_controller.joystick_y,
            left_trigger: snap.left_controller.trigger,
            left_grip: snap.left_controller.grip,
            right_active: u32::from(snap.right_controller_pose.active),
            right_pos,
            right_rot,
            right_lin_vel: snap.right_controller_pose.linear_velocity,
            right_ang_vel: snap.right_controller_pose.angular_velocity,
            right_buttons: snap.right_controller.state_bitmask,
            right_joy_x: snap.right_controller.joystick_x,
            right_joy_y: snap.right_controller.joystick_y,
            right_trigger: snap.right_controller.trigger,
            right_grip: snap.right_controller.grip,
            left_hand: BridgeHandData::from(&snap.left_hand),
            right_hand: BridgeHandData::from(&snap.right_hand),
            eye_to_head_valid: u32::from(snap.eye_to_head_valid),
            eye_to_head_pad: 0,
            left_eye_pos: snap.left_eye_pos,
            left_eye_rot: snap.left_eye_rot,
            right_eye_pos: snap.right_eye_pos,
            right_eye_rot: snap.right_eye_rot,
            tracking_origin: snap.tracking_origin as u32,
            local_space_height: snap.local_space_height,
            hmd_battery: battery_fraction(snap.hmd_battery_percent),
            left_battery: battery_fraction(snap.left_controller.battery_percent),
            right_battery: battery_fraction(snap.right_controller.battery_percent),
            left_lin_acc: snap.left_controller_pose.linear_acceleration,
            right_lin_acc: snap.right_controller_pose.linear_acceleration,
            gaze_valid: u32::from(steamvr_gaze.is_some()),
            gaze_dir: steamvr_gaze.unwrap_or([0.0, 0.0, -1.0]),
            body_trackers: std::array::from_fn(|slot| {
                let j_idx = BODY_TRACKER_JOINTS[slot];
                let enabled = (snap.body_tracking.enabled_tracker_mask & (1u32 << slot)) != 0;
                let mapped = snap.motion_trackers.roles[slot];
                let j = if let Some(id) = mapped {
                    snap.motion_trackers
                        .poses
                        .get(&id)
                        .copied()
                        .unwrap_or_default()
                } else {
                    snap.body_tracking.joints[j_idx]
                };
                let active = enabled && j.valid && (mapped.is_some() || snap.body_tracking.active);
                BridgeBodyTrackerData {
                    active: u32::from(active),
                    joint_type: j_idx as u32,
                    pos: j.pos,
                    rot: j.rot,
                    lin_vel: j.lin_vel,
                    ang_vel: j.ang_vel,
                    pad: 0,
                }
            }),
        };
        let actual = hub.build_bridge_packet_at(t);
        let to_bytes = |p: &BridgeTrackingPacket| unsafe {
            std::slice::from_raw_parts(
                (p as *const BridgeTrackingPacket).cast::<u8>(),
                std::mem::size_of::<BridgeTrackingPacket>(),
            )
        };
        assert_eq!(to_bytes(&actual), to_bytes(&expected));
    };

    check_at(now);

    // Also verify stale body tracking expiry matches snapshot_at().
    hub.state.write().unwrap().body_tracking.last_updated = Some(stale);
    check_at(now);

    // And verify body_tracking with active=true, last_updated=None does NOT expire.
    hub.state.write().unwrap().body_tracking.last_updated = None;
    check_at(now);
}
