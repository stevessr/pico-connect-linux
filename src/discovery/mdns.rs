//! mDNS / DNS-SD discovery matching `ps_service::DnssdServiceMac` (`_picoxrss2._tcp`).

use std::net::SocketAddr;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::DiscoveredPeer;

pub const MDNS_SERVICE_TYPE: &str = "_picoxrss2._tcp.local.";

/// Advertise our local TCP service and browse for PICO headsets over mDNS (cleanly shut down on stop).
pub fn spawn_mdns_discovery(
    local_service_id: String,
    tcp_service_port: u16,
    discovered_tx: mpsc::Sender<DiscoveredPeer>,
    stop_rx: watch::Receiver<bool>,
) {
    tokio::task::spawn_blocking(move || {
        let mdns = match ServiceDaemon::new() {
            Ok(d) => d,
            Err(e) => {
                warn!(err = %e, "{}", crate::i18n::tr("mDNS daemon failed to start (UDP broadcast still active)", "mDNS 守护进程启动失败（UDP 广播仍保持运行）"));
                return;
            }
        };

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

        let receiver = match mdns.browse(MDNS_SERVICE_TYPE) {
            Ok(r) => r,
            Err(e) => {
                warn!(err = %e, "{}", crate::i18n::tr("mDNS browse failed", "mDNS 浏览发现失败"));
                let _ = mdns.shutdown();
                return;
            }
        };

        loop {
            if *stop_rx.borrow() || !stop_rx.has_changed().is_ok() || discovered_tx.is_closed() {
                break;
            }
            match receiver.recv_timeout(Duration::from_millis(500)) {
                Ok(ServiceEvent::ServiceResolved(info)) => {
                    let fullname = info.get_fullname();
                    let instance_id = fullname
                        .split('.')
                        .next()
                        .unwrap_or(fullname)
                        .to_string();
                    if instance_id == local_service_id || instance_id.starts_with("xre_") {
                        continue;
                    }
                    let port = info.get_port();
                    for ip in info.get_addresses_v4() {
                        let addr = SocketAddr::new(std::net::IpAddr::V4(*ip), port);
                        debug!(peer_id = %instance_id, addr = %addr, "{}", crate::i18n::tr("discovered PICO peer via mDNS", "通过 mDNS 发现 PICO 对端"));
                        let _ = discovered_tx.try_send(DiscoveredPeer {
                            service_id: instance_id.clone(),
                            addr,
                            method: "mdns",
                        });
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    if receiver.is_disconnected()
                        || *stop_rx.borrow()
                        || stop_rx.has_changed().is_err()
                    {
                        break;
                    }
                }
            }
        }

        let _ = mdns.shutdown();
        debug!("{}", crate::i18n::tr("mDNS discovery daemon shut down", "mDNS 发现服务已停止"));
    });
}
