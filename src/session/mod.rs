//! Complete PICO Connect v20.6.7 Peer Session state machine.
//!
//! Drives the entire wire protocol over an established TCP or USB multiplexed transport:
//! - Channel 0: `ps_rpc::StreamingServer` (peer handshake, KeepAlive, NTP ClockSync,
//!   `AllocateSwitchChannelEvent` for `"PICOConnect"`)
//! - Switch Channel (e.g. ch 1): `ps_rpc::EventServer` for all PICO Connect Desktop & VR RPCs
//! - Dynamic Media Channels:
//!   - Desktop video channel(s) + HMD keyframe back-channel (`0xBD 0x01`)
//!   - VR dual-eye video channels (`left_eye`, `right_eye`) + HMD keyframe back-channel
//!   - Audio speaker channel (`kSend`, PC -> HMD 48kHz s16le stereo PCM)
//!   - Audio mic channel (`kReceive`, HMD -> PC 48kHz s16le stereo PCM)
//!   - VR `EventStream` channel (`EventServer`, 6DoF poses, controller buttons, FOV/IPD, haptics)

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

// 10.6.6 starts reading TCP before PeerServiceManager registers the new socket.
// An immediate cmd 101 can succeed while both switch proxies fail to attach.
const TCP_REGISTRATION_GRACE: Duration = Duration::from_millis(150);
const TCP_SWITCH_TIMEOUT: Duration = Duration::from_secs(5);

use bytes::Bytes;
use prost::Message;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, info, trace, warn};
use uuid::Uuid;

use crate::desktop::capture::spawn_desktop_video_streamer;
use crate::desktop::cursor::CursorStyleObserver;
use crate::desktop::display::{
    apply_os_display_layout, detect_displays, detect_logical_rects, fill_missing_display_rects,
    set_pico_hmd_outputs_enabled,
};
use crate::desktop::input::FlickCalibration;
pub(crate) type LiveDesktopInput = (Option<DesktopInputTuning>, Option<u16>, Option<FlickCalibration>);
use crate::desktop::input::{CursorPolicy, DesktopInputTuning, TouchConfig, VirtualInputDevice, is_headset_keyboard, is_input_reset};
use crate::desktop::pch_portal::PchEdge;
use crate::desktop::virtual_display::VirtualDisplayManager;
use crate::desktop::budget::{self, DesktopBudget, Rates};
use crate::media::bitrate::{AdaptiveBitrate, UsbBitrateGuard};
use crate::media::audio::{
    AUDIO_CHANNELS, AUDIO_SAMPLE_DEPTH, AUDIO_SAMPLE_RATE, spawn_audio_receiver,
    spawn_audio_sender,
};
use crate::media::dynamic_packet::{VideoPacketFormat, CONTROL_REQUEST_KEYFRAME, parse_control_packet};
use crate::media::encoder::{CaptureSource, EncoderBackend, VideoEncoderConfig};
use crate::media::gpu::{EncoderRouting, EncoderSelection};
use crate::proto::ps_rpc::audio_codec_config::AudioCodecType;
use crate::proto::ps_rpc::package_config::PackageType;
use crate::proto::ps_rpc::pico_connect::{
    AddVirtualDisplayRequest, AddVirtualDisplayResponse, ApplyConnectPermissionRequest,
    ApplyConnectPermissionResponse, BodyTrackerConfig, ChangeAudioPauseStateEvent,
    ChangeAudioStreamParamEvent, ChangeBodyTrackerConfigEvent, ChangeConfigEvent,
    ChangeDisplayStreamingParamRequest, ChangeDisplayStreamingParamResponse,
    ChangeDisplayWindowLayoutEvent, ChangeFrameRateEvent, ChangeHalfFrameRateFlagEvent,
    CloseDisplayRequest, CloseDisplayResponse,
    ConnectToExternalDeviceRequest, ConnectToExternalDeviceResponse, DesktopStreamingHmdEvent,
    DevicePoseAdjustmentEvent, DisconnectFromPeerDeviceRequest, DisconnectFromPeerDeviceResponse,
    DisplayInfo, DisplayStreamingParam, DisplayType, DynamicCommandEvent, GetSteamVrStateRequest,
    GetSteamVrStateResponse, InitializeSteamVrDriverRequest, InitializeSteamVrDriverResponse,
    InputDeviceEvent, InputDeviceType, LaunchDisplayRequest, LaunchDisplayResponse,
    LaunchSteamVrRequest, LaunchSteamVrResponse, MotionEvent, MouseCursorStyle,
    MouseCursorStyleEvent, MultiMotionEvent, MultipleTouchEvent, OperateGameEnvCheckEvent,
    PchActiveEvent, PchEnableEvent, PchRequestEvent, PchWindowMapEvent, PicoConnectAppInfo,
    PicoConnectStateType, ResetConnectPermissionEvent, Resolution, SetDisplayResolutionRequest,
    SetDisplayResolutionResponse, SetPrivacyModeRequest, SetPrivacyModeResponse,
    SetStreamingSessionParamRequest, SetStreamingSessionParamResponse, StartDisplayDetectRequest,
    StartDisplayDetectResponse, StartDisplayStreamingRequest, StartDisplayStreamingResponse,
    StartSteamVrDriverRequest, StartSteamVrDriverResponse, StartSteamVrStreamingRequest,
    StartSteamVrStreamingResponse, SteamVrState, StopDisplayDetectRequest,
    StopDisplayDetectResponse, StopDisplayStreamingRequest, StopDisplayStreamingResponse,
    StopSteamVrDriverRequest, StopSteamVrDriverResponse, StopSteamVrStreamingRequest,
    StopSteamVrStreamingResponse, StreamingContentType, UpdateDesktopStreamingStatisticsEvent,
    UpdateDeviceStateEvent, UpdateDisplayLayoutEvent, UpdateGameEnvStateEvent,
    UpdateSteamVrStateEvent, UpdateStreamingStatisticsEvent, XrShellInputButtonEvent,
};
use crate::proto::ps_rpc::video_codec_config::{VideoBitDepth, VideoCodecType};
use crate::proto::ps_rpc::{
    AllocateSwitchChannelEvent, AudioCodecConfig, AudioStream, BodyJointLocationsEvent,
    ChangeBodyTrackingStateEvent, ChangeEyeTrackingStateEvent, ChangeFaceTrackingStateEvent,
    ChangeHandTrackingStateEvent, ClockSyncReq, ClockSyncResp, CompatibleConnectPeerServiceReq,
    CompatibleConnectPeerServiceResp, CompatibleServiceEventNotify, ConnectPeerServiceReq,
    ConnectPeerServiceResp, ConnectionConfig, ConnectionType, ControllerButtonEvent,
    ControllerStateEvent, ControllerVibrationEvent, CreateSessionReq, CreateSessionResp,
    DeviceBatteryVolumesEvent, DeviceInfo, DevicePoseEvent, DeviceTrackingOriginEvent,
    DeviceType, Direction, DisconnectPeerServiceReq, DisconnectPeerServiceResp, EventMessage,
    EventStream, EyeTrackingDataEvent, FacialSimulationDataEvent, FovChangedEvent,
    HandJointLocationsEvent, IpdChangedEvent, KeepAliveReq, KeepAliveResp, PackageConfig,
    ReleaseSwitchChannelEvent, ServiceInfo, SessionParam, SideType,
    StartBodyTrackingCalibAppEvent, StreamingServiceType, UpdateBodyTrackerStateEvent,
    UpdateBodyTrackingStateEvent, UpdateLocalSpaceHeightEvent, UpdateSessionStateReq,
    UpdateSessionStateResp, VideoCodecConfig, VideoStream, ViewLocationsEvent,
};
use crate::proto::{err_result, event_types, make_event_message, ok_result};
use crate::rpc::wire::{
    RpcMessage, decode_rpc, encode_event_message, encode_notify_event_message,
    encode_request_proto, encode_response_event_message, encode_response_proto, event_cmd,
    streaming_cmd,
};
use crate::runtime::{ConnectedPeerInfo, RuntimeState, TrackingControlCmd, push_runtime_log};
use crate::transport::{
    CHANNEL_RPC_MAIN, TransportPacket,
    tcp::{PeerSender, UsbLinkSpeed},
};
use crate::vr::face_tracking::{FaceTrackingMode, VrcftOutputMode};
use crate::vr::session::{
    BODY_TRACKER_JOINTS, PoseAdjustment, TrackingOriginLevel, VrFrameSource, VrTrackingHub,
    spawn_vr_stereo_streamer,
};
use crate::vr::steamvr_install::{launch_or_restart_steamvr_for_driver, write_driver_full_config};

fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as i64
}

fn now_ms() -> i64 {
    now_us() / 1000
}

/// How long a VR session waits for SetStreamingSessionParamResponse to bind the eye streams
/// before sending on its own channel ids.
const VR_BIND_TIMEOUT: Duration = Duration::from_secs(5);


/// How long the headset may take to confirm a PCH request before input goes back to Linux.
/// Leaves room for Wi-Fi power-save wakeups and a slow first activation.
const PCH_CONFIRM_TIMEOUT: Duration = Duration::from_millis(2500);

/// Time since the PCH request whose confirmation is due at `deadline`.
fn pch_confirm_wait(deadline: tokio::time::Instant, now: tokio::time::Instant) -> Duration {
    PCH_CONFIRM_TIMEOUT.saturating_sub(deadline.saturating_duration_since(now))
}


/// Cap each display's reported refresh rate (`refresh_rate_khz`, millihertz) at `fps`.
fn cap_refresh_rates(displays: &[DisplayInfo], fps: u32) -> Vec<DisplayInfo> {
    let cap = if fps == 0 {
        (crate::refresh_rate::MAX_DESKTOP_FPS * 1000) as i32
    } else {
        (fps.clamp(15, crate::refresh_rate::MAX_DESKTOP_FPS) * 1000) as i32
    };
    let fallback = if fps == 0 { 60_000 } else { cap };
    displays
        .iter()
        .cloned()
        .map(|mut d| {
            if d.refresh_rate_khz <= 0 {
                d.refresh_rate_khz = fallback;
            } else if d.refresh_rate_khz > cap {
                d.refresh_rate_khz = cap;
            }
            d
        })
        .collect()
}

/// Manages a single connected PICO XR headset over TCP or USB.
pub struct PeerSession {
    session_id: u64,
    // One permit per role, not per display or TCP link. Dropping a failed
    // session also releases its permits without requiring a disconnect RPC.
    desktop_control: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
    vr_control: Option<tokio::sync::OwnedSemaphorePermit>,
    vr_setup_until: Option<Instant>,
    cfg: ServerConfig,
    sender: PeerSender,
    vr_hub: Arc<VrTrackingHub>,
    status: Option<Arc<RwLock<RuntimeState>>>,
    vdisp_mgr: VirtualDisplayManager,
    vdisp_done_tx: mpsc::UnboundedSender<AddVirtualDisplayDone>,
    vdisp_done_rx: Option<mpsc::UnboundedReceiver<AddVirtualDisplayDone>>,
    haptic_rx: Option<broadcast::Receiver<ControllerVibrationEvent>>,
    tracking_cmd_rx: Option<broadcast::Receiver<TrackingControlCmd>>,
    tracking_cmd_tx: Option<broadcast::Sender<TrackingControlCmd>>,
    desktop_input_rx: Option<watch::Receiver<LiveDesktopInput>>,
    calibration: Option<FlickCalibration>,
    pch_input_rx: Option<broadcast::Receiver<InputDeviceEvent>>,
    /// True while PC's Wayland InputCapture holds the cursor and requested PCH handover to HMD.
    pch_requested_by_pc: bool,
    // Do not inject a desktop IME event into an exclusive PCH capture. Replay it only
    // after the capture backend acknowledges that Linux owns keyboard focus again.
    pch_keyboard_pending: Vec<InputDeviceEvent>,
    /// Report the first packet per keyboard type, never the keys or typed text.
    keyboard_sources: std::collections::HashSet<InputDeviceType>,
    screen_keyboard: crate::desktop::keyboard::ScreenKeyboard,
    pch_keyboard_releasing: bool,
    /// Timestamp when the current PCH reverse-control handover started (grace period against initial edge hover).
    pch_activated_at: Option<Instant>,
    pending_pch_activation: Option<PendingPchActivation>,
    /// Display the confirmed handover left from; only meaningful while `pch_activated_at` is set.
    pch_active_display: Option<u64>,
    pch_retry_after: Option<tokio::time::Instant>,
    /// True once the HMD cursor has exited the PC desktop window (`HOVER_EXIT` or `inDisplayRegion=false`).
    pch_left_pc_window: bool,
    stop_rx: Option<watch::Receiver<bool>>,
    clipboard_rx: Option<watch::Receiver<bool>>,
    clipboard: Option<crate::clipboard::Bridge>,
    input: VirtualInputDevice,
    next_req_id: AtomicU32,
    next_channel: u8,
    /// Local RX switch channel we allocated & announced to HMD (`AllocateSwitchChannelEvent`).
    local_switch_channel: Option<u8>,
    /// Remote TX switch channel HMD allocated & announced to us (`AllocateSwitchChannelEvent`).
    remote_switch_channel: Option<u8>,
    /// Remote TX switch channel the HMD allocated for its `"PDC"` switch device. The headset
    /// routes every switch event by the connection it arrives on, and tracking-state events
    /// (`ChangeHandTrackingStateEvent`, `ChangeFaceTrackingStateEvent`, ...) are handled by
    /// `SwitchPDCDevice` only: sent on the PICO Connect channel the 10.6.6 app drops them with
    /// `switch_pico_connect_device.cpp: NotifyReceiveSwitchEvent: invalid event type=`.
    remote_pdc_channel: Option<u8>,
    desktop_event_channel: Option<u8>,
    remote_event_channel: Option<u8>,
    desktop_session_id: Option<Vec<u8>>,
    desktop_event_stream: Option<EventStream>,
    desktop_video_streams: HashMap<String, VideoStream>,
    pending_desktop: Option<PendingDesktop>,
    desktop_workers: budget::Workers,
    desktop_demands: Rates,
    adaptive_resolutions: HashMap<String, crate::desktop::dynamic_resolution::AdaptiveResolution>,
    adaptive_resolution_last_change: Option<Instant>,
    vr_video_stream_ids: Vec<Vec<u8>>,
    /// The exact negotiated coded dimensions/codec, not the SteamVR render target.
    vr_video_codec_config: Option<VideoCodecConfig>,
    video_sample: Option<(Instant, HashMap<Vec<u8>, (u8,u64,u64)>)>,
    video_sample_scratch: HashMap<Vec<u8>, (u8,u64,u64)>,
    modern_panel_wire_sent_at: Option<Instant>,
    wired_cache: Option<(bool, Option<std::net::SocketAddr>, bool)>,
    vr_event_channel: Option<u8>,
    connection_id: String,
    hmd_device_info: Option<DeviceInfo>,
    hmd_service_version: Option<String>,
    channel_roles: HashMap<u8, ChannelRole>,
    displays: Vec<DisplayInfo>,
    /// PCH window mappings successfully sent to this headset.
    pch_window_maps: BTreeMap<String, PchWindowMapEvent>,
    /// True once any mapping was sent. The headset only gets them when it opens the desktop;
    /// until then a handover cannot be checked against them and must still go through.
    pch_maps_sent: bool,
    active_desktop: HashMap<String, ActiveStreamGroup>,
    active_vr: Option<ActiveStreamGroup>,
    vr_gpu_priority: Option<crate::desktop::nvidia_budget::VrPriority>,
    session_gpu_monitor: Option<Arc<crate::desktop::nvidia_budget::Monitor>>,
    active_audio: Option<ActiveAudio>,
    active_audio_streams: Vec<AudioStream>,
    audio_paused: Arc<AtomicBool>,
    cursor_observer: Option<CursorStyleObserver>,
    vr_event_scratch: EventMessage,
    vr_pose_scratch: DevicePoseEvent,
    /// Remote TX channel handles keyed by `stream_id`, updated when `SetStreamingSessionParamResponse`
    /// returns the HMD's allocated remote RX channel numbers.
    video_tx_channels: HashMap<Vec<u8>, (Arc<AtomicU8>, mpsc::Sender<()>)>,
    audio_tx_channels: HashMap<Vec<u8>, Arc<AtomicU8>>,
    remote_mic_channel: Option<(Vec<u8>, u8)>,
    vr_driver_width: u32,
    vr_driver_height: u32,
    /// Per-eye size for headsets with a fixed panel cap (e.g. PICO 4 Ultra 2160x2160), or `None`
    /// for the configured resolution. Evaluated as soon as the HMD identifies itself so SteamVR
    /// allocates matching render targets instead of the Space Pro default.
    headset_render_resolution: Option<(u32, u32)>,
    /// Device name the panel resolution decision was last evaluated for.
    render_size_device: Option<String>,
    vr_driver_fps: u32,
    vr_config_dirty: bool,
    /// Present only for a negotiated, non-USB stereo session.
    vr_abr: Option<VrBitrate>,
    /// Present only for a negotiated USB stereo session.
    usb_vr_guard: Option<UsbVrBitrate>,
    /// Stage 1: Channel 0 `ConnectPeerService` discovery/standby link is active.
    peer_connected: bool,
    /// Stage 2: Headset actually connected via `ConnectToExternalDeviceRequest` (or active stream).
    app_connected: bool,
    /// Set once the session loop has ended: teardown must not publish this session as the
    /// connected peer again (a reconnect may already have replaced it).
    closing: bool,
    /// This session disabled the PICO DP output in KWin so the SteamVR driver could lease it;
    /// re-enable it (DP desktop mode) when the session ends.
    dp_output_released: Arc<AtomicBool>,
    /// Set to stop the background "keep the PICO DP output away from KDE" watcher.
    dp_watch_stop: Arc<AtomicBool>,
    /// Whether the HMD has been told the real `game.dpMode` (see `connection_config_json`).
    dp_announced: bool,
    /// Last DP-VR `SetStreamingSessionParamRequest` (content type + session param), kept so it
    /// can be re-sent while the HMD rejects it until the DP-VR signal is up.
    dpvr_session_param: Option<(i32, SessionParam)>,
    dpvr_param_retry_at: Option<tokio::time::Instant>,
    dpvr_param_retries: u32,
    /// DP-VR switch pacing / stuck-start recovery while a DP-VR session runs.
    dpvr_switch: Option<DpvrSwitch>,
}

impl PeerSession {
    pub fn new(cfg: ServerConfig, sender: PeerSender, vr_hub: Arc<VrTrackingHub>) -> Self {
        Self::with_runtime(cfg, sender, vr_hub, None, None, None, None)
    }

    pub fn with_runtime(
        cfg: ServerConfig,
        sender: PeerSender,
        vr_hub: Arc<VrTrackingHub>,
        status: Option<Arc<RwLock<RuntimeState>>>,
        haptic_rx: Option<broadcast::Receiver<ControllerVibrationEvent>>,
        tracking_cmd_rx: Option<broadcast::Receiver<TrackingControlCmd>>,
        stop_rx: Option<watch::Receiver<bool>>,
    ) -> Self {
        let max_virtual_displays = cfg.max_virtual_displays;
        let (eff_w, eff_h) = cfg.effective_vr_resolution();
        let vr_w = (eff_w.clamp(320, 8192)) & !1;
        let vr_h = (eff_h.clamp(320, 8192)) & !1;
        let vr_fps = cfg.effective_vr_fps();
        let initial_displays = status
            .as_ref()
            .and_then(|s| s.read().ok().map(|g| g.displays.clone()))
            .unwrap_or_default();
        let input = VirtualInputDevice::inactive();
        let (vdisp_done_tx, vdisp_done_rx) = mpsc::unbounded_channel();
        Self {
            session_id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            desktop_control: None,
            vr_control: None,
            vr_setup_until: None,
            cfg,
            sender,
            vr_hub,
            status,
            vdisp_mgr: VirtualDisplayManager::with_max_displays(max_virtual_displays),
            vdisp_done_tx,
            vdisp_done_rx: Some(vdisp_done_rx),
            haptic_rx,
            tracking_cmd_rx,
            tracking_cmd_tx: None,
            desktop_input_rx: None,
            calibration: None,
            pch_input_rx: None,
            pch_requested_by_pc: false,
            pch_keyboard_pending: Vec::new(),
            keyboard_sources: Default::default(),
            screen_keyboard: Default::default(),
            pch_keyboard_releasing: false,
            pch_activated_at: None,
            pending_pch_activation: None,
            pch_active_display: None,
            pch_retry_after: None,
            pch_left_pc_window: false,
            stop_rx,
            clipboard_rx: None,
            clipboard: None,
            input,
            next_req_id: AtomicU32::new(1),
            next_channel: 1,
            local_switch_channel: None,
            remote_switch_channel: None,
            remote_pdc_channel: None,
            desktop_event_channel: None,
            remote_event_channel: None,
            desktop_session_id: None,
            desktop_event_stream: None,
            desktop_video_streams: HashMap::new(),
            pending_desktop: None,
            desktop_workers: Default::default(),
            desktop_demands: Rates::new(),
            adaptive_resolutions: HashMap::new(),
            adaptive_resolution_last_change: None,
            vr_video_stream_ids: Vec::new(),
            vr_video_codec_config: None,
            video_sample: None,
            video_sample_scratch: HashMap::new(),
            modern_panel_wire_sent_at: None,
            wired_cache: None,
            vr_event_channel: None,
            connection_id: Uuid::new_v4().to_string(),
            hmd_device_info: None,
            hmd_service_version: None,
            channel_roles: HashMap::new(),
            displays: initial_displays,
            pch_window_maps: BTreeMap::new(),
            pch_maps_sent: false,
            active_desktop: HashMap::new(),
            active_vr: None,
            vr_gpu_priority: None,
            session_gpu_monitor: None,
            active_audio: None,
            active_audio_streams: Vec::new(),
            audio_paused: Arc::new(AtomicBool::new(false)),
            cursor_observer: None,
            vr_event_scratch: EventMessage::default(),
            vr_pose_scratch: DevicePoseEvent::default(),
            video_tx_channels: HashMap::new(),
            audio_tx_channels: HashMap::new(),
            remote_mic_channel: None,
            vr_driver_width: vr_w,
            vr_driver_height: vr_h,
            vr_driver_fps: vr_fps,
            vr_config_dirty: false,
            vr_abr: None,
            usb_vr_guard: None,
            headset_render_resolution: None,
            render_size_device: None,
            peer_connected: false,
            app_connected: false,
            closing: false,
            dp_output_released: Arc::new(AtomicBool::new(false)),
            dp_watch_stop: Arc::new(AtomicBool::new(true)),
            dp_announced: false,
            dpvr_session_param: None,
            dpvr_param_retry_at: None,
            dpvr_param_retries: 0,
            dpvr_switch: None,
        }
    }

    /// Fix the driver's render size to the headset's physical panel resolution when it uses
    /// Fixed-AADT only (10.6.6 / PICO 4 Ultra) rather than Space Pro's ET-AADT high-res target.
    ///
    /// SteamVR asks the driver for the recommended render target size once, when the HMD is
    /// activated, and never again. Deciding the size only when streaming starts therefore
    /// leaves SteamVR rendering at the configured default (e.g. 3840) while the driver already
    /// samples a 2160 region of that texture, cropping the picture. Deciding it as soon as the
    /// headset identifies itself keeps the driver, the persisted driver config and the
    /// encoder in agreement from the next SteamVR start onwards.
    fn apply_headset_render_resolution(&mut self) {
        // Re-evaluated from the session loop: the headset reports its name through several
        // different requests, so key the decision on the name rather than on one call site.
        let device = self.hmd_device_info.as_ref().map(|d| d.device_name.as_str());
        if !update_render_size_device_name(&mut self.render_size_device, device) {
            return;
        }
        if !self.hmd_device_info.as_ref().is_some_and(|d| is_p4u_device_name(&d.device_name)) {
            return;
        }
        let size = (P4U_PER_EYE_RES, P4U_PER_EYE_RES);
        if self.headset_render_resolution == Some(size) {
            return;
        }
        self.headset_render_resolution = Some(size);
        info!(
            per_eye_w = size.0,
            per_eye_h = size.1,
            "{}",
            crate::i18n::tr("10.6.6 Fixed-AADT headset detected: using its physical panel render resolution per eye", "检测到 10.6.6 Fixed-AADT 头显：按物理面板分辨率作为单眼渲染分辨率")
        );
        if self.active_vr.is_none() {
            self.apply_cfg_to_vr_driver();
        }
    }

    /// Per-eye render size for the connected headset: Fixed-AADT headsets (PICO 4 Ultra)
    /// render at their physical panel resolution before Fixed-AADT compression.
    fn session_vr_resolution(&self) -> (u32, u32) {
        match self.headset_render_resolution {
            Some(size) => size,
            None => self.cfg.effective_vr_resolution(),
        }
    }

    fn apply_cfg_to_vr_driver(&mut self) {
        let (eff_w, eff_h) = self.session_vr_resolution();
        let eff_fps = self.cfg.effective_vr_fps();
        let dp_mode = self.cfg.effective_dp_mode();
        self.vr_driver_width = eff_w;
        self.vr_driver_height = eff_h;
        self.vr_driver_fps = eff_fps;
        self.vr_config_dirty = false;
        if !self.tracking_focus() { return; }
        self.vr_hub.set_render_resolution(eff_w, eff_h);
        self.vr_hub.set_dp_mode(dp_mode, self.cfg.dpvr_rotation);
        self.vr_hub.set_refresh_rate(eff_fps as f32);
        let _ = write_driver_full_config(eff_w, eff_h, eff_fps, dp_mode, self.cfg.dpvr_rotation);
    }

    fn local_service_version(&self) -> String {
        self.hmd_service_version
            .clone()
            .unwrap_or_else(|| self.cfg.local_service_info().service_version)
    }

    fn local_service_info(&self) -> ServiceInfo {
        ServiceInfo {
            service_version: self.local_service_version(),
            ..self.cfg.local_service_info()
        }
    }

    pub fn with_virtual_displays(mut self, vdisp_mgr: VirtualDisplayManager) -> Self {
        self.vdisp_mgr = vdisp_mgr;
        self
    }

    pub(crate) fn with_desktop_input(mut self, mut rx: watch::Receiver<LiveDesktopInput>) -> Self {
        self.apply_desktop_input(rx.borrow_and_update().clone());
        self.desktop_input_rx = Some(rx);
        self
    }

    fn apply_desktop_input(&mut self, (tuning, back, calibration): LiveDesktopInput) {
        self.input.configure_desktop_input(tuning.as_ref(), back, calibration.clone());
        self.cfg.desktop_input_tuning = tuning;
        self.cfg.back_button_key = back;
        self.calibration = calibration;
    }

    pub fn with_pch_input(mut self, pch_input_rx: broadcast::Receiver<InputDeviceEvent>) -> Self {
        self.pch_input_rx = Some(pch_input_rx);
        self
    }

    pub fn with_clipboard(mut self, mut rx: watch::Receiver<bool>) -> Self {
        // The config snapshot may predate an outbound TCP handshake or a UI toggle.
        let enabled = *rx.borrow_and_update();
        self.cfg.desktop_clipboard = enabled && rx.has_changed().is_ok();
        self.clipboard_rx = Some(rx);
        self
    }

    fn clipboard_connected(&self) -> bool {
        self.app_connected && self.peer_connected && !self.closing && !self.uses_legacy_protocol()
    }

    fn sync_clipboard(&mut self) {
        let connected = self.clipboard_connected();
        let grant = crate::clipboard::Grant(self.clipboard_rx.clone());
        if connected && self.cfg.desktop_clipboard && grant.active() {
            self.clipboard
                .get_or_insert_with(|| crate::clipboard::Bridge::new(grant));
        } else {
            // Also drops any update retained while the transport was congested.
            self.clipboard = None;
        }
    }

    fn tick_clipboard(&mut self) -> anyhow::Result<()> {
        self.sync_clipboard();
        let channel = self.remote_switch_channel.or(self.local_switch_channel);
        if let Some(bridge) = &mut self.clipboard {
            bridge.flush(|wire| match channel {
                Some(ch) => self.sender.try_send_ctrl(ch, wire),
                None => Ok(false),
            })?;
        }
        Ok(())
    }

    fn sanitize_config_json(&self, contents: String) -> String {
        let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&contents) else {
            return contents;
        };
        if self.uses_legacy_protocol() {
            if let Some(game) = json.get_mut("game").and_then(|v| v.as_object_mut()) {
                game.insert("dpMode".into(), serde_json::json!(0));
                game.insert("bitDepth".into(), serde_json::json!(8));
            }
            if let Some(connect) = json.get_mut("connect").and_then(|v| v.as_object_mut()) {
                connect.insert("autoKmReverseControl".into(), serde_json::json!(false));
            }
            if let Some(desktop) = json.get_mut("desktop").and_then(|v| v.as_object_mut()) {
                desktop.insert("clipboard".into(), serde_json::json!(false));
            }
            return json.to_string();
        }
        // An older queued picture-settings broadcast cannot re-enable sharing.
        if let Some(flag) = json.pointer_mut("/desktop/clipboard") {
            *flag = self
                .clipboard_rx
                .as_ref()
                .map_or(self.cfg.desktop_clipboard, |rx| *rx.borrow())
                .into();
            return json.to_string();
        }
        contents
    }

    pub fn with_rpc_first_dial(self, _rpc_first: bool) -> Self {
        self
    }

    pub fn with_tracking_cmd_tx(
        mut self,
        tracking_cmd_tx: broadcast::Sender<TrackingControlCmd>,
    ) -> Self {
        self.tracking_cmd_tx = Some(tracking_cmd_tx);
        self
    }

    fn sync_displays_to_runtime(&mut self) {
        self.input.set_layout(&self.displays);
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard.desktop_peer().is_none_or(|p| p.session_id == self.session_id)
        {
            guard.displays = self.displays.clone();
            guard.displays_revision = guard.displays_revision.wrapping_add(1);
            guard.mark_changed();
        }
    }

    async fn finish_add_virtual_display(&mut self, done: AddVirtualDisplayDone) -> anyhow::Result<()> {
        let resp = match done.res {
            Ok((vdisp, _node_id)) => {
                let (w, h) = vdisp
                    .current_resolution
                    .as_ref()
                    .map(|r| (r.width, r.height))
                    .unwrap_or((1920.0, 1080.0));
                let map_ev = PchWindowMapEvent {
                    container_id: vdisp.display_id.clone(),
                    display_id: vdisp.display_id.clone(),
                    delete: false,
                    desktop_origin_x: vdisp.origin_x,
                    desktop_origin_y: vdisp.origin_y,
                    desktop_width: w,
                    desktop_height: h,
                };
                self.displays = crate::desktop::virtual_display::merge_display_lists(std::mem::take(&mut self.displays), vec![vdisp.clone()]);
                self.sync_displays_to_runtime();
                push_runtime_log(
                    &self.status,
                    format!("Created virtual display: {}", vdisp.display_name),
                );
                if !self.uses_legacy_protocol() {
                    let _ = self
                        .send_switch_notify(event_types::PCH_WINDOW_MAP, &map_ev)
                        .await;
                }
                AddVirtualDisplayResponse {
                    request_id: done.request_id,
                    result: ok_result(),
                    display_info: Some(vdisp),
                }
            }
            Err(e) => {
                warn!(err = %e, "{}", crate::i18n::tr("AddVirtualDisplayRequest rejected or failed", "AddVirtualDisplayRequest 被拒绝或失败"));
                push_runtime_log(
                    &self.status,
                    crate::tr_fmt!("Virtual display creation cancelled/failed: {e}", "创建虚拟显示器已取消或失败: {e}"),
                );
                AddVirtualDisplayResponse {
                    request_id: done.request_id,
                    result: err_result(
                        -1,
                        format!("Virtual display creation cancelled/failed: {e}"),
                    ),
                    display_info: None,
                }
            }
        };
        self.reply_event(
            done.reply_req_id,
            done.channel,
            event_types::ADD_VIRTUAL_DISPLAY_RESP,
            &resp,
        )
        .await
    }

    fn open_desktop_input(&mut self) {
        let mut input = VirtualInputDevice::try_open_with_touch(TouchConfig {
            enabled: self.cfg.touch_enabled,
            output: self.cfg.touch_output.clone(),
        });
        input.configure_desktop_input(self.cfg.desktop_input_tuning.as_ref(), self.cfg.back_button_key, self.calibration.clone());
        if let Some(policy) = self.cfg.cursor_policy {
            input.set_cursor_policy(policy);
        }
        input.set_layout(&self.displays);
        if self.cfg.desktop_touch {
            input.switch_touch_mode(true, &self.displays);
        }
        self.input = input;
        self.cursor_observer = CursorStyleObserver::try_open();
    }

    fn tracking_focus(&self) -> bool {
        self.app_connected && self.vr_hub.held_by(self.session_id)
    }

    fn try_control(&mut self, role: Control) -> bool {
        if !self.app_connected || self.closing {
            return false;
        }
        let Some(status) = &self.status else {
            return true;
        };
        if role == Control::SteamVr {
            if self.vr_control.is_none() {
                let Ok(st) = status.read() else { return false };
                let Ok(permit) = st.vr_slot.clone().try_acquire_owned() else {
                    return false;
                };
                self.vr_control = Some(permit);
                drop(st);
                self.update_connected_status();
                self.sync_controller_model();
                self.apply_headset_render_resolution();
            }
            // Launch/initialize can precede the first frame. Do not leave
            // the driver reserved forever if the client abandons setup.
            self.vr_setup_until = Some(Instant::now() + Duration::from_secs(45));
        } else if self.desktop_control.is_none() {
            let Ok(st) = status.read() else { return false };
            let Ok(permit) = st.desktop_slot.clone().try_acquire_owned() else {
                return false;
            };
            self.desktop_control = Some(Arc::new(permit));
        }
        true
    }

    fn release_vr_control(&mut self) {
        self.vr_setup_until = None;
        if let Some(_permit) = self.vr_control.take() {
            self.update_connected_status();
        }
    }

    fn release_idle_desktop(&mut self) {
        if self.pending_desktop.is_none() && self.active_desktop.is_empty() && self.desktop_control.is_some() {
            self.release_pch_on_disconnect();
            self.input = VirtualInputDevice::inactive();
            self.cursor_observer = None;
            self.desktop_control = None;
        }
    }

    fn update_connected_status(&self) {
        if !self.app_connected || self.closing {
            return;
        }
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            let (hmd_name, hmd_os) = self
                .hmd_device_info
                .as_ref()
                .map(|d| (d.device_name.clone(), d.device_os_type.clone()))
                .unwrap_or_else(|| ("PICO HMD".to_string(), "Android".to_string()));
            let hmd_model = crate::headset::HeadsetModel::from_device_name(&hmd_name);
            if self.vr_control.is_some() {
                guard.vr_reservation = Some(self.session_id);
            } else if guard.vr_reservation == Some(self.session_id) {
                guard.vr_reservation = None;
            }
            guard.connected_peers.insert(
                self.session_id,
                ConnectedPeerInfo {
                    session_id: self.session_id,
                    protocol_version: self.cfg.reported_app_version(Some(&hmd_name)).to_owned(),
                    protocol: if self.uses_legacy_protocol() {
                        crate::headset::PeerProtocol::Connect10
                    } else {
                        crate::headset::PeerProtocol::Modern
                    },
                    hmd_name,
                    hmd_model,
                    hmd_os,
                    peer_addr: self.sender.peer_addr().to_string(),
                    is_usb: self.sender.is_usb(),
                    desktop_streaming: !self.active_desktop.is_empty(),
                    vr_streaming: self.active_vr.is_some(),
                },
            );
            self.refresh_tracking_focus(&mut guard);
            guard.mark_changed();
        } else if self.status.is_none() {
            self.vr_hub.claim(self.session_id);
        }
    }

    fn refresh_tracking_focus(&self, st: &mut RuntimeState) {
        let old = st.connected_peer.as_ref().map(|p| p.session_id);
        st.refresh_focus();
        let next = st.connected_peer.as_ref();
        if old == next.map(|p| p.session_id) {
            return;
        }
        if let Some(id) = old {
            self.vr_hub.release(id);
            self.vr_hub.reset_tracking_inputs();
            self.vr_hub.reset_device_batteries();
        }
        if let Some(peer) = next {
            self.vr_hub.claim(peer.session_id);
            self.vr_hub.set_hmd_device_name(&peer.hmd_name);
        }
    }

    fn is_wired_cached(&mut self) -> bool {
        let is_usb = self.sender.is_usb();
        if is_usb {
            return true;
        }
        let local = self.sender.local_addr();
        if let Some((cached_usb, cached_addr, cached_wired)) = self.wired_cache
            && cached_usb == is_usb
            && cached_addr == local
        {
            return cached_wired;
        }
        let wired = crate::transport::lan::is_wired(local);
        self.wired_cache = Some((is_usb, local, wired));
        wired
    }

    fn publish_stream_statistics(&mut self) -> anyhow::Result<()> {
        use crate::proto::ps_rpc::pico_connect::VideoStreamStatisticData;
        let now = Instant::now();
        let mut desktop_encoders = self.active_desktop.iter().filter_map(|(id, active)| {
            let device = active.desktop_encoder.as_ref()?.current()?;
            let output = self.displays.iter().find(|d| &d.display_id == id)
                .map_or_else(|| id.clone(), |d| d.display_name.clone());
            Some(crate::runtime::DesktopEncoderStatus { output, device })
        }).collect::<Vec<_>>();
        desktop_encoders.sort_by(|a, b| a.output.cmp(&b.output));
        self.record_desktop_telemetry(|st| st.host_desktop_encoders.clone_from(&desktop_encoders));
        if !self.app_connected || (self.active_vr.is_none() && self.active_desktop.is_empty()) {
            self.video_sample = None;
            self.video_sample_scratch.clear();
            self.session_gpu_monitor = None;
            self.modern_panel_wire_sent_at = None;
            self.record_telemetry(|st| { st.host_stream_telemetry = None; st.host_gpu_telemetry = None; });
            return Ok(());
        }
        if self.active_vr.is_none() {
            self.modern_panel_wire_sent_at = None;
        }
        if self.session_gpu_monitor.is_none() && crate::desktop::nvidia_budget::latest_unique().is_none() {
            self.session_gpu_monitor = crate::desktop::nvidia_budget::Monitor::for_sole_nvidia_gpu();
        }
        let gpu = crate::desktop::nvidia_budget::latest_unique();
        self.record_telemetry(|st| st.host_gpu_telemetry = gpu.clone());
        let mut current = std::mem::take(&mut self.video_sample_scratch);
        current.clear();
        for (id, (ch, _)) in &self.video_tx_channels {
            let ch = ch.load(Ordering::Relaxed);
            if ch == 0 { continue; }
            let (frames, bytes) = self.sender.video_counts(ch);
            current.insert(id.clone(), (ch, frames, bytes));
        }
        let mut reports = Vec::new();
        let previous_sample = self.video_sample.replace((now, current));
        if let Some((previous_at, previous)) = previous_sample {
            let seconds = now.saturating_duration_since(previous_at).as_secs_f64();
            if (0.25..=5.0).contains(&seconds)
                && let Some((_, cur)) = self.video_sample.as_ref()
            {
                for (id, &(ch, frames, bytes)) in cur {
                    let Some(&(old_ch, old_frames, old_bytes)) = previous.get(id) else { continue; };
                    if old_ch != ch { continue; }
                    let (fps, kbps) = sampled_video_rate(old_frames, old_bytes, frames, bytes, seconds);
                    let (description, codec) = if let Some((name, stream)) = self.desktop_video_streams.iter().find(|(_, v)| &v.stream_id == id) {
                        (format!("Desktop {name}"), stream.video_codec_config.as_ref())
                    } else if let Some(i) = self.vr_video_stream_ids.iter().position(|v| v == id) {
                        (format!("VR eye {}", i + 1), self.vr_video_codec_config.as_ref())
                    } else {
                        (format!("Video channel {ch}"), None)
                    };
                    let mut report = VideoStreamStatisticData { description: description.into_bytes(), frame_rate: fps, bitrate_kbps: kbps, ..Default::default() };
                    let encode_us = self.sender.desktop_encode_us(ch);
                    if encode_us > 0 {
                        report.encode_time_cost = encode_us.div_ceil(1000) as i64;
                    }
                    let transport_ms = self
                        .sender
                        .video_network_feedback(&[ch])
                        .and_then(|f| (f.link.rtt_us > 0).then(|| (f.link.rtt_us / 2).div_ceil(1000) as i64))
                        .or_else(|| {
                            self.sender
                                .usb_video_feedback()
                                .and_then(|f| (f.last_write_us > 0).then(|| f.last_write_us.div_ceil(1000) as i64))
                        })
                        .unwrap_or(0);
                    if transport_ms > 0 {
                        report.transport_delay = transport_ms;
                    }
                    if report.encode_time_cost > 0 || report.transport_delay > 0 {
                        report.total_delay = report.encode_time_cost + report.transport_delay;
                    }
                    apply_stream_codec_statistics(&mut report, codec);
                    reports.push(report);
                }
                reports.sort_by(|a, b| a.description.cmp(&b.description));
            }
            self.video_sample_scratch = previous;
        }
        let legacy = self.uses_legacy_protocol();
        let send_modern_wire = !legacy
            && self.active_vr.is_some()
            && self.modern_panel_wire_sent_at.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(2))
            && self.remote_switch_channel.is_some();
        if reports.is_empty() && !send_modern_wire {
            return Ok(());
        }
        let wired = self.is_wired_cached();
        let ac_power = host_ac_power_connected();
        if !reports.is_empty() {
            let mut devices = desktop_encoders.iter().filter_map(|e| e.device.label.as_deref()).collect::<Vec<_>>();
            devices.sort_unstable();
            devices.dedup();
            let has_nvidia_encoder = desktop_encoders.iter().any(|e| e.device.is_nvidia());
            let desktop_active = !self.active_desktop.is_empty();
            let encoder_nvml = gpu.as_ref().filter(|_| !desktop_active || has_nvidia_encoder);
            let host_payload = UpdateStreamingStatisticsEvent {
                timestamp_ms: now_ms(),
                auto_bitrate: self.cfg.auto_bitrate,
                enable_interpolated_frame: self.cfg.asw_enabled,
                use_wire_network_flag: wired,
                power_cable_plug_flag: ac_power,
                video_stream_stats: reports,
                gpu_total_usage: encoder_nvml.and_then(|g| g.gpu_percent).unwrap_or(0) as i32,
                gpu_encode_usage: encoder_nvml.and_then(|g| g.encoder_percent).unwrap_or(0) as i32,
                gpu_memory_usage: encoder_nvml.and_then(|g| g.vram_percent).unwrap_or(0) as i32,
                gpu_device_type: if desktop_active { devices.join(" / ") } else {
                    encoder_nvml.map(|g| g.name.clone()).unwrap_or_default()
                },
                ..Default::default()
            };
            self.record_telemetry(|st| st.host_stream_telemetry = Some((now, host_payload.clone())));
            // APK ProcessPeerUpdateStreamingStatisticsEvent is the verified network handler.
            // UpdatePerformancePanelDataEvent is handled by a local client interface instead.
            if legacy && let Some(ch) = self.remote_switch_channel {
                let em = make_event_message(event_types::UPDATE_STREAMING_STATISTICS, &host_payload);
                let _ = self.sender.try_send_ctrl(ch, Bytes::from(em.encode_to_vec()))?;
            }
        }
        // Official PICO Connect 20.6.7.8 only sends UpdateStreamingStatisticsEvent every 2 s
        // while SteamVR is streaming, with GPU, power and network fields (empty video_stream_stats).
        if send_modern_wire && let Some(ch) = self.remote_switch_channel {
            let wire_payload = UpdateStreamingStatisticsEvent {
                timestamp_ms: now_ms(),
                use_wire_network_flag: wired,
                power_cable_plug_flag: ac_power,
                gpu_total_usage: gpu.as_ref().and_then(|g| g.gpu_percent).unwrap_or(0) as i32,
                gpu_encode_usage: gpu.as_ref().and_then(|g| g.encoder_percent).unwrap_or(0) as i32,
                gpu_memory_usage: gpu.as_ref().and_then(|g| g.vram_percent).unwrap_or(0) as i32,
                gpu_device_type: gpu.as_ref().map(|g| g.name.clone()).unwrap_or_default(),
                ..Default::default()
            };
            let em = make_event_message(event_types::UPDATE_STREAMING_STATISTICS, &wire_payload);
            let _ = self.sender.try_send_ctrl(ch, Bytes::from(em.encode_to_vec()))?;
            self.modern_panel_wire_sent_at = Some(now);
        }
        Ok(())
    }

    fn record_telemetry(&self, update: impl FnOnce(&mut crate::runtime::RuntimeState)) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard.connected_peer.as_ref().map(|p| p.session_id) == Some(self.session_id)
        {
            update(&mut guard);
            guard.mark_changed();
        }
    }

    fn record_telemetry_if(&self, update: impl FnOnce(&mut crate::runtime::RuntimeState) -> bool) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard.connected_peer.as_ref().map(|p| p.session_id) == Some(self.session_id)
            && update(&mut guard)
        {
            guard.mark_changed();
        }
    }

    fn record_desktop_telemetry(&self, update: impl FnOnce(&mut RuntimeState)) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard
                .desktop_peer()
                .or(guard.connected_peer.as_ref())
                .map(|p| p.session_id)
                == Some(self.session_id)
        {
            update(&mut guard);
            guard.mark_changed();
        }
    }

    fn clear_connected_status(&mut self) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            guard.connected_peers.remove(&self.session_id);
            if guard.vr_reservation == Some(self.session_id) {
                guard.vr_reservation = None;
            }
            self.refresh_tracking_focus(&mut guard);
            guard.mark_changed();
        } else if self.status.is_none() && self.vr_hub.release(self.session_id) {
            self.vr_hub.reset_tracking_inputs();
            self.vr_hub.reset_device_batteries();
        }
        self.input = VirtualInputDevice::inactive();
        self.cursor_observer = None;
        self.desktop_control = None;
        self.vr_control = None;
        self.vr_setup_until = None;
    }

    fn alloc_req_id(&self) -> u32 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed)
    }

    fn alloc_channel(&mut self) -> anyhow::Result<u8> {
        for _ in 0..240 {
            let ch = self.next_channel;
            self.next_channel = if self.next_channel >= 240 {
                1
            } else {
                self.next_channel + 1
            };
            if ch != 0
                && !self.channel_roles.contains_key(&ch)
                && Some(ch) != self.local_switch_channel
            {
                return Ok(ch);
            }
        }
        Err(anyhow::anyhow!("no free dynamic channels available"))
    }

    /// Tell the VR hub the headset model (controller pose offsets follow it).
    fn sync_controller_model(&mut self) {
        if let Some(d) = &self.hmd_device_info {
            if self.tracking_focus() { self.vr_hub.set_hmd_device_name(&d.device_name); }
            let was_dp = self.cfg.dpvr_mode;
            self.cfg.restrict_protocol_features(Some(&d.device_name));
            if was_dp && !self.cfg.dpvr_mode && self.active_vr.is_none() { self.apply_cfg_to_vr_driver(); }
        }
    }

    fn connection_type(&self) -> ConnectionType {
        if self.sender.is_usb() {
            ConnectionType::KConnectionUsb
        } else {
            ConnectionType::KConnectionTcp
        }
    }

    /// The selected or auto-resolved 10.x wire profile (not the headset model).
    fn uses_legacy_protocol(&self) -> bool {
        !self.cfg.protocol_profile(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())).modern()
    }

    /// PICO 4 Ultra (10.6.6) has no eye-tracking hardware, so eye-tracking capability/state
    /// must not be reported or enabled for it.
    fn hmd_supports_face_tracking(&self) -> bool {
        device_supports_face_tracking(self.hmd_device_info.as_ref().map(|d|d.device_name.as_str()))
    }

    fn hmd_supports_eye_tracking(&self) -> bool {
        device_supports_eye_tracking(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()))
    }

    fn should_enable_eye_tracking(&self) -> bool {
        self.cfg.enable_eye_tracking && self.hmd_supports_eye_tracking()
    }

    /// Headsets running 10.6.6 (PICO 4 Ultra / A9210) whose `AADTModuleGLES` runs Fixed-AADT
    /// expansion (`PipeConfig[0] = 1` Curve 1 for `< 3000`, `3` Curve 2 for `>= 3000`) without
    /// eye-tracked ET-AADT support.
    fn hmd_uses_fixed_aadt_only(&self) -> bool {
        self.cfg.uses_fixed_aadt(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()))
    }

    fn adapt_vr_bitrate(&mut self) {
        if let Some(abr) = &mut self.vr_abr {
            let channels = abr.channels.each_ref().map(|ch| ch.load(Ordering::Acquire));
            if channels != abr.bound {
                abr.bound = channels;
                abr.control.reset_feedback();
            }
            if channels.contains(&0) || channels[0] == channels[1] {
                return;
            }
            let Some(f) = self.sender.video_network_feedback(&channels) else { return };
            let previous = abr.control.current;
            let next = if self.cfg.auto_bitrate {
                abr.control.update(f, 0, Instant::now())
            } else {
                abr.control.update_fixed(abr.initial, f)
            };
            if let Some(next) = next {
                self.vr_hub.set_stream_bitrate(self.session_id, next);
                debug!(previous_per_eye_kbps = previous, per_eye_kbps = next, total_kbps = next * 2,
                    rtt_us = f.link.rtt_us, unsent_bytes = f.link.unsent_bytes,
                    audio_reserve_kbps = f.audio_reserve_kbps,
                    dropped = f.dropped, delayed = f.delayed, queue_us = f.queue_age_us,
                    "{}", crate::i18n::tr("SteamVR TCP adaptive bitrate", "SteamVR TCP 动态码率调整"));
            }
            return;
        }
        let Some(guard) = &mut self.usb_vr_guard else { return };
        let channels = guard.channels.each_ref().map(|ch| ch.load(Ordering::Acquire));
        if channels != guard.bound {
            guard.bound = channels;
            guard.control.reset_feedback();
        }
        if channels.contains(&0) || channels[0] == channels[1] {
            return;
        }
        let Some(f) = self.sender.usb_video_feedback() else { return };
        let previous = guard.control.current;
        if let Some(next) = guard.control.update(f) {
            self.vr_hub.set_stream_bitrate(self.session_id, next);
            if next < previous {
                warn!(
                    previous_per_eye_kbps = previous,
                    per_eye_kbps = next,
                    total_kbps = next * 2,
                    dropped = f.dropped,
                    slow_writes = f.slow_writes,
                    audio_dropped = f.audio_dropped,
                    audio_late_writes = f.audio_late_writes,
                    audio_queue_age_us = f.audio_queue_age_us,
                    "{}",
                    crate::i18n::tr(
                        "SteamVR USB bitrate reduced due to link or audio pressure",
                        "USB 链路或音频压力过高，已降低 SteamVR USB 码率"
                    )
                );
            } else {
                debug!(
                    previous_per_eye_kbps = previous,
                    per_eye_kbps = next,
                    total_kbps = next * 2,
                    dropped = f.dropped,
                    slow_writes = f.slow_writes,
                    "{}",
                    crate::i18n::tr(
                        "SteamVR USB bitrate recovered",
                        "SteamVR USB 码率已恢复"
                    )
                );
            }
        }
    }

    fn set_auto_bitrate(&mut self, enabled: bool) {
        if self.cfg.auto_bitrate == enabled { return; }
        self.cfg.auto_bitrate = enabled;
        if let Some(abr) = &mut self.vr_abr {
            abr.control.reset_feedback();
            if !enabled {
                let channels = abr.channels.each_ref().map(|ch| ch.load(Ordering::Acquire));
                let feedback = self.sender.video_network_feedback(&channels).unwrap_or_default();
                if let Some(next) = abr.control.update_fixed(abr.initial, feedback) {
                    self.vr_hub.set_stream_bitrate(self.session_id, next);
                }
            }
        }
    }

    /// Run the session event loop until the peer disconnects.
    /// If `initiate_handshake` is true (e.g. outbound TCP connection), proactively sends
    /// `ConnectPeerServiceReq` on channel 0.
    pub async fn run(mut self, mut rx: mpsc::Receiver<TransportPacket>, initiate_handshake: bool) {
        info!(peer = %self.sender.peer_addr(), initiate = initiate_handshake, "{}", crate::i18n::tr("starting PICO peer session", "正在启动 PICO 对等会话"));

        // The peer may request our config before providing its device info.
        self.cfg.desktop_clipboard &= !self.uses_legacy_protocol();

        let outbound_tcp = initiate_handshake && !self.sender.is_usb();
        if outbound_tcp {
            tokio::time::sleep(TCP_REGISTRATION_GRACE).await;
            if self.stop_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                return;
            }
        }
        if initiate_handshake && let Err(e) = self.send_connect_peer_service_req().await {
            warn!(err = %e, "{}", crate::i18n::tr("failed sending initial ConnectPeerServiceReq", "发送初始 ConnectPeerServiceReq 失败"));
            return;
        }

        let now = tokio::time::Instant::now();
        let mut keepalive_tick =
            tokio::time::interval_at(now + Duration::from_secs(5), Duration::from_secs(5));
        let mut usb_retry_tick =
            tokio::time::interval_at(now + Duration::from_millis(400), Duration::from_millis(800));
        let mut clocksync_tick =
            tokio::time::interval_at(now + Duration::from_secs(3), Duration::from_secs(3));
        let mut joystick_scroll_tick = tokio::time::interval(Duration::from_millis(16));
        let mut dpvr_tick = tokio::time::interval(Duration::from_millis(100));
        dpvr_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut shared_monitors = self.vdisp_mgr.subscribe_shared();
        joystick_scroll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut abr_tick = tokio::time::interval(crate::transport::tcp::TCP_INFO_POLL_INTERVAL);
        abr_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut clock_seq: u32 = 1;
        let mut waiting_for_switch = outbound_tcp;
        let switch_deadline = now + TCP_SWITCH_TIMEOUT;
        let mut panel_tick = tokio::time::interval(Duration::from_secs(1));
        panel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut clipboard_tick = tokio::time::interval(Duration::from_millis(100));
        clipboard_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut haptic_rx = self.haptic_rx.take();
        let mut desktop_input_rx = self.desktop_input_rx.take();
        let mut tracking_cmd_rx = self.tracking_cmd_rx.take();
        let mut vdisp_done_rx = self.vdisp_done_rx.take();
        let mut pch_input_rx = self.pch_input_rx.take();
        let mut stop_rx = self.stop_rx.take();
        let mut transport_resync_rx = self.sender.subscribe_resync();

        loop {
            if self.clipboard.is_some() && !self.clipboard_connected() {
                self.clipboard = None;
            }
            self.apply_headset_render_resolution();
            if self.remote_switch_channel.is_some() || self.app_connected {
                waiting_for_switch = false;
            }

            // Interactive input must not wait behind internal housekeeping.
            // Biased order serves stop/resync, PC->HMD PCH input, then inbound
            // HMD packets (motion/controller) before haptics and periodic timers.
            tokio::select! {
                biased;
                change = async { self.clipboard_rx.as_mut().unwrap().changed().await }, if self.clipboard_rx.is_some() => {
                    // Even off -> on coalesced by watch is a new authorization epoch.
                    self.clipboard = None;
                    self.cfg.desktop_clipboard = change.is_ok()
                        && !self.uses_legacy_protocol()
                        && *self.clipboard_rx.as_mut().unwrap().borrow_and_update();
                    if change.is_err() {
                        self.clipboard_rx = None;
                    }
                }
                _ = clipboard_tick.tick(), if self.cfg.desktop_clipboard && self.clipboard_connected() => {
                    if let Err(err) = self.tick_clipboard() {
                        debug!(%err, "clipboard control channel closed");
                        break;
                    }
                }
                stop_res = async {
                    if let Some(rx) = stop_rx.as_mut() {
                        rx.changed().await
                    } else {
                        std::future::pending::<Result<(), watch::error::RecvError>>().await
                    }
                } => {
                    if stop_res.is_err() || stop_rx.as_ref().map(|r| *r.borrow()).unwrap_or(true) {
                        info!(peer = %self.sender.peer_addr(), "{}", crate::i18n::tr("stopping peer session on shutdown", "关闭时正在停止对等会话"));
                        break;
                    }
                }
                _ = tokio::time::sleep_until(switch_deadline), if waiting_for_switch => {
                    // Channel 0 keepalives alone do not make a PC visible. A failed
                    // switch registration needs a fresh TCP connection, not another
                    // allocation on the dead proxy. Leave other sessions untouched.
                    let peer = self.sender.peer_addr();
                    let msg = crate::tr_fmt!("No PICOConnect channel from {peer}; retrying discovery",
                        "{peer} 未建立 PICOConnect 通道，将重新发现");
                    warn!("{msg}");
                    push_runtime_log(&self.status, msg);
                    break;
                }
                resync_res = async {
                    if let Some(rx) = transport_resync_rx.as_mut() {
                        rx.changed().await
                    } else {
                        std::future::pending::<Result<(), watch::error::RecvError>>().await
                    }
                } => {
                    match resync_res {
                        Ok(()) => {
                            let mut triggered = 0usize;
                            // A drop on one screen must not restart every
                            // encoder. Reconnect explicitly gates all channels.
                            for (channel, keyframe_tx) in self.video_tx_channels.values() {
                                let ch = channel.load(Ordering::Acquire);
                                if ch != 0 && self.sender.video_network_feedback(&[ch]).is_some_and(|f| f.needs_idr) {
                                    let _ = keyframe_tx.try_send(());
                                    triggered += 1;
                                }
                            }
                            if triggered > 0 {
                                debug!(
                                    peer = %self.sender.peer_addr(),
                                    streams = triggered,
                                    "{}",
                                    crate::i18n::tr("triggered IDR keyframe resync after TCP congestion purge or reconnect", "TCP 拥塞清理或重连后已触发 IDR 关键帧重同步")
                                );
                            }
                        }
                        Err(_) => {
                            transport_resync_rx = None;
                        }
                    }
                }
                // Run before the potentially continuous pose/input stream.
                _ = abr_tick.tick(), if self.vr_abr.is_some() || self.usb_vr_guard.is_some() => {
                    self.adapt_vr_bitrate();
                }
                pinp = async {
                    if let Some(rx) = pch_input_rx.as_mut() {
                        rx.recv().await
                    } else {
                        std::future::pending::<Result<InputDeviceEvent, broadcast::error::RecvError>>().await
                    }
                } => {
                    match pinp {
                        Ok(mut ev) => {
                            if self.app_connected
                                && self.pch_requested_by_pc
                                && !self.pch_keyboard_releasing
                                && self.pending_pch_activation.is_none()
                            {
                                // PICO Connect 10.6.6 `UInputDevice::ProcessEvent` reads `relative.x`
                                // for `REL_WHEEL` (keycode 101), whereas v20.6.7+ uses `relative.y`.
                                if self.uses_legacy_protocol()
                                    && ev.r#type == InputDeviceType::KInputDeviceMouse as i32
                                    && ev.keycode == 101
                                    && let Some(ref mut rel) = ev.relative
                                    && rel.x == 0.0
                                    && rel.y != 0.0
                                {
                                    rel.x = rel.y;
                                    rel.y = 0.0;
                                }
                                let _ = self.send_switch_notify(event_types::INPUT_DEVICE_EVENT, &ev).await;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            trace!(skipped = n, "{}", crate::i18n::tr("PCH input broadcast lagged", "PCH 输入广播接收滞后"));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            pch_input_rx = None;
                        }
                    }
                }
                pkt = rx.recv() => {
                    match pkt {
                        Some(p) => {
                            if let Err(e) = self.handle_packet(p).await {
                                warn!(peer = %self.sender.peer_addr(), err = %e, "{}", crate::i18n::tr("packet handling error", "数据包处理出错"));
                            }
                        }
                        None => {
                            info!(peer = %self.sender.peer_addr(), "{}", crate::i18n::tr("peer session disconnected", "对等会话已断开"));
                            push_runtime_log(
                                &self.status,
                                crate::tr_fmt!("HMD disconnected ({})", "头显已断开 ({})", self.sender.peer_addr()),
                            );
                            break;
                        }
                    }
                }
                haptic = async {
                    if let Some(rx) = haptic_rx.as_mut() {
                        rx.recv().await
                    } else {
                        std::future::pending::<Result<ControllerVibrationEvent, broadcast::error::RecvError>>().await
                    }
                } => {
                    match haptic {
                        Ok(ev) => {
                            if self.tracking_focus() { let _ = self.send_haptic_event(&ev).await; }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            trace!(skipped = n, "{}", crate::i18n::tr("haptic broadcast lagged", "触觉反馈广播接收滞后"));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            haptic_rx = None;
                        }
                    }
                }
                settings = async {
                    let Some(rx) = &mut desktop_input_rx else { return std::future::pending().await; };
                    rx.changed().await.ok()?;
                    Some(rx.borrow_and_update().clone())
                } => {
                    if let Some(settings) = settings { self.apply_desktop_input(settings); }
                    else { desktop_input_rx = None; }
                }
                tcmd = async {
                    if let Some(rx) = tracking_cmd_rx.as_mut() {
                        rx.recv().await
                    } else {
                        std::future::pending::<Result<TrackingControlCmd, broadcast::error::RecvError>>().await
                    }
                } => {
                    match tcmd {
                        Ok(cmd) => {
                            let _ = self.apply_tracking_cmd(cmd).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            debug!(skipped = n, "{}", crate::i18n::tr("tracking control command broadcast lagged", "追踪控制命令广播接收滞后"));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            tracking_cmd_rx = None;
                        }
                    }
                }
                done = async {
                    if let Some(rx) = vdisp_done_rx.as_mut() {
                        rx.recv().await
                    } else {
                        std::future::pending::<Option<AddVirtualDisplayDone>>().await
                    }
                } => {
                    match done {
                        Some(d) => {
                            if let Err(e) = self.finish_add_virtual_display(d).await {
                                warn!(err = %e, "{}", crate::i18n::tr("AddVirtualDisplayResponse send failed", "发送 AddVirtualDisplayResponse 失败"));
                            }
                        }
                        None => vdisp_done_rx = None,
                    }
                }
                _ = async {
                    match &self.pending_pch_activation {
                        Some(pending) => tokio::time::sleep_until(pending.deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    warn!(
                        timeout_ms = PCH_CONFIRM_TIMEOUT.as_millis() as u64,
                        "headset did not confirm PCH activation in time, returning input to Linux"
                    );
                    self.force_release_pch_to_pc().await;
                }
                _ = usb_retry_tick.tick(), if initiate_handshake && !self.peer_connected && self.sender.is_usb() => {
                    debug!(peer = %self.sender.peer_addr(), "{}", crate::i18n::tr("retrying ConnectPeerServiceReq on USB CSP link", "正在 USB CSP 链路上重试 ConnectPeerServiceReq"));
                    if self.send_connect_peer_service_req().await.is_err() {
                        break;
                    }
                }
                _ = dpvr_tick.tick(), if self.dpvr_switch.is_some() => {
                    self.dpvr_step().await;
                }
                _ = async {
                    match self.dpvr_param_retry_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.dpvr_param_retry_at = None;
                    self.resend_dpvr_session_param().await;
                }
                _ = async {
                    match &self.pending_desktop {
                        Some(plan) => tokio::time::sleep_until(plan.deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => self.cancel_desktop_plan("Desktop channel acknowledgement timed out"),
                Some(stopped) = self.desktop_workers.failed() => {
                    self.desktop_worker_failed(stopped);
                }
                _ = keepalive_tick.tick(), if self.peer_connected => {
                    let req = KeepAliveReq {
                        timestamp: now_ms(),
                        service_id: self.cfg.service_id.clone(),
                        connection_id: self.connection_id.clone(),
                        service_version: self.local_service_version(),
                    };
                    let wire = encode_request_proto(
                        streaming_cmd::KEEP_ALIVE,
                        self.alloc_req_id(),
                        &req,
                    );
                    if self.sender.try_send_ctrl(CHANNEL_RPC_MAIN, wire).is_err() {
                        break;
                    }
                }
                Ok(()) = shared_monitors.changed() => {
                    self.cancel_desktop_plan("Shared displays changed");
                    // The user (re)chose the monitors to share: update the headset's list.
                    if self.peer_connected && !self.displays.is_empty() {
                        info!(shared = ?self.vdisp_mgr.shared_physical(), "{}", crate::i18n::tr("shared monitors changed: updating the headset's display list", "共享显示器已变化，正在更新头显的显示器列表"));
                        if let Err(e) = self.publish_display_layout().await {
                            warn!("{}", crate::tr_fmt!("UpdateDisplayLayoutEvent: {e}", "更新显示器布局失败（UpdateDisplayLayoutEvent）：{e}"));
                        }
                    }
                }
                _ = joystick_scroll_tick.tick(),
                    if self.input.pointer_release_pending()
                        || (self.input.joystick_scroll_active() && self.active_vr.is_none()
                            && !self.active_desktop.is_empty() && !self.pch_requested_by_pc) =>
                {
                    // Release deadlines must still run during a stream or
                    // input-mode transition, even if scrolling is suspended.
                    self.input.tick_click_release();
                    if self.active_vr.is_none() && !self.active_desktop.is_empty() && !self.pch_requested_by_pc {
                        self.input.tick_joystick_scroll();
                    }
                }
                style = async {
                    match self.cursor_observer.as_mut() {
                        Some(obs) => obs.next_changed().await,
                        None => std::future::pending::<Option<crate::proto::ps_rpc::pico_connect::MouseCursorStyle>>().await,
                    }
                },
                    if self.cursor_observer.is_some()
                        && self.active_vr.is_none()
                        && !self.active_desktop.is_empty()
                        && !self.pch_requested_by_pc =>
                {
                    match style {
                        Some(style) => { let _ = self.send_mouse_cursor_style(style).await; }
                        None => { self.cursor_observer = None; }
                    }
                }
                _ = panel_tick.tick(),
                    if self.active_vr.is_some()
                        || !self.active_desktop.is_empty()
                        || self.vr_setup_until.is_some()
                        || self.video_sample.is_some()
                        || self.session_gpu_monitor.is_some()
                        || self.modern_panel_wire_sent_at.is_some() =>
                {
                    if self.active_vr.is_none() && self.vr_setup_until.is_some_and(|t| Instant::now() >= t) {
                        self.release_vr_control();
                    }
                    if let Err(e) = self.publish_stream_statistics() { debug!(err = %e, "{}", crate::i18n::tr("stream statistics update failed", "更新串流统计失败")); }
                    self.adapt_desktop_resolution();
                }
                _ = clocksync_tick.tick(), if self.peer_connected && !self.uses_legacy_protocol() => {
                    let req = ClockSyncReq {
                        sequence: clock_seq,
                        t1_us: now_us(),
                    };
                    clock_seq = clock_seq.wrapping_add(1);
                    let wire = encode_request_proto(
                        streaming_cmd::CLOCK_SYNC,
                        self.alloc_req_id(),
                        &req,
                    );
                    if self.sender.try_send_ctrl(CHANNEL_RPC_MAIN, wire).is_err() {
                        break;
                    }
                }
            }
        }

        self.closing = true;
        self.clipboard = None;
        self.release_pch_on_disconnect();
        self.stop_desktop_streaming();
        self.stop_vr_streaming();
        self.stop_audio_streams();
        self.restore_dp_output().await;
        self.clear_connected_status();
    }

    /// Take the PICO DP connector away from the KDE desktop so `driver_pico_linux.so` can lease
    /// it and drive the DP-VR timing (official: `ApplyLocalDpModeToDirectMode`).
    async fn release_dp_output_for_vr(&mut self) {
        // Test switch: keep KWin driving the PICO DP output during DP-VR (no lease), to compare the
        // HMD's DP-VR capture of KWin's signal vs. the driver's Vulkan/DRM-lease signal.
        if crate::vr::steamvr_bridge::pico_data_dir()
            .join("dp-no-release")
            .exists()
        {
            warn!(
                "{}",
                crate::i18n::tr("dp-no-release flag present: leaving PICO DP output to KDE during DP-VR (test mode)", "存在 dp-no-release 标志：DP-VR 期间将 PICO DP 输出保留给 KDE（测试模式）")
            );
            return;
        }
        // The HMD suspends its DP-in link while a USB session connects (`closeDPLink`) and only
        // brings it back a few seconds after it is told `dpMode`, at which point KWin re-enables
        // DP-1 as a desktop monitor. Keep watching for a while and take it away from KDE as soon
        // as it (re)appears, so the driver can lease it.
        DPVR_OUTPUT_OWNER.store(self.session_id, Ordering::Release);
        self.dp_watch_stop.store(true, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        self.dp_watch_stop = Arc::clone(&stop);
        let released = Arc::clone(&self.dp_output_released);
        let status = self.status.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while !stop.load(Ordering::Relaxed) && tokio::time::Instant::now() < deadline {
                match tokio::task::spawn_blocking(|| set_pico_hmd_outputs_enabled(false, || false))
                    .await
                {
                    Ok(Ok(changed)) if !changed.is_empty() => {
                        released.store(true, Ordering::Relaxed);
                        info!(outputs = ?changed, "{}", crate::i18n::tr("released PICO DP output from KDE desktop for DP-VR lease", "已从 KDE 桌面释放 PICO DP 输出以用于 DP-VR 独占"));
                        push_runtime_log(
                            &status,
                            format!(
                                "DP-VR: disabled {} in KDE so SteamVR can lease it",
                                changed.join(", ")
                            ),
                        );
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => debug!("{}", crate::tr_fmt!("PICO DP output release check failed: {e}", "检查 PICO DP 输出释放状态失败：{e}")),
                    Err(e) => warn!(err = %e, "{}", crate::i18n::tr("release PICO DP output task failed", "释放 PICO DP 输出任务失败")),
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
    }

    /// Give the PICO DP connector back to the KDE desktop (DP desktop mode) if this session took it.
    async fn restore_dp_output(&mut self) {
        self.dp_watch_stop.store(true, Ordering::Relaxed);
        release_dpvr_output_owner(self.session_id);
        if !self.dp_output_released.swap(false, Ordering::Relaxed) {
            return;
        }
        // Another session (e.g. the one that replaced this one) may already be using the output
        // for DP-VR; enabling it in KDE would revoke that session's lease.
        match tokio::task::spawn_blocking(|| set_pico_hmd_outputs_enabled(true, dpvr_output_held))
            .await
        {
            Ok(Ok(changed)) => {
                info!(outputs = ?changed, "{}", crate::i18n::tr("restored PICO DP output to KDE desktop", "已将 PICO DP 输出恢复到 KDE 桌面"));
            }
            Ok(Err(e)) => warn!(err = %e, "{}", crate::i18n::tr("failed to restore PICO DP output", "恢复 PICO DP 输出失败")),
            Err(e) => warn!(err = %e, "{}", crate::i18n::tr("restore PICO DP output task failed", "恢复 PICO DP 输出任务失败")),
        }
    }

    async fn dpvr_step(&mut self) {
        let Some(sw) = self.dpvr_switch.as_mut() else {
            return;
        };
        let report = self.vr_hub.dp_driver_status();
        let manual = self.vr_hub.take_dp_reconnect_request();
        if manual {
            info!(?report, "{}", crate::i18n::tr("DP reconnect requested from the GUI", "GUI 请求重新连接 DP"));
        }
        match sw.step(Instant::now(), report, manual) {
            DpvrAction::None => {}
            DpvrAction::Announce => {
                info!(?report, "{}", crate::i18n::tr("PC DP output ready; switching the HMD to DP-VR", "电脑 DP 输出已就绪，正在将头显切换到 DP-VR"));
                self.dp_announced = false;
                self.announce_dp_mode(true).await;
                self.resend_dpvr_session_param().await;
            }
            DpvrAction::RelinkAndAnnounce => {
                info!(
                    ?report,
                    "{}", crate::i18n::tr("PC DP output ready; restarting it and switching the HMD to DP-VR", "电脑 DP 输出已就绪，正在重启输出并将头显切换到 DP-VR")
                );
                self.vr_hub.request_dp_relink();
                self.dp_announced = false;
                self.announce_dp_mode(true).await;
                self.resend_dpvr_session_param().await;
            }
            DpvrAction::Withdraw => {
                warn!(
                    ?report,
                    "{}", crate::i18n::tr("DP connector still lacks the DP-VR mode; re-announcing the DP mode to the HMD", "DP 接口仍未提供 DP-VR 模式，正在重新向头显通告 DP 模式")
                );
                push_runtime_log(
                    &self.status,
                    "DP-VR: HMD did not switch its DP input; re-announcing DP mode".to_string(),
                );
                self.announce_dp_mode(false).await;
            }
            DpvrAction::Relink => {
                info!(
                    ?report,
                    "{}", crate::i18n::tr("restarting the DP output so the HMD sees a fresh link start", "正在重启 DP 输出以便头显检测到新链路")
                );
                push_runtime_log(&self.status, "DP-VR: restarting the DP output".to_string());
                self.vr_hub.request_dp_relink();
            }
        }
    }

    /// Tell the HMD the current DP mode via `UpdateDeviceStateEvent` (it then re-muxes its DP-in).
    async fn announce_dp_mode(&mut self, announce: bool) {
        if !self.app_connected || self.dp_announced == announce {
            return;
        }
        self.dp_announced = announce;
        let ev = UpdateDeviceStateEvent {
            hmd_device_info: self.hmd_device_info.clone(),
            external_device_info: Some(self.cfg.local_device_info()),
            connection_type: self.connection_type() as i32,
            state_type: PicoConnectStateType::KPicoConnectStateConnected as i32,
            config_json_string: self.cfg.connection_config_json_for(announce, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())),
        };
        match self
            .send_switch_notify(event_types::UPDATE_DEVICE_STATE, &ev)
            .await
        {
            Ok(()) => debug!(
                dp_mode = if announce {
                    self.cfg.effective_dp_mode()
                } else {
                    0
                },
                "{}",
                crate::i18n::tr("announced DP mode to HMD via UpdateDeviceStateEvent", "已通过 UpdateDeviceStateEvent 向头显通告 DP 模式")
            ),
            Err(e) => warn!(err = %e, "{}", crate::i18n::tr("failed sending UpdateDeviceStateEvent (DP mode)", "发送 UpdateDeviceStateEvent (DP 模式) 失败")),
        }
    }

    /// Re-send the DP-VR `SetStreamingSessionParamRequest` (the HMD answers `Invalid Param`
    /// until it receives the DP-VR signal from the leased connector).
    async fn resend_dpvr_session_param(&mut self) {
        if self.active_vr.is_none() || !self.cfg.dpvr_mode {
            return;
        }
        let Some((content_type, session_param)) = self.dpvr_session_param.clone() else {
            return;
        };
        let set_req = SetStreamingSessionParamRequest {
            request_id: Uuid::new_v4().to_string().into_bytes(),
            content_type,
            session_param: Some(session_param),
            config_json: self.cfg.default_game_config_json().into_bytes(),
            audio_config: Vec::new(),
        };
        debug!(
            attempt = self.dpvr_param_retries,
            "{}",
            crate::i18n::tr("re-sending DP-VR SetStreamingSessionParamRequest", "正在重发 DP-VR SetStreamingSessionParamRequest")
        );
        if let Err(e) = self
            .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
            .await
        {
            warn!(err = %e, "{}", crate::i18n::tr("failed re-sending DP-VR SetStreamingSessionParamRequest", "重发 DP-VR SetStreamingSessionParamRequest 失败"));
        }
    }

    fn cancel_pending_pch_activation(&mut self) {
        if self.pending_pch_activation.take().is_some() {
            // The headset ACK carries no request or display ID. Give it a confirmation
            // window to arrive while there is no new handover it could be mistaken for.
            self.pch_retry_after = Some(tokio::time::Instant::now() + PCH_CONFIRM_TIMEOUT);
        }
    }

    /// Unconditionally return PCH mouse/keyboard control back to the Linux desktop
    /// (e.g. before a KDE Wayland portal dialog pops up so the user can interact with it).
    async fn force_release_pch_to_pc(&mut self) {
        let was_active = self.pch_requested_by_pc;
        self.pch_keyboard_releasing |= was_active && self.tracking_cmd_tx.is_some();
        self.pch_requested_by_pc = false;
        self.pch_activated_at = None;
        self.cancel_pending_pch_activation();
        self.pch_left_pc_window = false;
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            if guard.pch_active {
                guard.pch_active = false;
                guard.mark_changed();
            }
        }
        if was_active {
            let main_display_id = self.primary_pch_display().unwrap_or(1);
            let req_ev = PchRequestEvent {
                cursor_screen_object_id: main_display_id,
                mouse_position_x: self.input.pad_x(&main_display_id.to_string(), 0.5),
                mouse_position_y: 0.5,
                active: false,
            };
            let _ = self
                .send_switch_notify(event_types::PCH_REQUEST, &req_ev)
                .await;
        }
        if let Some(tx) = &self.tracking_cmd_tx {
            let _ = tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
        }
        info!(
            was_active,
            "{}",
            crate::i18n::tr("forced PCH cursor release back to Linux desktop for portal dialog", "已强制将 PCH 光标释放回 Linux 桌面以响应门户弹窗")
        );
    }

    fn release_pch_on_disconnect(&mut self) {
        self.screen_keyboard.close_owned();
        self.pch_keyboard_pending.clear();
        self.keyboard_sources.clear();
        self.pch_keyboard_releasing = false;
        self.input.release_buttons();
        self.input.release_headset_keys();
        self.pch_retry_after = None;
        if self.pch_requested_by_pc {
            self.pch_requested_by_pc = false;
            self.pch_activated_at = None;
            self.pending_pch_activation = None;
            self.pch_left_pc_window = false;
            if let Some(st) = &self.status
                && let Ok(mut guard) = st.write()
            {
                guard.pch_active = false;
            }
            if let Some(tx) = &self.tracking_cmd_tx {
                let _ = tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
            }
        }
    }

    /// Tell the headset to drop its PC-side virtual input device.
    ///
    /// The headset's `ps_engine::UInputDevice::ProcessEvent` closes its `/dev/uinput`
    /// device when it receives `kInputDeviceNone`, which releases every key and button
    /// that is still held. The official client does the same from
    /// `DesktopActivity.resetPcKeyboard()`. Without this, keys or buttons that were
    /// still down when PCH ended stay pressed on the headset.
    async fn release_hmd_input_device(&mut self) {
        let ev = InputDeviceEvent {
            r#type: InputDeviceType::KInputDeviceNone as i32,
            ..Default::default()
        };
        if let Err(e) = self
            .send_switch_notify(event_types::INPUT_DEVICE_EVENT, &ev)
            .await
        {
            warn!(?e, "{}", crate::i18n::tr("failed to release headset input device after PCH", "PCH 结束后释放头显输入设备失败"));
        }
    }

    async fn request_pch_handover(
        &mut self,
        request: PchRequestEvent,
        target_visible: bool,
    ) -> anyhow::Result<()> {
        if !self.app_connected {
            return Ok(());
        }
        if request.active {
            let portal_active = self
                .status
                .as_ref()
                .is_some_and(|st| st.read().is_ok_and(|g| g.portal_dialog_active()));
            if self.uses_legacy_protocol()
                || !self.cfg.pch_enabled
                || portal_active
                || !target_visible
                || self
                    .pch_retry_after
                    .is_some_and(|until| tokio::time::Instant::now() < until)
            {
                self.force_release_pch_to_pc().await;
                return Ok(());
            }
            if self.pch_requested_by_pc {
                return Ok(());
            }
            self.input.release_buttons();
            self.pending_pch_activation = Some(PendingPchActivation {
                display_id: request.cursor_screen_object_id,
                deadline: tokio::time::Instant::now() + PCH_CONFIRM_TIMEOUT,
            });
            self.pch_retry_after = None;
        } else {
            self.cancel_pending_pch_activation();
        }

        self.pch_requested_by_pc = request.active;
        self.pch_activated_at = None;
        self.pch_left_pc_window = false;
        self.send_switch_notify(event_types::PCH_REQUEST, &request)
            .await?;
        if !request.active {
            self.release_hmd_input_device().await;
        }
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            if guard.pch_active {
                guard.pch_active = false;
                guard.mark_changed();
            }
        }
        info!(
            active = request.active,
            display_id = request.cursor_screen_object_id,
            pos_x = request.mouse_position_x,
            pos_y = request.mouse_position_y,
            "sent PCHRequestEvent to HMD"
        );
        Ok(())
    }

    async fn return_pch_cursor_to_pc(&mut self, display_id: &str, norm_x: f32, norm_y: f32) {
        self.pch_keyboard_releasing |= self.pch_requested_by_pc && self.tracking_cmd_tx.is_some();
        self.pch_requested_by_pc = false;
        self.pch_activated_at = None;
        self.cancel_pending_pch_activation();
        self.pch_left_pc_window = false;

        let target = display_id
            .parse::<u64>()
            .ok()
            .filter(|id| self.pch_display_is_visible(*id));
        let (request_x, request_y) = if target.is_some() {
            (norm_x, norm_y)
        } else {
            (0.5, 0.5)
        };
        let req_ev = PchRequestEvent {
            cursor_screen_object_id: target.or_else(|| self.primary_pch_display()).unwrap_or(1),
            mouse_position_x: request_x,
            mouse_position_y: request_y,
            active: false,
        };
        let _ = self
            .send_switch_notify(event_types::PCH_REQUEST, &req_ev)
            .await;
        self.release_hmd_input_device().await;

        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            if guard.pch_active {
                guard.pch_active = false;
                guard.mark_changed();
            }
        }

        // Map `(display_id, norm_x, norm_y)` back to Wayland logical `(x, y)` inset by 24px
        // from all outer monitor edges so releasing InputCapture doesn't bounce back into a 1px barrier.
        let desktop_x = self.input.unpad_x(display_id, norm_x);
        let cursor_pos = self
            .displays
            .iter()
            .find(|d| d.display_id == display_id)
            .and_then(|d| {
                let mut rects = detect_logical_rects();
                fill_missing_display_rects(&mut rects, &self.displays);
                rects.get(&d.display_name).map(|lr| {
                    let raw_x = lr.x as f64 + (desktop_x.clamp(0.0, 1.0) as f64) * (lr.width as f64);
                    let raw_y = lr.y as f64 + (norm_y.clamp(0.0, 1.0) as f64) * (lr.height as f64);
                    let inset_x = (24.0_f64).min((lr.width as f64) * 0.25);
                    let inset_y = (24.0_f64).min((lr.height as f64) * 0.25);
                    let tx = raw_x.clamp(lr.x as f64 + inset_x, (lr.x + lr.width) as f64 - inset_x);
                    let ty =
                        raw_y.clamp(lr.y as f64 + inset_y, (lr.y + lr.height) as f64 - inset_y);
                    (tx, ty)
                })
            });

        debug!(
            display_id,
            norm_x,
            desktop_x,
            norm_y,
            ?cursor_pos,
            "{}",
            crate::i18n::tr("HMD cursor re-entered PC window -> returning cursor focus to Linux desktop", "头显光标重新进入 PC 窗口 -> 正在将光标焦点交还给 Linux 桌面")
        );
        if let Some(tx) = &self.tracking_cmd_tx {
            let _ = tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos });
        }
    }

    fn route_headset_input_device(&mut self, ev: InputDeviceEvent) {
        if is_input_reset(&ev) {
            self.pch_keyboard_pending.clear();
            // On activation all injected keys were released. Do not send an artificial
            // mouse or keyboard release into an active compositor capture.
            if !self.pch_requested_by_pc && !self.pch_keyboard_releasing {
                self.input.handle_input_device(&ev);
            }
            return;
        }
        // A switch channel can outlive the desktop. Ignore late keyboard packets,
        // but always allow the reset above to release any outstanding keys.
        let keyboard = is_headset_keyboard(&ev);
        if keyboard {
            if !self.app_connected || self.active_desktop.is_empty() {
                return;
            }
            if ev.down && self.keyboard_sources.insert(ev.r#type()) {
                let name = ev.r#type().as_str_name();
                debug!(device_type = name, "{}", crate::i18n::tr("received headset keyboard InputDeviceEvent", "收到头显键盘事件 InputDeviceEvent"));
                push_runtime_log(&self.status, format!("HMD InputDeviceEvent: {name}"));
            }
        }
        if self.pch_requested_by_pc || self.pch_keyboard_releasing {
            if !keyboard {
                return;
            }
            if !self.pch_keyboard_releasing {
                let Some(tx) = &self.tracking_cmd_tx else { return; };
                if tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None }).is_err() {
                    return;
                }
                self.pch_keyboard_releasing = true;
            }
            // Bound the queue even if a capture backend fails to acknowledge release.
            if self.pch_keyboard_pending.len() < 256 {
                self.pch_keyboard_pending.push(ev);
            } else {
                self.pch_keyboard_pending.clear();
            }
            return;
        }
        self.input.handle_input_device(&ev);
    }

    fn dispatch_desktop_controller(&mut self, ev: &ControllerButtonEvent, stream: bool) {
        let accepted = self.active_vr.is_none() && !self.active_desktop.is_empty() && !self.pch_requested_by_pc;
        self.input.trace_seam_controller_ingress(stream, accepted);
        if accepted {
            self.input.handle_controller_button(ev, self.uses_legacy_protocol());
        }
    }

    fn finish_pch_keyboard_release(&mut self) {
        self.pch_keyboard_releasing = false;
        for ev in std::mem::take(&mut self.pch_keyboard_pending) {
            self.input.handle_input_device(&ev);
        }
    }

}

mod config;
mod dpvr;
mod rpc_main;
mod switch_events;
mod vr_events;
mod policy;
mod power;
mod pending_desktop;
mod audio_display;
mod desktop_stream;
mod vr_stream;
mod tracking_cmds;
#[cfg(test)]
mod tests;


pub use config::{DEFAULT_APP_VERSION, ProtocolProfile, ServerConfig, default_device_name};
pub use dpvr::dpvr_output_held;
use dpvr::{DPVR_OUTPUT_OWNER, DpvrAction, DpvrSwitch, release_dpvr_output_owner};
use audio_display::{ActiveAudio, PendingAudioStreams};
use pending_desktop::{
    ActiveStreamGroup, AddVirtualDisplayDone, ChannelRole, Control, DeferredStart,
    PendingDesktop, PendingDesktopStream, PendingPchActivation, PortalDialogGuard,
    UsbVrBitrate, VrBitrate,
};
pub use policy::{
    MAX_DESKTOP_BITRATE_KBPS, MAX_VR_BITRATE_KBPS, P4U_PER_EYE_RES,
    P4U_TCP_DEFAULT_MAX_BITRATE_KBPS,
    USB_HIGH_SPEED_VR_INITIAL_BITRATE_KBPS, USB_HIGH_SPEED_VR_MAX_BITRATE_KBPS,
    USB_SUPERSPEED_FIXED_AADT_VR_INITIAL_BITRATE_KBPS,
    USB_SUPERSPEED_FIXED_AADT_VR_MAX_BITRATE_KBPS,
    USB_SUPERSPEED_VR_MAX_BITRATE_KBPS,
    USB_UNKNOWN_SPEED_VR_INITIAL_BITRATE_KBPS, USB_UNKNOWN_SPEED_VR_MAX_BITRATE_KBPS,
    DESKTOP_UNLOCKED_MAX_KBPS, device_supports_av1,
};
pub(crate) use policy::{calc_et_aadt_dim, calc_fixed_aadt_dim, desktop_target_kbps, desktop_video_codec_for, nvenc_hevc_pad_right};
use policy::*;
use power::*;
