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

/// Advertise our local TCP service and browse for PICO headsets over mDNS (cleanly shut down on stop).
pub fn spawn_mdns_discovery(
    local_service_id: String,
    tcp_service_port: u16,
    live_cfg: Arc<RwLock<ServerConfig>>,
    discovered_tx: mpsc::Sender<DiscoveredPeer>,
    stop_rx: watch::Receiver<bool>,
) {
    tokio::task::spawn_blocking(move || {
        let priority = live_cfg.read().unwrap().network_priority;
        if priority == NetworkPriority::WiredOnly {
            info!("mDNS discovery disabled in wired-only mode");
            return;
        }
        let mdns = match ServiceDaemon::new() {
            Ok(d) => d,
            Err(e) => {
                warn!(err = %e, "{}", crate::i18n::tr("mDNS daemon failed to start (UDP broadcast still active)", "mDNS 守护进程启动失败（UDP 广播仍保持运行）"));
                return;
            }
        };

        let mut disabled = Vec::new();
        sync_mdns_interfaces(&mdns, &mut disabled, priority);

        let host_label = format!("{}.local.", local_service_id.replace(['.', ' '], "-"));
        let svc_info = match ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &local_service_id,
            &host_label,
            "",
            tcp_service_port,
            None,
        ) {
            Ok(s) => s.enable_addr_auto(),
            Err(e) => {
                warn!(err = %e, "{}", crate::i18n::tr("mDNS ServiceInfo build failed", "构建 mDNS ServiceInfo 失败"));
                let _ = mdns.shutdown();
                return;
            }
        };

        if let Err(e) = mdns.register(svc_info) {
            warn!(err = %e, "{}", crate::i18n::tr("mDNS register failed", "mDNS 注册失败"));
        } else {
            info!(
                service_type = MDNS_SERVICE_TYPE,
                instance = %local_service_id,
                port = tcp_service_port,
                "{}",
                crate::i18n::tr("mDNS service registered", "mDNS 服务已注册")
            );
        }

        let receivers: Vec<_> = [MDNS_SERVICE_TYPE, LEGACY_TYPE]
            .into_iter()
            .filter_map(|ty| {
                mdns.browse(ty)
                    .map_err(|e| {
                        warn!(service_type = ty, err = %e, "mDNS browse failed");
                    })
                    .ok()
            })
            .collect();
        // mDNS can resolve only once. Keep those endpoints available for re-dial
        // until the daemon receives a goodbye or expires their DNS records.
        let mut services = HashMap::new();
        let mut refresh = Instant::now();
        while !*stop_rx.borrow()
            && stop_rx.has_changed().is_ok()
            && !discovered_tx.is_closed()
            && receivers.iter().any(|r| !r.is_disconnected())
        {
            for receiver in &receivers {
                match receiver.recv_timeout(Duration::from_millis(125)) {
                    Ok(ServiceEvent::ServiceResolved(info)) => {
                        let peers = resolved_peers(&info, &local_service_id);
                        for peer in &peers {
                            let _ = discovered_tx.try_send(peer.clone());
                        }
                        services.insert(info.get_fullname().to_owned(), peers);
                    }
                    Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                        services.remove(&fullname);
                    }
                    _ => {}
                }
            }
            if refresh.elapsed() >= Duration::from_secs(4) {
                let priority = live_cfg.read().unwrap().network_priority;
                if priority == NetworkPriority::WiredOnly {
                    break;
                }
                sync_mdns_interfaces(&mdns, &mut disabled, priority);
                for peer in services.values().flatten() {
                    let _ = discovered_tx.try_send(peer.clone());
                }
                refresh = Instant::now();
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
