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

use bytes::{Bytes, BytesMut};
use prost::Message;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, info, trace, warn};
use uuid::Uuid;

use crate::desktop::capture::spawn_desktop_video_streamer;
use crate::desktop::cursor::CursorStyleObserver;
use crate::desktop::display::{
    apply_os_display_layout, detect_displays, fill_missing_display_rects,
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
    BorrowedEventMessage, BorrowedRpcMessage, RPC_TX_SLAB_BYTES, decode_event_message_borrowed,
    decode_rpc_borrowed, encode_event_message_into, encode_notify_event_message_into,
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

/// Flat 256-entry lookup table for dynamic channel roles on the packet hot path.
struct ChannelRoleTable {
    slots: Box<[Option<ChannelRole>; 256]>,
    count: usize,
}

impl ChannelRoleTable {
    fn new() -> Self {
        let slots = std::iter::repeat_with(|| None)
            .take(256)
            .collect::<Vec<Option<ChannelRole>>>()
            .into_boxed_slice()
            .try_into()
            .ok()
            .unwrap();
        Self { slots, count: 0 }
    }

    #[inline]
    fn get(&self, ch: &u8) -> Option<&ChannelRole> {
        self.slots[*ch as usize].as_ref()
    }

    #[inline]
    fn contains_key(&self, ch: &u8) -> bool {
        self.slots[*ch as usize].is_some()
    }

    #[inline]
    fn insert(&mut self, ch: u8, role: ChannelRole) -> Option<ChannelRole> {
        let prev = self.slots[ch as usize].replace(role);
        if prev.is_none() {
            self.count += 1;
        }
        prev
    }

    #[inline]
    fn remove(&mut self, ch: &u8) -> Option<ChannelRole> {
        let prev = self.slots[*ch as usize].take();
        if prev.is_some() {
            self.count -= 1;
        }
        prev
    }

    #[cfg(test)]
    #[inline]
    fn len(&self) -> usize {
        self.count
    }

    #[cfg(test)]
    fn entry(&mut self, ch: u8) -> ChannelRoleEntry<'_> {
        ChannelRoleEntry {
            slot: &mut self.slots[ch as usize],
            count: &mut self.count,
        }
    }
}

#[cfg(test)]
struct ChannelRoleEntry<'a> {
    slot: &'a mut Option<ChannelRole>,
    count: &'a mut usize,
}

#[cfg(test)]
impl<'a> ChannelRoleEntry<'a> {
    fn or_insert(self, default: ChannelRole) -> &'a mut ChannelRole {
        if self.slot.is_none() {
            *self.slot = Some(default);
            *self.count += 1;
        }
        self.slot.as_mut().unwrap()
    }
}

#[derive(Default)]
pub(super) struct EventDecodeScratch {
    vr_pose: DevicePoseEvent,
    vr_view_locations: ViewLocationsEvent,
    vr_face: FacialSimulationDataEvent,
    vr_hand: HandJointLocationsEvent,
    vr_body: BodyJointLocationsEvent,
    vr_controller_state: ControllerStateEvent,
    vr_motion_tracker: crate::proto::ps_rpc::LocateMotionTrackerData,
    motion_event: MotionEvent,
    multi_motion_event: MultiMotionEvent,
    touch_event: MultipleTouchEvent,
}

#[inline]
pub(super) fn is_droppable_relative_mouse_move(ev: &InputDeviceEvent) -> bool {
    ev.r#type == InputDeviceType::KInputDeviceMouse as i32
        && ev.keycode == 100
        && !ev.down
        && ev.relative.is_some()
        && ev.absolute.is_none()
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
    mod_caps: ModCapabilities,
    user_pch_enabled: bool,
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
    channel_roles: ChannelRoleTable,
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
    decode_scratch: EventDecodeScratch,
    tx_slab: BytesMut,
    last_motion_tracker_ui_at: Option<Instant>,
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

mod config;
mod dpvr;
mod dpvr_control;
mod event_loop;
pub mod mod_bridge;
mod pch_input;
mod peer_state;
mod setup;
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

pub use mod_bridge::ModCapabilities;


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
