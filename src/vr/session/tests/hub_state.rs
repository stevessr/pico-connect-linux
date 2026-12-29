use super::*;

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

#[test]
fn record_pose_arrival_keeps_sorted_and_deduplicates_out_of_order() {
    let hub = VrTrackingHub::new();
    let now = Instant::now();
    hub.record_pose_arrival_at(100_020_000_000, now);
    hub.record_pose_arrival_at(100_010_000_000, now);
    hub.record_pose_arrival_at(100_030_000_000, now);
    hub.record_pose_arrival_at(100_020_000_000, now);
    hub.record_pose_arrival_at(100_015_000_000, now);

    let (ts, w10, w15, w20) = {
        let q = hub.pose_arrivals.lock().unwrap();
        let ts: Vec<i64> = q.iter().map(|a| a.pose_ts_ns).collect();
        (ts, q[0].wall_ms, q[1].wall_ms, q[2].wall_ms)
    };
    assert_eq!(
        ts,
        vec![
            100_010_000_000,
            100_015_000_000,
            100_020_000_000,
            100_030_000_000
        ]
    );
    assert_eq!(hub.measure_render_time_ms(100_020_000_000, w20 + 17), 17);
    assert_eq!(hub.measure_render_time_ms(100_018_000_000, w15 + 23), 23);
    assert_eq!(hub.measure_render_time_ms(100_012_000_000, w10 + 11), 11);
}

#[test]
fn broadcast_ipc_emits_shared_newline_terminated_bytes() {
    let hub = VrTrackingHub::new();
    let mut rx1 = hub.ipc_tx.subscribe();
    let mut rx2 = hub.ipc_tx.subscribe();
    hub.broadcast_ipc();
    let b1 = rx1.try_recv().unwrap();
    let b2 = rx2.try_recv().unwrap();
    assert_eq!(b1.as_ptr(), b2.as_ptr());
    assert_eq!(b1.last(), Some(&b'\n'));
    let parsed: serde_json::Value = serde_json::from_slice(&b1[..b1.len() - 1]).unwrap();
    assert!(parsed.get("hmd").is_some());
}

#[tokio::test]
async fn broadcast_ipc_offloads_and_coalesces_on_background_task() {
    let hub = VrTrackingHub::new();
    let mut rx1 = hub.ipc_tx.subscribe();
    let mut rx2 = hub.ipc_tx.subscribe();
    hub.state.write().unwrap().hmd_battery_percent = 55;
    hub.broadcast_ipc();
    hub.state.write().unwrap().hmd_battery_percent = 77;
    hub.broadcast_ipc();
    let b1 = tokio::time::timeout(Duration::from_secs(2), rx1.recv())
        .await
        .unwrap()
        .unwrap();
    let b2 = tokio::time::timeout(Duration::from_secs(2), rx2.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b1.as_ptr(), b2.as_ptr());
    assert_eq!(b1.last(), Some(&b'\n'));
    let parsed: serde_json::Value = serde_json::from_slice(&b1[..b1.len() - 1]).unwrap();
    assert_eq!(parsed["hmd_battery_percent"], 77);
    hub.shutdown();
}
