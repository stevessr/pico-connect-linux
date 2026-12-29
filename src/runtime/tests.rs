use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::sync::{broadcast, watch};

use crate::desktop::virtual_display::VirtualDisplayManager;
use crate::discovery::DiscoveredPeer;
use crate::session::ServerConfig;
use crate::vr::session::VrTrackingHub;

use super::*;

#[tokio::test]
async fn restart_shutdown_releases_ipc_and_bridge_before_rebinding() {
    use tokio::net::UnixStream;
    use crate::vr::steamvr_bridge::spawn_bridge_at;

    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&root).unwrap();
    let ipc = root.join("ipc");
    let bridge = root.join("bridge");
    let hub = VrTrackingHub::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..2 {
            let (stop_tx, stop) = watch::channel(false);
            let (driver_tx, mut connected) = watch::channel(false);
            let (haptic_tx, _) = broadcast::channel(1);
            let cfg = ServerConfig::default();
            let handle = RuntimeHandle {
                status: Default::default(),
                vr_hub: hub.clone(),
                vdisp_mgr: VirtualDisplayManager::new(),
                service_tasks: vec![
                    hub.spawn_ipc_server(ipc.clone(), stop.clone()),
                    spawn_bridge_at(bridge.clone(), hub.clone(), haptic_tx.clone(), driver_tx, stop),
                ],
                haptic_tx,
                tracking_cmd_tx: broadcast::channel(1).0,
                desktop_input_tx: watch::channel((None, cfg.back_button_key, None)).0,
                pch_input_tx: broadcast::channel(1).0,
                live_cfg: Arc::new(RwLock::new(cfg)),
                clipboard_tx: watch::channel(false).0,
                edge_portal: Mutex::new(None),
                stop_tx,
            };
            while !ipc.exists() || !bridge.exists() {
                tokio::task::yield_now().await;
            }
            let _json = UnixStream::connect(&ipc).await.unwrap();
            let _driver = UnixStream::connect(&bridge).await.unwrap();
            drop(connected.wait_for(|v| *v).await.unwrap());
            handle.shutdown().await.unwrap();
            assert!(!*connected.borrow());
            assert!(!ipc.exists() && !bridge.exists());
        }
    }).await.unwrap();
    hub.shutdown();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn overlapping_portal_dialogs_hold_capture_until_the_last_drop() {
    let state = Arc::new(RwLock::new(RuntimeState::default()));
    let first = PortalDialogGuard::new(Some(state.clone()));
    let second = PortalDialogGuard::new(Some(state.clone()));
    drop(first);
    assert!(state.read().unwrap().portal_dialog_active());
    drop(second);
    assert!(!state.read().unwrap().portal_dialog_active());
}

#[test]
fn discovery_keeps_coexisting_ports_merges_transports_and_expires_stale_entries() {
    let mut st = RuntimeState::default();
    let peer = |id: &str, addr: &str, method| DiscoveredPeer {
        service_id: id.to_string(),
        addr: addr.parse().unwrap(),
        method,
    };
    st.add_discovered_peer(peer("hmd_a", "192.168.1.5:34621", "udp_broadcast"));
    st.add_discovered_peer(peer("hmd_b", "192.168.1.5:40305", "mdns"));
    st.add_discovered_peer(peer("hmd_c", "192.168.1.6:40305", "mdns"));
    st.add_discovered_peer(peer("hmd_b", "192.168.1.5:40305", "udp_broadcast"));
    assert_eq!(st.discovered_peers.len(), 3);
    assert_eq!(st.discovered_peers[1].method, "udp_broadcast");
    st.wifi_links.insert(st.discovered_peers[1].addr);
    st.expire_discovery(std::time::Instant::now() + Duration::from_secs(16));
    assert_eq!(st.discovered_peers.len(), 1);
    assert_eq!(st.discovered_peers[0].addr.port(), 40305);
}

#[test]
fn add_discovered_peer_skips_state_revision_bump_when_unchanged() {
    let mut st = RuntimeState::default();
    let peer = |id: &str, method| DiscoveredPeer {
        service_id: id.to_string(),
        addr: "192.168.1.5:34621".parse().unwrap(),
        method,
    };
    let rev0 = st.state_revision;
    st.add_discovered_peer(peer("hmd_a", "udp_broadcast"));
    let rev1 = st.state_revision;
    assert_ne!(rev1, rev0);

    // Repeating an identical discovery updates `discovery_seen` without bumping `state_revision`.
    let old_seen = std::time::Instant::now() - Duration::from_secs(10);
    st.discovery_seen
        .insert("192.168.1.5:34621".parse().unwrap(), old_seen);
    st.add_discovered_peer(peer("hmd_a", "udp_broadcast"));
    assert_eq!(st.state_revision, rev1);
    assert!(st.discovery_seen[&"192.168.1.5:34621".parse().unwrap()] > old_seen);

    // Changing method or service_id bumps `state_revision`.
    st.add_discovered_peer(peer("hmd_a", "mdns"));
    let rev2 = st.state_revision;
    assert_ne!(rev2, rev1);
    st.add_discovered_peer(peer("hmd_b", "mdns"));
    assert_ne!(st.state_revision, rev2);
}

#[test]
fn network_priority_defaults_to_wired_first() {
    assert_eq!(NetworkPriority::default(), NetworkPriority::WiredFirst);
}

#[test]
fn network_priority_connection_decisions() {
    use ConnectionAction::*;
    use NetworkPriority::*;
    use TransportKind::*;

    for priority in [WiredFirst, WirelessFirst, WirelessOnly] {
        assert_eq!(decide_connection_action(priority, Some(Tcp), Tcp), Accept);
        assert!(allow_default_route_dial(priority, Some(Tcp)));
    }
    // WiredFirst: Ethernet preempts USB and Wi-Fi; equal LAN peers can coexist.
    assert_eq!(decide_connection_action(WiredFirst, None, Lan), Accept);
    for lower in [Usb, Tcp] {
        assert_eq!(decide_connection_action(WiredFirst, Some(lower), Lan), Replace);
        assert_eq!(decide_connection_action(WiredFirst, Some(Lan), lower), Reject);
    }
    assert_eq!(decide_connection_action(WiredFirst, Some(Lan), Lan), Accept);
    assert_eq!(decide_connection_action(WiredOnly, None, Lan), Reject);
    assert_eq!(decide_connection_action(WirelessOnly, None, Lan), Accept);
    assert_eq!(decide_connection_action(WirelessFirst, Some(Lan), Usb), Reject);
    assert_eq!(decide_connection_action(WiredFirst, None, Usb), Accept);
    assert_eq!(decide_connection_action(WiredFirst, None, Tcp), Accept);
    assert_eq!(decide_connection_action(WiredFirst, Some(Tcp), Usb), Replace);
    assert_eq!(decide_connection_action(WiredFirst, Some(Usb), Tcp), Reject);
    assert!(!allow_default_route_dial(WiredFirst, Some(Usb)));
    assert!(!allow_default_route_dial(WiredFirst, Some(Lan)));
    assert!(allow_default_route_dial(WiredFirst, Some(Tcp)));
    assert!(allow_default_route_dial(WiredFirst, None));

    // WirelessFirst: TCP preempts USB; USB rejected while TCP active.
    assert_eq!(decide_connection_action(WirelessFirst, Some(Usb), Tcp), Replace);
    assert_eq!(decide_connection_action(WirelessFirst, Some(Tcp), Usb), Reject);
    assert!(allow_default_route_dial(WirelessFirst, Some(Usb)));
    assert!(allow_default_route_dial(WirelessFirst, Some(Tcp)));

    // WiredOnly / WirelessOnly
    assert_eq!(decide_connection_action(WiredOnly, None, Tcp), Reject);
    assert_eq!(decide_connection_action(WiredOnly, None, Usb), Accept);
    assert!(!allow_default_route_dial(WiredOnly, None));
    assert_eq!(decide_connection_action(WirelessOnly, None, Usb), Reject);
    assert_eq!(decide_connection_action(WirelessOnly, None, Tcp), Accept);
    assert!(allow_default_route_dial(WirelessOnly, None));
}

#[test]
fn wired_first_probes_upgrade_for_active_tcp_without_fallback() {
    use NetworkPriority::*;
    use TransportKind::*;

    assert_eq!(should_dial_discovered(WiredFirst, Some(Tcp), Some(Tcp), true, 1), (true, false));
    assert_eq!(should_dial_discovered(WiredFirst, Some(Tcp), Some(Tcp), false, 1), (false, false));
    assert_eq!(should_dial_discovered(WiredFirst, Some(Lan), Some(Lan), true, 1), (false, false));
    assert_eq!(should_dial_discovered(WiredFirst, Some(Usb), Some(Usb), true, 1), (false, false));
    assert_eq!(should_dial_discovered(WirelessFirst, Some(Tcp), Some(Tcp), true, 1), (false, false));
    assert_eq!(should_dial_discovered(WiredOnly, None, None, true, 0), (false, false));
    assert_eq!(should_dial_discovered(WiredFirst, Some(Tcp), None, false, 8), (false, false));
    assert_eq!(should_dial_discovered(WiredFirst, Some(Usb), None, true, 1), (true, false));
    assert_eq!(should_dial_discovered(WiredFirst, Some(Tcp), None, true, 1), (true, true));
}
