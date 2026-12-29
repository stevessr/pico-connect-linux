//! Advertise the PC service and browse both generations of PICO headset DNS-SD.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::DiscoveredPeer;
use crate::runtime::NetworkPriority;
use crate::session::ServerConfig;

pub const MDNS_SERVICE_TYPE: &str = "_picoxrss2._tcp.local.";

// NetworkDiscoveryUtil.start() in the 10.6.6 Android client uses the older name.
const LEGACY_TYPE: &str = "_picoxrss._tcp.local.";
// Keep well below RuntimeState::expire_discovery's 15 s timeout without idle 125 ms polling.
const MDNS_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

fn resolved_peers(info: &ServiceInfo, local: &str) -> Vec<DiscoveredPeer> {
    let id = info.get_fullname().split('.').next().unwrap_or_default();
    if id.is_empty()
        || id == local
        || id.starts_with("xre_")
        || info.get_port() == 0
        || (info.get_type() == LEGACY_TYPE && !id.starts_with("hmd_"))
    {
        return Vec::new();
    }
    info.get_addresses_v4()
        .into_iter()
        .map(|ip| DiscoveredPeer {
            service_id: id.to_owned(),
            addr: SocketAddr::new((*ip).into(), info.get_port()),
            method: "mdns",
        })
        .collect()
}

fn sync_mdns_interfaces(mdns: &ServiceDaemon, prev: &mut Vec<String>, priority: NetworkPriority) {
    let next = crate::transport::lan::mdns_disabled_interfaces(priority);
    if next == *prev {
        return;
    }
    for name in prev.iter().filter(|n| !next.contains(n)) {
        if let Err(e) = mdns.enable_interface(IfKind::Name(name.clone())) {
            debug!(interface = %name, err = %e, "mDNS enable_interface failed");
        }
    }
    for name in next.iter().filter(|n| !prev.contains(n)) {
        if let Err(e) = mdns.disable_interface(IfKind::Name(name.clone())) {
            debug!(interface = %name, err = %e, "mDNS disable_interface failed");
        }
    }
    debug!(?priority, disabled = ?next, "mDNS interface policy updated");
    *prev = next;
}

/// Update tracked mDNS services on a resolved record and return whether peers should be emitted
/// (either the endpoint set changed or a keepalive refresh is due before expiry).
fn record_resolved_service(
    services: &mut HashMap<String, (Vec<DiscoveredPeer>, Instant)>,
    fullname: &str,
    peers: Vec<DiscoveredPeer>,
    now: Instant,
    refresh_interval: Duration,
) -> bool {
    if peers.is_empty() {
        services.remove(fullname);
        return false;
    }
    let emit = match services.get(fullname) {
        Some((prev, last_emitted)) => {
            *prev != peers || now.saturating_duration_since(*last_emitted) >= refresh_interval
        }
        None => true,
    };
    if emit {
        services.insert(fullname.to_owned(), (peers, now));
    }
    emit
}

fn handle_service_event(
    event: ServiceEvent,
    local_service_id: &str,
    services: &mut HashMap<String, (Vec<DiscoveredPeer>, Instant)>,
    discovered_tx: &mpsc::Sender<DiscoveredPeer>,
) {
    match event {
        ServiceEvent::ServiceResolved(info) => {
            let fullname = info.get_fullname().to_owned();
            let peers = resolved_peers(&info, local_service_id);
            let now = Instant::now();
            if record_resolved_service(services, &fullname, peers, now, MDNS_REFRESH_INTERVAL)
                && let Some((stored, _)) = services.get(&fullname)
            {
                for peer in stored {
                    let _ = discovered_tx.try_send(peer.clone());
                }
            }
        }
        ServiceEvent::ServiceRemoved(_, fullname) => {
            services.remove(&fullname);
        }
        _ => {}
    }
}

/// Advertise our local TCP service and browse for PICO headsets over mDNS (cleanly shut down on stop).
pub fn spawn_mdns_discovery(
    local_service_id: String,
    tcp_service_port: u16,
    live_cfg: Arc<RwLock<ServerConfig>>,
    discovered_tx: mpsc::Sender<DiscoveredPeer>,
    mut stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let priority = live_cfg.read().unwrap().network_priority;
        if priority == NetworkPriority::WiredOnly {
            info!("mDNS discovery disabled in wired-only mode");
            return;
        }
        let local_id_setup = local_service_id.clone();
        let setup = tokio::task::spawn_blocking(move || {
            let mdns = match ServiceDaemon::new() {
                Ok(d) => d,
                Err(e) => {
                    warn!(err = %e, "{}", crate::i18n::tr("mDNS daemon failed to start (UDP broadcast still active)", "mDNS 守护进程启动失败（UDP 广播仍保持运行）"));
                    return None;
                }
            };

            let mut disabled = Vec::new();
            sync_mdns_interfaces(&mdns, &mut disabled, priority);

            let host_label = format!("{}.local.", local_id_setup.replace(['.', ' '], "-"));
            let svc_info = match ServiceInfo::new(
                MDNS_SERVICE_TYPE,
                &local_id_setup,
                &host_label,
                "",
                tcp_service_port,
                None,
            ) {
                Ok(s) => s.enable_addr_auto(),
                Err(e) => {
                    warn!(err = %e, "{}", crate::i18n::tr("mDNS ServiceInfo build failed", "构建 mDNS ServiceInfo 失败"));
                    let _ = mdns.shutdown();
                    return None;
                }
            };

            if let Err(e) = mdns.register(svc_info) {
                warn!(err = %e, "{}", crate::i18n::tr("mDNS register failed", "mDNS 注册失败"));
            } else {
                info!(
                    service_type = MDNS_SERVICE_TYPE,
                    instance = %local_id_setup,
                    port = tcp_service_port,
                    "{}",
                    crate::i18n::tr("mDNS service registered", "mDNS 服务已注册")
                );
            }

            let browse = |ty: &str| {
                mdns.browse(ty)
                    .map_err(|e| {
                        warn!(service_type = ty, err = %e, "mDNS browse failed");
                    })
                    .ok()
            };
            let rx_modern = browse(MDNS_SERVICE_TYPE);
            let rx_legacy = browse(LEGACY_TYPE);
            Some((mdns, disabled, rx_modern, rx_legacy))
        })
        .await
        .ok()
        .flatten();

        let Some((mdns, mut disabled, mut rx_modern, mut rx_legacy)) = setup else {
            return;
        };

        // mDNS can resolve only once. Keep those endpoints available for re-dial
        // until the daemon receives a goodbye or expires their DNS records.
        let mut services: HashMap<String, (Vec<DiscoveredPeer>, Instant)> = HashMap::new();
        let mut refresh_tick = tokio::time::interval(MDNS_REFRESH_INTERVAL);
        refresh_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume the immediate first tick; initial interface sync just ran above.
        refresh_tick.tick().await;

        while !*stop_rx.borrow()
            && !discovered_tx.is_closed()
            && (rx_modern.is_some() || rx_legacy.is_some())
        {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                _ = discovered_tx.closed() => {
                    break;
                }
                ev = async {
                    match rx_modern.as_ref() {
                        Some(rx) => rx.recv_async().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match ev {
                        Ok(event) => handle_service_event(event, &local_service_id, &mut services, &discovered_tx),
                        Err(_) => rx_modern = None,
                    }
                }
                ev = async {
                    match rx_legacy.as_ref() {
                        Some(rx) => rx.recv_async().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match ev {
                        Ok(event) => handle_service_event(event, &local_service_id, &mut services, &discovered_tx),
                        Err(_) => rx_legacy = None,
                    }
                }
                _ = refresh_tick.tick() => {
                    let priority = live_cfg.read().unwrap().network_priority;
                    if priority == NetworkPriority::WiredOnly {
                        break;
                    }
                    sync_mdns_interfaces(&mdns, &mut disabled, priority);
                    let now = Instant::now();
                    for (peers, last_emitted) in services.values_mut() {
                        if now.saturating_duration_since(*last_emitted) >= MDNS_REFRESH_INTERVAL {
                            for peer in peers.iter() {
                                let _ = discovered_tx.try_send(peer.clone());
                            }
                            *last_emitted = now;
                        }
                    }
                }
            }
        }
        let _ = mdns.shutdown();
        debug!(
            "{}",
            crate::i18n::tr("mDNS discovery daemon shut down", "mDNS 发现服务已停止")
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_service_deduplicates_until_change_or_refresh_due() {
        let mut services = HashMap::new();
        let t0 = Instant::now();
        let peer_a = vec![DiscoveredPeer {
            service_id: "hmd_1".into(),
            addr: "192.0.2.4:42929".parse().unwrap(),
            method: "mdns",
        }];
        let peer_b = vec![DiscoveredPeer {
            service_id: "hmd_1".into(),
            addr: "192.0.2.5:42929".parse().unwrap(),
            method: "mdns",
        }];
        assert!(record_resolved_service(&mut services, "svc", peer_a.clone(), t0, MDNS_REFRESH_INTERVAL));
        assert!(!record_resolved_service(
            &mut services,
            "svc",
            peer_a.clone(),
            t0 + Duration::from_secs(2),
            MDNS_REFRESH_INTERVAL
        ));
        assert!(record_resolved_service(
            &mut services,
            "svc",
            peer_a.clone(),
            t0 + MDNS_REFRESH_INTERVAL,
            MDNS_REFRESH_INTERVAL
        ));
        assert!(record_resolved_service(
            &mut services,
            "svc",
            peer_b,
            t0 + MDNS_REFRESH_INTERVAL + Duration::from_secs(1),
            MDNS_REFRESH_INTERVAL
        ));
        assert!(!record_resolved_service(
            &mut services,
            "svc",
            Vec::new(),
            t0 + MDNS_REFRESH_INTERVAL + Duration::from_secs(2),
            MDNS_REFRESH_INTERVAL
        ));
        assert!(!services.contains_key("svc"));
    }

    #[test]
    fn legacy_headset_preserves_the_handshake_id() {
        let info = ServiceInfo::new(
            LEGACY_TYPE,
            "hmd_example",
            "example.local.",
            "192.0.2.4",
            42929,
            None,
        )
        .unwrap();
        let peers = resolved_peers(&info, "xre_local");
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].addr, "192.0.2.4:42929".parse().unwrap());
        assert_eq!(peers[0].service_id, "hmd_example");
        assert_eq!(peers[0].method, "mdns");
        assert!(resolved_peers(&info, "hmd_example").is_empty());
        for ty in [LEGACY_TYPE, MDNS_SERVICE_TYPE] {
            let pc =
                ServiceInfo::new(ty, "xre_other", "pc.local.", "192.0.2.3", 56137, None).unwrap();
            assert!(resolved_peers(&pc, "xre_local").is_empty());
            let hmd =
                ServiceInfo::new(ty, "hmd_stock", "vr.local.", "192.0.2.4", 35619, None).unwrap();
            assert_eq!(resolved_peers(&hmd, "xre_local")[0].method, "mdns");
        }
    }
}
