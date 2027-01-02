use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, info, warn};

use crate::desktop::virtual_display::VirtualDisplayManager;
use crate::discovery::DiscoveredPeer;
use crate::discovery::broadcast::spawn_udp_broadcast_discovery;
use crate::discovery::mdns::spawn_mdns_discovery;
use crate::proto::ps_rpc::ControllerVibrationEvent;
use crate::proto::ps_rpc::pico_connect::InputDeviceEvent;
use crate::session::{PeerSession, ServerConfig};
use crate::transport::TransportPacket;
use crate::transport::tcp::{
    PeerSender, TcpReconnectRegistry, accept_tcp_with_reconnect, connect_tcp_on,
};
use crate::transport::usb::spawn_usb_watcher;
use crate::vr::session::VrTrackingHub;
use crate::vr::steamvr_bridge::spawn_steamvr_driver_bridge;

use super::handle::RuntimeHandle;
use super::state::{RuntimeState, TrackingControlCmd, push_runtime_log};
use super::watchers::{
    configure_vr_and_driver, resolve_runtime_encoders, spawn_auto_pch_barrier,
    spawn_dp_desktop_keeper, spawn_driver_connection_watcher, spawn_initial_display_scan,
    spawn_niri_output_watcher, spawn_steamvr_driver_setup,
};

/// Connection priority between Ethernet LAN, USB and Wi-Fi.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkPriority {
    /// Prefer Ethernet LAN, then USB, then Wi-Fi.
    #[default]
    WiredFirst,
    /// Prefer wireless (TCP/Wi-Fi) connection; fall back to USB if no wireless session is active,
    /// and preempt an active USB session if wireless connects.
    WirelessFirst,
    /// Allow wired (USB) connections only; reject incoming TCP and disable Wi-Fi auto-dial.
    WiredOnly,
    /// Allow wireless (TCP/Wi-Fi) connections only; disable USB watcher and reject USB connections.
    WirelessOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportKind {
    Usb,
    Lan,
    Tcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionAction {
    Accept,
    Replace,
    Reject,
}

pub(crate) fn decide_connection_action(
    priority: NetworkPriority,
    active: Option<TransportKind>,
    incoming: TransportKind,
) -> ConnectionAction {
    use TransportKind::{Lan, Tcp, Usb};

    // Only WiredFirst distinguishes Ethernet from other TCP sessions.
    if priority == NetworkPriority::WiredFirst {
        match (active, incoming) {
            (Some(Lan), Lan) => return ConnectionAction::Accept,
            (Some(Lan), _) => return ConnectionAction::Reject,
            (Some(Usb | Tcp), Lan) => return ConnectionAction::Replace,
            _ => {}
        }
    }
    let as_tcp = |kind| if kind == Lan { Tcp } else { kind };
    let active = active.map(as_tcp);
    let incoming = as_tcp(incoming);
    match (priority, incoming) {
        (NetworkPriority::WiredOnly, TransportKind::Tcp) => return ConnectionAction::Reject,
        (NetworkPriority::WirelessOnly, TransportKind::Usb) => return ConnectionAction::Reject,
        _ => {}
    }

    match (active, incoming, priority) {
        (None, _, _) => ConnectionAction::Accept,
        (Some(TransportKind::Usb), TransportKind::Tcp, NetworkPriority::WiredFirst) => {
            ConnectionAction::Reject
        }
        (Some(TransportKind::Tcp), TransportKind::Usb, NetworkPriority::WirelessFirst) => {
            ConnectionAction::Reject
        }
        (Some(TransportKind::Tcp), TransportKind::Tcp, _) => ConnectionAction::Accept,
        (Some(_), _, _) => ConnectionAction::Replace,
    }
}

pub(crate) fn allow_default_route_dial(
    priority: NetworkPriority,
    active: Option<TransportKind>,
) -> bool {
    match priority {
        NetworkPriority::WiredOnly => false,
        NetworkPriority::WiredFirst => !matches!(active, Some(TransportKind::Usb | TransportKind::Lan)),
        NetworkPriority::WirelessFirst | NetworkPriority::WirelessOnly => true,
    }
}

/// Decide whether a discovered peer should be dialed and whether default-route fallback is allowed.
///
/// In `WiredFirst` mode, an active non-wired TCP session still triggers wired-only upgrade probes
/// (`allow_fallback = false`) once an Ethernet interface matches the peer subnet.
pub(crate) fn should_dial_discovered(
    priority: NetworkPriority,
    active: Option<TransportKind>,
    existing_endpoint_kind: Option<TransportKind>,
    has_wired_iface: bool,
    session_count: usize,
) -> (bool, bool) {
    if priority == NetworkPriority::WiredOnly {
        return (false, false);
    }
    match existing_endpoint_kind {
        Some(TransportKind::Lan | TransportKind::Usb) => (false, false),
        Some(TransportKind::Tcp) => {
            if priority == NetworkPriority::WiredFirst && has_wired_iface {
                (true, false)
            } else {
                (false, false)
            }
        }
        None => {
            if session_count >= MAX_WIFI_PEERS {
                (false, false)
            } else {
                (true, allow_default_route_dial(priority, active))
            }
        }
    }
}

// Bound idle transports too: a discovery advert is not a streaming request.
const MAX_WIFI_PEERS: usize = 8;

struct ActiveSession {
    kind: TransportKind,
    endpoint: Option<SocketAddr>,
    stop_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

async fn stop_session(mut session: ActiveSession, deadline: tokio::time::Instant) {
    let _ = session.stop_tx.send(true);
    // Dropping a timed-out JoinHandle detaches a session that can still
    // spawn a receiver against the next service's socket path.
    if tokio::time::timeout_at(deadline, &mut session.join).await.is_err() {
        session.join.abort();
        let _ = session.join.await;
    }
}

async fn preempt_sessions(sessions: &mut Vec<ActiveSession>) {
    for session in sessions.iter() {
        let _ = session.stop_tx.send(true);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    for session in sessions.drain(..) {
        stop_session(session, deadline).await;
    }
}

/// Start the complete PICO Connect server stack (TCP, UDP/mDNS discovery, USB watcher,
/// SteamVR OpenVR bridge socket, JSON IPC socket, OSC face/eye tracking forwarder).
pub async fn start_server_runtime(
    cfg: ServerConfig,
    bind_port: u16,
    enable_usb: bool,
    vr_ipc_socket: Option<PathBuf>,
    auto_dial_discovered: bool,
    vr_hub: Arc<VrTrackingHub>,
    status: Arc<RwLock<RuntimeState>>,
) -> anyhow::Result<RuntimeHandle> {
    // Reserve the endpoint before probing devices, changing driver settings
    // or spawning the IPC/discovery stack. A failed bind has no side effects.
    let listener = TcpListener::bind(("0.0.0.0", bind_port)).await
        .map_err(|e| anyhow::Error::new(e).context(format!("TCP :{bind_port}")))?;
    let local_port = listener.local_addr()?.port();

    let mut cfg = cfg;
    // Keep saved GUI preferences intact; enforce the selected legacy profile on the runtime copy.
    cfg.restrict_protocol_features(None);
    crate::apply_runtime_tuning(cfg.tuning);
    resolve_runtime_encoders(&mut cfg).await?;
    // Undo audio default-device switching left behind by a server that exited while streaming.
    crate::media::audio::recover_audio_routing().await;
    crate::desktop::display::set_primary_display(cfg.primary_display.clone());
    configure_vr_and_driver(&cfg, &vr_hub, &status);

    let live_cfg = Arc::new(RwLock::new(cfg.clone()));
    crate::desktop::hdr::set_live(cfg.desktop_hdr);
    let (clipboard_tx, clipboard_rx) = watch::channel(cfg.desktop_clipboard);

    let (tracking_cmd_tx, _) = broadcast::channel::<TrackingControlCmd>(64);
    let vdisp_mgr = VirtualDisplayManager::with_max_displays(cfg.max_virtual_displays);
    spawn_initial_display_scan(Arc::clone(&status), vdisp_mgr.clone(), &cfg);

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let (haptic_tx, _) = broadcast::channel::<ControllerVibrationEvent>(64);
    let (desktop_input_tx, desktop_input_rx) = watch::channel((cfg.desktop_input_tuning.clone(), cfg.back_button_key, None));
    let (pch_input_tx, _) = broadcast::channel::<InputDeviceEvent>(512);

    if crate::desktop::backend::primary().name() == "niri" {
        spawn_niri_output_watcher(
            Arc::clone(&status),
            vdisp_mgr.clone(),
            tracking_cmd_tx.clone(),
            stop_rx.clone(),
        );
    }

    let mut service_tasks = Vec::new();
    if let Some(ipc_path) = vr_ipc_socket {
        service_tasks.push(vr_hub.spawn_ipc_server(ipc_path, stop_rx.clone()));
    }
    spawn_steamvr_driver_setup();

    // Start SteamVR OpenVR driver bridge socket (`~/.local/share/pico-connect-linux/vr-bridge.sock`)
    let (driver_conn_tx, driver_conn_rx) = watch::channel(false);
    service_tasks.push(spawn_steamvr_driver_bridge(
        Arc::clone(&vr_hub),
        haptic_tx.clone(),
        driver_conn_tx,
        stop_rx.clone(),
    ));
    spawn_driver_connection_watcher(
        driver_conn_rx,
        Arc::clone(&status),
        tracking_cmd_tx.clone(),
        stop_rx.clone(),
    );

    info!(
        port = local_port,
        service_id = %cfg.service_id,
        name = %cfg.device_name,
        os_type = %cfg.device_os_type,
        "{}",
        crate::i18n::tr("PICO Connect Linux server listening on TCP", "PICO Connect Linux 服务正在监听 TCP")
    );
    if let Ok(mut guard) = status.write() {
        guard.running = true;
        guard.listening_port = local_port;
        guard.push_log(crate::tr_fmt!(
            "Service started: TCP :{local_port} | name={} | OS={}",
            "服务已启动: TCP :{local_port} | 名称={} | 系统={}",
            cfg.device_name,
            cfg.device_os_type
        ));
    }

    // Start LAN discovery (UDP broadcast on 61375, 61537, 61735 + mDNS _picoxrss2._tcp)
    let (disc_tx, mut disc_rx) = mpsc::channel::<DiscoveredPeer>(64);
    spawn_udp_broadcast_discovery(
        cfg.service_id.clone(),
        local_port,
        Arc::clone(&live_cfg),
        disc_tx.clone(),
        stop_rx.clone(),
    );
    spawn_mdns_discovery(
        cfg.service_id.clone(),
        local_port,
        Arc::clone(&live_cfg),
        disc_tx,
        stop_rx.clone(),
    );

    // Start USB bulk watcher
    let (usb_tx, mut usb_rx) = mpsc::channel(8);
    if enable_usb && cfg.network_priority != NetworkPriority::WirelessOnly {
        spawn_usb_watcher(usb_tx, stop_rx.clone(), clipboard_rx.clone());
    }
    vdisp_mgr.spawn_hyprland_reload_watcher(stop_rx.clone());

    if cfg.dpvr_mode {
        spawn_dp_desktop_keeper(stop_rx.clone());
    }

    let auto_pch_handle = spawn_auto_pch_barrier(&cfg, &tracking_cmd_tx, &pch_input_tx, &status);

    let mut handle = RuntimeHandle {
        status: Arc::clone(&status),
        vr_hub: Arc::clone(&vr_hub),
        vdisp_mgr: vdisp_mgr.clone(),
        haptic_tx: haptic_tx.clone(),
        tracking_cmd_tx: tracking_cmd_tx.clone(),
        desktop_input_tx,
        pch_input_tx: pch_input_tx.clone(),
        live_cfg: Arc::clone(&live_cfg),
        clipboard_tx,
        edge_portal: Mutex::new(auto_pch_handle),
        stop_tx: stop_tx.clone(),
        service_tasks,
    };

    handle.service_tasks.push(tokio::spawn(async move {
        let dialed_peers = Arc::new(Mutex::new(HashSet::<SocketAddr>::new()));
        let upgrade_probing = Arc::new(Mutex::new(HashSet::<SocketAddr>::new()));
        let tcp_reconnect_registry = TcpReconnectRegistry::new();
        let (tcp_ready_tx, mut tcp_ready_rx) =
            mpsc::channel::<(PeerSender, mpsc::Receiver<TransportPacket>, bool, Option<SocketAddr>)>(16);
        let mut sessions = Vec::<ActiveSession>::new();
        let mut sweep = tokio::time::interval(Duration::from_secs(3));
        let refresh_active = |sessions: &mut Vec<ActiveSession>| {
            sessions.retain(|s| !s.join.is_finished());
            sessions.first().map(|s| s.kind)
        };

        loop {
            tokio::select! {
                biased;
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        info!("{}", crate::i18n::tr("stopping PICO Connect runtime loop", "正在停止 PICO Connect 运行时主循环"));
                        preempt_sessions(&mut sessions).await;
                        break;
                    }
                }
                _ = sweep.tick() => {
                    refresh_active(&mut sessions);
                    if let Ok(mut st) = status.write() {
                        let next_links: HashSet<_> =
                            sessions.iter().filter_map(|s| s.endpoint).collect();
                        if st.wifi_links != next_links {
                            st.wifi_links = next_links;
                            st.mark_changed();
                        }
                        st.expire_discovery(std::time::Instant::now());
                    }
                }
                Some((usb_sender, usb_pkt_rx)) = usb_rx.recv() => {
                    let priority = live_cfg.read().unwrap().network_priority;
                    let active_kind = refresh_active(&mut sessions);
                    match decide_connection_action(priority, active_kind, TransportKind::Usb) {
                        ConnectionAction::Reject => {
                            info!(
                                peer = %usb_sender.peer_addr(),
                                ?priority,
                                "{}",
                                crate::i18n::tr("ignoring USB connection due to network priority policy", "根据网络优先策略忽略 USB 连接")
                            );
                            continue;
                        }
                        ConnectionAction::Replace => {
                            info!(
                                peer = %usb_sender.peer_addr(),
                                "{}",
                                crate::i18n::tr("switching active session to wired USB connection", "正在将当前会话切换至有线 USB 连接")
                            );
                            preempt_sessions(&mut sessions).await;
                        }
                        ConnectionAction::Accept => {}
                    }

                    if let Ok(mut st) = status.write() && !st.wifi_links.is_empty() {
                        st.wifi_links.clear();
                        st.mark_changed();
                    }
                    let mut cur_cfg = live_cfg.read().unwrap().clone();
                    // Rotate BOTH `service_id` and `device_id` on every new USB session:
                    // the headset's PICO Connect UI keys its USB PC entry & connection state by
                    // `device_id`, so reusing an old `device_id` after a USB disconnect or
                    // `00cb` -> `00c5` switch leaves the headset UI ignoring Connect clicks!
                    let fresh_uuid = uuid::Uuid::new_v4();
                    let short = fresh_uuid.simple().to_string();
                    cur_cfg.service_id = format!("xre_{}", &short[..8]);
                    cur_cfg.device_id = fresh_uuid.to_string();
                    info!(
                        peer = %usb_sender.peer_addr(),
                        service_id = %cur_cfg.service_id,
                        device_id = %cur_cfg.device_id,
                        "{}",
                        crate::i18n::tr("starting USB session with fresh service_id & device_id", "正在使用新的 service_id 与 device_id 启动 USB 会话")
                    );
                    let (sess_stop_tx, sess_stop_rx) = watch::channel(false);
                    let sess = PeerSession::with_runtime(
                        cur_cfg,
                        usb_sender,
                        Arc::clone(&vr_hub),
                        Some(Arc::clone(&status)),
                        Some(haptic_tx.subscribe()),
                        Some(tracking_cmd_tx.subscribe()),
                        Some(sess_stop_rx),
                    )
                    .with_clipboard(clipboard_rx.clone())
                    .with_pch_input(pch_input_tx.subscribe())
                    .with_desktop_input(desktop_input_rx.clone())
                    .with_tracking_cmd_tx(tracking_cmd_tx.clone())
                    .with_virtual_displays(vdisp_mgr.clone());
                    let join = tokio::spawn(async move {
                        sess.run(usb_pkt_rx, true).await;
                    });
                    sessions.push(ActiveSession {
                        kind: TransportKind::Usb,
                        endpoint: None,
                        stop_tx: sess_stop_tx,
                        join,
                    });
                }
                Some((tcp_sender, tcp_rx, initiate_handshake, dialed_addr)) = tcp_ready_rx.recv() => {
                    if let Some(addr) = dialed_addr
                        && let Ok(mut set) = upgrade_probing.lock()
                    {
                        set.remove(&addr);
                    }
                    let priority = live_cfg.read().unwrap().network_priority;
                    let active_kind = refresh_active(&mut sessions);
                    let endpoint = dialed_addr.or_else(|| tcp_sender.peer_addr().parse().ok());
                    let incoming = if crate::transport::lan::is_wired(tcp_sender.local_addr()) {
                        TransportKind::Lan
                    } else {
                        TransportKind::Tcp
                    };
                    let existing_idx = endpoint
                        .and_then(|ep| sessions.iter().position(|s| s.endpoint == Some(ep)));
                    let same_endpoint_upgrade = priority == NetworkPriority::WiredFirst
                        && incoming == TransportKind::Lan
                        && existing_idx.is_some_and(|i| sessions[i].kind == TransportKind::Tcp);
                    if !same_endpoint_upgrade
                        && (sessions.len() >= MAX_WIFI_PEERS || existing_idx.is_some())
                    {
                        if let Some(addr) = dialed_addr
                            && !sessions.iter().any(|s| s.endpoint == Some(addr))
                            && let Ok(mut set) = dialed_peers.lock()
                        {
                            set.remove(&addr);
                        }
                        continue;
                    }
                    if same_endpoint_upgrade {
                        if let Some(idx) = existing_idx {
                            info!(
                                peer = %tcp_sender.peer_addr(),
                                "{}",
                                crate::i18n::tr("upgrading active TCP session to wired Ethernet LAN", "正在将当前 TCP 会话升级至有线以太网 LAN")
                            );
                            let old = sessions.remove(idx);
                            stop_session(old, tokio::time::Instant::now() + Duration::from_secs(3)).await;
                        }
                    } else {
                        match decide_connection_action(priority, active_kind, incoming) {
                            ConnectionAction::Reject => {
                                info!(
                                    peer = %tcp_sender.peer_addr(),
                                    ?priority,
                                    "{}",
                                    crate::i18n::tr("ignoring TCP connection due to network priority policy", "根据网络优先策略忽略 TCP 连接")
                                );
                                if let Some(addr) = dialed_addr
                                    && let Ok(mut set) = dialed_peers.lock()
                                {
                                    set.remove(&addr);
                                }
                                continue;
                            }
                            ConnectionAction::Replace => {
                                if active_kind == Some(TransportKind::Usb) {
                                    info!(
                                        peer = %tcp_sender.peer_addr(),
                                        "{}",
                                        crate::i18n::tr("switching active session to TCP connection", "正在将当前会话切换至 TCP 连接")
                                    );
                                }
                                preempt_sessions(&mut sessions).await;
                            }
                            ConnectionAction::Accept => {}
                        }
                    }
                    if let Some(addr) = dialed_addr
                        && let Ok(mut set) = dialed_peers.lock()
                    {
                        set.insert(addr);
                    }

                    if let Some(addr) = endpoint && let Ok(mut st) = status.write() && st.wifi_links.insert(addr) {
                        st.mark_changed();
                    }
                    let cur_cfg = live_cfg.read().unwrap().clone();
                    let (sess_stop_tx, sess_stop_rx) = watch::channel(false);
                    let sess = PeerSession::with_runtime(
                        cur_cfg,
                        tcp_sender,
                        Arc::clone(&vr_hub),
                        Some(Arc::clone(&status)),
                        Some(haptic_tx.subscribe()),
                        Some(tracking_cmd_tx.subscribe()),
                        Some(sess_stop_rx),
                    )
                    .with_clipboard(clipboard_rx.clone())
                    .with_pch_input(pch_input_tx.subscribe())
                    .with_desktop_input(desktop_input_rx.clone())
                    .with_tracking_cmd_tx(tracking_cmd_tx.clone())
                    .with_virtual_displays(vdisp_mgr.clone());
                    let dialed = Arc::clone(&dialed_peers);
                    let join = tokio::spawn(async move {
                        sess.run(tcp_rx, initiate_handshake).await;
                        if let Some(addr) = dialed_addr
                            && let Ok(mut set) = dialed.lock()
                        {
                            set.remove(&addr);
                        }
                    });
                    sessions.push(ActiveSession {
                        kind: incoming,
                        endpoint,
                        stop_tx: sess_stop_tx,
                        join,
                    });
                }
                accept = listener.accept() => {
                    match accept {
                        Ok((stream, peer_addr)) => {
                            let priority = live_cfg.read().unwrap().network_priority;
                            if priority == NetworkPriority::WiredOnly {
                                debug!(peer = %peer_addr, "{}", crate::i18n::tr("ignoring incoming TCP connection in wired-only mode", "仅有线模式下忽略传入的 TCP 连接"));
                                continue;
                            }
                            info!(peer = %peer_addr, "{}", crate::i18n::tr("accepted incoming TCP connection from HMD", "已接收来自头显的 TCP 入站连接"));
                            let reg = tcp_reconnect_registry.clone();
                            let ready_tx = tcp_ready_tx.clone();
                            tokio::spawn(async move {
                                match accept_tcp_with_reconnect(stream, peer_addr, reg).await {
                                    Ok(Some((sender, rx))) => {
                                        let _ = ready_tx.send((sender, rx, false, None)).await;
                                    }
                                    Ok(None) => {
                                        // Socket was transparently rebound to an existing PeerSession via PRC1 token
                                    }
                                    Err(e) => {
                                        warn!(peer = %peer_addr, err = %e, "{}", crate::i18n::tr("incoming TCP handshake/peek failed", "入站 TCP 握手/探测失败"));
                                    }
                                }
                            });
                        }
                        Err(e) => warn!(err = %e, "{}", crate::i18n::tr("TCP accept error", "TCP 接收连接出错")),
                    }
                }
                Some(peer) = disc_rx.recv() => {
                    if let Ok(mut st) = status.write() {
                        st.add_discovered_peer(peer.clone());
                    }
                    let priority = live_cfg.read().unwrap().network_priority;
                    let active_kind = refresh_active(&mut sessions);
                    let existing_endpoint_kind = sessions
                        .iter()
                        .find(|s| s.endpoint == Some(peer.addr))
                        .map(|s| s.kind);
                    let is_upgrade = existing_endpoint_kind == Some(TransportKind::Tcp);
                    let already_in_flight = if is_upgrade {
                        upgrade_probing
                            .lock()
                            .map(|set| set.contains(&peer.addr))
                            .unwrap_or(false)
                    } else if existing_endpoint_kind.is_none() {
                        dialed_peers
                            .lock()
                            .map(|set| set.contains(&peer.addr))
                            .unwrap_or(false)
                    } else {
                        false
                    };
                    let interface = if auto_dial_discovered
                        && !already_in_flight
                        && priority == NetworkPriority::WiredFirst
                        && matches!(existing_endpoint_kind, None | Some(TransportKind::Tcp))
                    {
                        crate::transport::lan::interface_for(peer.addr)
                    } else {
                        None
                    };
                    let (want_dial, allow_fallback) = if auto_dial_discovered && !already_in_flight {
                        should_dial_discovered(
                            priority,
                            active_kind,
                            existing_endpoint_kind,
                            interface.is_some(),
                            sessions.len(),
                        )
                    } else {
                        (false, false)
                    };
                    let should_dial = want_dial
                        && if is_upgrade {
                            upgrade_probing
                                .lock()
                                .map(|mut set| set.insert(peer.addr))
                                .unwrap_or(false)
                        } else {
                            dialed_peers
                                .lock()
                                .map(|mut set| set.len() < MAX_WIFI_PEERS && set.insert(peer.addr))
                                .unwrap_or(false)
                        };
                    if should_dial {
                        let ready_tx = tcp_ready_tx.clone();
                        let dialed = Arc::clone(&dialed_peers);
                        let probing = Arc::clone(&upgrade_probing);
                        let status = Arc::clone(&status);
                        let service_id = peer.service_id.clone();
                        let method = peer.method;
                        tokio::spawn(async move {
                            let release_guard = |is_upgrade: bool| {
                                let target = if is_upgrade { &probing } else { &dialed };
                                if let Ok(mut set) = target.lock() {
                                    set.remove(&peer.addr);
                                }
                            };
                            if !allow_fallback && interface.is_none() {
                                release_guard(is_upgrade);
                                return;
                            }
                            if is_upgrade {
                                debug!(
                                    service_id = %service_id,
                                    addr = %peer.addr,
                                    iface = ?interface,
                                    "probing wired Ethernet upgrade for active TCP peer"
                                );
                            } else {
                                info!(
                                    service_id = %service_id,
                                    addr = %peer.addr,
                                    method = method,
                                    "{}",
                                    crate::i18n::tr("discovered PICO HMD, initiating peer connection", "已发现 PICO 头显，正在发起对等连接")
                                );
                                push_runtime_log(
                                    &Some(status),
                                    format!("Discovered HMD {} ({}, {})", peer.addr, service_id, method),
                                );
                            }
                            match connect_tcp_on(peer.addr, interface, allow_fallback).await {
                                Ok((sender, rx)) => {
                                    if ready_tx.send((sender, rx, true, Some(peer.addr))).await.is_err() {
                                        release_guard(is_upgrade);
                                    }
                                }
                                Err(e) => {
                                    if is_upgrade {
                                        debug!(addr = %peer.addr, err = %e, "wired Ethernet upgrade probe failed");
                                        tokio::time::sleep(Duration::from_secs(5)).await;
                                    } else {
                                        warn!(addr = %peer.addr, err = %e, "{}", crate::i18n::tr("connect to discovered peer failed", "连接已发现的头显节点失败"));
                                        // Brief cooldown before allowing auto-redial
                                        tokio::time::sleep(Duration::from_secs(3)).await;
                                    }
                                    release_guard(is_upgrade);
                                }
                            }
                        });
                    }
                }
            }
        }
    }));

    Ok(handle)
}
