//! Shared server runtime controller used by both `pico-connect-linux` CLI and `pico-connect-gui`.

mod handle;
mod server;
mod state;
mod watchers;

pub use handle::RuntimeHandle;
pub use server::{NetworkPriority, start_server_runtime};
#[cfg(test)]
pub(crate) use server::{
    ConnectionAction, TransportKind, allow_default_route_dial, decide_connection_action,
    should_dial_discovered,
};
pub use state::{
    ConnectedPeerInfo, DesktopEncoderStatus, HostTcpLinkTelemetry, PortalDialogGuard,
    RuntimeState, TrackingControlCmd, push_runtime_log,
};
#[cfg(test)]
use state::MAX_LOG_LINES;

#[cfg(test)]
mod tests;

#[cfg(test)]
#[test]
fn tracker_status_and_telemetry_are_session_local() {
    let mut state = RuntimeState::default();
    state.record_tracker_connection(17, 1);
    state.record_tracker_connection(23, 0);
    state.record_tracker_connection(17, 99);
    assert_eq!(state.motion_tracker_connections.get(&17), Some(&true));
    assert_eq!(state.motion_tracker_connections.get(&23), Some(&false));
    use crate::proto::ps_rpc::{LocateMotionTrackerData, MotionTrackerSpaceLocation};
    state.record_tracker_locations(&LocateMotionTrackerData { timestamp_ns: 1, tracker_locations: vec![
        MotionTrackerSpaceLocation { tracker_id: 17, location_flags: 3, ..Default::default() },
        MotionTrackerSpaceLocation { tracker_id: 23, location_flags: 3, ..Default::default() },
    ] });
    assert!(state.motion_tracker_locations.contains_key(&17));
    assert!(!state.motion_tracker_locations.contains_key(&23));
    state.record_tracker_connection(17, 0);
    assert!(state.motion_tracker_locations.is_empty());
    state.clear_telemetry();
    assert!(state.motion_tracker_connections.is_empty());
    assert!(state.desktop_telemetry.is_none());
    assert!(state.stream_telemetry.is_none());
}

#[cfg(test)]
#[test]
fn tracker_inventory_and_power_keys_are_session_scoped() {
    use crate::proto::ps_rpc::MotionConnectState;
    let mut state = RuntimeState::default();
    state.record_tracker_inventory(MotionConnectState {
        tracker_sum: 2, tracker_sn: vec!["A".into(), "B".into()],
    });
    assert_eq!(state.motion_tracker_inventory.as_ref().unwrap().tracker_sum, 2);
    assert!(state.motion_tracker_connections.is_empty());
    state.record_tracker_inventory(MotionConnectState {
        tracker_sum: -1, tracker_sn: vec![],
    });
    assert_eq!(state.motion_tracker_inventory.as_ref().unwrap().tracker_sum, 2);
    state.record_tracker_power_key(u64::MAX, true);
    assert!(state.motion_tracker_power_keys[&u64::MAX].1);
    state.record_tracker_connection(u64::MAX, 0);
    assert!(state.motion_tracker_power_keys.is_empty());
    state.record_tracker_power_key(u64::MAX, false);
    assert!(state.motion_tracker_power_keys.is_empty());
    state.record_tracker_power_key(2, false);
    state.clear_telemetry();
    assert!(state.motion_tracker_inventory.is_none());
    assert!(state.motion_tracker_power_keys.is_empty());
}

#[cfg(test)]
mod log_snapshot_tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn runtime_log_snapshot_is_shared_until_a_write() {
        let mut state = RuntimeState::default();
        for i in 0..MAX_LOG_LINES { state.push_log(format!("entry {i}")); }
        let snapshot = state.clone();
        assert!(Arc::ptr_eq(&state.logs, &snapshot.logs));
        state.push_log("new entry");
        assert_eq!(state.logs.len(), MAX_LOG_LINES);
        assert_eq!(snapshot.logs.len(), MAX_LOG_LINES);
        assert!(snapshot.logs.front().unwrap().ends_with("entry 0"));
        assert!(state.logs.front().unwrap().ends_with("entry 1"));
        assert!(state.logs.back().unwrap().ends_with("new entry"));
        assert!(!Arc::ptr_eq(&state.logs, &snapshot.logs));
    }
}
