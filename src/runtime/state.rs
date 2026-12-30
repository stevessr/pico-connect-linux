use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::desktop::input::CursorPolicy;
use crate::discovery::DiscoveredPeer;
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, InputDeviceEvent};
use crate::vr::face_tracking::FaceTrackingMode;
use crate::vr::session::{PoseAdjustment, TrackingOriginLevel};

pub(super) const MAX_LOG_LINES: usize = 250;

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
    /// True when a modded legacy 10.6.6 headset advertised clipboard bridge support.
    pub mod_clipboard: bool,
    /// True when a modded legacy 10.6.6 headset advertised PCH handover bridge support.
    pub mod_pch: bool,
    pub hmd_os: String,
    pub peer_addr: String,
    pub is_usb: bool,
    /// Present when the TCP session is bound to a wired Ethernet interface.
    pub lan_link: Option<crate::transport::lan::LanLinkInfo>,
    pub desktop_streaming: bool,
    pub vr_streaming: bool,
}

impl ConnectedPeerInfo {
    pub fn supports_pch(&self) -> bool {
        crate::session::ProtocolProfile::from_version(&self.protocol_version).modern()
            || self.mod_pch
    }

    pub fn supports_clipboard(&self) -> bool {
        crate::session::ProtocolProfile::from_version(&self.protocol_version).modern()
            || self.mod_clipboard
    }

    pub fn is_lan(&self) -> bool {
        !self.is_usb && self.lan_link.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostTcpLinkTelemetry {
    pub sampled_at: std::time::Instant,
    pub rtt_us: u32,
    pub unsent_bytes: u32,
    pub retrans: u32,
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
    pub(super) discovery_seen: HashMap<SocketAddr, std::time::Instant>,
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
    pub host_tcp_link: Option<HostTcpLinkTelemetry>,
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
            host_tcp_link: None,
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
        self.host_tcp_link = None;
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
            if old.service_id != peer.service_id || old.method != peer.method {
                *old = peer;
                self.mark_changed();
            }
        } else {
            self.discovered_peers.push(peer);
            self.mark_changed();
        }
    }

    pub(super) fn expire_discovery(&mut self, now: std::time::Instant) -> bool {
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
