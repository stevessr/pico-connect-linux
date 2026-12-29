use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{Notify, watch};
use tracing::{debug, info, warn};

use super::oscquery::{
    SharedOscQueryDiscovery, VrchatInstance, follow_vrchat, probe_local_vrchat_oscquery,
    refresh_vrchat_oscquery,
};

/// Spawn bidirectional OSCQuery HTTP + mDNS (`_oscjson._tcp.local.`) service:
/// - Server: advertises `PICO-Connect-VRCFT` with `/avatar/change` so VRChat notifies us on avatar switch.
/// - Client: browses `_oscjson._tcp.local.` for `VRChat-Client-*` and syncs VRChat's live OSC port
///   and `/avatar/parameters` tree (Float + Binary Bool + Status Bool + Native Eye rules).
pub fn spawn_vrcft_oscquery_service(
    mut stop_rx: watch::Receiver<bool>,
    discovery: SharedOscQueryDiscovery,
    manual_refresh: Arc<Notify>,
    osc_enabled: Arc<std::sync::atomic::AtomicBool>,
) {
    tokio::spawn(async move {
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) => {
                warn!("{}", crate::tr_fmt!("VRCFT OSCQuery HTTP server bind failed (127.0.0.1:0): {e}", "绑定 VRCFT OSCQuery HTTP 服务失败（127.0.0.1:0）：{e}"));
                return;
            }
        };
        let http_port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        if http_port == 0 {
            return;
        }

        // Bind a real ephemeral UDP port for incoming VRChat OSC notifications (e.g. /avatar/change)
        let osc_rx_sock = match UdpSocket::bind("127.0.0.1:0").await {
            Ok(s) => s,
            Err(e) => {
                warn!("{}", crate::tr_fmt!("VRCFT OSC receive socket bind failed (127.0.0.1:0): {e}", "绑定 VRCFT OSC 接收套接字失败（127.0.0.1:0）：{e}"));
                return;
            }
        };
        let osc_rx_port = osc_rx_sock.local_addr().map(|a| a.port()).unwrap_or(0);
        if osc_rx_port == 0 {
            return;
        }

        let avatar_changed_notify = Arc::new(Notify::new());

        // Listen for incoming VRChat OSC notifications (`/avatar/change`)
        let mut udp_stop = stop_rx.clone();
        let notify_udp = Arc::clone(&avatar_changed_notify);
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                tokio::select! {
                    res = udp_stop.changed() => {
                        if res.is_err() || *udp_stop.borrow() {
                            break;
                        }
                    }
                    res = osc_rx_sock.recv_from(&mut buf) => {
                        match res {
                            Ok((n, _)) => {
                                if buf[..n].starts_with(b"/avatar/change\0") {
                                    debug!("{}", crate::i18n::tr("received VRChat /avatar/change OSC notification -> refreshing OSCQuery", "收到 VRChat /avatar/change OSC 通知，正在刷新 OSCQuery"));
                                    notify_udp.notify_one();
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });

        // Start mDNS daemon: advertise our OSCQuery server AND browse for VRChat's OSCQuery server!
        let mdns_guard = match ServiceDaemon::new() {
            Ok(d) => Some(d),
            Err(e) => {
                warn!(
                    "{}", crate::tr_fmt!("mDNS unavailable (UDP 5353 taken?): {e}; finding VRChat by probing its local ports only", "mDNS 不可用（UDP 5353 可能被占用）：{e}；仅通过探测本地端口查找 VRChat")
                );
                None
            }
        };
        let vrchat: Arc<RwLock<Option<VrchatInstance>>> = Arc::new(RwLock::new(None));

        if let Some(mdns) = &mdns_guard {
            let host = format!("pico-vrcft-{http_port}.local.");
            if let Ok(info) = ServiceInfo::new(
                "_oscjson._tcp.local.",
                "PICO-Connect-VRCFT",
                &host,
                "127.0.0.1",
                http_port,
                None,
            ) && let Err(e) = mdns.register(info)
            {
                warn!("{}", crate::tr_fmt!("mDNS register of the VRCFT OSCQuery service failed: {e}", "通过 mDNS 注册 VRCFT OSCQuery 服务失败：{e}"));
            }

            match mdns.browse("_oscjson._tcp.local.") {
                Err(e) => warn!("{}", crate::tr_fmt!("mDNS browse for VRChat OSCQuery failed: {e}", "通过 mDNS 查找 VRChat OSCQuery 失败：{e}")),
                Ok(browse_rx) => {
                    let mut browse_stop = stop_rx.clone();
                    let vrchat_slot = Arc::clone(&vrchat);
                    let notify_mdns = Arc::clone(&avatar_changed_notify);
                    let disc_browse = Arc::clone(&discovery);
                    tokio::spawn(async move {
                        loop {
                            tokio::select! {
                                res = browse_stop.changed() => {
                                    if res.is_err() || *browse_stop.borrow() {
                                        break;
                                    }
                                }
                                ev = browse_rx.recv_async() => {
                                    match ev {
                                        Ok(ServiceEvent::ServiceResolved(svc)) => {
                                            let fullname = svc.get_fullname();
                                            if fullname.starts_with("VRChat-Client-") {
                                                let ip = svc
                                                    .get_addresses_v4()
                                                    .into_iter()
                                                    .next()
                                                    .map(|ip| IpAddr::V4(*ip))
                                                    .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
                                                let port = svc.get_port();
                                                if port > 0 {
                                                    let inst = VrchatInstance {
                                                        http: SocketAddr::new(ip, port),
                                                        name: fullname.to_string(),
                                                    };
                                                    follow_vrchat(&vrchat_slot, &disc_browse, inst, "mDNS");
                                                    notify_mdns.notify_one();
                                                }
                                            }
                                        }
                                        Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                                            // Only the instance we follow: a restarted VRChat's old
                                            // instance often says goodbye after the new one appeared.
                                            let mut slot = vrchat_slot.write().unwrap();
                                            if slot.as_ref().is_some_and(|v| v.name == fullname) {
                                                info!(instance = %fullname, "{}", crate::i18n::tr("VRChat OSCQuery service went away", "VRChat OSCQuery 服务已离线"));
                                                *slot = None;
                                                let mut d = disc_browse.write().unwrap();
                                                d.vrchat_osc_target = None;
                                                d.avatar_params = None;
                                            }
                                        }
                                        Ok(_) => {}
                                        Err(_) => break,
                                    }
                                }
                            }
                        }
                    });
                }
            }
        }

        // Background task: follow VRChat's OSCQuery server. Refresh on discovery, `/avatar/change`
        // and the GUI's manual refresh, and poll every 5 s: VRChat does not always send
        // `/avatar/change` to us, and right after it starts its avatar tree is not there yet.
        {
            let mut query_stop = stop_rx.clone();
            let vrchat_slot = Arc::clone(&vrchat);
            let disc_q = Arc::clone(&discovery);
            let notify_q = Arc::clone(&avatar_changed_notify);
            tokio::spawn(async move {
                let mut gen_counter: u64 = 0;
                let mut fingerprint: Option<u64> = None;
                let mut dead_polls = 0u32;
                let mut neg_cache = std::collections::HashMap::new();
                let mut probe_backoff = Duration::from_secs(5);
                let mut next_probe_at = std::time::Instant::now();
                let mut next_connected_poll_at = std::time::Instant::now();
                let mut tick = tokio::time::interval(Duration::from_secs(5));
                loop {
                    let (manual, forced) = tokio::select! {
                        res = query_stop.changed() => {
                            if res.is_err() || *query_stop.borrow() {
                                break;
                            }
                            continue;
                        }
                        _ = notify_q.notified() => {
                            // Brief settle so VRChat finishes populating its new avatar OSCQuery tree
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            (false, true)
                        }
                        _ = manual_refresh.notified() => {
                            debug!("{}", crate::i18n::tr("VRCFT OSCQuery refresh requested", "收到 VRCFT OSCQuery 刷新请求"));
                            fingerprint = None;
                            neg_cache.clear();
                            probe_backoff = Duration::from_secs(5);
                            next_probe_at = std::time::Instant::now();
                            (true, true)
                        }
                        _ = tick.tick() => (false, false),
                    };
                    if !osc_enabled.load(std::sync::atomic::Ordering::Acquire) && !manual {
                        continue;
                    }
                    let current = vrchat_slot.read().unwrap().clone();
                    // Without an instance (or on a manual refresh), look for VRChat ourselves
                    // with exponential backoff (5s -> 10s -> 20s -> 30s) and negative-cached ports.
                    let now = std::time::Instant::now();
                    if (current.is_none() && now >= next_probe_at) || manual {
                        if let Some(found) = probe_local_vrchat_oscquery(&mut neg_cache).await {
                            probe_backoff = Duration::from_secs(5);
                            next_probe_at = now;
                            if current.as_ref().map(|c| c.http) != Some(found.http) {
                                follow_vrchat(&vrchat_slot, &disc_q, found, "local port probe");
                            }
                        } else if !manual {
                            next_probe_at = now + probe_backoff;
                            probe_backoff = (probe_backoff * 2).min(Duration::from_secs(30));
                        }
                    }
                    let Some(inst) = vrchat_slot.read().unwrap().clone() else {
                        if manual {
                            warn!(
                                "{}", crate::i18n::tr("VRCFT refresh: VRChat OSCQuery not found (VRChat not running, or OSC disabled in VRChat?)", "刷新 VRCFT 时未找到 VRChat OSCQuery（请检查 VRChat 是否运行并已启用 OSC）")
                            );
                        }
                        continue;
                    };
                    if current.as_ref() != Some(&inst) {
                        fingerprint = None;
                        dead_polls = 0;
                        next_connected_poll_at = now;
                    }
                    // When already bound, avoid 2-3 HTTP GETs every 5 s; `/avatar/change`
                    // notifications and manual refresh bypass this interval immediately.
                    if !forced && now < next_connected_poll_at {
                        continue;
                    }
                    let outcome = refresh_vrchat_oscquery(
                        inst.http,
                        &disc_q,
                        &mut gen_counter,
                        &mut fingerprint,
                    )
                    .await;
                    if outcome.alive {
                        dead_polls = 0;
                        next_connected_poll_at = std::time::Instant::now() + Duration::from_secs(30);
                        continue;
                    }
                    dead_polls += 1;
                    next_connected_poll_at = std::time::Instant::now() + Duration::from_secs(5);
                    if dead_polls >= 3 {
                        warn!(instance = %inst.name, oscquery = %inst.http, "{}", crate::i18n::tr("VRChat OSCQuery stopped answering; forgetting it", "VRChat OSCQuery 已停止响应，正在清除该实例"));
                        let mut slot = vrchat_slot.write().unwrap();
                        if slot.as_ref() == Some(&inst) {
                            *slot = None;
                            let mut d = disc_q.write().unwrap();
                            d.vrchat_osc_target = None;
                            d.avatar_params = None;
                        }
                        dead_polls = 0;
                    }
                }
            });
        }

        info!(
            http_port,
            osc_port = osc_rx_port,
            "{}", crate::i18n::tr("built-in VRCFT v5 OSCQuery HTTP/mDNS service active (server + VRChat client discovery)", "内置 VRCFT v5 OSCQuery HTTP/mDNS 服务已启动（服务端 + VRChat 客户端发现）")
        );

        let host_info = serde_json::json!({
            "NAME": "PICO-Connect-Linux-VRCFT",
            "OSC_IP": "127.0.0.1",
            "OSC_PORT": osc_rx_port,
            "OSC_TRANSPORT": "UDP",
            "EXTENSIONS": {
                "ACCESS": true,
                "CLIPMODE": false,
                "RANGE": true,
                "TYPE": true,
                "VALUE": true
            }
        })
        .to_string();

        let avatar_change_node = serde_json::json!({
            "FULL_PATH": "/avatar/change",
            "ACCESS": 2,
            "TYPE": "s"
        })
        .to_string();

        let avatar_node = serde_json::json!({
            "FULL_PATH": "/avatar",
            "ACCESS": 0,
            "CONTENTS": {
                "change": {
                    "FULL_PATH": "/avatar/change",
                    "ACCESS": 2,
                    "TYPE": "s"
                }
            }
        })
        .to_string();

        let root_node = serde_json::json!({
            "FULL_PATH": "/",
            "ACCESS": 0,
            "CONTENTS": {
                "avatar": {
                    "FULL_PATH": "/avatar",
                    "ACCESS": 0,
                    "CONTENTS": {
                        "change": {
                            "FULL_PATH": "/avatar/change",
                            "ACCESS": 2,
                            "TYPE": "s"
                        }
                    }
                }
            }
        })
        .to_string();

        loop {
            tokio::select! {
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    let Ok((mut stream, _)) = accept_res else {
                        warn!("{}", crate::i18n::tr("OSCQuery accept ended", "OSCQuery 连接接收已结束"));
                        break;
                    };
                    let hi = host_info.clone();
                    let rn = root_node.clone();
                    let an = avatar_node.clone();
                    let acn = avatar_change_node.clone();
                    tokio::spawn(async move {
                        let mut req_buf = [0u8; 1024];
                        if let Ok(n) = stream.read(&mut req_buf).await {
                            let req = String::from_utf8_lossy(&req_buf[..n]);
                            let target = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let (path, query) = match target.split_once('?') {
                                Some((p, q)) => (p, Some(q)),
                                None => (target, None),
                            };
                            let (status, body) = if query.map(|q| q.contains("HOST_INFO")).unwrap_or(false) {
                                ("200 OK", hi)
                            } else {
                                match path {
                                    "/" => ("200 OK", rn),
                                    "/avatar" => ("200 OK", an),
                                    "/avatar/change" => ("200 OK", acn),
                                    _ => ("404 Not Found", "{}".to_string()),
                                }
                            };
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                    });
                }
            }
        }

        if let Some(mdns) = mdns_guard {
            let _ = mdns.shutdown();
        }
        debug!("{}", crate::i18n::tr("OSCQuery HTTP/mDNS service stopped", "OSCQuery HTTP/mDNS 服务已停止"));
    });
}
