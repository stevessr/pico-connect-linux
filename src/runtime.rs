//! Shared server runtime controller used by both `pico-connect-linux` CLI and `pico-connect-gui`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, info, warn};

use crate::desktop::display::{
    detect_displays, pico_hmd_connector_needs_enable, set_pico_hmd_outputs_enabled,
};
use crate::desktop::input::CursorPolicy;
use crate::desktop::niri_pch::spawn_experimental_niri_pch;
use crate::desktop::pch_portal::{PchEdge, PchPortalHandle, spawn_wayland_pch_barrier};
use crate::desktop::virtual_display::VirtualDisplayManager;
use crate::discovery::DiscoveredPeer;
use crate::discovery::broadcast::spawn_udp_broadcast_discovery;
use crate::discovery::mdns::spawn_mdns_discovery;
use crate::headset::ProtocolMode;
use crate::proto::ps_rpc::ControllerVibrationEvent;
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, InputDeviceEvent};
use crate::session::{PeerSession, ServerConfig};
use crate::transport::TransportPacket;
use crate::transport::tcp::{
    PeerSender, TcpReconnectRegistry, accept_tcp_with_reconnect, connect_tcp_on,
};
use crate::transport::usb::spawn_usb_watcher;
use crate::vr::face_tracking::FaceTrackingMode;
use crate::vr::session::{PoseAdjustment, TrackingOriginLevel, VrTrackingHub};
use crate::vr::steamvr_bridge::spawn_steamvr_driver_bridge;
use crate::vr::steamvr_install::{ensure_steamvr_driver_ready, write_driver_full_config};

const MAX_LOG_LINES: usize = 250;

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

// Bound idle transports too: a discovery advert is not a streaming request.
const MAX_WIFI_PEERS: usize = 8;

struct ActiveSession {
    kind: TransportKind,
    endpoint: Option<SocketAddr>,
    stop_tx: watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

async fn preempt_sessions(sessions: &mut Vec<ActiveSession>) {
    for session in sessions.iter() {
        let _ = session.stop_tx.send(true);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    for mut session in sessions.drain(..) {
        // Dropping a timed-out JoinHandle detaches a session that can still
        // spawn a receiver against the next service's socket path.
        if tokio::time::timeout_at(deadline, &mut session.join).await.is_err() {
            session.join.abort();
            let _ = session.join.await;
        }
    }
}

/// Live control command sent from GUI/CLI to active connected HMD session(s).
#[derive(Debug, Clone)]
pub enum TrackingControlCmd {
    SetFaceTracking {
        enable: bool,
        mode: FaceTrackingMode,
    },
    SetEyeTracking {
        enable: bool,
    },
    SetHandTracking {
        enable: bool,
    },
    SetBodyTracking {
        enable: bool,
        alg_mode: i32,
        tracker_mask: u32,
    },
    AssignMotionTracker { session_id: u64, slot: usize, tracker_id: Option<u32> },
    StartBodyTrackingCalib {
        calib_mode: i32,
    },
    SetTrackingOrigin {
        level: TrackingOriginLevel,
    },
    SetLocalSpaceHeight {
        height: f32,
    },
    SetHeightOffset {
        offset_m: f32,
    },
    SetPoseAdjustment {
        hmd: PoseAdjustment,
        left_ctrl: PoseAdjustment,
        right_ctrl: PoseAdjustment,
    },
    RecenterVrSpace,
    ResetVrSpaceCalibration,
    /// Push updated official `config_json` via `ChangeConfigEvent` (SR, sharpening, gamma, color, ASW, etc.)
    PushConfigJson(String),
    /// Toggle SSW / ASW half-frame-rate interpolation (`ChangeHalfFrameRateFlagEvent`)
    SetHalfFrameRate(bool),
    /// Enable/disable PC-to-HMD reverse mouse/keyboard sharing (`PCHEnableEvent`)
    SetPchEnabled(bool),
    /// Activate/deactivate HMD cursor focus (`PCHRequestEvent` with exact exit display & edge coords)
    SetPchActive {
        active: bool,
        show_cursor: bool,
    },
    /// Request PCH edge handover to/from HMD (`PCHRequestEvent` only — no `PCHActiveEvent` bounce!)
    SetPchRequest {
        active: bool,
        display_id: u64,
        pos_x: f32,
        pos_y: f32,
    },
    /// Forward a PC mouse or keyboard event to the headset while PCH is active (`InputDeviceEvent`)
    SendPchInput(InputDeviceEvent),
    /// Notify Wayland InputCapture portal to release cursor back to PC desktop (HMD returned focus).
    /// Optional `cursor_pos` is the Wayland logical `(x, y)` coordinate to warp the desktop cursor to.
    ReleasePchCapture {
        cursor_pos: Option<(f64, f64)>,
    },
    /// Update PC monitor layout coordinates (`UpdateDisplayLayoutEvent` + `PCHWindowMapEvent`)
    UpdateDisplayLayout(Vec<DisplayInfo>),
    /// Observed compositor/manager state, not an instruction to change OS geometry.
    RefreshDisplayList(Vec<DisplayInfo>),
    ResizeVirtualDisplay { session_id: u64, display_id: String, resolution: crate::proto::ps_rpc::pico_connect::Resolution, fps: Option<u32> },
    /// Toggle whether HMD/GUI layout changes are also applied to Linux desktop (`kscreen-doctor`/`xrandr`)
    SetSyncLayoutToOs(bool),
    /// Desktop touch input mode (presses become touches)
    SetTouchInput(bool),
    /// Change host ray following without reinitializing the input devices.
    SetCursorPolicy(CursorPolicy),
    /// Audio routing while streaming (applies to the next started audio stream pair)
    SetAudioRouting {
        keep_pc_output: bool,
        keep_pc_mic: bool,
    },
    /// Pause/resume headset speaker audio (`ChangeAudioPauseStateEvent`)
    SetAudioPaused(bool),
    /// Send Wayland/desktop mouse cursor style (`MouseCursorStyleEvent`) to HMD
    SetMouseCursorStyle(i32),
    /// Notify active HMD session(s) when SteamVR `driver_pico_linux.so` connects or disconnects
    SteamVrDriverStateChanged(bool),
    /// Live sync VR resolution / refresh rate / DP-VR settings from GUI to active PeerSession(s)
    UpdateVrConfig {
        dpvr_mode: bool,
        dpvr_clarity_mode: u32,
        dpvr_rotation: u32,
        dpvr_color_mode: String,
        dpvr_gamma: f32,
        vr_width: u32,
        vr_height: u32,
        vr_fps: u32,
    },
}

#[derive(Debug, Clone)]
pub struct ConnectedPeerInfo {
    pub session_id: u64,
    /// The device name the headset reports (a codename such as "swan").
    pub hmd_name: String,
    /// The headset recognised from `hmd_name`.
    pub hmd_model: crate::headset::HeadsetModel,
    pub protocol_version: String,
    /// The PICO Connect protocol used with this headset.
    pub protocol: crate::headset::PeerProtocol,
    pub hmd_os: String,
    pub peer_addr: String,
    pub is_usb: bool,
    pub desktop_streaming: bool,
    pub vr_streaming: bool,
}

impl ConnectedPeerInfo {
    pub fn supports_pch(&self) -> bool {
        crate::session::ProtocolProfile::from_version(&self.protocol_version).modern()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopEncoderStatus {
    pub output: String,
    pub device: crate::media::gpu::DesktopEncoderDevice,
}

#[derive(Debug, Clone)]
pub struct RuntimeState {
    pub running: bool,
    pub listening_port: u16,
    pub connected_peer: Option<ConnectedPeerInfo>,
    pub discovered_peers: Vec<DiscoveredPeer>,
    /// connected_peer is the tracking/telemetry focus; keep every connected app separately.
    pub connected_peers: HashMap<u64, ConnectedPeerInfo>,
    pub wifi_links: HashSet<SocketAddr>,
    pub(crate) vr_reservation: Option<u64>,
    pub(crate) desktop_slot: Arc<tokio::sync::Semaphore>,
    pub(crate) vr_slot: Arc<tokio::sync::Semaphore>,
    discovery_seen: HashMap<SocketAddr, std::time::Instant>,
    pub steamvr_driver_connected: bool,
    pub pch_active: bool,
    pub pch_portal_status: String,
    /// False while the connected headset cannot take the PC's keyboard and mouse (PICO
    /// Connect 10.6, or PCH switched off): the edge barrier then lets the pointer stay.
    pub pch_available: bool,
    /// Count outstanding desktop portal dialogs,
    /// temporarily suppressing PCH edge-barrier capture so the user can always interact with it.
    portal_dialogs: usize,
    pub displays: Vec<DisplayInfo>,
    pub displays_revision: u64,
    /// Monotonic revision bumped whenever any field relevant to UI snapshots changes.
    pub state_revision: u64,
    pub display_resize_result: Option<(String, bool)>,
    pub peer_performance_panel: Option<bool>,
    pub logs: Arc<VecDeque<String>>,
    pub motion_tracker_connections: std::collections::BTreeMap<u64, bool>,
    pub motion_tracker_request: Option<crate::proto::ps_rpc::RequestMotionTrackerCompleteEvent>,
    /// Peer-reported aggregate inventory; no positional association with numeric IDs.
    pub motion_tracker_inventory: Option<crate::proto::ps_rpc::MotionConnectState>,
    /// Last reported power-key event per tracker; diagnostics only, no power action.
    pub motion_tracker_power_keys: std::collections::BTreeMap<u64, (std::time::Instant, bool)>,
    pub motion_tracker_locations: std::collections::BTreeMap<u32, (std::time::Instant, crate::proto::ps_rpc::MotionTrackerSpaceLocation)>,
    pub host_desktop_encoders: Vec<DesktopEncoderStatus>,
    pub host_gpu_telemetry: Option<crate::desktop::nvidia_budget::GpuSample>,
    pub host_stream_telemetry: Option<(std::time::Instant, crate::proto::ps_rpc::pico_connect::UpdateStreamingStatisticsEvent)>,
    pub stream_telemetry: Option<(std::time::Instant, crate::proto::ps_rpc::pico_connect::UpdateStreamingStatisticsEvent)>,
    pub desktop_telemetry: Option<(std::time::Instant, crate::proto::ps_rpc::pico_connect::UpdateDesktopStreamingStatisticsEvent)>,
    pub link_telemetry: Option<(std::time::Instant, crate::proto::ps_rpc::pico_connect::DesktopStreamingHmdEvent)>,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            running: false,
            listening_port: 0,
            connected_peer: None,
            discovered_peers: Vec::new(),
            connected_peers: HashMap::new(),
            wifi_links: HashSet::new(),
            vr_reservation: None,
            desktop_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            vr_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            discovery_seen: HashMap::new(),
            steamvr_driver_connected: false,
            pch_active: false,
            pch_portal_status: crate::i18n::tr("Inactive", "未激活").to_string(),
            pch_available: true,
            portal_dialogs: 0,
            displays: Vec::new(),
            displays_revision: 0,
            state_revision: 1,
            display_resize_result: None,
            peer_performance_panel: None,
            logs: Arc::default(),
            motion_tracker_connections: Default::default(),
            motion_tracker_request: None,
            motion_tracker_inventory: None,
            motion_tracker_power_keys: Default::default(),
            motion_tracker_locations: Default::default(),
            host_desktop_encoders: Vec::new(),
            host_gpu_telemetry: None,
            host_stream_telemetry: None,
            stream_telemetry: None,
            desktop_telemetry: None,
            link_telemetry: None,
        }
    }
}

impl RuntimeState {
    pub fn clear_telemetry(&mut self) {
        self.display_resize_result = None;
        self.peer_performance_panel = None;
        self.motion_tracker_connections.clear();
        self.motion_tracker_request = None;
        self.motion_tracker_inventory = None;
        self.motion_tracker_power_keys.clear();
        self.motion_tracker_locations.clear();
        self.host_desktop_encoders.clear();
        self.host_gpu_telemetry = None;
        self.host_stream_telemetry = None;
        self.stream_telemetry = None;
        self.desktop_telemetry = None;
        self.link_telemetry = None;
    }
    pub fn record_tracker_inventory(&mut self, event: crate::proto::ps_rpc::MotionConnectState) {
        // Preserve the reported count and serial list independently; the descriptor
        // does not define a mapping between this list and numeric tracking IDs.
        if !(0..=64).contains(&event.tracker_sum) || event.tracker_sn.len() > 64
            || event.tracker_sn.iter().any(|sn| sn.len() > 256 || sn.chars().any(char::is_control))
        {
            return;
        }
        self.motion_tracker_inventory = Some(event);
    }

    pub fn record_tracker_power_key(&mut self, id: u64, long_click: bool) {
        if self.motion_tracker_connections.get(&id) == Some(&false) { return; }
        let now = std::time::Instant::now();
        self.motion_tracker_power_keys.retain(|_, (at, _)| now.saturating_duration_since(*at).as_secs() < 10);
        if self.motion_tracker_power_keys.len() >= 64 && !self.motion_tracker_power_keys.contains_key(&id) { return; }
        self.motion_tracker_power_keys.insert(id, (now, long_click));
    }

    pub fn record_tracker_connection(&mut self, id: u64, state: i32) {
        if !(0..=1).contains(&state) { return; }
        if self.motion_tracker_connections.len() >= 64 && !self.motion_tracker_connections.contains_key(&id) { return; }
        self.motion_tracker_connections.insert(id, state == 1);
        if state == 0 {
            self.motion_tracker_power_keys.remove(&id);
            if let Ok(id32) = u32::try_from(id) { self.motion_tracker_locations.remove(&id32); }
        }
    }
    pub fn record_tracker_locations(&mut self, event: &crate::proto::ps_rpc::LocateMotionTrackerData) {
        let now = std::time::Instant::now();
        self.motion_tracker_locations.retain(|_, (at, _)| now.duration_since(*at).as_secs() < 5);
        for loc in event.tracker_locations.iter().take(64) {
            if self.motion_tracker_connections.get(&u64::from(loc.tracker_id)) == Some(&false) { continue; }
            if self.motion_tracker_locations.len() >= 64 && !self.motion_tracker_locations.contains_key(&loc.tracker_id) { continue; }
            self.motion_tracker_locations.insert(loc.tracker_id, (now, loc.clone()));
        }
    }
    pub fn push_log(&mut self, msg: impl Into<String>) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let h = (secs / 3600) % 24;
        let m = (secs / 60) % 60;
        let s = secs % 60;
        let line = format!("[{h:02}:{m:02}:{s:02}] {}", msg.into());
        // Snapshots share logs until the next actual producer update. A GUI
        // frame no longer allocates/clones every log string on every tick.
        let logs = Arc::make_mut(&mut self.logs);
        if logs.len() >= MAX_LOG_LINES {
            logs.pop_front();
        }
        logs.push_back(line);
        self.mark_changed();
    }

    #[inline]
    pub fn mark_changed(&mut self) {
        self.state_revision = self.state_revision.wrapping_add(1);
    }

    pub fn desktop_peer(&self) -> Option<&ConnectedPeerInfo> {
        self.connected_peers
            .values()
            .find(|p| p.desktop_streaming)
            .or_else(|| self.connected_peer.as_ref().filter(|p| p.desktop_streaming))
    }

    pub(crate) fn refresh_focus(&mut self) {
        // An idle connection must not redirect telemetry, tracking or haptics.
        let next = self
            .connected_peers
            .values()
            .min_by_key(|p| {
                (
                    self.vr_reservation != Some(p.session_id),
                    !p.vr_streaming,
                    !p.desktop_streaming,
                    p.session_id,
                )
            })
            .cloned();
        if self.connected_peer.as_ref().map(|p| p.session_id) != next.as_ref().map(|p| p.session_id)
        {
            let desktop = self.desktop_telemetry.take();
            let resize = self.display_resize_result.take();
            self.clear_telemetry();
            if self.connected_peers.values().any(|p| p.desktop_streaming) {
                self.desktop_telemetry = desktop;
                self.display_resize_result = resize;
            }
        }
        self.connected_peer = next;
    }

    /// Multiple services may share an IP but listen on different ports.
    pub fn add_discovered_peer(&mut self, peer: DiscoveredPeer) {
        self.discovery_seen
            .insert(peer.addr, std::time::Instant::now());
        if let Some(old) = self
            .discovered_peers
            .iter_mut()
            .find(|p| p.addr == peer.addr)
        {
            *old = peer;
        } else {
            self.discovered_peers.push(peer);
        }
        self.mark_changed();
    }

    fn expire_discovery(&mut self, now: std::time::Instant) -> bool {
        let prev_seen = self.discovery_seen.len();
        let prev_peers = self.discovered_peers.len();
        self.discovery_seen.retain(|addr, at| {
            self.wifi_links.contains(addr) || now.duration_since(*at) < Duration::from_secs(15)
        });
        self.discovered_peers
            .retain(|p| self.discovery_seen.contains_key(&p.addr));
        let changed = self.discovery_seen.len() != prev_seen
            || self.discovered_peers.len() != prev_peers;
        if changed {
            self.mark_changed();
        }
        changed
    }
}

pub fn push_runtime_log(status: &Option<Arc<RwLock<RuntimeState>>>, msg: impl Into<String>) {
    if let Some(st) = status
        && let Ok(mut guard) = st.write()
    {
        guard.push_log(msg);
    }
}

impl RuntimeState {
    pub fn portal_dialog_active(&self) -> bool {
        self.portal_dialogs != 0
    }
}

pub struct PortalDialogGuard {
    status: Option<Arc<RwLock<RuntimeState>>>,
}

impl PortalDialogGuard {
    pub fn new(status: Option<Arc<RwLock<RuntimeState>>>) -> Self {
        if let Some(st) = &status
            && let Ok(mut guard) = st.write()
        {
            guard.portal_dialogs += 1;
            guard.mark_changed();
        }
        Self { status }
    }
}

impl Drop for PortalDialogGuard {
    fn drop(&mut self) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            guard.portal_dialogs -= 1;
            guard.mark_changed();
        }
    }
}

/// Live handle to a running PICO Connect server instance.
pub struct RuntimeHandle {
    pub status: Arc<RwLock<RuntimeState>>,
    pub vr_hub: Arc<VrTrackingHub>,
    pub vdisp_mgr: VirtualDisplayManager,
    pub haptic_tx: broadcast::Sender<ControllerVibrationEvent>,
    pub tracking_cmd_tx: broadcast::Sender<TrackingControlCmd>,
    desktop_input_tx: watch::Sender<crate::session::LiveDesktopInput>,
    pub pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    live_cfg: Arc<RwLock<ServerConfig>>,
    clipboard_tx: watch::Sender<bool>,
    edge_portal: Mutex<Option<PchPortalHandle>>,
    stop_tx: watch::Sender<bool>,
    service_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl RuntimeHandle {
    /// Resolve after the listener, active sessions and virtual displays have drained.
    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        if let Some(displays) = self.signal_stop() {
            self.service_tasks.push(displays);
        }
        // A failing worker must not detach the remaining socket owners.
        let mut result = Ok(());
        for task in self.service_tasks.drain(..) {
            result = result.and(task.await);
        }
        let encoded = self.vr_hub.stop_encoded_receiver().await;
        crate::media::audio::drain_audio().await;
        result?;
        encoded?;
        Ok(())
    }

    pub fn stop(&self) {
        drop(self.signal_stop());
    }

    fn signal_stop(&self) -> Option<tokio::task::JoinHandle<()>> {
        if self.stop_tx.send_replace(true) {
            return None; // Drop must not close displays twice.
        }
        self.set_edge_capture(None);
        let displays = tokio::runtime::Handle::try_current().ok().map(|rt| {
            let mgr = self.vdisp_mgr.clone();
            rt.spawn(async move {
                mgr.close_all().await;
            })
        });
        if let Ok(mut st) = self.status.write() {
            st.running = false;
            st.mark_changed();
            if let Some(peer) = &st.connected_peer {
                self.vr_hub.release(peer.session_id);
                self.vr_hub.reset_tracking_inputs();
                self.vr_hub.reset_device_batteries();
            }
            st.connected_peers.clear();
            st.vr_reservation = None;
            st.wifi_links.clear();
            st.discovered_peers.clear();
            st.discovery_seen.clear();
            st.connected_peer = None;
            st.clear_telemetry();
            let before = st.displays.len();
            st.displays.retain(|d| {
                d.display_type
                    != crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePicoVirtual as i32
                    && !d.display_id.starts_with("virtual-")
            });
            if st.displays.len() != before {
                st.displays_revision = st.displays_revision.wrapping_add(1);
            }
            st.push_log(crate::i18n::tr(
                "PICO Connect service stopped",
                "PICO Connect 服务已停止",
            ));
        }
        displays
    }

    /// Unlike broadcast commands, revocation must reach lagging and connecting peers.
    pub fn set_desktop_clipboard(&self, enabled: bool) {
        self.clipboard_tx.send_if_modified(|current| {
            let changed = *current != enabled;
            *current = enabled;
            changed
        });
        if let Ok(mut cfg) = self.live_cfg.write() {
            cfg.desktop_clipboard = enabled;
        }
    }

    /// Desktop HDR switch and calibration. The calibration reaches running HDR streams at
    /// once; the switch applies to desktop streams started from now on.
    pub fn set_desktop_hdr(&self, hdr: crate::desktop::hdr::DesktopHdr) {
        crate::desktop::hdr::set_live(hdr);
        if let Ok(mut cfg) = self.live_cfg.write() {
            cfg.desktop_hdr = hdr.sanitized();
        }
    }

    pub fn send_tracking_cmd(&self, cmd: TrackingControlCmd) {
        let _ = self.tracking_cmd_tx.send(cmd);
    }

    pub fn set_desktop_input(&self, cfg: &ServerConfig, calibration: Option<crate::desktop::input::FlickCalibration>) {
        if let Ok(mut live) = self.live_cfg.write() {
            live.desktop_input_tuning.clone_from(&cfg.desktop_input_tuning);
            live.back_button_key = cfg.back_button_key;
        }
        self.desktop_input_tx.send_replace((cfg.desktop_input_tuning.clone(), cfg.back_button_key, calibration));
    }

    pub fn set_cursor_policy(&self, policy: CursorPolicy) {
        if let Ok(mut cfg) = self.live_cfg.write() {
            cfg.cursor_policy = Some(policy);
        }
        self.send_tracking_cmd(TrackingControlCmd::SetCursorPolicy(policy));
    }

    /// Update live server config for future sessions and push VR/DP-VR settings to active session(s).
    /// Use `cfg` for the next headset sessions (the running one gets a command).
    pub fn set_live_config(&self, cfg: &ServerConfig) {
        if let Ok(mut guard) = self.live_cfg.write() {
            let running_encoder = (
                guard.encoder_backend,
                guard.encoder_gpu.take(),
                guard.encoder_routing,
                std::mem::take(&mut guard.display_encoders),
                guard.vr_encoder.take(),
                guard.desktop_bitrate_kbps,
                std::mem::take(&mut guard.desktop_budget),
            );
            let running_version = guard.app_version_name.clone();
            let running_package = guard.package_type;
            let running_experimental = guard.experimental_1067_dynamic_extension;
            *guard = cfg.clone();
            guard.app_version_name = running_version;
            // Keep the resolved device paired with its backend until restart.
            (
                guard.encoder_backend,
                guard.encoder_gpu,
                guard.encoder_routing,
                guard.display_encoders,
                guard.vr_encoder,
                guard.desktop_bitrate_kbps,
                guard.desktop_budget,
            ) = running_encoder;
            // Packetization is a restart-bound setting, never a live stream mutation.
            guard.package_type = running_package;
            guard.experimental_1067_dynamic_extension = running_experimental;
            guard.restrict_protocol_features(None);
        }
    }

    pub fn update_vr_config(&self, cfg: &ServerConfig) {
        self.set_live_config(cfg);
        let mut cfg = self.live_cfg.read().map(|g| g.clone()).unwrap_or_else(|_| cfg.clone());
        let peer_name = self.status.read().ok().and_then(|s| s.connected_peer.as_ref().map(|p| p.hmd_name.clone()));
        cfg.restrict_protocol_features(peer_name.as_deref());
        let vr_active = self
            .status
            .read()
            .map(|s| s.connected_peer.as_ref().is_some_and(|p| p.vr_streaming))
            .unwrap_or(false);
        if !vr_active {
            let (eff_w, eff_h) = cfg.effective_vr_resolution();
            let eff_fps = cfg.effective_vr_fps();
            let dp_mode = cfg.effective_dp_mode();
            self.vr_hub.set_render_resolution(eff_w, eff_h);
            self.vr_hub.set_dp_mode(dp_mode, cfg.dpvr_rotation);
            self.vr_hub.set_refresh_rate(eff_fps as f32);
            let _ = write_driver_full_config(eff_w, eff_h, eff_fps, dp_mode, cfg.dpvr_rotation);
        }
        self.send_tracking_cmd(TrackingControlCmd::UpdateVrConfig {
            dpvr_mode: cfg.dpvr_mode,
            dpvr_clarity_mode: cfg.dpvr_clarity_mode,
            dpvr_rotation: cfg.dpvr_rotation,
            dpvr_color_mode: cfg.dpvr_color_mode.clone(),
            dpvr_gamma: cfg.dpvr_gamma,
            vr_width: cfg.vr_width,
            vr_height: cfg.vr_height,
            vr_fps: cfg.vr_fps,
        });
    }

    pub fn send_pch_input(&self, ev: InputDeviceEvent) {
        let _ = self.pch_input_tx.send(ev);
    }

    pub fn trigger_test_haptic(&self, side_type: i32, amplitude: f32, duration: f32) {
        let _ = self.haptic_tx.send(ControllerVibrationEvent {
            side_type,
            amplitude,
            duration,
            frequency: 160.0,
        });
    }

    /// Arm Wayland InputCapture edge crossing on `edge`, replacing any running barrier, or
    /// disarm it with `None`.
    pub fn set_edge_capture(&self, edge: Option<PchEdge>) {
        let Ok(mut guard) = self.edge_portal.lock() else {
            return;
        };
        if let Some(prev) = guard.take() {
            prev.stop();
        }
        let exp_niri = self
            .live_cfg
            .read()
            .is_ok_and(|c| c.experimental_niri_pch);
        *guard = edge.map(|edge| {
            if exp_niri {
                spawn_experimental_niri_pch(
                    edge,
                    self.tracking_cmd_tx.clone(),
                    self.pch_input_tx.clone(),
                    Arc::clone(&self.status),
                )
            } else {
                spawn_wayland_pch_barrier(
                    edge,
                    self.tracking_cmd_tx.clone(),
                    self.pch_input_tx.clone(),
                    Arc::clone(&self.status),
                )
            }
        });
    }

    /// Whether an edge-crossing barrier is armed (its portal session is still running).
    pub fn edge_capture_active(&self) -> bool {
        self.edge_portal
            .lock()
            .is_ok_and(|g| g.as_ref().is_some_and(PchPortalHandle::is_alive))
    }

    /// Hand the cursor back to the Linux desktop while it is in the headset.
    pub fn release_edge_cursor(&self) {
        if let Ok(guard) = self.edge_portal.lock()
            && let Some(p) = guard.as_ref()
        {
            p.release_cursor();
        }
    }
}

impl Drop for RuntimeHandle {
    fn drop(&mut self) {
        self.stop();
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
    let runtime_fmt = crate::media::encoder_probe::Format {
        codec: cfg.codec,
        ten_bit: cfg.effective_bit_depth() == 10,
    };
    let mut resolver = crate::media::encoder_probe::Resolver::default();
    (cfg.encoder_backend, cfg.encoder_gpu) = resolver.resolve_for_format(
        cfg.encoder_backend,
        cfg.encoder_gpu.as_deref(),
        runtime_fmt,
    ).await?;
    for (output, sel) in &mut cfg.display_encoders {
        let desktop_fmt = crate::media::encoder_probe::Format {
            codec: cfg.codec,
            ten_bit: cfg.qsv_color.ten_bit(sel.backend, cfg.codec, true),
        };
        let (backend, gpu) = resolver.resolve_for_format(
            sel.backend,
            sel.gpu.as_deref(),
            desktop_fmt,
        ).await?;
        tracing::info!(output = %output, ?backend, ?gpu, "Resolved display encoder override");
        sel.backend = backend;
        sel.gpu = gpu;
    }
    if let Some(ref mut vr_sel) = cfg.vr_encoder {
        let (backend, gpu) = resolver.resolve_for_format(
            vr_sel.backend,
            vr_sel.gpu.as_deref(),
            runtime_fmt,
        ).await?;
        tracing::info!(?backend, ?gpu, "Resolved VR encoder override");
        vr_sel.backend = backend;
        vr_sel.gpu = gpu;
    } else if cfg.encoder_routing == crate::media::gpu::EncoderRouting::Nearest {
        let (backend, gpu) = resolver.resolve_for_format(
            crate::media::encoder::EncoderBackend::Auto,
            None,
            runtime_fmt,
        ).await?;
        tracing::info!(?backend, ?gpu, "Resolved nearest-policy VR encoder");
        cfg.vr_encoder = Some(crate::media::gpu::EncoderSelection::new(backend, gpu));
    }
    // Undo audio default-device switching left behind by a server that exited while streaming.
    crate::media::audio::recover_audio_routing().await;
    crate::desktop::display::set_primary_display(cfg.primary_display.clone());
    vr_hub.set_osc_config(cfg.osc_enabled, cfg.osc_target);
    vr_hub.set_vrcft_mode(cfg.vrcft_output_mode);
    vr_hub.set_vrcft_eye_options(cfg.vrcft_eye_options());
    let (eff_w, eff_h) = cfg.effective_vr_resolution();
    let eff_fps = cfg.effective_vr_fps();
    let dp_mode = cfg.effective_dp_mode();
    vr_hub.set_refresh_rate(eff_fps as f32);
    vr_hub.set_render_resolution(eff_w, eff_h);
    vr_hub.set_dp_mode(dp_mode, cfg.dpvr_rotation);
    let _ = write_driver_full_config(eff_w, eff_h, eff_fps, dp_mode, cfg.dpvr_rotation);
    if let Err(e) = crate::vr::steamvr_install::write_stream_live_gaze(cfg.stream_live_gaze) {
        warn!("{}", crate::tr_fmt!("failed to write the streaming gaze setting for the SteamVR driver: {e}", "为 SteamVR 驱动写入串流视线追踪设置失败：{e}"));
    }
    if let Err(e) = crate::vr::steamvr_install::write_hand_gestures(&cfg.hand_gestures) {
        warn!(err = %e, "{}", crate::i18n::tr("failed to write hand gesture settings for the SteamVR driver", "写入 SteamVR 驱动手势设置失败"));
    }
    // Keep an installed driver in sync with this build (a stale one drops every tracking packet).
    if let Some(msg) = crate::vr::steamvr_install::refresh_installed_driver_logged()
        && let Ok(mut guard) = status.write()
    {
        guard.push_log(msg);
    }
    // The headset may start SteamVR itself; keep the installed input profiles current.
    if crate::vr::steamvr_install::installed_driver_dir()
        .join("driver.vrdrivermanifest")
        .exists()
        && let Err(e) = crate::vr::steamvr_install::ensure_driver_input_profiles()
    {
        warn!(err = %e, "{}", crate::i18n::tr("failed to refresh SteamVR input profiles", "刷新 SteamVR 输入配置文件失败"));
    }

    let live_cfg = Arc::new(RwLock::new(cfg.clone()));
    crate::desktop::hdr::set_live(cfg.desktop_hdr);
    let (clipboard_tx, clipboard_rx) = watch::channel(cfg.desktop_clipboard);

    let (tracking_cmd_tx, _) = broadcast::channel::<TrackingControlCmd>(64);
    let vdisp_mgr = VirtualDisplayManager::with_max_displays(cfg.max_virtual_displays);

    // Populate initial display list off the Tokio async worker thread, and pre-warm
    // the Wayland ScreenCast portal in the background so KeepAlive is never blocked
    // when the headset later sends StartDisplayStreamingRequest.
    {
        let st_c = Arc::clone(&status);
        let mgr_c = vdisp_mgr.clone();
        let capture_source = cfg.capture_source;
        let global_backend = cfg.encoder_backend;
        let routing = cfg.encoder_routing;
        let display_overrides = cfg.display_encoders.clone();
        tokio::spawn(async move {
            mgr_c.clean_up_wayfire_outputs().await;
            let mut displays = tokio::task::spawn_blocking(detect_displays)
                .await
                .unwrap_or_default();
            displays = mgr_c.merge_detected_displays(displays).await;
            let prewarm_portal = crate::desktop::capture::needs_physical_portal(capture_source, global_backend)
                || display_overrides
                    .values()
                    .any(|s| crate::desktop::capture::needs_physical_portal(capture_source, s.backend))
                || (routing == crate::media::gpu::EncoderRouting::Nearest
                    && displays.iter().any(|d| {
                        d.display_type
                            == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical as i32
                            && crate::media::gpu::smart_desktop_selection(&d.display_name)
                                .map(|s| s.backend)
                                .or_else(|| crate::media::gpu::display_gpu(&d.display_name).map(|g| g.preferred()))
                                .is_some_and(|b| crate::desktop::capture::needs_physical_portal(capture_source, b))
                    }));
            if let Ok(mut guard) = st_c.write() {
                guard.displays = displays.clone();
                guard.displays_revision = guard.displays_revision.wrapping_add(1);
                guard.mark_changed();
            }
            if prewarm_portal {
                mgr_c.ensure_physical_monitors_bg(displays);
            }
        });
    }

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let (haptic_tx, _) = broadcast::channel::<ControllerVibrationEvent>(64);
    let (desktop_input_tx, desktop_input_rx) = watch::channel((cfg.desktop_input_tuning.clone(), cfg.back_button_key, None));
    let (pch_input_tx, _) = broadcast::channel::<InputDeviceEvent>(512);

    // Use only successful native niri enumeration, never a synthetic fallback monitor.
    // Debounce two identical snapshots and reject results racing an explicit display edit.
    if crate::desktop::backend::primary().name() == "niri" {
        let st = Arc::clone(&status);
        let manager = vdisp_mgr.clone();
        let commands = tracking_cmd_tx.clone();
        let mut stop = stop_rx.clone();
        tokio::spawn(async move {
            let mut wl_rx = crate::desktop::niri::spawn_output_watch_rx(stop.clone());
            let mut poll_tick = tokio::time::interval(std::time::Duration::from_secs(
                if wl_rx.is_some() { 30 } else { 2 },
            ));
            poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut candidate: Option<Vec<DisplayInfo>> = None;
            let mut confirm_at: Option<tokio::time::Instant> = None;
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    ev = async {
                        match wl_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if ev.is_none() {
                            // Wayland connection closed; drop back to 2s NIRI_SOCKET polling.
                            wl_rx = None;
                            poll_tick = tokio::time::interval(std::time::Duration::from_secs(2));
                            poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                            continue;
                        }
                        confirm_at = Some(tokio::time::Instant::now() + Duration::from_millis(150));
                        continue;
                    }
                    _ = async {
                        match confirm_at {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        confirm_at = None;
                    }
                    _ = poll_tick.tick() => {}
                }
                let revision = st.read().map(|g| g.displays_revision).unwrap_or_default();
                let detected = tokio::task::spawn_blocking(|| crate::desktop::backend::primary().detect_displays()).await.ok().flatten();
                let Some(mut detected) = detected else { candidate = None; continue; };
                // A transient empty scan must not tear down all active streams.
                if detected.is_empty() { candidate = None; continue; }
                let managed_names = manager.managed_output_names();
                let observed: std::collections::HashSet<_> = detected.iter().map(|d| d.display_name.clone()).collect();
                detected = manager.merge_detected_displays(detected).await;
                for d in &mut detected {
                    if managed_names.contains(&d.display_name) && !observed.contains(&d.display_name) { d.connected = false; }
                }
                if candidate.as_ref() != Some(&detected) {
                    candidate = Some(detected);
                    // When event-driven, schedule the confirming snapshot shortly
                    // instead of waiting for the 30s safety-net tick.
                    if wl_rx.is_some() {
                        confirm_at = Some(tokio::time::Instant::now() + Duration::from_millis(200));
                    }
                    continue;
                }
                if let Ok(mut g) = st.write() {
                    if g.displays_revision != revision || g.portal_dialog_active() || g.displays == detected { continue; }
                    g.displays = detected.clone();
                    g.displays_revision = g.displays_revision.wrapping_add(1);
                    g.mark_changed();
                    let _ = commands.send(TrackingControlCmd::RefreshDisplayList(detected));
                }
            }
        });
    }

    let mut service_tasks = Vec::new();
    if let Some(ipc_path) = vr_ipc_socket {
        service_tasks.push(vr_hub.spawn_ipc_server(ipc_path, stop_rx.clone()));
    }

    // Ensure SteamVR OpenVR driver (`driver_pico_linux.so`) is installed, registered in
    // openvrpaths.vrpath, and unblocked in steamvr.vrsettings before SteamVR starts.
    tokio::spawn(async {
        match tokio::task::spawn_blocking(ensure_steamvr_driver_ready).await {
            Ok(Ok(true)) => {
                info!("{}", crate::i18n::tr("SteamVR driver (driver_pico_linux.so) installed/registered/enabled cleanly", "SteamVR 驱动 (driver_pico_linux.so) 已完成安装、注册并启用"));
            }
            Ok(Ok(false)) => {}
            Ok(Err(e)) => {
                warn!(err = %e, "{}", crate::i18n::tr("SteamVR driver auto-setup skipped; run `./steamvr-driver/build.sh` if SteamVR cannot find PICO HMD", "已跳过 SteamVR 驱动自动配置；若 SteamVR 找不到 PICO 头显请运行 `./steamvr-driver/build.sh`"));
            }
            Err(e) => {
                warn!(err = %e, "{}", crate::i18n::tr("SteamVR driver auto-setup task panicked", "SteamVR 驱动自动配置任务发生异常"));
            }
        }
    });

    // Start SteamVR OpenVR driver bridge socket (`~/.local/share/pico-connect-linux/vr-bridge.sock`)
    let (driver_conn_tx, mut driver_conn_rx) = watch::channel(false);
    service_tasks.push(spawn_steamvr_driver_bridge(
        Arc::clone(&vr_hub),
        haptic_tx.clone(),
        driver_conn_tx,
        stop_rx.clone(),
    ));
    {
        let st_c = Arc::clone(&status);
        let cmd_c = tracking_cmd_tx.clone();
        let mut stop_c = stop_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = stop_c.changed() => {
                        if res.is_err() || *stop_c.borrow() { break; }
                    }
                    res = driver_conn_rx.changed() => {
                        if res.is_err() { break; }
                        let connected = *driver_conn_rx.borrow();
                        if let Ok(mut guard) = st_c.write() {
                            guard.steamvr_driver_connected = connected;
                            guard.push_log(if connected {
                                crate::i18n::tr(
                                    "SteamVR driver (driver_pico_linux.so) connected",
                                    "SteamVR 驱动 (driver_pico_linux.so) 已连接",
                                )
                            } else {
                                crate::i18n::tr(
                                    "SteamVR driver disconnected",
                                    "SteamVR 驱动已断开",
                                )
                            });
                        }
                        let _ = cmd_c.send(TrackingControlCmd::SteamVrDriverStateChanged(connected));
                    }
                }
            }
        });
    }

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
        disc_tx.clone(),
        stop_rx.clone(),
    );
    spawn_mdns_discovery(cfg.service_id.clone(), local_port, disc_tx, stop_rx.clone());

    // Start USB bulk watcher
    let (usb_tx, mut usb_rx) = mpsc::channel(8);
    if enable_usb && cfg.network_priority != NetworkPriority::WirelessOnly {
        spawn_usb_watcher(usb_tx, stop_rx.clone(), clipboard_rx.clone());
    }

    // DP-desktop keeper: KWin remembers the PICO DP output as disabled after a DP-VR lease
    // (and the HMD usually drops DP before our session ends, so it cannot be restored then).
    // While no DP-VR session holds it, re-enable it whenever it is connected but undriven,
    // otherwise the HMD's DP desktop (needed to activate USB mode) never comes up.
    if cfg.dpvr_mode {
        let mut keeper_stop = stop_rx.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                tokio::select! {
                    res = keeper_stop.changed() => {
                        if res.is_err() || *keeper_stop.borrow() { break; }
                    }
                    _ = tick.tick() => {
                        if crate::session::dpvr_output_held() || !pico_hmd_connector_needs_enable() {
                            continue;
                        }
                        // `kscreen-doctor -j` can take a second while KWin handles a DP hotplug;
                        // a DP-VR session may take the output meanwhile, so check again last thing.
                        match tokio::task::spawn_blocking(|| {
                            set_pico_hmd_outputs_enabled(true, crate::session::dpvr_output_held)
                        })
                        .await
                        {
                            Ok(Ok(changed)) if !changed.is_empty() => {
                                info!(outputs = ?changed, "{}", crate::i18n::tr("re-enabled PICO DP output in KDE for DP desktop mode", "已在 KDE 中为 DP 桌面模式重新启用 PICO DP 输出"));
                            }
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => debug!("{}", crate::tr_fmt!("DP desktop keeper: {e}", "DP 桌面保持服务：{e}")),
                            Err(e) => debug!("{}", crate::tr_fmt!("DP desktop keeper task failed: {e}", "DP 桌面保持任务失败：{e}")),
                        }
                    }
                }
            }
        });
    }

    // Automatically arm Wayland InputCapture edge barriers when PCH is enabled on Wayland
    // so both CLI and GUI users can slide the mouse off any desktop edge directly into the HMD.
    let auto_pch_handle =
        if cfg.pch_enabled && cfg.pch_edge_capture && cfg.experimental_niri_pch {
            Some(spawn_experimental_niri_pch(
                cfg.pch_edge,
                tracking_cmd_tx.clone(),
                pch_input_tx.clone(),
                Arc::clone(&status),
            ))
        } else if cfg.pch_enabled && cfg.pch_edge_capture && std::env::var("WAYLAND_DISPLAY").is_ok() {
            Some(spawn_wayland_pch_barrier(
                cfg.pch_edge,
                tracking_cmd_tx.clone(),
                pch_input_tx.clone(),
                Arc::clone(&status),
            ))
        } else {
            None
        };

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
        // Headsets whose next Wi-Fi dial skips the PRC1 hello: 10.6.x drops a connection
        // that starts with it. Set from the protocol of each answered handshake (so a PICO
        // Space Pro goes back to PRC1 and its reconnection), flipped when one goes unanswered.
        let rpc_first_peers = Arc::new(Mutex::new(HashSet::<std::net::IpAddr>::new()));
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
                    let priority = live_cfg.read().unwrap().network_priority;
                    let active_kind = refresh_active(&mut sessions);
                    let endpoint = dialed_addr.or_else(|| tcp_sender.peer_addr().parse().ok());
                    if sessions.len() >= MAX_WIFI_PEERS
                        || sessions.iter().any(|s| endpoint.is_some() && s.endpoint == endpoint)
                    {
                        if let Some(addr) = dialed_addr && let Ok(mut set) = dialed_peers.lock() {
                            set.remove(&addr);
                        }
                        continue;
                    }
                    let incoming = if crate::transport::lan::is_wired(tcp_sender.local_addr()) {
                        TransportKind::Lan
                    } else {
                        TransportKind::Tcp
                    };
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
                    let allow_fallback = allow_default_route_dial(priority, active_kind);
                    let should_dial = auto_dial_discovered
                        && priority != NetworkPriority::WiredOnly
                        && sessions.len() < MAX_WIFI_PEERS
                        && !sessions.iter().any(|s| s.endpoint == Some(peer.addr))
                        && dialed_peers
                            .lock()
                            .map(|mut set| set.len() < MAX_WIFI_PEERS && set.insert(peer.addr))
                            .unwrap_or(false);
                    if should_dial {
                        let ready_tx = tcp_ready_tx.clone();
                        let dialed = Arc::clone(&dialed_peers);
                        let rpc_first_set = Arc::clone(&rpc_first_peers);
                        let status = Arc::clone(&status);
                        let service_id = peer.service_id.clone();
                        let method = peer.method;
                        let ip = peer.addr.ip();
                        let (protocol, rpc_first, auto) = {
                            let cur = live_cfg.read().unwrap();
                            let p = cur.protocol;
                            let rf = match p {
                                ProtocolMode::Auto => rpc_first_set.lock().is_ok_and(|s| s.contains(&ip)),
                                ProtocolMode::Modern => false,
                                ProtocolMode::Connect10 => true,
                            };
                            (p, rf, p == ProtocolMode::Auto)
                        };
                        let _ = (protocol, rpc_first, auto);
                        tokio::spawn(async move {
                            let interface = if priority == NetworkPriority::WiredFirst {
                                crate::transport::lan::interface_for(peer.addr)
                            } else {
                                None
                            };
                            if !allow_fallback && interface.is_none() {
                                if let Ok(mut set) = dialed.lock() {
                                    set.remove(&peer.addr);
                                }
                                return;
                            }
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
                            match connect_tcp_on(peer.addr, interface, allow_fallback).await {
                                Ok((sender, rx)) => {
                                    if ready_tx.send((sender, rx, true, Some(peer.addr))).await.is_err()
                                        && let Ok(mut set) = dialed.lock()
                                    {
                                        set.remove(&peer.addr);
                                    }
                                }
                                Err(e) => {
                                    warn!(addr = %peer.addr, err = %e, "{}", crate::i18n::tr("connect to discovered peer failed", "连接已发现的头显节点失败"));
                                    // Brief cooldown before allowing auto-redial
                                    tokio::time::sleep(Duration::from_secs(3)).await;
                                    if let Ok(mut set) = dialed.lock() {
                                        set.remove(&peer.addr);
                                    }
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

#[cfg(test)]
mod tests {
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
}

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
