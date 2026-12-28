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
    RpcMessage, decode_rpc, encode_notify_proto, encode_request_proto, encode_response_proto,
    event_cmd, streaming_cmd,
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

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub service_id: String,
    pub device_id: String,
    pub device_name: String,
    pub app_version_name: Option<String>,
    /// Advertised OS type (`"Windows"` enables BOTH Desktop & VR modes on PICO headsets).
    pub device_os_type: String,
    pub codec: VideoCodecType,
    pub encoder_backend: EncoderBackend,
    /// PCI address or render path in preferences; normalized to a device override at startup.
    pub encoder_gpu: Option<String>,
    /// Multi-GPU routing policy (`global` vs `nearest` DRM connector GPU per physical display).
    pub encoder_routing: EncoderRouting,
    /// Per-display manual encoder/GPU overrides keyed by output name (e.g. `"HDMI-A-1"`, `"eDP-1"`).
    pub display_encoders: BTreeMap<String, EncoderSelection>,
    /// Independent VR encoder/GPU override (`None` follows global policy or nearest NVENC GPU).
    pub vr_encoder: Option<EncoderSelection>,
    pub capture_source: CaptureSource,
    pub desktop_fps: u32,
    pub desktop_dynamic_resolution: bool,
    pub desktop_clipboard: bool,
    pub desktop_hdr: crate::desktop::hdr::DesktopHdr,
    pub desktop_bitrate_unlock: bool,
    pub protocol: crate::headset::ProtocolMode,
    pub nvenc_vulkan_fallback: bool,
    pub qsv_low_power: bool,
    pub qsv_color: crate::media::encoder::QsvColor,
    pub desktop_bitrate_kbps: u32,
    pub desktop_budget: DesktopBudget,
    pub vr_width: u32,
    pub vr_height: u32,
    pub vr_fps: u32,
    pub vr_bitrate_kbps: u32,
    /// Initial total VR bitrate ceiling for 10.6.6 Fixed-AADT headsets over Wi-Fi TCP.
    pub p4u_tcp_max_bitrate_kbps: u32,
    /// Official PICO Connect VR resolution preset key (`"smooth"`, `"sd"`, `"hd"`, `"ultra"`,
    /// `"uhd"`, `"uhdplus"`, `"legend"`, `"legendplus"`).
    pub vr_resolution_preset: String,
    /// Enable 10-bit HEVC encoding (`VideoBitDepth::K10Bit`, only active when codec is H.265).
    pub bit_depth_10: bool,
    /// Desktop touch input mode: headset presses become touches.
    pub desktop_touch: bool,
    /// Host cursor following, independent of remapping. None keeps environment / backend defaults.
    pub cursor_policy: Option<CursorPolicy>,
    /// Enable SSW / ASW half-frame-rate interpolation on headset (`game.asw` + `half_frame_rate_flag`).
    pub asw_enabled: bool,
    /// Wi-Fi VR streaming: the ET-AADT sharp region follows the eye-tracking gaze (else it stays
    /// in the centre).
    pub stream_live_gaze: bool,
    /// Enable headset-side Super Resolution (`game.superResolution` + `lab.superResolution`).
    pub super_resolution: bool,
    /// VR sharpening intensity `0..=100` (official default: 75).
    pub sharpen_rate: u32,
    /// Desktop sharpening intensity `0..=100` (official default: 0).
    pub desktop_sharpen_rate: u32,
    /// Display gamma `0.5..=1.5` (official default: 1.0).
    pub gamma: f32,
    /// Color mode (`"default"`, `"vivid"`, `"bright"`, `"natural"`).
    pub color_mode: String,
    /// Live TCP VR bitrate adaptation and the corresponding game.autoBitrate flag.
    /// USB and DP-VR do not use TCP rate control.
    pub auto_bitrate: bool,
    /// Frame buffering for jitter smoothing (`game.frameBuffer`).
    pub frame_buffer: bool,
    /// Show headset performance overlay (`game.performancePanel`).
    pub performance_panel: bool,
    /// Enable PC-to-HMD reverse keyboard/mouse sharing (PCH / 鼠标跨屏联动).
    pub pch_enabled: bool,
    /// Arm Wayland InputCapture edge crossing when the server starts (needs `pch_enabled`).
    pub pch_edge_capture: bool,
    /// Desktop edge that moves the cursor into the headset.
    pub pch_edge: PchEdge,
    /// Experimental: enable niri PC-to-HMD reverse keyboard/mouse sharing (Plan A Wayland native,
    /// falling back to Plan B evdev EVIOCGRAB).
    pub experimental_niri_pch: bool,
    /// When true, layout changes from HMD (`ChangeDisplayWindowLayoutEvent`) or GUI are also
    /// applied to the Linux desktop via `kscreen-doctor` (KDE Wayland) or `xrandr` (X11).
    pub sync_layout_to_os: bool,
    pub package_type: PackageType,
    /// Explicit opt-in to the descriptor-backed but headset-unverified 10.6.7 TLV format.
    pub experimental_1067_dynamic_extension: bool,
    pub vr_frame_source: VrFrameSource,
    pub enable_face_tracking: bool,
    pub face_tracking_mode: FaceTrackingMode,
    pub vrcft_output_mode: VrcftOutputMode,
    /// Gaze angle sent as ±1 on avatar `EyeX/Y` parameters; 0 sends VRCFT's raw tangent.
    pub vrcft_eye_range_deg: f32,
    /// Drive both avatar eyes from the mean gaze instead of each eye's own sample.
    pub vrcft_eye_sync: bool,
    pub enable_eye_tracking: bool,
    pub enable_hand_tracking: bool,
    pub enable_body_tracking: bool,
    pub body_tracking_alg_mode: i32,
    pub body_tracker_mask: u32,
    pub tracking_origin: TrackingOriginLevel,
    pub local_space_height: f32,
    pub height_offset_m: f32,
    pub hmd_pose_adjustment: PoseAdjustment,
    pub left_ctrl_pose_adjustment: PoseAdjustment,
    pub right_ctrl_pose_adjustment: PoseAdjustment,
    /// Bare-hand input in the SteamVR driver.
    pub hand_gestures: crate::vr::steamvr_install::HandGestures,
    /// Enable lossless DisplayPort Direct Mode (DP-VR: 5176x2804@90Hz via Vulkan DRM Lease,
    /// zero video channels over USB, 4-row in-frame metadata shader).
    pub dpvr_mode: bool,
    /// Official PICO DP-VR clarity mode: 1 = 2800x2588, 2 = 4200x3882 (AADT), 3 = 5600x5176 (ET-AADT).
    pub dpvr_clarity_mode: u32,
    /// Official PICO DP-VR color mode: `"default"`, `"none"`, `"rec2020"`, `"hsv1_4"`.
    pub dpvr_color_mode: String,
    /// DP-VR display gamma `0.5..=1.5`.
    pub dpvr_gamma: f32,
    /// DP-VR eye panel rotation inside 5176x2800 active frame: 0=90° CW, 1=90° CCW, 2=0°, 3=180°.
    pub dpvr_rotation: u32,
    pub osc_enabled: bool,
    pub osc_target: SocketAddr,
    /// While streaming, keep playing on the PC's own output too (default: headset only).
    pub audio_keep_pc_output: bool,
    /// While streaming, keep the PC's default microphone (default: switch to the headset mic).
    pub audio_keep_pc_mic: bool,
    /// Optional primary display output name (e.g. `eDP-1`, `DP-1`, `HDMI-A-1`).
    /// When `None`, niri and DRM default to the first `eDP*` built-in panel if present.
    pub primary_display: Option<String>,
    /// Maximum number of virtual displays allowed (default 3).
    pub max_virtual_displays: usize,
    /// Native single-contact touch input on niri instead of mouse clicks/drags. Opt-in: `None` /
    /// `Some(false)` keep the mouse pointer (the default), `Some(true)` (`--touch` /
    /// `--touch-output`) enables native touch on compositor-native backends like niri.
    pub touch_enabled: Option<bool>,
    /// Target niri output name or "auto" for adaptive single-screen touch /
    /// multi-screen pointer routing. None preserves environment/primary behavior.
    /// Setting a CLI output implies touch even when touch_enabled is None.
    pub touch_output: Option<String>,
    /// Linux evdev keycode mapped from the controller/HMD Back button (`XRShellInputButtonEvent`
    /// with `button_id = 10001`) in desktop mode (`Some(1)` = `KEY_ESC` by default, `None` = disabled).
    pub back_button_key: Option<u16>,
    /// Optional explicit input settings; None preserves environment defaults.
    pub desktop_input_tuning: Option<DesktopInputTuning>,
    /// Connection priority between Ethernet LAN, USB and Wi-Fi (default: wired-first).
    pub network_priority: crate::runtime::NetworkPriority,
}

/// Session id of the DP-VR session that owns the PICO DP output (0 = none). KDE must keep the
/// output disabled while it is owned so the SteamVR driver can lease it, and the runtime's
/// DP-desktop keeper only re-enables it while nobody owns it. Ownership is per session so that
/// an old session finishing its cleanup cannot hand the output back to KDE under the lease of
/// the session that replaced it.
static DPVR_OUTPUT_OWNER: AtomicU64 = AtomicU64::new(0);

/// How long a VR session waits for SetStreamingSessionParamResponse to bind the eye streams
/// before sending on its own channel ids.
const VR_BIND_TIMEOUT: Duration = Duration::from_secs(5);

/// After the PC side of DP-VR is ready (DP output leased), wait this long before telling the HMD
/// to switch, so the HMD never re-muxes its DP-in while KDE or the driver still change the link.
const DPVR_SWITCH_SETTLE: Duration = Duration::from_millis(500);
/// Longest wait for the driver to lease the DP output (KDE can take ~5 s to give it up while the
/// HMD hotplugs). The DP link must not change after the HMD switched: once it shows frames, a
/// link drop makes it leave DP-VR.
const DPVR_SWITCH_TIMEOUT: Duration = Duration::from_secs(10);
/// The connector still lacks the DP-VR mode this long after the switch: re-announce.
const DPVR_NO_MODE_LIMIT: Duration = Duration::from_secs(4);
/// Gap between withdrawing and re-announcing the DP mode.
const DPVR_REANNOUNCE_GAP: Duration = Duration::from_millis(1500);
const DPVR_MAX_REANNOUNCES: u32 = 2;

/// What the DP-VR switch pacing wants the session to do.
/// How long the headset may take to confirm a PCH request before input goes back to Linux.
/// Leaves room for Wi-Fi power-save wakeups and a slow first activation.
const PCH_CONFIRM_TIMEOUT: Duration = Duration::from_millis(2500);

/// Time since the PCH request whose confirmation is due at `deadline`.
fn pch_confirm_wait(deadline: tokio::time::Instant, now: tokio::time::Instant) -> Duration {
    PCH_CONFIRM_TIMEOUT.saturating_sub(deadline.saturating_duration_since(now))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DpvrAction {
    None,
    /// Tell the HMD the DP mode and send the DP-VR session parameters.
    Announce,
    /// The driver's output is still running from before: restart it (it stays dark ~1.5 s) and
    /// tell the HMD at once, so the link comes back only after the HMD switched its DP-in.
    RelinkAndAnnounce,
    /// Withdraw the DP mode; `Announce` follows after `DPVR_REANNOUNCE_GAP`.
    Withdraw,
    /// Have the driver restart the DP output (GUI button only: on a headset that already shows
    /// frames, the link drop makes it leave DP-VR).
    Relink,
}

/// Paces a DP-VR start (the HMD is told only once the driver holds the DP output). The HMD's
/// DP-in shows DP-VR frames only if the video starts after it switched: with the output still
/// running from an earlier DP-VR session it never sees a start and leaves DP-VR after ~8 s, so a
/// running output is restarted together with the switch (`RelinkAndAnnounce`). It also recovers
/// the HMD getting stuck on its loading screen:
/// - it retrained the link before switching its EDID, so the connector lacks the DP-VR mode
///   -> withdraw and re-announce the DP mode so the HMD switches (and hotplugs) again;
/// - its DP-in missed the video start (frames keep flowing, it never shows them) -> restart the
///   output, by hand only: the PC cannot tell this from a headset that shows the frames.
#[derive(Debug)]
struct DpvrSwitch {
    started: Instant,
    announced_at: Option<Instant>,
    reannounce_at: Option<Instant>,
    reannounces: u32,
    no_vr_mode_since: Option<Instant>,
}

impl DpvrSwitch {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            announced_at: None,
            reannounce_at: None,
            reannounces: 0,
            no_vr_mode_since: None,
        }
    }

    /// `report`: the driver's (status, modesets); `manual`: the GUI's "reconnect DP" button.
    fn step(&mut self, now: Instant, report: Option<(u32, u32)>, manual: bool) -> DpvrAction {
        use crate::vr::session::{DP_STATUS_NO_VR_MODE, DP_STATUS_SCANOUT};
        let status = report.map(|r| r.0);
        if status == Some(DP_STATUS_NO_VR_MODE) {
            self.no_vr_mode_since.get_or_insert(now);
        } else {
            self.no_vr_mode_since = None;
        }

        if let Some(at) = self.reannounce_at {
            if now < at {
                return DpvrAction::None;
            }
            self.reannounce_at = None;
            return self.announce(now);
        }
        let Some(announced) = self.announced_at else {
            // Without a driver report (SteamVR not up yet) there is no lease to wait for.
            let ready = matches!(
                status,
                None | Some(DP_STATUS_NO_VR_MODE | DP_STATUS_SCANOUT)
            );
            let waited = now.duration_since(self.started);
            if manual || (ready && waited >= DPVR_SWITCH_SETTLE) || waited >= DPVR_SWITCH_TIMEOUT {
                let action = self.announce(now);
                if status == Some(DP_STATUS_SCANOUT) {
                    return DpvrAction::RelinkAndAnnounce;
                }
                return action;
            }
            return DpvrAction::None;
        };
        let since = now.duration_since(announced);
        let stale_edid = self
            .no_vr_mode_since
            .is_some_and(|t| now.duration_since(t) >= DPVR_NO_MODE_LIMIT);
        if manual {
            if status == Some(DP_STATUS_NO_VR_MODE) {
                return self.withdraw(now);
            }
            return DpvrAction::Relink;
        }
        if stale_edid && since >= DPVR_NO_MODE_LIMIT && self.reannounces < DPVR_MAX_REANNOUNCES {
            self.reannounces += 1;
            return self.withdraw(now);
        }
        DpvrAction::None
    }

    fn announce(&mut self, now: Instant) -> DpvrAction {
        self.announced_at = Some(now);
        self.no_vr_mode_since = None;
        DpvrAction::Announce
    }

    fn withdraw(&mut self, now: Instant) -> DpvrAction {
        self.reannounce_at = Some(now + DPVR_REANNOUNCE_GAP);
        self.no_vr_mode_since = None;
        DpvrAction::Withdraw
    }
}

/// True while a DP-VR session owns the PICO DP output.
pub fn dpvr_output_held() -> bool {
    DPVR_OUTPUT_OWNER.load(Ordering::Acquire) != 0
}

/// Give up the PICO DP output if `session_id` owns it.
fn release_dpvr_output_owner(session_id: u64) {
    let _ = DPVR_OUTPUT_OWNER.compare_exchange(session_id, 0, Ordering::AcqRel, Ordering::Acquire);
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

/// Build the default advertised PC device name using the system hostname (e.g. `my-pc (Linux)`).
pub fn default_device_name() -> String {
    #[cfg(unix)]
    let host = {
        let mut buf = [0u8; 256];
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..len]).trim().to_string()
        } else {
            String::new()
        }
    };
    #[cfg(not(unix))]
    let host = String::new();

    let host = if !host.is_empty() {
        host
    } else {
        std::fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Linux-Host".to_string())
    };
    format!("{host} (Linux)")
}

pub const DEFAULT_APP_VERSION: &str = "20.6.7.8";

/// Protocol evidence is independent of hardware. 10.6.7 SDK descriptors include
/// DynamicExtension but do not establish headset wire support or packet header length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolProfile { Legacy10, Sdk1067, Modern20 }
impl ProtocolProfile {
    pub fn from_version(version: &str) -> Self {
        if version == "10.6.7" || version.starts_with("10.6.7.") { Self::Sdk1067 }
        else if version.starts_with("10.") { Self::Legacy10 } else { Self::Modern20 }
    }
    pub fn modern(self) -> bool { self == Self::Modern20 }
    pub fn sdk_dynamic_extension(self) -> bool { self != Self::Legacy10 }

    /// Both supplied 10.6.7 SDKs define VideoCodecConfig fields 1–6 only.
    /// Prost omits default scalar values, so clear modern-only tags 7/8 without
    /// changing the local encoder's GOP or the saved configuration.
    fn wire_video_codec_config(self, mut codec: VideoCodecConfig) -> VideoCodecConfig {
        if !self.modern() {
            codec.gop = 0;
            codec.bit_depth = VideoBitDepth::K8Bit as i32;
        }
        codec
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            service_id: format!("xre_{}", &Uuid::new_v4().to_string()[..8]),
            device_id: Uuid::new_v4().to_string(),
            device_name: default_device_name(),
            app_version_name: None,
            device_os_type: "Windows".to_string(),
            codec: VideoCodecType::KH265,
            encoder_backend: EncoderBackend::Auto,
            encoder_gpu: None,
            encoder_routing: EncoderRouting::Global,
            display_encoders: BTreeMap::new(),
            vr_encoder: None,
            capture_source: CaptureSource::Auto,
            desktop_fps: crate::refresh_rate::DEFAULT_DESKTOP_FPS,
            desktop_dynamic_resolution: false,
            desktop_clipboard: false,
            desktop_hdr: Default::default(),
            desktop_bitrate_unlock: false,
            protocol: crate::headset::ProtocolMode::Auto,
            nvenc_vulkan_fallback: true,
            qsv_low_power: true,
            qsv_color: Default::default(),
            desktop_bitrate_kbps: 30_000,
            desktop_budget: DesktopBudget::default(),
            vr_width: 3840,
            vr_height: 3840,
            vr_fps: 90,
            vr_bitrate_kbps: 200_000,
            p4u_tcp_max_bitrate_kbps: P4U_TCP_DEFAULT_MAX_BITRATE_KBPS,
            vr_resolution_preset: "uhdplus".to_string(),
            bit_depth_10: false,
            desktop_touch: false,
            cursor_policy: None,
            asw_enabled: false,
            stream_live_gaze: true,
            super_resolution: false,
            sharpen_rate: 20,
            desktop_sharpen_rate: 0,
            gamma: 1.0,
            color_mode: "default".to_string(),
            auto_bitrate: true,
            frame_buffer: false,
            performance_panel: false,
            pch_enabled: true,
            pch_edge_capture: true,
            pch_edge: PchEdge::All,
            experimental_niri_pch: false,
            sync_layout_to_os: true,
            package_type: PackageType::KDynamicExtension,
            experimental_1067_dynamic_extension: false,
            vr_frame_source: VrFrameSource::Auto,
            enable_face_tracking: true,
            face_tracking_mode: FaceTrackingMode::HybridFaceAndLips,
            vrcft_output_mode: VrcftOutputMode::VrcftStandalone,
            vrcft_eye_range_deg: 30.0,
            vrcft_eye_sync: true,
            enable_eye_tracking: true,
            enable_hand_tracking: true,
            enable_body_tracking: false,
            body_tracking_alg_mode: 1,
            body_tracker_mask: 0xFF,
            tracking_origin: TrackingOriginLevel::FloorLevel,
            local_space_height: 0.0,
            height_offset_m: 0.0,
            hmd_pose_adjustment: PoseAdjustment::default(),
            left_ctrl_pose_adjustment: PoseAdjustment::default(),
            right_ctrl_pose_adjustment: PoseAdjustment::default(),
            hand_gestures: Default::default(),
            dpvr_mode: false,
            dpvr_clarity_mode: 3,
            dpvr_color_mode: "default".to_string(),
            dpvr_gamma: 1.0,
            dpvr_rotation: 0,
            osc_enabled: true,
            osc_target: "127.0.0.1:9000".parse().unwrap(),
            audio_keep_pc_output: false,
            audio_keep_pc_mic: false,
            primary_display: None,
            max_virtual_displays: crate::desktop::virtual_display::DEFAULT_MAX_VIRTUAL_DISPLAYS,
            touch_enabled: None,
            touch_output: None,
            back_button_key: Some(crate::desktop::input::DEFAULT_BACK_BUTTON_KEYCODE),
            desktop_input_tuning: None,
            network_priority: crate::runtime::NetworkPriority::WiredFirst,
        }
    }
}

impl ServerConfig {
    pub fn vrcft_eye_options(&self) -> crate::vr::vrcft::EyeOptions {
        crate::vr::vrcft::EyeOptions {
            param_range_deg: (self.vrcft_eye_range_deg > 1.0).then_some(self.vrcft_eye_range_deg),
            sync_eyes: self.vrcft_eye_sync,
        }
    }

    /// User-configurable experimental ceiling, not a guarantee of codec or link throughput.
    /// Official PICO Connect defaults are lower (AVC 1000 Mbps, HEVC/AV1 600 Mbps).
    pub fn max_vr_bitrate_kbps(&self) -> u32 {
        MAX_VR_BITRATE_KBPS
    }

    pub fn wireless_vr_initial_max_kbps(&self) -> u32 {
        self.vr_bitrate_kbps.clamp(20_000, self.max_vr_bitrate_kbps())
    }

    pub fn wireless_vr_initial_kbps(&self) -> u32 {
        self.p4u_tcp_max_bitrate_kbps.clamp(20_000, self.wireless_vr_initial_max_kbps())
    }

    pub fn usb_vr_initial_bitrate_kbps(&self, fixed_aadt: bool, speed: UsbLinkSpeed) -> u32 {
        match speed {
            UsbLinkSpeed::HighSpeed => USB_HIGH_SPEED_VR_INITIAL_BITRATE_KBPS,
            UsbLinkSpeed::Unknown => USB_UNKNOWN_SPEED_VR_INITIAL_BITRATE_KBPS,
            UsbLinkSpeed::SuperSpeed if fixed_aadt => USB_SUPERSPEED_FIXED_AADT_VR_INITIAL_BITRATE_KBPS,
            UsbLinkSpeed::SuperSpeed => USB_SUPERSPEED_VR_MAX_BITRATE_KBPS,
        }
    }

    pub fn usb_vr_max_bitrate_kbps(&self, fixed_aadt: bool, speed: UsbLinkSpeed) -> u32 {
        match speed {
            UsbLinkSpeed::HighSpeed => USB_HIGH_SPEED_VR_MAX_BITRATE_KBPS,
            UsbLinkSpeed::Unknown => USB_UNKNOWN_SPEED_VR_MAX_BITRATE_KBPS,
            UsbLinkSpeed::SuperSpeed if fixed_aadt => USB_SUPERSPEED_FIXED_AADT_VR_MAX_BITRATE_KBPS,
            UsbLinkSpeed::SuperSpeed => USB_SUPERSPEED_VR_MAX_BITRATE_KBPS,
        }
    }

    /// Per-eye startup rate and recovery ceiling. The Fixed-AADT TCP limit
    /// constrains startup (and fixed mode), not an explicit higher ABR target.
    /// USB applies link-speed caps independently of the Wi-Fi initial limit.
    fn vr_eye_rates(&self, fixed_aadt: bool, usb_speed: Option<UsbLinkSpeed>) -> (u32, u32) {
        if let Some(speed) = usb_speed {
            let max_total = self
                .max_vr_bitrate_kbps()
                .min(self.usb_vr_max_bitrate_kbps(fixed_aadt, speed));
            let ceiling = (self.vr_bitrate_kbps.min(max_total) / 2).max(5_000);
            let initial_cap = (self.usb_vr_initial_bitrate_kbps(fixed_aadt, speed) / 2).max(5_000);
            let initial = ceiling.min(initial_cap);
            return (initial, ceiling);
        }
        let ceiling = (self.vr_bitrate_kbps.min(self.max_vr_bitrate_kbps()) / 2).max(5_000);
        let initial = if fixed_aadt {
            ceiling.min(self.wireless_vr_initial_kbps() / 2)
        } else {
            ceiling
        };
        (initial, ceiling)
    }

    pub fn effective_bit_depth(&self) -> u32 {
        if self.bit_depth_10 && self.codec == VideoCodecType::KH265 {
            10
        } else {
            8
        }
    }
    pub fn local_device_info(&self) -> DeviceInfo {
        DeviceInfo {
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            device_os_type: self.device_os_type.clone(),
            device_version: "10.0.22631".to_string(),
        }
    }

    pub fn local_service_info(&self) -> ServiceInfo {
        ServiceInfo {
            service_id: self.service_id.clone(),
            service_name: "StreamingServiceExternal".to_string(),
            service_version: "2.5.6.7".to_string(),
            service_type: StreamingServiceType::KStreamingServiceMrExternal as i32,
        }
    }

    pub fn reported_app_version(&self, peer_name: Option<&str>) -> &str {
        self.app_version_name.as_deref().unwrap_or_else(|| {
            if peer_name.is_some_and(is_p4u_device_name) {
                "10.6.6"
            } else {
                DEFAULT_APP_VERSION
            }
        })
    }

    pub fn protocol_profile(&self, peer_name: Option<&str>) -> ProtocolProfile {
        ProtocolProfile::from_version(self.reported_app_version(peer_name))
    }

    /// Apply wire-compatible settings to a runtime copy, not the user's saved preferences.
    pub fn restrict_protocol_features(&mut self, peer_name: Option<&str>) {
        if !self.protocol_profile(peer_name).modern() {
            self.desktop_clipboard = false;
            self.pch_enabled = false;
            self.pch_edge_capture = false;
            self.dpvr_mode = false;
            self.bit_depth_10 = false;
            self.stream_live_gaze = false;
        }
    }

    pub fn supports_face_tracking(&self, peer_name: Option<&str>) -> bool {
        device_supports_face_tracking(peer_name)
    }

    pub fn supports_eye_tracking(&self, peer_name: Option<&str>) -> bool {
        device_supports_eye_tracking(peer_name)
    }

    pub fn uses_fixed_aadt(&self, peer_name: Option<&str>) -> bool {
        peer_name.is_some_and(is_p4u_device_name)
            || headset_uses_fixed_aadt_only(self.reported_app_version(peer_name))
    }

    /// Wire packet type for the connected headset.
    ///
    /// The 10.6.6 PackageConfig descriptor ends at kDynamic (3); sending kDynamicExtension (4)
    /// leaves its decoder without a depacketizer.
    pub fn headset_package_type(&self, peer_name: Option<&str>) -> PackageType {
        let profile = self.protocol_profile(peer_name);
        match self.package_type {
            PackageType::KDynamicExtension
                if !profile.modern()
                    && !(profile == ProtocolProfile::Sdk1067 && self.experimental_1067_dynamic_extension) =>
            {
                PackageType::KDynamic
            }
            other => other,
        }
    }

    fn uses_experimental_1067_extension(&self, peer_name: Option<&str>) -> bool {
        self.protocol_profile(peer_name) == ProtocolProfile::Sdk1067
            && self.headset_package_type(peer_name) == PackageType::KDynamicExtension
    }

    pub(crate) fn media_package(&self, peer_name: Option<&str>) -> VideoPacketFormat {
        let legacy_dynamic = !self.protocol_profile(peer_name).modern();
        VideoPacketFormat {
            kind: self.headset_package_type(peer_name),
            legacy_dynamic,
        }
    }

    /// Official PICO Connect v20.6.7 `PICOConnectAppInfo` schema (verified from Electron `app.asar`):
    /// `app_version_code: 10`, `platform_type: "win32" | "darwin"`, `memory_size: "<N> GB"`.
    pub fn app_info(&self, peer_name: Option<&str>) -> PicoConnectAppInfo {
        let platform_type = if self.device_os_type.eq_ignore_ascii_case("Windows") {
            "win32".to_string()
        } else if self.device_os_type.eq_ignore_ascii_case("macOS")
            || self.device_os_type.eq_ignore_ascii_case("Darwin")
        {
            "darwin".to_string()
        } else {
            self.device_os_type.clone()
        };
        PicoConnectAppInfo {
            app_version_code: 10,
            app_version_name: self.reported_app_version(peer_name).to_owned(),
            platform_type,
            platform_version_name: "10.0.22631".to_string(),
            cpu_model: "Linux x86_64".to_string(),
            memory_size: "32 GB".to_string(),
            graphics_card: crate::desktop::nvidia_budget::latest_unique()
                .map(|g| g.name)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "NVIDIA/Linux GPU".to_string()),
            device_id: self.device_id.as_bytes().to_vec(),
        }
    }

    pub fn effective_dp_mode(&self) -> u32 {
        if self.dpvr_mode {
            self.dpvr_clarity_mode.clamp(1, 3)
        } else {
            0
        }
    }

    pub fn effective_vr_fps(&self) -> u32 {
        if self.dpvr_mode {
            90
        } else {
            self.vr_fps.clamp(30, 144)
        }
    }

    pub fn effective_vr_resolution(&self) -> (u32, u32) {
        match self.effective_dp_mode() {
            1 => (2800, 2588),
            2 => (4200, 3882),
            3 => (5600, 5176),
            _ => (
                self.vr_width.clamp(320, 8192) & !1,
                self.vr_height.clamp(320, 8192) & !1,
            ),
        }
    }

    /// Sub-object `game` of the official PICO Connect v20.6.7 config JSON.
    ///
    /// Connection-level configs (`ApplyConnectPermissionResponse`, `ConnectToExternalDeviceResponse`,
    /// `UpdateDeviceStateEvent`) carry the full `{"game": ..., "desktop": ...}` object (the HMD
    /// reads `/game/dpMode` there to switch its DP-in link mode). A SteamVR
    /// `SetStreamingSessionParamRequest` however must carry THIS flat object: the HMD's
    /// `VideoRenderOpenXR::StartRender` treats `config_json` as the game config and
    /// `updateDPMode` reads a top-level `dpMode` (verified in the headset's
    /// `libstreaming_server.so`); with the nested form it sees `dp_mode == 0` and rejects a
    /// video-less DP-VR session with "Invalid Param".
    pub fn effective_codec_for(&self, peer_name: Option<&str>) -> VideoCodecType {
        if self.codec == VideoCodecType::KAv1 && !device_supports_av1(peer_name) {
            VideoCodecType::KH265
        } else {
            self.codec
        }
    }

    pub fn default_game_config_value(&self) -> serde_json::Value {
        self.default_game_config_value_for(None)
    }

    pub fn default_game_config_value_for(&self, peer_name: Option<&str>) -> serde_json::Value {
        let codec_str = match self.effective_codec_for(peer_name) {
            VideoCodecType::KH265 => "hevc",
            VideoCodecType::KAv1 => "av1",
            _ => "avc",
        };
        let (vr_w, vr_h) = self.effective_vr_resolution();
        let mbps = (self.vr_bitrate_kbps / 1000).clamp(20, self.max_vr_bitrate_kbps() / 1000);
        let bit_depth = if self.protocol_profile(peer_name).modern() { self.effective_bit_depth() } else { 8 };
        let sharpen = (self.sharpen_rate.min(95) as f64) / 100.0;
        let gamma = if self.gamma.is_finite() {
            self.gamma.clamp(0.5, 1.5)
        } else {
            1.0
        };
        let dpvr_gamma = if self.dpvr_gamma.is_finite() {
            self.dpvr_gamma.clamp(0.5, 1.5)
        } else {
            1.0
        };
        let effective_gamma = if self.dpvr_mode {
            dpvr_gamma as f64
        } else {
            0.9 * (gamma as f64)
        };
        let effective_color = if self.dpvr_mode {
            self.dpvr_color_mode.as_str()
        } else {
            self.color_mode.as_str()
        };
        let face_enabled = self.enable_face_tracking && self.supports_face_tracking(peer_name);
        let ft_mode = if face_enabled {
            self.face_tracking_mode as i32
        } else {
            0
        };
        let body_joints = [0, 1, 2, 4, 5, 9, 10, 11, 16, 17, 18, 19, 20, 21]
            .into_iter()
            .map(|jt| {
                let enabled = self.enable_body_tracking
                    && BODY_TRACKER_JOINTS
                        .iter()
                        .enumerate()
                        .any(|(slot, &j)| j == jt && (self.body_tracker_mask & (1u32 << slot)) != 0);
                serde_json::json!({ "jointType": jt, "enableFlag": enabled })
            })
            .collect::<Vec<_>>();

        serde_json::json!({
            "resolution": {
                "width": vr_w,
                "height": vr_h
            },
            "bitrateMbps": mbps,
            "autoBitrate": self.auto_bitrate,
            "codec": codec_str,
            "bitDepth": bit_depth,
            "bright": 1,
            "saturation": 1.2,
            "contrast": 1,
            "sharpenRate": sharpen,
            "colorMode": effective_color,
            "gamma": effective_gamma,
            "frameBuffer": self.frame_buffer,
            "refreshRate": self.effective_vr_fps(),
            "asw": self.asw_enabled && !self.dpvr_mode,
            "superResolution": self.super_resolution,
            "dpMode": self.effective_dp_mode(),
            "faceTrackingMode": ft_mode,
            "faceTrackingTransferProtocol": if face_enabled { 2 } else { 0 },
            "controllerSensitivity": 25,
            "hmdSensitivity": 33,
            "performancePanel": self.performance_panel,
            "handTracking": self.enable_hand_tracking,
            "alpha_extension": false,
            "depth_extension": false,
            "vstChromaKey": {
                "enabled": false,
                "algorithm": 3,
                "keyColor": [1, 0.35, 0.37],
                "similarity": 0.1,
                "smoothness": 0.03,
                "spill": 0,
                "saturationGuard": 0.18,
                "svWeight": 0.25,
                "transparency": 1,
                "historyColors": [],
                "edgeSmoothing": true
            },
            "bodyTracker": body_joints,
            "controllerOffset": {
                "left": {
                    "x": self.left_ctrl_pose_adjustment.x,
                    "y": self.left_ctrl_pose_adjustment.y,
                    "z": self.left_ctrl_pose_adjustment.z,
                    "pitch": self.left_ctrl_pose_adjustment.pitch,
                    "yaw": self.left_ctrl_pose_adjustment.yaw,
                    "roll": self.left_ctrl_pose_adjustment.roll
                },
                "right": {
                    "x": self.right_ctrl_pose_adjustment.x,
                    "y": self.right_ctrl_pose_adjustment.y,
                    "z": self.right_ctrl_pose_adjustment.z,
                    "pitch": self.right_ctrl_pose_adjustment.pitch,
                    "yaw": self.right_ctrl_pose_adjustment.yaw,
                    "roll": self.right_ctrl_pose_adjustment.roll
                }
            }
        })
    }

    pub fn default_audio_config_value(&self) -> serde_json::Value {
        serde_json::json!({
            "mic": true,
            "micVolume": 50,
            "output": "both",
            "changeDefaultMic": true,
            "micDenoise": true,
            "desktopSpatialAudioEnabled": false
        })
    }

    /// Flat `game` config for SteamVR `SetStreamingSessionParamRequest.config_json`.
    pub fn default_game_config_json(&self) -> String {
        self.default_game_config_value().to_string()
    }

    pub fn default_game_config_json_for(&self, peer_name: Option<&str>) -> String {
        self.default_game_config_value_for(peer_name).to_string()
    }

    /// Full config for connection-level events (`ApplyConnectPermissionResponse`,
    /// `ConnectToExternalDeviceResponse`, `UpdateDeviceStateEvent`).
    ///
    /// The HMD runs `ApplyPeerDpModeFromConfig` on `/game/dpMode` from the permission response and
    /// from `UpdateDeviceStateEvent`: `SetDynamicLinkMode(0)` re-muxes its Type-C DP-in lanes and
    /// toggles HPD, which on this link repeatedly wedged or killed the USB CSP device right after
    /// connecting. So announce `dpMode = 0` while connecting and only announce the real DP mode
    /// (via `UpdateDeviceStateEvent`) when a DP-VR session actually starts.
    pub fn connection_config_json(&self, announce_dp: bool) -> String {
        self.connection_config_json_for(announce_dp, None)
    }

    pub fn connection_config_json_for(&self, announce_dp: bool, peer_name: Option<&str>) -> String {
        let mut v: serde_json::Value =
            serde_json::from_str(&self.default_config_json_for(peer_name)).unwrap_or_default();
        if !announce_dp && let Some(game) = v.get_mut("game").and_then(|g| g.as_object_mut()) {
            game.insert("dpMode".to_string(), serde_json::json!(0));
        }
        v.to_string()
    }

    /// Exact official PICO Connect v20.6.7 wire `config_json_string` schema (`game`, `desktop`,
    /// `connect`, `audio`), verified directly from `InitializePICOConnectInfoEvent` in official
    /// `PICOConnect-v20.6.7.8` Electron `app.asar` (`lp(e)` / `up(e)` / `pp(e)`).
    pub fn default_config_json(&self) -> String {
        self.default_config_json_for(None)
    }

    pub fn default_config_json_for(&self, peer_name: Option<&str>) -> String {
        let modern = self.protocol_profile(peer_name).modern()
            && self.protocol != crate::headset::ProtocolMode::Connect10;
        let mut wire_cfg = self.clone();
        wire_cfg.restrict_protocol_features(peer_name);
        let desk_sharpen = (self.desktop_sharpen_rate.min(95) as f64) / 100.0;

        serde_json::json!({
            "game": wire_cfg.default_game_config_value_for(peer_name),
            "desktop": {
                "sharpenRate": desk_sharpen,
                "mipmapBias": -0.25,
                "clipboard": modern && self.desktop_clipboard,
                "privacyMode": false
            },
            "connect": {
                "autoConnect": true,
                "verification": false,
                "token": "",
                "confirmWirelessConnect": false,
                "autoKmReverseControl": modern && self.pch_enabled
            },
            "audio": self.default_audio_config_value(),
            "virtualDisplays": []
        })
        .to_string()
    }
}

enum ChannelRole {
    PicoConnectSwitch,
    VideoKeyframeFeedback { keyframe_tx: mpsc::Sender<()> },
    AudioSpeaker,
    AudioMicReceiver { mic_tx: mpsc::Sender<Bytes> },
    VrEventStream,
}

struct PortalDialogGuard {
    _inner: crate::runtime::PortalDialogGuard,
}

impl PortalDialogGuard {
    fn new(status: Option<Arc<RwLock<RuntimeState>>>) -> Self {
        Self {
            _inner: crate::runtime::PortalDialogGuard::new(status),
        }
    }
}

struct PendingDesktopStream {
    display_id: String,
    stream_id: Vec<u8>,
    vch: u8,
    tx_ch: Arc<AtomicU8>,
    kf_tx: mpsc::Sender<()>,
    enc_cfg: VideoEncoderConfig,
    pad_right: u32,
    input_pad: u32,
    kf_rx: mpsc::Receiver<()>,
}

struct DeferredStart {
    req: StartDisplayStreamingRequest,
    reply_req_id: Option<u32>,
    channel: u8,
}

struct PendingDesktop {
    queued: std::collections::VecDeque<DeferredStart>,
    request_id: Vec<u8>,
    proposal: SessionParam,
    deadline: tokio::time::Instant,
    demands: Rates,
    rates: Rates,
    streams: Vec<(String, VideoStream)>,
    videos: Vec<PendingDesktopStream>,
    audio: Option<PendingAudioStreams>,
    event_ch: Option<u8>,
    changes: Vec<(String, u32, u32, u32)>,
}

impl PendingDesktop {
    fn missing_videos(&self, sp: &SessionParam) -> usize {
        self.videos.iter().filter(|new| !sp.video_streams.iter().any(|v| v.stream_id == new.stream_id)).count()
    }

    // PICO 4 Ultra can return Undef without a Result, but echo BOTH
    // transaction IDs and the desktop descriptor. Fixed-AADT detection is
    // device based; the configured app version need not be "10.6.6".
    fn compact_ack(&self, peer: &PeerSession, ack: &SetStreamingSessionParamResponse) -> bool {
        let Some(sp) = &ack.session_param else { return false; };
        if self.videos.is_empty() || self.missing_videos(sp) != 0 {
            return false;
        }
        let correlated = ack.content_type == StreamingContentType::KStreamingContentUndef as i32
            && sp.description == b"desktop"
            && !ack.request_id.is_empty() && ack.request_id == self.request_id
            && !sp.session_id.is_empty() && sp.session_id == self.proposal.session_id;
        let legacy = peer.cfg.reported_app_version(peer.hmd_device_info.as_ref().map(|d| d.device_name.as_str())) == "10.6.6"
            && (sp.description.is_empty() || sp.description == b"desktop")
            && (ack.request_id.is_empty() || ack.request_id == self.request_id)
            && (sp.session_id.is_empty() || sp.session_id == self.proposal.session_id);
        correlated || legacy
    }

    fn channels(&self, peer: &PeerSession, ack: &SetStreamingSessionParamResponse, extension: bool)
        -> anyhow::Result<HashMap<Vec<u8>, u8>>
    {
        use anyhow::ensure;
        ensure!(tokio::time::Instant::now() < self.deadline, "expired");
        let compact = self.compact_ack(peer, ack);
        ensure!(ack.result.as_ref().map_or(compact, |r| r.result_code == 0), "negative or missing result");
        let sp = ack.session_param.as_ref().ok_or_else(|| anyhow::anyhow!("missing session"))?;
        ensure!(compact || sp.session_id == self.proposal.session_id, "stale session");
        ensure!(compact || sp.video_streams.len() == self.proposal.video_streams.len(), "incomplete video set");
        // The peer may omit unchanged routes. They remain in use. Reserve
        // receive-side control lanes and other content before desktop channels.
        let mut used = std::collections::HashSet::from([CHANNEL_RPC_MAIN]);
        used.extend(peer.remote_switch_channel.or(peer.local_switch_channel));
        used.extend(peer.remote_pdc_channel);
        for (id, (channel, _)) in &peer.video_tx_channels {
            if !peer.desktop_video_streams.values().any(|v| &v.stream_id == id)
                || (compact && self.proposal.video_streams.iter().any(|v| &v.stream_id == id)
                    && !sp.video_streams.iter().any(|v| &v.stream_id == id))
            {
                used.insert(channel.load(Ordering::Relaxed));
            }
        }
        if sp.event_streams.is_empty() {
            used.extend(peer.remote_event_channel);
            used.extend(peer.vr_event_channel);
        } else if let Some(vr) = peer.vr_event_channel {
            if peer.remote_event_channel == Some(vr) {
                // The VR haptics writer still owns this route. Desktop may
                // repeat its shared binding, but cannot move it unilaterally.
                ensure!(sp.event_streams[0].connection_config.as_ref()
                    .is_some_and(|cc| cc.channel == u32::from(vr)), "shared VR event channel moved");
            } else {
                used.insert(vr);
            }
        }
        for (id, tx) in &peer.audio_tx_channels {
            if !sp.audio_streams.iter().any(|a| &a.stream_id == id) {
                used.insert(tx.load(Ordering::Relaxed));
            }
        }
        if let Some((id, ch)) = &peer.remote_mic_channel
            && !sp.audio_streams.iter().any(|a| &a.stream_id == id)
        {
            used.insert(*ch);
        }
        let mut channels = HashMap::new();
        for stream in &sp.video_streams {
            ensure!(self.proposal.video_streams.iter().any(|v| v.stream_id == stream.stream_id),
                "unexpected video ID");
            ensure!(!extension || stream.package_config.as_ref().is_none_or(|pc|
                pc.packet_type == PackageType::KDynamicExtension as i32), "packet format mismatch");
            let cc = stream.connection_config.as_ref().ok_or_else(|| anyhow::anyhow!("missing video binding"))?;
            ensure!(cc.direction == Direction::KReceive as i32 || (compact && cc.direction == 0), "wrong video direction");
            let ch = u8::try_from(cc.channel)?;
            ensure!(ch != 0 && used.insert(ch), "invalid or duplicate channel");
            ensure!(channels.insert(stream.stream_id.clone(), ch).is_none(), "duplicate video ID");
        }
        let mut audio_ids = std::collections::HashSet::new();
        for stream in &sp.audio_streams {
            let local = self.proposal.audio_streams.iter().find(|a| a.stream_id == stream.stream_id)
                .and_then(|a| a.connection_config.as_ref()).ok_or_else(|| anyhow::anyhow!("unknown audio"))?;
            let cc = stream.connection_config.as_ref().ok_or_else(|| anyhow::anyhow!("missing audio binding"))?;
            ensure!(audio_ids.insert(&stream.stream_id), "duplicate audio ID");
            let expected = if local.direction == Direction::KSend as i32 { Direction::KReceive } else { Direction::KSend };
            ensure!(cc.direction == expected as i32 || (compact && cc.direction == 0), "wrong audio direction");
            let ch = u8::try_from(cc.channel)?;
            ensure!(ch != 0 && used.insert(ch), "invalid audio channel");
        }
        if self.audio.is_some() && !compact {
            ensure!(sp.audio_streams.len() == self.proposal.audio_streams.len(), "missing audio streams");
        }
        ensure!(sp.event_streams.len() <= 1, "duplicate event channel");
        if let Some(event) = sp.event_streams.first() {
            ensure!(self.proposal.event_streams.iter().any(|e| e.stream_id == event.stream_id), "unknown event stream");
            let cc = event.connection_config.as_ref().ok_or_else(|| anyhow::anyhow!("missing event binding"))?;
            let ch = u8::try_from(cc.channel)?;
            ensure!((cc.direction == Direction::KSendAndReceive as i32 || (compact && cc.direction == 0)) && ch != 0 && used.insert(ch),
                "invalid event channel");
        } else {
            ensure!(compact || self.event_ch.is_none(), "missing new event channel");
        }
        Ok(channels)
    }
}

struct ActiveStreamGroup {
    stop_tx: watch::Sender<bool>,
    channels: Vec<u8>,
    desktop_encoder: Option<crate::transport::tcp::DesktopEncoderObservation>,
}

impl ActiveStreamGroup {
    fn stop_desktop(&self) {
        if let Some(encoder) = &self.desktop_encoder {
            encoder.retire();
        }
        let _ = self.stop_tx.send(true);
    }
}

struct VrBitrate {
    control: AdaptiveBitrate,
    initial: u32,
    channels: [Arc<AtomicU8>; 2],
    bound: [u8; 2],
}

struct UsbVrBitrate {
    control: UsbBitrateGuard,
    channels: [Arc<AtomicU8>; 2],
    bound: [u8; 2],
}

struct AddVirtualDisplayDone {
    request_id: String,
    reply_req_id: Option<u32>,
    channel: u8,
    res: Result<(DisplayInfo, Option<u32>), String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Desktop,
    SteamVr,
}

struct PendingPchActivation {
    display_id: u64,
    deadline: tokio::time::Instant,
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

    async fn send_haptic_event(&self, ev: &ControllerVibrationEvent) -> anyhow::Result<()> {
        if let Some(ch) = self.vr_event_channel {
            let em = make_event_message(event_types::CONTROLLER_VIBRATION, ev);
            let wire = encode_notify_proto(event_cmd::NOTIFY_EVENT, &em);
            self.sender.send(ch, wire).await?;
        }
        Ok(())
    }

    async fn apply_tracking_cmd(&mut self, cmd: TrackingControlCmd) -> anyhow::Result<()> {
        let desktop = self.app_connected && !self.active_desktop.is_empty();
        if !desktop && matches!(&cmd, TrackingControlCmd::SendPchInput(_)
            | TrackingControlCmd::SetMouseCursorStyle(_)) {
            return Ok(());
        }
        if !self.tracking_focus() && matches!(&cmd,
            TrackingControlCmd::StartBodyTrackingCalib { .. }
            | TrackingControlCmd::RecenterVrSpace | TrackingControlCmd::ResetVrSpaceCalibration)
        {
            return Ok(());
        }
        let apply_os_layout = matches!(&cmd, TrackingControlCmd::UpdateDisplayLayout(_));
        match cmd {
            TrackingControlCmd::SetFaceTracking { enable, mode } => {
                self.cfg.enable_face_tracking = enable && self.hmd_supports_face_tracking();
                self.cfg.face_tracking_mode = mode;
                self.send_face_tracking_state(self.cfg.enable_face_tracking, mode).await?;
            }
            TrackingControlCmd::SetEyeTracking { enable } => {
                if self.hmd_supports_eye_tracking() {
                    self.cfg.enable_eye_tracking = enable;
                    self.send_eye_tracking_state(enable).await?;
                } else {
                    self.cfg.enable_eye_tracking = false;
                }
            }
            TrackingControlCmd::SetHandTracking { enable } => {
                self.cfg.enable_hand_tracking = enable;
                if !enable {
                    self.vr_hub.set_hand_tracking_active(false);
                }
                self.send_hand_tracking_state(enable).await?;
            }
            TrackingControlCmd::SetBodyTracking {
                enable,
                alg_mode,
                tracker_mask,
            } => {
                self.cfg.enable_body_tracking = enable;
                self.cfg.body_tracking_alg_mode = alg_mode;
                self.cfg.body_tracker_mask = tracker_mask;
                self.vr_hub.set_body_tracker_enabled_mask(tracker_mask);
                if !enable {
                    self.vr_hub.set_body_tracking_active(false);
                }
                self.send_body_tracking_state(enable, alg_mode, 1).await?;
                self.send_body_tracker_config(enable, tracker_mask).await?;
            }
            TrackingControlCmd::AssignMotionTracker { session_id, slot, tracker_id } => {
                if self.app_connected && session_id == self.session_id { self.vr_hub.assign_motion_tracker(slot, tracker_id); }
            }
            TrackingControlCmd::StartBodyTrackingCalib { calib_mode } => {
                self.send_start_body_tracking_calib_app(calib_mode, true)
                    .await?;
            }
            TrackingControlCmd::SetTrackingOrigin { level } => {
                self.cfg.tracking_origin = level;
                self.vr_hub.set_tracking_origin(level);
                self.send_tracking_origin(level).await?;
            }
            TrackingControlCmd::SetLocalSpaceHeight { height } => {
                self.cfg.local_space_height = height;
                self.vr_hub.set_local_space_height(height);
                self.send_local_space_height(height).await?;
            }
            TrackingControlCmd::SetHeightOffset { offset_m } => {
                self.cfg.height_offset_m = offset_m;
                self.vr_hub.set_height_offset(offset_m);
            }
            TrackingControlCmd::SetPoseAdjustment {
                hmd,
                left_ctrl,
                right_ctrl,
            } => {
                self.cfg.hmd_pose_adjustment = hmd;
                self.cfg.left_ctrl_pose_adjustment = left_ctrl;
                self.cfg.right_ctrl_pose_adjustment = right_ctrl;
                self.vr_hub.set_pose_adjustments(hmd, left_ctrl, right_ctrl);
                self.send_device_pose_adjustment(hmd, left_ctrl, right_ctrl)
                    .await?;
            }
            TrackingControlCmd::RecenterVrSpace => {
                self.vr_hub.recenter_vr_space();
            }
            TrackingControlCmd::ResetVrSpaceCalibration => {
                self.cfg.hmd_pose_adjustment = PoseAdjustment::default();
                self.cfg.left_ctrl_pose_adjustment = PoseAdjustment::default();
                self.cfg.right_ctrl_pose_adjustment = PoseAdjustment::default();
                self.cfg.height_offset_m = 0.0;
                self.vr_hub.reset_space_calibration();
                self.send_device_pose_adjustment(
                    PoseAdjustment::default(),
                    PoseAdjustment::default(),
                    PoseAdjustment::default(),
                )
                .await?;
            }
            TrackingControlCmd::PushConfigJson(contents) => {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&contents) {
                    if let Some(open) = json["game"]["performancePanel"].as_bool() {
                        self.cfg.performance_panel = open;
                    }
                    if let Some(enabled) = json["game"]["autoBitrate"].as_bool() {
                        self.set_auto_bitrate(enabled);
                    }
                }
                let contents = self.sanitize_config_json(contents);
                let ev = ChangeConfigEvent { contents };
                self.send_switch_notify(event_types::CHANGE_CONFIG, &ev)
                    .await?;
                debug!("{}", crate::i18n::tr("pushed live ChangeConfigEvent to HMD", "已向头显推送实时 ChangeConfigEvent"));
            }
            TrackingControlCmd::SetHalfFrameRate(flag) => {
                self.cfg.asw_enabled = flag;
                if !self.cfg.dpvr_mode {
                    let ev = ChangeHalfFrameRateFlagEvent {
                        half_frame_rate_flag: flag,
                    };
                    self.send_switch_notify(event_types::CHANGE_HALF_FRAME_RATE_FLAG, &ev)
                        .await?;
                    debug!(
                        asw = flag,
                        "{}",
                        crate::i18n::tr("sent ChangeHalfFrameRateFlagEvent (SSW/ASW) to HMD", "已向头显发送 ChangeHalfFrameRateFlagEvent (SSW/ASW)")
                    );
                }
            }
            TrackingControlCmd::SetPchEnabled(enable) => {
                self.cfg.pch_enabled = enable;
                if self.uses_legacy_protocol() { return Ok(()); }
                let ev = PchEnableEvent { enable };
                self.send_switch_notify(event_types::PCH_ENABLE, &ev)
                    .await?;
                debug!(
                    enable,
                    "{}",
                    crate::i18n::tr("sent PCHEnableEvent (mouse/keyboard sharing) to HMD", "已向头显发送 PCHEnableEvent（键鼠共享）")
                );
            }
            TrackingControlCmd::SetPchActive { active, .. } => {
                if active && !self.uses_legacy_protocol() {
                    self.pch_keyboard_pending.clear();
                    self.pch_keyboard_releasing = false;
                    self.input.trace_seam_boundary("pch_takeover");
                    self.input.release_headset_keys();
                }
                let main_display_id = self.primary_pch_display();
                let target_id = main_display_id.unwrap_or(1);
                let request = PchRequestEvent {
                    cursor_screen_object_id: target_id,
                    mouse_position_x: self.input.pad_x(&target_id.to_string(), 1.0),
                    mouse_position_y: 0.5,
                    active,
                };
                let visible = self.pch_display_is_visible(request.cursor_screen_object_id);
                self.request_pch_handover(request, visible).await?;
                if !active {
                    self.finish_pch_keyboard_release();
                }
            }
            TrackingControlCmd::SetPchRequest {
                active,
                display_id,
                pos_x,
                pos_y,
            } => {
                if active && !self.uses_legacy_protocol() {
                    self.pch_keyboard_pending.clear();
                    self.pch_keyboard_releasing = false;
                    self.input.trace_seam_boundary("pch_takeover");
                    self.input.release_headset_keys();
                }
                let visible = self.pch_display_is_visible(display_id);
                let target_id = if visible {
                    display_id
                } else {
                    self.primary_pch_display().unwrap_or(1)
                };
                let raw_x = if visible { pos_x } else { 0.5 };
                let request = PchRequestEvent {
                    cursor_screen_object_id: target_id,
                    mouse_position_x: self.input.pad_x(&target_id.to_string(), raw_x),
                    mouse_position_y: if visible { pos_y } else { 0.5 },
                    active,
                };
                self.request_pch_handover(request, visible).await?;
                if !active {
                    self.finish_pch_keyboard_release();
                }
            }
            TrackingControlCmd::ReleasePchCapture { .. } => {}
            TrackingControlCmd::SendPchInput(ev) => {
                if self.uses_legacy_protocol() { return Ok(()); }
                self.send_switch_notify(event_types::INPUT_DEVICE_EVENT, &ev)
                    .await?;
            }
            TrackingControlCmd::UpdateDisplayLayout(displays) | TrackingControlCmd::RefreshDisplayList(displays) => {
                self.reconcile_desktop_outputs(&displays);
                self.release_idle_desktop();
                self.displays = displays.clone();
                let apply_here = desktop || (self.tracking_focus() && self.status.as_ref()
                    .is_none_or(|s| s.read().is_ok_and(|st| st.desktop_peer().is_none())));
                if apply_os_layout && self.cfg.sync_layout_to_os && apply_here {
                    let displays_for_os = displays.clone();
                    match tokio::task::spawn_blocking(move || {
                        apply_os_display_layout(&displays_for_os)
                    })
                    .await
                    {
                        Ok(Ok(msg)) => push_runtime_log(&self.status, msg),
                        Ok(Err(e)) => warn!(err = %e, "{}", crate::i18n::tr("apply_os_display_layout failed", "应用系统显示器布局失败")),
                        Err(e) => warn!(err = %e, "{}", crate::i18n::tr("apply_os_display_layout task panicked", "应用系统显示器布局任务异常")),
                    }
                }
                self.sync_displays_to_runtime();
                self.publish_display_layout().await?;
            }
            TrackingControlCmd::ResizeVirtualDisplay { session_id, display_id, resolution, fps } => {
                if session_id != self.session_id || !self.app_connected { return Ok(()); }
                if !self.vdisp_mgr.is_virtual_display(&display_id).await { 
                    self.record_desktop_telemetry(|st| {
                        st.display_resize_result = Some((
                            crate::i18n::tr(
                                "Virtual display no longer exists",
                                "虚拟显示器已不存在",
                            ).into(),
                            false,
                        ));
                    });
                    return Ok(());
                }
                let resp = self.handle_set_display_mode(SetDisplayResolutionRequest {
                    request_id: Uuid::new_v4().to_string(), display_id, resolution: Some(resolution),
                }, fps).await;
                let ok = resp.result.as_ref().is_some_and(|r| r.result_code == 0);
                let message = if ok {
                    let r = resp.resolution.as_ref().unwrap_or(&resolution);
                    let hz = self.displays.iter().find(|d| d.display_id == resp.display_id).map_or(0.0, |d| d.refresh_rate_khz as f32/1000.0);
                    format!("{}: {}×{} @ {:.1} Hz", resp.display_id, r.width, r.height, hz)
                } else {
                    resp.result
                        .map(|r| r.description)
                        .unwrap_or_else(|| crate::i18n::tr("Resize failed", "调整分辨率失败").into())
                };
                self.record_desktop_telemetry(|st| st.display_resize_result = Some((message, ok)));
            }
            TrackingControlCmd::SetTouchInput(enable) => {
                self.cfg.desktop_touch = enable;
                if desktop { self.input.switch_touch_mode(enable, &self.displays); }
            }
            TrackingControlCmd::SetCursorPolicy(policy) => {
                self.cfg.cursor_policy = Some(policy);
                self.input.set_cursor_policy(policy);
            }
            TrackingControlCmd::SetSyncLayoutToOs(enable) => {
                self.cfg.sync_layout_to_os = enable;
                info!(enable, "{}", crate::i18n::tr("updated sync_layout_to_os", "已更新 sync_layout_to_os 设置"));
            }
            TrackingControlCmd::SetAudioRouting {
                keep_pc_output,
                keep_pc_mic,
            } => {
                self.cfg.audio_keep_pc_output = keep_pc_output;
                self.cfg.audio_keep_pc_mic = keep_pc_mic;
                info!(
                    keep_pc_output,
                    keep_pc_mic, "{}", crate::i18n::tr("updated audio routing (next stream start)", "已更新音频路由（下次串流启动时生效）")
                );
            }
            TrackingControlCmd::SetAudioPaused(paused) => {
                self.set_audio_paused(paused);
                let ev = ChangeAudioPauseStateEvent { pause_flag: paused };
                self.send_switch_notify(event_types::CHANGE_AUDIO_PAUSE_STATE, &ev)
                    .await?;
                debug!(paused, "{}", crate::i18n::tr("sent ChangeAudioPauseStateEvent on Switch channel", "已在 Switch 通道发送 ChangeAudioPauseStateEvent"));
            }
            TrackingControlCmd::SetMouseCursorStyle(style_raw) => {
                let style = MouseCursorStyle::try_from(style_raw)
                    .unwrap_or(MouseCursorStyle::KMouseCursorStyleDefault);
                self.send_mouse_cursor_style(style).await?;
            }
            TrackingControlCmd::SteamVrDriverStateChanged(connected) => {
                if !connected && self.active_vr.is_some() {
                    // SteamVR quit, not the headset: its audio streams are still open, and a
                    // restarted SteamVR reuses them, so the audio keeps running.
                    self.stop_vr_streaming_keep_audio(true);
                    self.release_vr_control();
                }
                if self.app_connected {
                    let state = if !connected {
                        SteamVrState::KSteamVrStateInstalled
                    } else if self.active_vr.is_some() {
                        SteamVrState::KSteamVrStateStreaming
                    } else {
                        SteamVrState::KSteamVrStateConnected
                    };
                    let ev = UpdateSteamVrStateEvent {
                        steamvr_state: state as i32,
                    };
                    let _ = self
                        .send_switch_notify(event_types::UPDATE_STEAMVR_STATE, &ev)
                        .await;
                    debug!(connected, ?state, "{}", crate::i18n::tr("pushed UpdateSteamVRStateEvent to HMD", "已向头显推送 UpdateSteamVRStateEvent"));
                }
            }
            TrackingControlCmd::UpdateVrConfig {
                dpvr_mode,
                dpvr_clarity_mode,
                dpvr_rotation,
                dpvr_color_mode,
                dpvr_gamma,
                vr_width,
                vr_height,
                vr_fps,
            } => {
                self.cfg.dpvr_mode = dpvr_mode && !self.uses_legacy_protocol();
                self.cfg.dpvr_clarity_mode = dpvr_clarity_mode.clamp(1, 3);
                self.cfg.dpvr_rotation = dpvr_rotation.min(3);
                self.cfg.dpvr_color_mode = dpvr_color_mode;
                self.cfg.dpvr_gamma = if dpvr_gamma.is_finite() {
                    dpvr_gamma.clamp(0.5, 1.5)
                } else {
                    1.0
                };
                self.cfg.vr_width = vr_width.clamp(320, 8192) & !1;
                self.cfg.vr_height = vr_height.clamp(320, 8192) & !1;
                self.cfg.vr_fps = vr_fps.clamp(30, 144);
                if self.active_vr.is_none() {
                    self.apply_cfg_to_vr_driver();
                } else {
                    self.vr_config_dirty = true;
                }
                // Official service: "game.dpMode changed via client ChangeConfigEvent, broadcast
                // UpdateDeviceStateEvent to prepared peers" — tell the HMD about the new config.
                if self.app_connected {
                    let ev = UpdateDeviceStateEvent {
                        hmd_device_info: self.hmd_device_info.clone(),
                        external_device_info: Some(self.cfg.local_device_info()),
                        connection_type: self.connection_type() as i32,
                        state_type: PicoConnectStateType::KPicoConnectStateConnected as i32,
                        config_json_string: self.cfg.connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())),
                    };
                    if let Err(e) = self
                        .send_switch_notify(event_types::UPDATE_DEVICE_STATE, &ev)
                        .await
                    {
                        warn!(err = %e, "{}", crate::i18n::tr("failed sending UpdateDeviceStateEvent after config change", "配置变更后发送 UpdateDeviceStateEvent 失败"));
                    }
                }
                info!(
                    dpvr = self.cfg.dpvr_mode,
                    dp_mode = self.cfg.effective_dp_mode(),
                    w = self.vr_driver_width,
                    h = self.vr_driver_height,
                    fps = self.vr_driver_fps,
                    deferred = self.vr_config_dirty,
                    "{}",
                    crate::i18n::tr("updated live VR/DP-VR session config", "已更新实时 VR/DP-VR 会话配置")
                );
            }
        }
        Ok(())
    }

    async fn send_face_tracking_state(
        &mut self,
        enable: bool,
        mode: FaceTrackingMode,
    ) -> anyhow::Result<()> {
        let enable = enable && self.hmd_supports_face_tracking();
        let ev = ChangeFaceTrackingStateEvent {
            enable_flag: enable,
            facial_simulation_mode: if enable { mode as i32 } else { 0 },
        };
        // HMD `SwitchPDCDevice::ProcessPeerChangeFaceTrackingStateEvent` handles this on the PDC
        // switch connection (not the PICO Connect channel, which rejects it as an invalid event
        // type, and not the VR EventStream).
        self.send_tracking_notify(event_types::CHANGE_FACE_TRACKING_STATE, &ev)
            .await?;
        debug!(
            enable,
            mode = ?mode,
            wire_mode = ev.facial_simulation_mode,
            "{}",
            crate::i18n::tr("sent ChangeFaceTrackingStateEvent on Switch channel", "已在 Switch 通道发送 ChangeFaceTrackingStateEvent")
        );
        Ok(())
    }

    async fn send_eye_tracking_state(&mut self, enable: bool) -> anyhow::Result<()> {
        let ev = ChangeEyeTrackingStateEvent {
            enable_flag: enable,
        };
        // HMD `SwitchPDCDevice::ProcessPeerChangeEyeTrackingStateEvent` handles this on the PDC
        // switch connection.
        self.send_tracking_notify(event_types::CHANGE_EYE_TRACKING_STATE, &ev)
            .await?;
        debug!(enable, "{}", crate::i18n::tr("sent ChangeEyeTrackingStateEvent on Switch channel", "已在 Switch 通道发送 ChangeEyeTrackingStateEvent"));
        Ok(())
    }

    async fn send_hand_tracking_state(&mut self, enable: bool) -> anyhow::Result<()> {
        let ev = ChangeHandTrackingStateEvent {
            enable_flag: enable,
        };
        // HMD `SwitchPDCDevice::ProcessPeerChangeHandTrackingStateEvent` handles this on the PDC
        // switch connection.
        self.send_tracking_notify(event_types::CHANGE_HAND_TRACKING_STATE, &ev)
            .await?;
        debug!(
            enable,
            "{}",
            crate::i18n::tr("sent ChangeHandTrackingStateEvent on Switch channel", "已在 Switch 通道发送 ChangeHandTrackingStateEvent")
        );
        Ok(())
    }

    async fn send_body_tracking_state(
        &mut self,
        enable: bool,
        alg_mode: i32,
        body_joint_set: i32,
    ) -> anyhow::Result<()> {
        let ev = ChangeBodyTrackingStateEvent {
            enable_flag: enable,
            body_joint_set,
            bone_length: None,
            alg_mode,
        };
        // HMD `SwitchPDCDevice::ProcessPeerChangeBodyTrackingStateEvent` handles this on the PDC
        // switch connection.
        self.send_tracking_notify(event_types::CHANGE_BODY_TRACKING_STATE, &ev)
            .await?;
        debug!(
            enable,
            alg_mode,
            body_joint_set,
            "{}", crate::i18n::tr("sent ChangeBodyTrackingStateEvent on Switch channel", "已在 Switch 通道发送 ChangeBodyTrackingStateEvent")
        );
        Ok(())
    }

    async fn send_body_tracker_config(
        &mut self,
        enable: bool,
        tracker_mask: u32,
    ) -> anyhow::Result<()> {
        let config = [0, 1, 2, 4, 5, 9, 10, 11, 16, 17, 18, 19, 20, 21]
            .into_iter()
            .map(|jt| {
                let on = enable
                    && BODY_TRACKER_JOINTS
                        .iter()
                        .enumerate()
                        .any(|(slot, &j)| j == jt && (tracker_mask & (1u32 << slot)) != 0);
                BodyTrackerConfig {
                    joint_type: jt as i32,
                    enable_flag: on,
                }
            })
            .collect();
        let ev = ChangeBodyTrackerConfigEvent { config };
        self.send_switch_notify(event_types::CHANGE_BODY_TRACKER_CONFIG, &ev)
            .await?;
        Ok(())
    }

    async fn send_start_body_tracking_calib_app(
        &mut self,
        calib_mode: i32,
        show_prompt: bool,
    ) -> anyhow::Result<()> {
        let ev = StartBodyTrackingCalibAppEvent {
            calib_flag_string: b"pico_connect_linux".to_vec(),
            calib_mode,
            show_prompt,
        };
        self.send_switch_notify(event_types::START_BODY_TRACKING_CALIB_APP, &ev)
            .await?;
        debug!(
            calib_mode,
            show_prompt,
            "{}", crate::i18n::tr("sent StartBodyTrackingCalibAppEvent on Switch channel", "已在 Switch 通道发送 StartBodyTrackingCalibAppEvent")
        );
        Ok(())
    }

    async fn send_tracking_origin(&mut self, level: TrackingOriginLevel) -> anyhow::Result<()> {
        let ev = DeviceTrackingOriginEvent { level: level as i32 };
        self.send_switch_notify(event_types::DEVICE_TRACKING_ORIGIN, &ev)
            .await?;
        debug!(origin = ?level, "{}", crate::i18n::tr("sent DeviceTrackingOriginEvent on Switch channel", "已在 Switch 通道发送 DeviceTrackingOriginEvent"));
        Ok(())
    }

    async fn send_local_space_height(&mut self, height: f32) -> anyhow::Result<()> {
        let ev = UpdateLocalSpaceHeightEvent { height };
        self.send_switch_notify(event_types::UPDATE_LOCAL_SPACE_HEIGHT, &ev)
            .await?;
        debug!(height, "{}", crate::i18n::tr("sent UpdateLocalSpaceHeightEvent on Switch channel", "已在 Switch 通道发送 UpdateLocalSpaceHeightEvent"));
        Ok(())
    }

    async fn send_mouse_cursor_style(&mut self, style: MouseCursorStyle) -> anyhow::Result<()> {
        if self.uses_legacy_protocol() { return Ok(()); }
        let ev = MouseCursorStyleEvent {
            style: style as i32,
        };
        self.send_switch_notify(event_types::MOUSE_CURSOR_STYLE, &ev)
            .await?;
        tracing::trace!(?style, "{}", crate::i18n::tr("sent MouseCursorStyleEvent on Switch channel", "已在 Switch 通道发送 MouseCursorStyleEvent"));
        Ok(())
    }

    async fn send_device_pose_adjustment(
        &mut self,
        hmd: PoseAdjustment,
        left_ctrl: PoseAdjustment,
        right_ctrl: PoseAdjustment,
    ) -> anyhow::Result<()> {
        let ev = DevicePoseAdjustmentEvent {
            data_arr: vec![
                hmd.to_proto(DeviceType::KDeviceTypeHead, None),
                left_ctrl.to_proto(DeviceType::KDeviceTypeHandController, Some(SideType::KSideLeft)),
                right_ctrl.to_proto(
                    DeviceType::KDeviceTypeHandController,
                    Some(SideType::KSideRight),
                ),
            ],
        };
        self.send_switch_notify(event_types::DEVICE_POSE_ADJUSTMENT, &ev)
            .await?;
        debug!("{}", crate::i18n::tr("sent DevicePoseAdjustmentEvent on Switch channel", "已在 Switch 通道发送 DevicePoseAdjustmentEvent"));
        Ok(())
    }

    async fn send_connect_peer_service_req(&self) -> anyhow::Result<()> {
        let req = ConnectPeerServiceReq {
            device_info: Some(self.cfg.local_device_info()),
            service_info: Some(self.cfg.local_service_info()),
            connection_id: self.connection_id.clone(),
            telemetry_trace_id: Uuid::new_v4().to_string(),
        };
        let wire = encode_request_proto(
            streaming_cmd::CONNECT_PEER_SERVICE,
            self.alloc_req_id(),
            &req,
        );
        self.sender.send(CHANNEL_RPC_MAIN, wire).await
    }

    async fn ensure_switch_channel_allocated(&mut self) -> anyhow::Result<u8> {
        if let Some(ch) = self.local_switch_channel {
            return Ok(ch);
        }
        let ch = self.alloc_channel()?;
        self.local_switch_channel = Some(ch);
        self.channel_roles
            .insert(ch, ChannelRole::PicoConnectSwitch);

        let ev = AllocateSwitchChannelEvent {
            switch_type: event_types::SWITCH_TYPE_PICO_CONNECT.to_string(),
            channel_id: ch as i32,
        };
        let msg = make_event_message(event_types::ALLOCATE_SWITCH_CHANNEL, &ev);
        // Official `StreamingServiceExternal::NotifyConnectionRequest -> ProcessAllocateSwitchChannelReq`
        // expects `AllocateSwitchChannelEvent` over `PROCESS_SERVICE_REQUEST` (cmd_id = 201).
        let wire = encode_request_proto(
            streaming_cmd::PROCESS_SERVICE_REQUEST,
            self.alloc_req_id(),
            &msg,
        );
        if let Err(e) = self.sender.send(CHANNEL_RPC_MAIN, wire).await {
            self.local_switch_channel = None;
            self.channel_roles.remove(&ch);
            return Err(e);
        }
        debug!(channel = ch, "{}", crate::i18n::tr("allocated local PICOConnect switch channel", "已分配本地 PICOConnect 开关通道"));
        Ok(ch)
    }

    async fn tx_switch_channel(&mut self) -> anyhow::Result<u8> {
        if let Some(ch) = self.remote_switch_channel {
            return Ok(ch);
        }
        self.ensure_switch_channel_allocated().await
    }

    /// TX channel for tracking-state events. The headset registers
    /// `SwitchPDCDevice::ProcessPeer{ChangeHand,Face,Eye,Body}TrackingStateEvent` on its `"PDC"`
    /// switch connection and dispatches switch events per connection. Sent on the PICO Connect
    /// channel the 10.6.6 app drops them: `switch_pico_connect_device.cpp:779
    /// NotifyReceiveSwitchEvent: invalid event type= ChangeHandTrackingStateEvent`. The VR runtime
    /// still enabled hand tracking from the `"handTracking"` field of `SetStreamingSessionParam`,
    /// which is why only live toggles appeared broken. Fall back to the PICO Connect channel for
    /// headset apps that do not allocate a PDC switch device.
    async fn tx_tracking_channel(&mut self) -> anyhow::Result<u8> {
        if let Some(ch) = self.remote_pdc_channel {
            return Ok(ch);
        }
        self.tx_switch_channel().await
    }

    async fn send_tracking_notify<M: Message>(
        &mut self,
        event_type: &str,
        payload: &M,
    ) -> anyhow::Result<()> {
        let ch = self.tx_tracking_channel().await?;
        let em = make_event_message(event_type, payload);
        self.sender.send(ch, Bytes::from(em.encode_to_vec())).await
    }

    /// Official `SwitchPicoConnectExternal::AllocateRemoteChannel -> SendPeerResetConnectPermission`:
    /// Once the HMD allocates its remote `"PICOConnect"` switch channel, the PC MUST send a raw
    /// `ResetConnectPermissionEvent` on that channel so the headset recognizes the PC app is ready
    /// and sends `ApplyConnectPermissionRequest` to display this host in its scan list.
    async fn send_reset_connect_permission(&mut self) -> anyhow::Result<()> {
        let Some(remote_ch) = self.remote_switch_channel else {
            return Ok(());
        };
        let ev = ResetConnectPermissionEvent {
            reason: Some(crate::proto::ps_rpc::Result {
                // `ps_common::Result(module = 0x10, code = 0x3FD, "Init Connect Permission")`
                // encoded as `(0x10 << 24) | 0x3FD` = `0x100003FD`.
                result_code: 0x1000_03FD,
                description: "Init Connect Permission".to_string(),
            }),
            state_type: PicoConnectStateType::KPicoConnectStateIdle as i32,
        };
        let em = make_event_message(event_types::RESET_CONNECT_PERMISSION, &ev);
        self.sender
            .send(remote_ch, Bytes::from(em.encode_to_vec()))
            .await?;
        debug!(
            channel = remote_ch,
            "{}",
            crate::i18n::tr("sent ResetConnectPermissionEvent (Init Connect Permission) on PICOConnect switch channel", "已在 PICOConnect 开关通道发送 ResetConnectPermissionEvent（初始化连接权限）")
        );
        Ok(())
    }

    /// Handle Channel 0 service events (`AllocateSwitchChannelEvent` / `ReleaseSwitchChannelEvent`).
    /// Returns `Ok(true)` if the peer just allocated its remote `"PICOConnect"` switch channel.
    fn handle_channel0_service_event(&mut self, em: &EventMessage) -> anyhow::Result<bool> {
        let raw_etype = String::from_utf8_lossy(&em.event_type);
        let etype = raw_etype.rsplit('.').next().unwrap_or(raw_etype.as_ref());
        match etype {
            event_types::ALLOCATE_SWITCH_CHANNEL => {
                let ev = AllocateSwitchChannelEvent::decode(em.contents.as_slice())?;
                debug!(
                    switch_type = %ev.switch_type,
                    channel = ev.channel_id,
                    "{}",
                    crate::i18n::tr("HMD allocated remote switch channel", "头显已分配远端开关通道")
                );
                let is_pico_connect = ev
                    .switch_type
                    .eq_ignore_ascii_case(event_types::SWITCH_TYPE_PICO_CONNECT)
                    || ev.switch_type.eq_ignore_ascii_case("pico_connect");
                let is_pdc = ev
                    .switch_type
                    .eq_ignore_ascii_case(event_types::SWITCH_TYPE_PDC)
                    || ev.switch_type.eq_ignore_ascii_case("pdc");
                if ev.channel_id > 0 && ev.channel_id < 254 {
                    if is_pico_connect {
                        self.remote_switch_channel = Some(ev.channel_id as u8);
                        return Ok(true);
                    }
                    if is_pdc {
                        self.remote_pdc_channel = Some(ev.channel_id as u8);
                        debug!(
                            channel = ev.channel_id,
                            "{}",
                            crate::i18n::tr(
                                "HMD allocated remote PDC switch channel (tracking state events)",
                                "头显已分配远端 PDC 开关通道（追踪状态事件）"
                            )
                        );
                    }
                }
            }
            event_types::RELEASE_SWITCH_CHANNEL => {
                let ev = ReleaseSwitchChannelEvent::decode(em.contents.as_slice())?;
                debug!(
                    switch_type = %ev.switch_type,
                    channel = ev.channel_id,
                    "{}",
                    crate::i18n::tr("HMD released remote switch channel", "头显已释放远端开关通道")
                );
                if ev.channel_id > 0 && ev.channel_id < 254 {
                    let ch = ev.channel_id as u8;
                    if self.remote_switch_channel == Some(ch) {
                        self.remote_switch_channel = None;
                    }
                    if self.remote_pdc_channel == Some(ch) {
                        self.remote_pdc_channel = None;
                    }
                }
            }
            other => debug!(event_type = %other, "{}", crate::i18n::tr("unhandled Channel 0 service event", "未处理的通道 0 服务事件")),
        }
        Ok(false)
    }

    /// Official `SwitchConnectionManager::SendToConnection`: switch channel messages are sent as
    /// RAW serialized `ps_rpc::EventMessage` directly in the channel payload (no `ps_rpc::Rpc`
    /// `0x20C9` / `0x30` / `0x40` header).
    async fn send_switch_notify<M: Message>(
        &mut self,
        event_type: &str,
        payload: &M,
    ) -> anyhow::Result<()> {
        let ch = self.tx_switch_channel().await?;
        let em = make_event_message(event_type, payload);
        self.sender.send(ch, Bytes::from(em.encode_to_vec())).await
    }

    async fn send_switch_request<M: Message>(
        &mut self,
        event_type: &str,
        payload: &M,
    ) -> anyhow::Result<u32> {
        let ch = self.tx_switch_channel().await?;
        let req_id = self.alloc_req_id();
        let em = make_event_message(event_type, payload);
        self.sender
            .send(ch, Bytes::from(em.encode_to_vec()))
            .await?;
        Ok(req_id)
    }

    async fn handle_packet(&mut self, pkt: TransportPacket) -> anyhow::Result<()> {
        if pkt.channel == CHANNEL_RPC_MAIN {
            return self.handle_main_rpc(pkt.payload).await;
        }

        // Dispatch by dynamic channel role
        match self.channel_roles.get(&pkt.channel) {
            Some(ChannelRole::PicoConnectSwitch) => {
                self.handle_switch_channel(pkt.channel, pkt.payload).await
            }
            Some(ChannelRole::VrEventStream) => {
                self.handle_vr_event_stream(pkt.channel, pkt.payload).await
            }
            Some(ChannelRole::VideoKeyframeFeedback { keyframe_tx }) => {
                if let Ok(CONTROL_REQUEST_KEYFRAME) = parse_control_packet(&pkt.payload) {
                    let _ = keyframe_tx.try_send(());
                }
                Ok(())
            }
            Some(ChannelRole::AudioMicReceiver { mic_tx }) => {
                let _ = mic_tx.try_send(pkt.payload);
                Ok(())
            }
            Some(ChannelRole::AudioSpeaker) => Ok(()),
            None => {
                trace!(
                    channel = pkt.channel,
                    len = pkt.payload.len(),
                    "{}", crate::i18n::tr("ignoring packet on unmapped channel", "忽略未映射通道上的数据包")
                );
                Ok(())
            }
        }
    }

    async fn handle_main_rpc(&mut self, payload: Bytes) -> anyhow::Result<()> {
        match decode_rpc(payload)? {
            RpcMessage::Request(req) => {
                match req.cmd_id {
                    streaming_cmd::CONNECT_PEER_SERVICE => {
                        let c = ConnectPeerServiceReq::decode(req.body.as_slice())?;
                        let is_other_pc = c.service_info.as_ref().is_some_and(|s| {
                            s.service_type
                                == StreamingServiceType::KStreamingServiceMrExternal as i32
                        });
                        debug!(
                            hmd = ?c.device_info.as_ref().map(|d| &d.device_name),
                            os = ?c.device_info.as_ref().map(|d| &d.device_os_type),
                            conn_id = %c.connection_id,
                            is_other_pc,
                            "{}",
                            crate::i18n::tr("Peer ConnectPeerServiceReq", "收到对端 ConnectPeerServiceReq")
                        );
                        if is_other_pc {
                            debug!(peer = %self.sender.peer_addr(), "{}", crate::i18n::tr("ignoring ConnectPeerServiceReq from another PC host", "忽略来自其他电脑的 ConnectPeerServiceReq"));
                            let resp = ConnectPeerServiceResp {
                                result: err_result(-1, "peer is external PC host"),
                                device_info: Some(self.cfg.local_device_info()),
                                service_info: Some(self.cfg.local_service_info()),
                                connection_id: self.connection_id.clone(),
                                telemetry_trace_id: c.telemetry_trace_id,
                            };
                            let wire = encode_response_proto(req.request_id, 0, &resp);
                            let _ = self.sender.send(CHANNEL_RPC_MAIN, wire).await;
                            return Ok(());
                        }
                        self.hmd_device_info = c.device_info;
                        if let Some(sv) = c
                            .service_info
                            .as_ref()
                            .map(|s| s.service_version.trim())
                            .filter(|s| !s.is_empty())
                        {
                            self.hmd_service_version = Some(sv.to_string());
                        }
                        self.sync_controller_model();
                        if !c.connection_id.is_empty() {
                            self.connection_id = c.connection_id.clone();
                        }
                        self.peer_connected = true;
                        push_runtime_log(
                            &self.status,
                            format!(
                                "HMD discovered & ready (waiting for Connect): {} ({})",
                                self.hmd_device_info
                                    .as_ref()
                                    .map(|d| d.device_name.as_str())
                                    .unwrap_or("PICO HMD"),
                                self.sender.peer_addr()
                            ),
                        );
                        let resp = ConnectPeerServiceResp {
                            result: ok_result(),
                            device_info: Some(self.cfg.local_device_info()),
                            service_info: Some(self.local_service_info()),
                            connection_id: self.connection_id.clone(),
                            telemetry_trace_id: c.telemetry_trace_id,
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                        self.ensure_switch_channel_allocated().await?;
                    }
                    streaming_cmd::COMPATIBLE_CONNECT_PEER_SERVICE => {
                        let c = CompatibleConnectPeerServiceReq::decode(req.body.as_slice())?;
                        debug!(device_name = %c.device_name, "{}", crate::i18n::tr("HMD CompatibleConnectPeerServiceReq", "收到头显 CompatibleConnectPeerServiceReq"));
                        if !c.service_version.trim().is_empty() {
                            self.hmd_service_version = Some(c.service_version.trim().to_string());
                        }
                        self.hmd_device_info = Some(DeviceInfo {
                            device_id: c.device_id,
                            device_name: c.device_name,
                            device_os_type: c.device_os_type,
                            device_version: c.service_version,
                        });
                        self.sync_controller_model();
                        self.peer_connected = true;
                        self.apply_headset_render_resolution();
                        let resp = CompatibleConnectPeerServiceResp {
                            result: ok_result(),
                            service_id: self.cfg.service_id.clone(),
                            service_name: "StreamingServiceExternal".to_string(),
                            service_version: self.local_service_version(),
                            device_id: self.cfg.device_id.clone(),
                            device_name: self.cfg.device_name.clone(),
                            device_os_type: self.cfg.device_os_type.clone(),
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                        self.ensure_switch_channel_allocated().await?;
                    }
                    streaming_cmd::DISCONNECT_PEER_SERVICE => {
                        let d = DisconnectPeerServiceReq::decode(req.body.as_slice())?;
                        debug!(reason = d.reason_code, "{}", crate::i18n::tr("HMD DisconnectPeerServiceReq", "收到头显 DisconnectPeerServiceReq"));
                        let resp = DisconnectPeerServiceResp {
                            result: ok_result(),
                            service_id: self.cfg.service_id.clone(),
                            connection_id: self.connection_id.clone(),
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                        self.peer_connected = false;
                        self.app_connected = false;
                        self.release_pch_on_disconnect();
                        self.stop_desktop_streaming();
                        self.stop_vr_streaming();
                        self.clear_connected_status();
                    }
                    streaming_cmd::KEEP_ALIVE => {
                        let ka = KeepAliveReq::decode(req.body.as_slice())?;
                        if !self.peer_connected && self.sender.is_usb() {
                            debug!(
                                peer = %self.sender.peer_addr(),
                                req_id = req.request_id,
                                hmd_service_id = %ka.service_id,
                                hmd_conn_id = %ka.connection_id,
                                hmd_ver = %ka.service_version,
                                "{}", crate::i18n::tr("KeepAliveReq on USB before ConnectPeerServiceResp", "USB 在 ConnectPeerServiceResp 之前收到 KeepAliveReq")
                            );
                            // If the HMD is still pinging a stale previous connection_id before
                            // accepting our fresh ConnectPeerServiceReq, do not ACK it — letting
                            // the stale session expire immediately unblocks handshake!
                            if !ka.connection_id.is_empty()
                                && ka.connection_id != self.connection_id
                            {
                                return Ok(());
                            }
                        } else {
                            trace!(ts = ka.timestamp, "{}", crate::i18n::tr("KeepAliveReq", "收到保活请求 KeepAliveReq"));
                        }
                        if !ka.service_version.trim().is_empty()
                            && self.hmd_service_version.is_none()
                        {
                            self.hmd_service_version = Some(ka.service_version.trim().to_string());
                        }
                        let resp = KeepAliveResp {
                            timestamp: ka.timestamp,
                            service_id: self.cfg.service_id.clone(),
                            connection_id: self.connection_id.clone(),
                            service_version: self.local_service_version(),
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.try_send_ctrl(CHANNEL_RPC_MAIN, wire)?;
                    }
                    streaming_cmd::CLOCK_SYNC => {
                        let t2 = now_us();
                        let cs = ClockSyncReq::decode(req.body.as_slice())?;
                        let t3 = now_us();
                        let resp = ClockSyncResp {
                            sequence: cs.sequence,
                            t1_us: cs.t1_us,
                            t2_us: t2,
                            t3_us: t3,
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.try_send_ctrl(CHANNEL_RPC_MAIN, wire)?;
                    }
                    streaming_cmd::PROCESS_SERVICE_REQUEST => {
                        let em = EventMessage::decode(req.body.as_slice())?;
                        let allocated_remote_switch = self.handle_channel0_service_event(&em)?;
                        // Official peer expects `EventMessage { contents: ps_rpc::Result("Success") }`
                        let ok_em = EventMessage {
                            event_id: 0,
                            event_type: Vec::new(),
                            contents: crate::proto::ps_rpc::Result {
                                result_code: 0,
                                description: "Success".to_string(),
                            }
                            .encode_to_vec(),
                        };
                        let wire = encode_response_proto(req.request_id, 0, &ok_em);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                        if allocated_remote_switch {
                            // Ensure HMD has our local switch channel before prompting it to
                            // send `ApplyConnectPermissionRequest`.
                            let _ = self.ensure_switch_channel_allocated().await;
                            if let Err(e) = self.send_reset_connect_permission().await {
                                warn!(err = %e, "{}", crate::i18n::tr("failed sending ResetConnectPermissionEvent", "发送 ResetConnectPermissionEvent 失败"));
                            }
                        }
                    }
                    streaming_cmd::COMPATIBLE_CREATE_SESSION => {
                        let cr = CreateSessionReq::decode(req.body.as_slice())?;
                        let sid = cr.session_param.map(|s| s.session_id).unwrap_or_default();
                        let resp = CreateSessionResp {
                            result: ok_result(),
                            session_id: sid,
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                    }
                    streaming_cmd::COMPATIBLE_UPDATE_SESSION_STATE => {
                        let up = UpdateSessionStateReq::decode(req.body.as_slice())?;
                        let sid = up.session_param.map(|s| s.session_id).unwrap_or_default();
                        let resp = UpdateSessionStateResp {
                            result: ok_result(),
                            session_id: sid,
                        };
                        let wire = encode_response_proto(req.request_id, 0, &resp);
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                    }
                    other => {
                        debug!(cmd_id = other, "{}", crate::i18n::tr("unhandled Channel 0 request", "未处理的通道 0 请求"));
                        let wire =
                            encode_response_proto(req.request_id, -1, &EventMessage::default());
                        self.sender.send(CHANNEL_RPC_MAIN, wire).await?;
                    }
                }
            }
            RpcMessage::Response(resp) => {
                // Check if this is ConnectPeerServiceResp or ClockSyncResp
                if let Ok(c) = ConnectPeerServiceResp::decode(resp.body.as_slice())
                    && c.device_info.is_some()
                    && !self.peer_connected
                {
                    let is_other_pc = c.service_info.as_ref().is_some_and(|s| {
                        s.service_type == StreamingServiceType::KStreamingServiceMrExternal as i32
                    });
                    if is_other_pc {
                        debug!(
                            peer = %self.sender.peer_addr(),
                            name = ?c.device_info.as_ref().map(|d| &d.device_name),
                            "{}", crate::i18n::tr("ignoring ConnectPeerServiceResp from another PC host", "忽略来自其他电脑的 ConnectPeerServiceResp")
                        );
                        return Ok(());
                    }
                    info!(
                        hmd = ?c.device_info.as_ref().map(|d| &d.device_name),
                        "{}",
                        crate::i18n::tr("ConnectPeerServiceResp accepted (standby discovery link ready)", "ConnectPeerServiceResp 已接受（待命发现链路就绪）")
                    );
                    self.hmd_device_info = c.device_info;
                    if let Some(sv) = c
                        .service_info
                        .as_ref()
                        .map(|s| s.service_version.trim())
                        .filter(|s| !s.is_empty())
                    {
                        self.hmd_service_version = Some(sv.to_string());
                    }
                    self.sync_controller_model();
                    self.peer_connected = true;
                    push_runtime_log(
                        &self.status,
                        format!(
                            "HMD discovered & ready (waiting for Connect): {} ({})",
                            self.hmd_device_info
                                .as_ref()
                                .map(|d| d.device_name.as_str())
                                .unwrap_or("PICO HMD"),
                            self.sender.peer_addr()
                        ),
                    );
                    self.ensure_switch_channel_allocated().await?;
                }
                if let Ok(cs) = ClockSyncResp::decode(resp.body.as_slice())
                    && cs.t2_us != 0
                    && cs.t3_us != 0
                {
                    let t4 = now_us();
                    // NTP clock offset: ((t2 - t1) + (t3 - t4)) / 2
                    let offset = ((cs.t2_us - cs.t1_us) + (cs.t3_us - t4)) / 2;
                    if self.tracking_focus() { self.vr_hub.update_clock_offset(offset); }
                    trace!(seq = cs.sequence, offset_us = offset, "{}", crate::i18n::tr("ClockSync updated", "已更新时钟同步 ClockSync"));
                }
            }
            RpcMessage::Notify { cmd_id, body } => match cmd_id {
                streaming_cmd::PROCESS_SERVICE_NOTIFY => {
                    let em = EventMessage::decode(body.as_ref())?;
                    if self.handle_channel0_service_event(&em)? {
                        let _ = self.ensure_switch_channel_allocated().await;
                        if let Err(e) = self.send_reset_connect_permission().await {
                            warn!("{}", crate::tr_fmt!("failed sending ResetConnectPermissionEvent: {e}", "发送 ResetConnectPermissionEvent 失败：{e}"));
                        }
                    }
                }
                streaming_cmd::COMPATIBLE_PROCESS_SERVICE_EVENT => {
                    let ev = CompatibleServiceEventNotify::decode(body.as_ref())?;
                    if let Some(em) = ev.event {
                        let _ = self
                            .handle_pico_connect_event(em, None, CHANNEL_RPC_MAIN)
                            .await;
                    }
                }
                _ => trace!(cmd_id, "{}", crate::i18n::tr("ignored Channel 0 notify", "已忽略通道 0 通知")),
            },
            RpcMessage::Raw(_) => {}
        }
        Ok(())
    }

    async fn handle_switch_channel(&mut self, channel: u8, payload: Bytes) -> anyhow::Result<()> {
        // Official PICO Connect v20.6.7 `SwitchConnectionManager::NotifyReceiveData` carries
        // RAW serialized `ps_rpc::EventMessage` directly in the switch channel payload (protobuf
        // field tags 0x08 / 0x12 / 0x1A; no `ps_rpc::Rpc` 0x20C9 / 0x30 / 0x40 framing).
        if matches!(payload.first(), Some(0x08 | 0x12 | 0x1A))
            && let Ok(em) = EventMessage::decode(payload.as_ref())
            && !em.event_type.is_empty()
            && em
                .event_type
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'_')
        {
            debug!(
                channel,
                event_type = %String::from_utf8_lossy(&em.event_type),
                len = em.contents.len(),
                "{}", crate::i18n::tr("received raw EventMessage on PICOConnect switch channel", "在 PICOConnect Switch 通道收到原始 EventMessage")
            );
            return self.handle_pico_connect_event(em, None, channel).await;
        }

        // Fallback for legacy/test EventServer-framed switch packets (`0x20C9` / `0x30` / `0x40`).
        match decode_rpc(payload)? {
            RpcMessage::Notify { cmd_id, body } => {
                if cmd_id == event_cmd::NOTIFY_EVENT {
                    let em = EventMessage::decode(body.as_ref())?;
                    self.handle_pico_connect_event(em, None, channel).await?;
                }
            }
            RpcMessage::Request(req) => {
                if req.cmd_id == event_cmd::REQUEST_EVENT {
                    let em = EventMessage::decode(req.body.as_slice())?;
                    self.handle_pico_connect_event(em, Some(req.request_id), channel)
                        .await?;
                }
            }
            RpcMessage::Response(resp) => {
                trace!(
                    req_id = resp.request_id,
                    err = resp.error_code,
                    "{}", crate::i18n::tr("switch RPC response", "Switch 通道 RPC 响应")
                );
                if let Ok(em) = EventMessage::decode(resp.body.as_slice())
                    && !em.event_type.is_empty()
                {
                    let _ = self.handle_pico_connect_event(em, None, channel).await;
                }
            }
            RpcMessage::Raw(_) => {}
        }
        Ok(())
    }

    async fn reply_event<M: Message>(
        &mut self,
        reply_req_id: Option<u32>,
        channel: u8,
        event_type: &str,
        msg: &M,
    ) -> anyhow::Result<()> {
        let em = make_event_message(event_type, msg);
        if let Some(req_id) = reply_req_id {
            let wire = encode_response_proto(req_id, 0, &em);
            self.sender.send(channel, wire).await
        } else {
            // Official `SwitchConnectionManager::SendToConnection`: send RAW `EventMessage`
            // on the remote switch channel (or fallback to `channel` when not set).
            let tx_ch = self.remote_switch_channel.unwrap_or(channel);
            self.sender
                .send(tx_ch, Bytes::from(em.encode_to_vec()))
                .await
        }
    }

    async fn handle_pico_connect_event(
        &mut self,
        em: EventMessage,
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
        let raw_etype = String::from_utf8_lossy(&em.event_type);
        let etype = raw_etype.rsplit('.').next().unwrap_or(raw_etype.as_ref());
        let result = self
            .dispatch_switch_event(etype, &em, reply_req_id, channel)
            .await;
        // Also release on failed startup or a resize that removed the last stream.
        self.release_idle_desktop();
        if self.active_vr.is_none()
            && matches!(
                etype,
                event_types::STOP_STEAMVR_DRIVER_REQ
                    | event_types::STOP_STEAMVR_STREAMING_REQ
                    | event_types::START_STEAMVR_STREAMING_REQ
            )
        {
            self.release_vr_control();
        }
        result
    }

    async fn dispatch_switch_event(
        &mut self,
        etype: &str,
        em: &EventMessage,
        reply_req_id: Option<u32>,
        channel: u8,
    ) -> anyhow::Result<()> {
        // Reply with the request's own wire type and ID. A busy stream is not a
        // failed handshake; the other client can still use the independent role.
        macro_rules! require_control {
            ($role:ident, $req:ident, $event:ident, $response:ident) => {
                if !self.try_control(Control::$role) {
                    let message = if Control::$role == Control::SteamVr {
                        crate::i18n::tr("SteamVR control unavailable", "SteamVR 已被占用或尚未连接")
                    } else {
                        crate::i18n::tr("Desktop control unavailable", "桌面已被占用或尚未连接")
                    };
                    push_runtime_log(&self.status, format!("{} ({})", message, self.sender.peer_addr()));
                    return self.reply_event(reply_req_id, channel, event_types::$event, &$response {
                        request_id: $req.request_id,
                        result: err_result(-1, message),
                        ..Default::default()
                    }).await;
                }
            };
        }
        if matches!(
            etype,
            event_types::MOTION_EVENT
                | event_types::MULTI_MOTION_EVENT
                | event_types::MULTIPLE_TOUCH_EVENT
                | event_types::TOGGLE_VIRTUAL_KEYBOARD
                | event_types::INPUT_DEVICE_EVENT
                | event_types::XR_SHELL_INPUT_BUTTON
                | event_types::PCH_REQUEST
                | event_types::PCH_ENABLE
                | event_types::PCH_WINDOW_MAP
                | event_types::CHANGE_DISPLAY_WINDOW_LAYOUT
        ) && (!self.app_connected || self.active_desktop.is_empty())
        {
            return Ok(());
        }
        if matches!(
            etype,
            event_types::UPDATE_BODY_TRACKER_STATE
                | event_types::UPDATE_BODY_TRACKING_STATE
                | event_types::LOCATE_MOTION_TRACKER_DATA
                | event_types::MOTION_TRACKER_CONNECTION_STATE
                | event_types::DEVICE_BATTERY_VOLUMES
                | event_types::CONTROLLER_STATE
                | event_types::CHANGE_FRAME_RATE
                | event_types::CHANGE_HALF_FRAME_RATE_FLAG
        ) && !self.tracking_focus()
        {
            return Ok(());
        }
        match etype {
            // ======================== HANDSHAKE & PERMISSION ========================
            event_types::APPLY_CONNECT_PERMISSION_REQ => {
                let req = ApplyConnectPermissionRequest::decode(em.contents.as_slice())?;
                info!(
                    hmd = ?req.device_info.as_ref().map(|d| &d.device_name),
                    "{}",
                    crate::i18n::tr("ApplyConnectPermissionRequest -> auto-approved", "ApplyConnectPermissionRequest -> 已自动批准")
                );
                if req.device_info.is_some() {
                    self.hmd_device_info = req.device_info;
                    self.sync_controller_model();
                }
                push_runtime_log(
                    &self.status,
                    format!(
                        "HMD permission approved (visible in headset list): {} ({})",
                        self.hmd_device_info
                            .as_ref()
                            .map(|d| d.device_name.as_str())
                            .unwrap_or("PICO HMD"),
                        self.sender.peer_addr()
                    ),
                );
                let peer_name = self.hmd_device_info.as_ref().map(|d| d.device_name.as_str());
                let mut app_info = self.cfg.app_info(peer_name);
                if self.cfg.app_version_name.is_none() && app_info.app_version_name == DEFAULT_APP_VERSION {
                    app_info.app_version_name = crate::headset::PeerProtocol::Modern
                        .app_version_name_for_service(self.hmd_service_version.as_deref());
                }
                info!(
                    advertised = %app_info.app_version_name,
                    hmd_service_version = ?self.hmd_service_version,
                    "PICO Connect version reported to the headset"
                );
                let resp = ApplyConnectPermissionResponse {
                    result: ok_result(),
                    device_info: Some(self.cfg.local_device_info()),
                    connection_type: self.connection_type() as i32,
                    state_type: PicoConnectStateType::KPicoConnectStateIdle as i32,
                    app_info: Some(app_info),
                    config_json_string: self.cfg.connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::APPLY_CONNECT_PERMISSION_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::CONNECT_TO_EXTERNAL_DEVICE_REQ => {
                let req = ConnectToExternalDeviceRequest::decode(em.contents.as_slice())?;
                info!(
                    hmd = ?req.hmd_device_info.as_ref().map(|d| &d.device_name),
                    local_addr = %req.local_address,
                    "{}",
                    crate::i18n::tr("ConnectToExternalDeviceRequest -> connected!", "ConnectToExternalDeviceRequest -> 已连接！")
                );
                if req.hmd_device_info.is_some() {
                    self.hmd_device_info = req.hmd_device_info;
                    self.sync_controller_model();
                }
                if !self.hmd_supports_eye_tracking() {
                    self.cfg.enable_eye_tracking = false;
                }
                if !self.hmd_supports_face_tracking() { self.cfg.enable_face_tracking=false; }
                self.app_connected = true;
                self.update_connected_status();
                if self.tracking_focus() && self.active_vr.is_none() && self.hmd_device_info.is_some() {
                    self.apply_cfg_to_vr_driver();
                }
                push_runtime_log(
                    &self.status,
                    format!(
                        "HMD connected: {} ({})",
                        self.hmd_device_info
                            .as_ref()
                            .map(|d| d.device_name.as_str())
                            .unwrap_or("PICO HMD"),
                        self.sender.peer_addr()
                    ),
                );
                let resp = ConnectToExternalDeviceResponse {
                    result: ok_result(),
                    hmd_device_info: self.hmd_device_info.clone(),
                    external_device_info: Some(self.cfg.local_device_info()),
                    connection_type: self.connection_type() as i32,
                    state_type: PicoConnectStateType::KPicoConnectStateConnected as i32,
                    config_json_str: self.cfg.connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::CONNECT_TO_EXTERNAL_DEVICE_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::DISCONNECT_FROM_PEER_DEVICE_REQ => {
                let req = DisconnectFromPeerDeviceRequest::decode(em.contents.as_slice())?;
                info!(reason = ?req.reason, "{}", crate::i18n::tr("DisconnectFromPeerDeviceRequest", "收到 DisconnectFromPeerDeviceRequest 断开连接请求"));
                self.app_connected = false;
                self.release_pch_on_disconnect();
                self.stop_desktop_streaming();
                self.stop_vr_streaming();
                self.clear_connected_status();
                push_runtime_log(
                    &self.status,
                    format!(
                        "HMD disconnected from session: {} ({})",
                        self.hmd_device_info
                            .as_ref()
                            .map(|d| d.device_name.as_str())
                            .unwrap_or("PICO HMD"),
                        self.sender.peer_addr()
                    ),
                );
                let resp = DisconnectFromPeerDeviceResponse {
                    result: ok_result(),
                    hmd_device_info: self.hmd_device_info.clone(),
                    external_device_info: Some(self.cfg.local_device_info()),
                    connection_type: self.connection_type() as i32,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::DISCONNECT_FROM_PEER_DEVICE_RESP,
                    &resp,
                )
                .await?;
            }

            // ======================== DESKTOP STREAMING ========================
            event_types::START_DISPLAY_DETECT_REQ => {
                let req = StartDisplayDetectRequest::decode(em.contents.as_slice())?;
                // `kscreen-doctor -j` normally answers in ~20 ms, but while KWin is handling the
                // PICO DP-1 hotplug/modeset of a 00cb -> 00c5 mode switch it can block for 4-5 s.
                // The HMD gives up waiting for StartDisplayDetectResponse (black screen, no
                // StartDisplayStreamingRequest), so never wait more than 1 s: fall back to the
                // cached display list and let the late detection finish in the background.
                let cached: Vec<DisplayInfo> = self
                    .displays
                    .iter()
                    .filter(|d| d.display_type != DisplayType::KDisplayTypePicoVirtual as i32)
                    .cloned()
                    .collect();
                let detect = tokio::task::spawn_blocking(detect_displays);
                let displays = if cached.is_empty() {
                    detect.await.unwrap_or_default()
                } else {
                    match tokio::time::timeout(Duration::from_secs(1), detect).await {
                        Ok(Ok(d)) if !d.is_empty() => d,
                        Ok(_) => cached,
                        Err(_) => {
                            warn!(
                                cached = cached.len(),
                                "{}",
                                crate::i18n::tr("display detection still blocked after 1s (KWin busy with DP hotplug?), answering with cached displays", "显示器检测阻塞超过 1s（KWin 可能正在处理 DP 热插拔），使用缓存的显示器列表响应")
                            );
                            cached
                        }
                    }
                };
                let displays = self.vdisp_mgr.merge_detected_displays(displays).await;
                self.reconcile_desktop_outputs(&displays);
                self.displays = displays;
                self.sync_displays_to_runtime();
                debug!(
                    count = self.displays.len(),
                    displays = ?self.displays.iter().map(|d| (
                        &d.display_id,
                        &d.display_name,
                        d.main_display,
                        (d.origin_x, d.origin_y),
                        d.current_resolution.as_ref().map(|r| (r.width, r.height, r.scale))
                    )).collect::<Vec<_>>(),
                    "{}",
                    crate::i18n::tr("StartDisplayDetectRequest", "收到 StartDisplayDetectRequest 显示器检测请求")
                );
                let resp = StartDisplayDetectResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    display_infos: self.displays_for_hmd(&self.displays),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::START_DISPLAY_DETECT_RESP,
                    &resp,
                )
                .await?;
                if !self.uses_legacy_protocol() {
                    if let Err(error) = self.sync_pch_window_maps(&resp.display_infos, true).await {
                        warn!(%error, "failed to register desktop PCH window maps");
                    }
                    // Desktop detection can start after the runtime's enable event was sent.
                    let enable = self.cfg.pch_enabled;
                    if let Err(error) = self
                        .send_switch_notify(event_types::PCH_ENABLE, &PchEnableEvent { enable })
                        .await
                    {
                        warn!(%error, "failed to synchronize PCH when opening the desktop");
                    }
                }
            }
            event_types::STOP_DISPLAY_DETECT_REQ => {
                let req = StopDisplayDetectRequest::decode(em.contents.as_slice())?;
                let resp = StopDisplayDetectResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::STOP_DISPLAY_DETECT_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::LAUNCH_DISPLAY_REQ => {
                let req = LaunchDisplayRequest::decode(em.contents.as_slice())?;
                let dinfo = self
                    .displays
                    .iter()
                    .find(|d| d.display_id == req.display_id)
                    .cloned()
                    .or_else(|| self.displays.first().cloned());
                let resp = LaunchDisplayResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    display_info: dinfo,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::LAUNCH_DISPLAY_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::ADD_VIRTUAL_DISPLAY_REQ => {
                let req = AddVirtualDisplayRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, ADD_VIRTUAL_DISPLAY_RESP, AddVirtualDisplayResponse);
                let fps = req.frame_rate.max(60) as u32;
                let needs_dialog = self.vdisp_mgr.needs_dialog();
                if needs_dialog {
                    self.force_release_pch_to_pc().await;
                }
                let status = self.status.clone();
                let vdisp_mgr = self.vdisp_mgr.clone();
                let done_tx = self.vdisp_done_tx.clone();
                let desktop_permit = self.desktop_control.clone();
                let request_id = req.request_id;
                tokio::spawn(async move {
                    let _permit = desktop_permit;
                    let _portal_guard = if needs_dialog {
                        Some(PortalDialogGuard::new(status))
                    } else {
                        None
                    };
                    let res = vdisp_mgr
                        .create_virtual_display(1920, 1080, fps)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    let _ = done_tx.send(AddVirtualDisplayDone {
                        request_id,
                        reply_req_id,
                        channel,
                        res,
                    });
                });
            }
            event_types::CLOSE_DISPLAY_REQ => {
                let req = CloseDisplayRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, CLOSE_DISPLAY_RESP, CloseDisplayResponse);
                let previous = self.displays_for_hmd(&self.displays);
                let mut closed_ids = Vec::new();
                for did in &req.display_id {
                    if self.vdisp_mgr.close_virtual_display(did).await {
                        self.stop_desktop_video_only(Some(std::slice::from_ref(did)));
                        self.displays.retain(|d| d.display_id != *did);
                        closed_ids.push(did.clone());
                        push_runtime_log(&self.status, format!("Closed virtual display: {did}"));
                    }
                }
                if !closed_ids.is_empty() {
                    self.stop_desktop_video_only(Some(&closed_ids));
                    self.sync_displays_to_runtime();
                }
                let resp = CloseDisplayResponse {
                    request_id: req.request_id,
                    result: if closed_ids.len() == req.display_id.len() { ok_result() } else { err_result(-1, "One or more virtual displays could not be closed") },
                    display_id: closed_ids.clone(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::CLOSE_DISPLAY_RESP,
                    &resp,
                )
                .await?;
                let current = self.displays_for_hmd(&self.displays);
                self.notify_display_changes(&previous, &current).await;
                for id in closed_ids {
                    if let Some(map) = self.pch_window_maps.get(&id) {
                        self.send_pch_window_map(PchWindowMapEvent {
                            delete: true,
                            ..map.clone()
                        })
                        .await?;
                    }
                }
            }
            event_types::SET_DISPLAY_RESOLUTION_REQ => {
                let req = SetDisplayResolutionRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, SET_DISPLAY_RESOLUTION_RESP, SetDisplayResolutionResponse);
                let resp = self.handle_set_display_resolution(req).await;
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::SET_DISPLAY_RESOLUTION_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::START_DISPLAY_STREAMING_REQ => {
                let req = StartDisplayStreamingRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, START_DISPLAY_STREAMING_RESP, StartDisplayStreamingResponse);
                info!(
                    streams = req.streaming_params.len(),
                    params = ?req.streaming_params.iter().map(|p| (
                        &p.display_id,
                        p.resolution.as_ref().map(|r| (r.width, r.height)),
                        p.capture_resolution.as_ref().map(|r| (r.width, r.height)),
                        p.frame_rate,
                        p.bitrate_kbps,
                        p.rotation_clockwise_degree
                    )).collect::<Vec<_>>(),
                    "{}",
                    crate::i18n::tr("StartDisplayStreamingRequest", "收到 StartDisplayStreamingRequest 开始桌面串流请求")
                );
                let start = DeferredStart { req, reply_req_id, channel };
                if let Some(plan) = &mut self.pending_desktop
                    && plan.queued.len() < 8
                    && let [p] = start.req.streaming_params.as_slice()
                    && !plan.demands.contains_key(&p.display_id)
                    && plan.queued.iter().all(|q| q.req.streaming_params[0].display_id != p.display_id)
                {
                    // A headset can send one Start per monitor in a burst. Keep the
                    // original RPC context and reply only once its own Set is sent.
                    plan.queued.push_back(start);
                } else {
                    self.answer_desktop_start(start).await?;
                }
            }
            event_types::CHANGE_DISPLAY_STREAMING_PARAM_REQ => {
                let req = ChangeDisplayStreamingParamRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, CHANGE_DISPLAY_STREAMING_PARAM_RESP, ChangeDisplayStreamingParamResponse);
                debug!(
                    streams = req.streaming_params.len(),
                    params = ?req.streaming_params.iter().map(|p| (
                        &p.display_id,
                        p.resolution.as_ref().map(|r| (r.width, r.height)),
                        p.capture_resolution.as_ref().map(|r| (r.width, r.height)),
                        p.frame_rate,
                        p.bitrate_kbps,
                        p.rotation_clockwise_degree
                    )).collect::<Vec<_>>(),
                    "{}",
                    crate::i18n::tr("ChangeDisplayStreamingParamRequest", "收到 ChangeDisplayStreamingParamRequest 修改串流参数请求")
                );
                let (result, applied) = match self.change_desktop_streaming_params(&req.streaming_params).await {
                    Ok(applied) => (ok_result(), applied),
                    Err(e) => {
                        push_runtime_log(&self.status, format!("Desktop stream request failed: {e}"));
                        self.release_idle_desktop();
                        (err_result(-1, e.to_string()), Vec::new())
                    }
                };
                let resp = ChangeDisplayStreamingParamResponse {
                    request_id: req.request_id,
                    result,
                    streaming_params: applied,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::CHANGE_DISPLAY_STREAMING_PARAM_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::STOP_DISPLAY_STREAMING_REQ => {
                let req = StopDisplayStreamingRequest::decode(em.contents.as_slice())?;
                require_control!(Desktop, req, STOP_DISPLAY_STREAMING_RESP, StopDisplayStreamingResponse);
                info!(
                    stop_all = req.stop_all_flag,
                    ids = ?req.display_ids,
                    "{}",
                    crate::i18n::tr("StopDisplayStreamingRequest", "收到 StopDisplayStreamingRequest 停止桌面串流请求")
                );
                let stop_all = req.stop_all_flag || req.display_ids.is_empty();
                if stop_all {
                    self.stop_desktop_video_only(None);
                } else {
                    self.stop_desktop_video_only(Some(&req.display_ids));
                }
                // Match official SwitchPicoConnectExternal::ProcessPeerStopDisplayStreamingRequest:
                // send an updated SetStreamingSessionParamRequest (with content_type = Undef when
                // stop_all or no desktop video streams remain, else Desktop) BEFORE replying
                // StopDisplayStreamingResponse, so HMD's StreamingSessionDevice transitions
                // GetContentType() back to kStreamingContentUndef and allows StartSteamVRStreamingRequest!
                if let Some(session_id) = self.desktop_session_id.clone() {
                    let all_stopped = stop_all || self.desktop_video_streams.is_empty();
                    let next_content_type = if all_stopped {
                        StreamingContentType::KStreamingContentUndef as i32
                    } else {
                        StreamingContentType::KStreamingContentDesktop as i32
                    };
                    let mut remaining_videos: Vec<VideoStream> =
                        self.desktop_video_streams.values().cloned().collect();
                    sort_video_streams_by_display(&mut remaining_videos);
                    let session_param = SessionParam {
                        session_id,
                        description: b"desktop".to_vec(),
                        connection_type: self.connection_type() as i32,
                        audio_streams: self.active_audio_streams.clone(),
                        video_streams: remaining_videos,
                        event_streams: self.desktop_event_stream.iter().cloned().collect(),
                        udp_probe: None,
                    };
                    let set_req = SetStreamingSessionParamRequest {
                        request_id: Uuid::new_v4().to_string().into_bytes(),
                        content_type: next_content_type,
                        session_param: Some(session_param),
                        config_json: self
                            .cfg
                            .connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()))
                            .into_bytes(),
                        audio_config: Vec::new(),
                    };
                    if let Err(e) = self
                        .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
                        .await
                    {
                        warn!(
                            ?e,
                            "{}",
                            crate::i18n::tr("failed to send SetStreamingSessionParamRequest on StopDisplayStreamingRequest", "处理 StopDisplayStreamingRequest 时发送 SetStreamingSessionParamRequest 失败")
                        );
                    } else {
                        debug!(
                            content_type = next_content_type,
                            remaining_videos = self.desktop_video_streams.len(),
                            "{}",
                            crate::i18n::tr("sent SetStreamingSessionParamRequest after StopDisplayStreamingRequest", "处理 StopDisplayStreamingRequest 后已发送 SetStreamingSessionParamRequest")
                        );
                    }
                }
                let resp = StopDisplayStreamingResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::STOP_DISPLAY_STREAMING_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::SET_PRIVACY_MODE_REQ => {
                let req = SetPrivacyModeRequest::decode(em.contents.as_slice())?;
                let resp = SetPrivacyModeResponse {
                    request_id: req.request_id,
                    result: err_result(-1, "Privacy mode is not implemented on this capture backend"),
                    privacy_mode: 0,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::SET_PRIVACY_MODE_RESP,
                    &resp,
                )
                .await?;
            }

            // ======================== DESKTOP INPUT EVENTS ========================
            event_types::MOTION_EVENT => {
                if let Ok(ev) = MotionEvent::decode(em.contents.as_slice()) {
                    if self.pch_requested_by_pc {
                        // Never inject into PC /dev/uinput while InputCapture is active (would echo back into EIS!).
                        // Instead, detect when the HMD cursor leaves a PC window and later moves back onto one,
                        // and seamlessly deactivate PCH + release Wayland InputCapture at the exact re-entry point.
                        if ev.action_event == 10 {
                            // Android MotionEvent.ACTION_HOVER_EXIT
                            self.pch_left_pc_window = true;
                        } else if ev.action_event == 9 || ev.action_event == 7 {
                            // ACTION_HOVER_ENTER (9) / ACTION_HOVER_MOVE (7)
                            let grace_ok = self
                                .pch_activated_at
                                .is_some_and(|t| t.elapsed() >= Duration::from_millis(250));
                            let desktop_x = self.input.unpad_x(&ev.display_id, ev.normalized_x);
                            let well_inside = desktop_x > 0.03
                                && desktop_x < 0.97
                                && ev.normalized_y > 0.03
                                && ev.normalized_y < 0.97;
                            if grace_ok && (self.pch_left_pc_window || well_inside) {
                                self.return_pch_cursor_to_pc(
                                    &ev.display_id,
                                    ev.normalized_x,
                                    ev.normalized_y,
                                )
                                .await;
                            }
                        }
                    } else {
                        self.input.handle_motion(&ev);
                    }
                }
            }
            event_types::MULTI_MOTION_EVENT => {
                if !self.pch_requested_by_pc
                    && let Ok(ev) = MultiMotionEvent::decode(em.contents.as_slice())
                {
                    self.input.handle_multi_motion(&ev);
                }
            }
            event_types::MULTIPLE_TOUCH_EVENT => {
                if !self.pch_requested_by_pc
                    && let Ok(ev) = MultipleTouchEvent::decode(em.contents.as_slice())
                {
                    self.input.handle_touch(&ev);
                }
            }
            event_types::TOGGLE_VIRTUAL_KEYBOARD => {
                if let Ok(ev) = crate::proto::ps_rpc::pico_connect::ToggleVirtualKeyboardEvent::decode(em.contents.as_slice())
                    && ev.state == 1 && self.app_connected && !self.active_desktop.is_empty() && !self.pch_requested_by_pc && !self.pch_keyboard_releasing
                {
                    self.input.release_headset_keys();
                    match self.screen_keyboard.toggle().await {
                        Ok(message) => push_runtime_log(&self.status, message),
                        Err(e) => push_runtime_log(&self.status, format!("Screen keyboard unavailable: {e:#}")),
                    }
                }
            }
            event_types::INPUT_DEVICE_EVENT => {
                if let Ok(ev) = InputDeviceEvent::decode(em.contents.as_slice()) {
                    self.route_headset_input_device(ev);
                }
            }
            event_types::XR_SHELL_INPUT_BUTTON => {
                if let Ok(ev) = XrShellInputButtonEvent::decode(em.contents.as_slice()) {
                    debug!(
                        source_type = ev.source_type,
                        button_id = ev.button_id,
                        active = ev.active,
                        "{}", crate::i18n::tr("HMD XRShellInputButtonEvent", "收到头显 XRShellInputButtonEvent")
                    );
                    if self.pch_requested_by_pc && ev.source_type == 99 && !ev.active {
                        // HMD PSSDisplayRepository `inDisplayRegion false`: cursor left all PC display windows.
                        self.pch_left_pc_window = true;
                    }
                    if !self.pch_requested_by_pc {
                        self.input.handle_xr_shell_input_button(&ev);
                    }
                }
            }
            event_types::CLIPBOARD_UPDATE => {
                self.sync_clipboard();
                if let Some(bridge) = &mut self.clipboard {
                    bridge.receive(&em.contents);
                }
            }

            // ======================== VR / STEAMVR / OPENXR ========================
            event_types::OPERATE_GAME_ENV_CHECK => {
                let op = OperateGameEnvCheckEvent::decode(em.contents.as_slice())
                    .map(|e| e.operation)
                    .unwrap_or(0);
                debug!(
                    operation = op,
                    "{}",
                    crate::i18n::tr("OperateGameEnvCheckEvent -> reporting game environment ready (OK)", "OperateGameEnvCheckEvent -> 报告游戏环境就绪 (OK)")
                );
                let ev = UpdateGameEnvStateEvent {
                    result: ok_result(),
                };
                self.send_switch_notify(event_types::UPDATE_GAME_ENV_STATE, &ev)
                    .await?;
            }
            event_types::GET_STEAMVR_STATE_REQ => {
                let req = GetSteamVrStateRequest::decode(em.contents.as_slice())?;
                let driver_connected = self
                    .status
                    .as_ref()
                    .and_then(|s| s.read().ok().map(|g| g.steamvr_driver_connected))
                    .unwrap_or(false);
                let state = if self.active_vr.is_some() {
                    SteamVrState::KSteamVrStateStreaming
                } else if driver_connected {
                    SteamVrState::KSteamVrStateConnected
                } else {
                    SteamVrState::KSteamVrStateInstalled
                };
                let resp = GetSteamVrStateResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    state: state as i32,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::GET_STEAMVR_STATE_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::LAUNCH_STEAMVR_REQ => {
                let req = LaunchSteamVrRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, LAUNCH_STEAMVR_RESP, LaunchSteamVrResponse);
                if self.active_vr.is_none() { self.apply_cfg_to_vr_driver(); }
                let driver_connected = self
                    .status
                    .as_ref()
                    .and_then(|s| s.read().ok().map(|g| g.steamvr_driver_connected))
                    .unwrap_or(false);
                info!(
                    driver_connected,
                    "{}",
                    crate::i18n::tr("LaunchSteamVRRequest -> launching/connecting Linux SteamVR", "LaunchSteamVRRequest -> 正在启动/连接 Linux SteamVR")
                );
                let resp = LaunchSteamVrResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::LAUNCH_STEAMVR_RESP,
                    &resp,
                )
                .await?;
                if driver_connected {
                    let ev = UpdateSteamVrStateEvent {
                        steamvr_state: SteamVrState::KSteamVrStateConnected as i32,
                    };
                    let _ = self
                        .send_switch_notify(event_types::UPDATE_STEAMVR_STATE, &ev)
                        .await;
                } else {
                    if let Some(msg) = crate::vr::steamvr_install::refresh_installed_driver_logged()
                    {
                        push_runtime_log(&self.status, msg);
                    }
                    // Ensure driver readiness, restart any stale vrserver running without
                    // driver_pico_linux.so, and launch SteamVR in the background; when it
                    // connects to `vr-bridge.sock`, `SteamVrDriverStateChanged(true)` pushes
                    // `UpdateSteamVRStateEvent(Connected)` to the headset automatically.
                    tokio::spawn(async {
                        if let Err(e) =
                            tokio::task::spawn_blocking(launch_or_restart_steamvr_for_driver)
                                .await
                        {
                            warn!(?e, "{}", crate::i18n::tr("failed to launch/restart SteamVR for driver", "为驱动启动/重启 SteamVR 失败"));
                        }
                    });
                }
            }
            event_types::INITIALIZE_STEAMVR_DRIVER_REQ => {
                let req = InitializeSteamVrDriverRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, INITIALIZE_STEAMVR_DRIVER_RESP, InitializeSteamVrDriverResponse);
                if self.cfg.dpvr_mode {
                    let (dp_w, dp_h) = self.cfg.effective_vr_resolution();
                    self.vr_driver_width = dp_w;
                    self.vr_driver_height = dp_h;
                    self.vr_driver_fps = 90;
                } else {
                    if req.width > 0 {
                        self.vr_driver_width = (req.width as u32).clamp(320, 8192) & !1;
                    }
                    if req.height > 0 {
                        self.vr_driver_height = (req.height as u32).clamp(320, 8192) & !1;
                    }
                    if req.frame_rate > 0 {
                        self.vr_driver_fps = (req.frame_rate as u32).clamp(30, 144);
                    }
                }
                let dp_mode = self.cfg.effective_dp_mode();
                self.vr_config_dirty = false;
                self.vr_hub.set_refresh_rate(self.vr_driver_fps as f32);
                self.vr_hub
                    .set_render_resolution(self.vr_driver_width, self.vr_driver_height);
                self.vr_hub.set_dp_mode(dp_mode, self.cfg.dpvr_rotation);
                let _ = write_driver_full_config(
                    self.vr_driver_width,
                    self.vr_driver_height,
                    self.vr_driver_fps,
                    dp_mode,
                    self.cfg.dpvr_rotation,
                );
                info!(
                    w = self.vr_driver_width,
                    h = self.vr_driver_height,
                    fps = self.vr_driver_fps,
                    dp_mode,
                    "{}",
                    crate::i18n::tr("InitializeSteamVRDriverRequest", "收到 InitializeSteamVRDriverRequest 初始化 SteamVR 驱动请求")
                );
                let resp = InitializeSteamVrDriverResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    width: self.vr_driver_width as i32,
                    height: self.vr_driver_height as i32,
                    frame_rate: self.vr_driver_fps as i32,
                    half_frame_rate_flag: !self.cfg.dpvr_mode
                        && (self.cfg.asw_enabled || req.half_frame_rate_flag),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::INITIALIZE_STEAMVR_DRIVER_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::START_STEAMVR_DRIVER_REQ => {
                let req = StartSteamVrDriverRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, START_STEAMVR_DRIVER_RESP, StartSteamVrDriverResponse);
                info!("{}", crate::i18n::tr("StartSteamVRDriverRequest", "收到 StartSteamVRDriverRequest 启动 SteamVR 驱动请求"));
                let resp = StartSteamVrDriverResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::START_STEAMVR_DRIVER_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::STOP_STEAMVR_DRIVER_REQ => {
                let req = StopSteamVrDriverRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, STOP_STEAMVR_DRIVER_RESP, StopSteamVrDriverResponse);
                info!("{}", crate::i18n::tr("StopSteamVRDriverRequest", "收到 StopSteamVRDriverRequest 停止 SteamVR 驱动请求"));
                self.stop_vr_streaming();
                let resp = StopSteamVrDriverResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::STOP_STEAMVR_DRIVER_RESP,
                    &resp,
                )
                .await?;
            }
            event_types::START_STEAMVR_STREAMING_REQ => {
                let req = StartSteamVrStreamingRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, START_STEAMVR_STREAMING_RESP, StartSteamVrStreamingResponse);
                info!("{}", crate::i18n::tr("StartSteamVRStreamingRequest -> launching dual-eye VR session", "StartSteamVRStreamingRequest -> 正在启动双眼 VR 串流会话"));
                let res = self
                    .start_vr_streaming(StreamingContentType::KStreamingContentSteamVrApp)
                    .await;
                let resp = StartSteamVrStreamingResponse {
                    request_id: req.request_id,
                    result: match res {
                        Ok(()) => ok_result(),
                        Err(e) => err_result(-1, e.to_string()),
                    },
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::START_STEAMVR_STREAMING_RESP,
                    &resp,
                )
                .await?;
                if resp
                    .result
                    .as_ref()
                    .map(|r| r.result_code == 0)
                    .unwrap_or(false)
                {
                    let _ = self
                        .send_switch_notify(
                            event_types::UPDATE_STEAMVR_STATE,
                            &UpdateSteamVrStateEvent {
                                steamvr_state: SteamVrState::KSteamVrStateStreaming as i32,
                            },
                        )
                        .await;
                    if self.cfg.asw_enabled && !self.cfg.dpvr_mode {
                        let _ = self
                            .send_switch_notify(
                                event_types::CHANGE_HALF_FRAME_RATE_FLAG,
                                &ChangeHalfFrameRateFlagEvent {
                                    half_frame_rate_flag: true,
                                },
                            )
                            .await;
                    }
                    if self.cfg.enable_face_tracking {
                        let _ = self
                            .send_face_tracking_state(true, self.cfg.face_tracking_mode)
                            .await;
                    }
                    if self.should_enable_eye_tracking() {
                        let _ = self.send_eye_tracking_state(true).await;
                    }
                    if self.cfg.enable_hand_tracking {
                        let _ = self.send_hand_tracking_state(true).await;
                    }
                    if self.cfg.enable_body_tracking {
                        self.vr_hub
                            .set_body_tracker_enabled_mask(self.cfg.body_tracker_mask);
                        let _ = self
                            .send_body_tracking_state(true, self.cfg.body_tracking_alg_mode, 1)
                            .await;
                    }
                    self.vr_hub.set_tracking_origin(self.cfg.tracking_origin);
                    self.vr_hub
                        .set_local_space_height(self.cfg.local_space_height);
                    self.vr_hub.set_height_offset(self.cfg.height_offset_m);
                    self.vr_hub.set_pose_adjustments(
                        self.cfg.hmd_pose_adjustment,
                        self.cfg.left_ctrl_pose_adjustment,
                        self.cfg.right_ctrl_pose_adjustment,
                    );
                }
            }
            event_types::STOP_STEAMVR_STREAMING_REQ => {
                let req = StopSteamVrStreamingRequest::decode(em.contents.as_slice())?;
                require_control!(SteamVr, req, STOP_STEAMVR_STREAMING_RESP, StopSteamVrStreamingResponse);
                info!("{}", crate::i18n::tr("StopSteamVRStreamingRequest", "收到 StopSteamVRStreamingRequest 停止 VR 串流请求"));
                // Keep the headset audio streams open for the switch back to desktop.
                self.cancel_desktop_plan("VR mode changed");
                self.stop_vr_streaming_keep_audio(true);
                self.announce_dp_mode(false).await;
                if let Some(session_id) = self.desktop_session_id.clone() {
                    let session_param = SessionParam {
                        session_id,
                        description: b"steamvr".to_vec(),
                        connection_type: self.connection_type() as i32,
                        audio_streams: self.active_audio_streams.clone(),
                        video_streams: Vec::new(),
                        event_streams: self.desktop_event_stream.iter().cloned().collect(),
                        udp_probe: None,
                    };
                    let set_req = SetStreamingSessionParamRequest {
                        request_id: Uuid::new_v4().to_string().into_bytes(),
                        content_type: StreamingContentType::KStreamingContentUndef as i32,
                        session_param: Some(session_param),
                        config_json: self
                            .cfg
                            .connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()))
                            .into_bytes(),
                        audio_config: Vec::new(),
                    };
                    let _ = self
                        .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
                        .await;
                }
                let resp = StopSteamVrStreamingResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::STOP_STEAMVR_STREAMING_RESP,
                    &resp,
                )
                .await?;
                let driver_connected = self
                    .status
                    .as_ref()
                    .and_then(|s| s.read().ok().map(|g| g.steamvr_driver_connected))
                    .unwrap_or(false);
                let next_state = if driver_connected {
                    SteamVrState::KSteamVrStateConnected
                } else {
                    SteamVrState::KSteamVrStateInstalled
                };
                let _ = self
                    .send_switch_notify(
                        event_types::UPDATE_STEAMVR_STATE,
                        &UpdateSteamVrStateEvent {
                            steamvr_state: next_state as i32,
                        },
                    )
                    .await;
            }
            event_types::CHANGE_FRAME_RATE => {
                if let Ok(ev) = ChangeFrameRateEvent::decode(em.contents.as_slice()) {
                    if self.cfg.dpvr_mode {
                        self.vr_driver_fps = 90;
                        self.vr_hub.set_refresh_rate(90.0);
                        debug!(
                            requested = ev.frame_rate,
                            "{}",
                            crate::i18n::tr("ignoring ChangeFrameRateEvent in DP-VR mode (pinned to 90Hz)", "DP-VR 模式下忽略 ChangeFrameRateEvent（固定为 90Hz）")
                        );
                    } else if ev.frame_rate > 0 {
                        self.vr_driver_fps = (ev.frame_rate as u32).clamp(30, 144);
                        self.vr_hub.set_refresh_rate(self.vr_driver_fps as f32);
                        let _ = write_driver_full_config(
                            self.vr_driver_width,
                            self.vr_driver_height,
                            self.vr_driver_fps,
                            0,
                            self.cfg.dpvr_rotation,
                        );
                        info!(fps = self.vr_driver_fps, "{}", crate::i18n::tr("VR frame rate updated", "VR 帧率已更新"));
                    }
                }
            }
            event_types::CHANGE_HALF_FRAME_RATE_FLAG => {
                if let Ok(ev) = ChangeHalfFrameRateFlagEvent::decode(em.contents.as_slice()) {
                    self.cfg.asw_enabled = ev.half_frame_rate_flag;
                    debug!(
                        asw = ev.half_frame_rate_flag,
                        "{}",
                        crate::i18n::tr("HMD ChangeHalfFrameRateFlagEvent", "收到头显 ChangeHalfFrameRateFlagEvent")
                    );
                }
            }
            event_types::CHANGE_DISPLAY_WINDOW_LAYOUT => {
                if let Ok(ev) = ChangeDisplayWindowLayoutEvent::decode(em.contents.as_slice()) {
                    for wl in &ev.window_layouts {
                        if let Some(d) = self
                            .displays
                            .iter_mut()
                            .find(|d| d.display_id == wl.display_id)
                        {
                            d.origin_x = wl.origin_x;
                            d.origin_y = wl.origin_y;
                        }
                    }
                    if self.cfg.sync_layout_to_os {
                        let displays_for_os = self.displays.clone();
                        match tokio::task::spawn_blocking(move || {
                            apply_os_display_layout(&displays_for_os)
                        })
                        .await
                        {
                            Ok(Ok(msg)) => push_runtime_log(
                                &self.status,
                                format!("HMD layout change -> {msg}"),
                            ),
                            Ok(Err(e)) => warn!(err = %e, "{}", crate::i18n::tr("sync HMD display layout to OS failed", "同步头显显示器布局到系统失败")),
                            Err(e) => warn!(err = %e, "{}", crate::i18n::tr("sync HMD display layout task panicked", "同步头显显示器布局任务异常")),
                        }
                    } else {
                        push_runtime_log(
                            &self.status,
                            format!(
                                "HMD updated {} display position(s) (synced to control panel)",
                                ev.window_layouts.len()
                            ),
                        );
                    }
                    debug!(
                        count = ev.window_layouts.len(),
                        "{}",
                        crate::i18n::tr("HMD updated display window layout", "头显已更新显示窗口布局")
                    );
                    self.sync_displays_to_runtime();
                }
            }
            event_types::PCH_ENABLE => {
                if let Ok(ev) = PchEnableEvent::decode(em.contents.as_slice()) {
                    self.cfg.pch_enabled = ev.enable;
                    debug!(enable = ev.enable, "{}", crate::i18n::tr("HMD PCHEnableEvent", "收到头显 PCHEnableEvent"));
                }
            }
            event_types::PCH_ACTIVE => {
                if let Ok(ev) = PchActiveEvent::decode(em.contents.as_slice()) {
                    debug!(
                        active = ev.active,
                        show_cursor = ev.show_cursor,
                        pch_requested_by_pc = self.pch_requested_by_pc,
                        "{}",
                        crate::i18n::tr("HMD PCHActiveEvent", "收到头显 PCHActiveEvent")
                    );
                    if ev.active {
                        if self.pch_requested_by_pc {
                            let target = self.pending_pch_activation.as_ref().map(|p| p.display_id);
                            let waited_ms = if let Some(pending) = &self.pending_pch_activation {
                                let now = tokio::time::Instant::now();
                                if now >= pending.deadline
                                    || !self.pch_display_is_visible(pending.display_id)
                                {
                                    self.force_release_pch_to_pc().await;
                                    return Ok(());
                                }
                                Some(pch_confirm_wait(pending.deadline, now).as_millis() as u64)
                            } else {
                                None
                            };

                            // This also lets the headset retry its ACK if it missed our reply.
                            let confirm = PchActiveEvent {
                                active: true,
                                show_cursor: false,
                            };
                            self.send_switch_notify(event_types::PCH_ACTIVE, &confirm)
                                .await?;

                            if let Some(waited_ms) = waited_ms {
                                self.pending_pch_activation = None;
                                self.pch_active_display = target;
                                self.pch_activated_at = Some(Instant::now());
                                if let Some(st) = &self.status
                                    && let Ok(mut guard) = st.write()
                                {
                                    if !guard.pch_active {
                                        guard.pch_active = true;
                                        guard.mark_changed();
                                    }
                                }
                                info!(waited_ms, "confirmed PCH activation");
                            }
                        } else {
                            // Reset unsolicited or late PREPARE messages so the headset
                            // can accept the next PCHRequestEvent(active=true).
                            let main_display_id = self.primary_pch_display().unwrap_or(1);
                            let reset_req = PchRequestEvent {
                                cursor_screen_object_id: main_display_id,
                                mouse_position_x: self.input.pad_x(&main_display_id.to_string(), 0.5),
                                mouse_position_y: 0.5,
                                active: false,
                            };
                            let _ = self
                                .send_switch_notify(event_types::PCH_REQUEST, &reset_req)
                                .await;
                            debug!("{}", crate::i18n::tr("reset unsolicited HMD PCH PREPARE state to INACTIVE", "已将头显主动发起的 PCH PREPARE 状态重置为 INACTIVE"));
                        }
                    } else {
                        // HMD exited reverse control (e.g. cursor moved back onto a PC desktop window!)
                        self.pch_keyboard_releasing |= self.pch_requested_by_pc && self.tracking_cmd_tx.is_some();
                        self.pch_requested_by_pc = false;
                        self.pch_activated_at = None;
                        self.cancel_pending_pch_activation();
                        self.pch_left_pc_window = false;
                        if let Some(st) = &self.status
                            && let Ok(mut guard) = st.write()
                        {
                            guard.pch_active = false;
                        }
                        if let Some(tx) = &self.tracking_cmd_tx {
                            let _ =
                                tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
                        }
                    }
                }
            }
            event_types::PCH_REQUEST => {
                if let Ok(ev) = PchRequestEvent::decode(em.contents.as_slice()) {
                    if let Some(st) = &self.status
                        && let Ok(mut guard) = st.write()
                    {
                        if guard.pch_active != ev.active {
                            guard.pch_active = ev.active;
                            guard.mark_changed();
                        }
                    }
                    debug!(
                        active = ev.active,
                        x = ev.mouse_position_x,
                        y = ev.mouse_position_y,
                        "{}", crate::i18n::tr("HMD PCHRequestEvent", "收到头显 PCHRequestEvent")
                    );
                }
            }
            event_types::PCH_WINDOW_MAP => {
                if let Ok(ev) = PchWindowMapEvent::decode(em.contents.as_slice()) {
                    debug!(display = %ev.display_id, delete = ev.delete, "{}", crate::i18n::tr("HMD PCHWindowMapEvent", "收到头显 PCHWindowMapEvent"));
                }
            }

            // ======================== MISC / TELEMETRY ========================
            event_types::SET_STREAMING_SESSION_PARAM_RESP => {
                if let Ok(resp) = SetStreamingSessionParamResponse::decode(em.contents.as_slice()) {
                    debug!(
                        content_type = resp.content_type,
                        result = ?resp.result,
                        has_session_param = resp.session_param.is_some(),
                        desc = ?resp.session_param.as_ref().map(|sp| String::from_utf8_lossy(&sp.description).to_string()),
                        videos = resp.session_param.as_ref().map(|sp| sp.video_streams.len()).unwrap_or(0),
                        audios = resp.session_param.as_ref().map(|sp| sp.audio_streams.len()).unwrap_or(0),
                        events = resp.session_param.as_ref().map(|sp| sp.event_streams.len()).unwrap_or(0),
                        "{}",
                        crate::i18n::tr("HMD SetStreamingSessionParamResponse", "收到头显 SetStreamingSessionParamResponse")
                    );
                    // Untyped video replies must never fall through to the generic
                    // audio/event rebinder after cancellation, replacement or commit.
                    // Keep legacy VR-only responses and idle stop replies separate.
                    let untyped = resp.content_type == StreamingContentType::KStreamingContentUndef as i32;
                    let vr_only = untyped && self.active_vr.is_some()
                        && resp.session_param.as_ref().is_some_and(|sp| !sp.video_streams.is_empty()
                            && sp.video_streams.iter().all(|v| {
                                matches!(v.stream_id.as_slice(), b"left_eye" | b"right_eye")
                                    && self.video_tx_channels.contains_key(&v.stream_id)
                            }));
                    if untyped && vr_only && resp.result.as_ref().is_some_and(|r| r.result_code != 0) {
                        return Ok(());
                    }
                    if resp.content_type == StreamingContentType::KStreamingContentDesktop as i32
                        || (untyped && !vr_only && (self.pending_desktop.is_some()
                            || !self.active_desktop.is_empty()
                            || resp.result.as_ref().is_some_and(|r| r.result_code != 0)
                            || resp.session_param.as_ref().is_some_and(|sp| !sp.video_streams.is_empty())))
                    {
                        self.accept_desktop_ack(&resp).await?;
                        return Ok(());
                    }
                    if resp.content_type == StreamingContentType::KStreamingContentSteamVrApp as i32
                        && self.cfg.dpvr_mode
                        && self.active_vr.is_some()
                        && self.dpvr_session_param.is_some()
                    {
                        let failed = resp.result.as_ref().is_some_and(|r| r.result_code != 0);
                        if !failed {
                            self.dpvr_param_retries = 0;
                            self.dpvr_param_retry_at = None;
                        } else if self.dpvr_param_retries < 30 {
                            self.dpvr_param_retries += 1;
                            self.dpvr_param_retry_at =
                                Some(tokio::time::Instant::now() + Duration::from_secs(1));
                            warn!(
                                attempt = self.dpvr_param_retries,
                                "{}",
                                crate::i18n::tr("HMD rejected DP-VR session param (DP-VR signal not up yet?), retrying in 1s", "头显拒绝了 DP-VR 会话参数（DP-VR 信号尚未就绪？），1s 后重试")
                            );
                        } else {
                            warn!("{}", crate::i18n::tr("HMD kept rejecting DP-VR session param; giving up", "头显持续拒绝 DP-VR 会话参数；放弃重试"));
                            push_runtime_log(
                                &self.status,
                                "DP-VR: HMD rejected the session (no DP-VR signal?)".to_string(),
                            );
                        }
                    }
                    let experimental_extension = self.cfg.uses_experimental_1067_extension(
                        self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
                    );
                    if experimental_extension && resp.result.as_ref().is_some_and(|r| r.result_code != 0) {
                        warn!(result = ?resp.result, "{}", crate::i18n::tr("10.6.7 experimental DynamicExtension rejected; no video channels bound", "10.6.7 实验性 DynamicExtension 被拒绝，未绑定视频通道"));
                        push_runtime_log(&self.status, "10.6.7 DynamicExtension rejected by headset; stop streaming and select Dynamic (48 B) before retrying".to_owned());
                        return Ok(());
                    }
                    if let Some(sp) = resp.session_param {
                        for vs in &sp.video_streams {
                            if experimental_extension && vs.package_config.as_ref().is_some_and(|pc| pc.packet_type != PackageType::KDynamicExtension as i32) {
                                warn!(stream_id = ?vs.stream_id, "{}", crate::i18n::tr("10.6.7 headset returned a different packet format; refusing to bind this video stream", "10.6.7 头显返回了不同的数据包格式，拒绝绑定此视频流"));
                                push_runtime_log(&self.status, "10.6.7 packet format mismatch; stop streaming and select Dynamic (48 B) before retrying".to_owned());
                                continue;
                            }
                            if let Some(cc) = &vs.connection_config {
                                let Ok(remote_ch) = u8::try_from(cc.channel) else {
                                    warn!(channel = cc.channel, "{}", crate::i18n::tr("headset video channel exceeds transport channel range", "头显视频通道超出传输通道范围"));
                                    continue;
                                };
                                let desc = String::from_utf8_lossy(&vs.description);
                                let sid = String::from_utf8_lossy(&vs.stream_id);
                                tracing::debug!(
                                    stream_id = %sid,
                                    desc = %desc,
                                    remote_ch,
                                    dir = cc.direction,
                                    "{}", crate::i18n::tr("HMD remote VideoStream channel", "头显远端 VideoStream 通道")
                                );
                                if remote_ch > 0
                                    && !self.desktop_video_streams.values().any(|d| d.stream_id == vs.stream_id)
                                    && let Some((tx_ch, kf_tx)) =
                                        self.video_tx_channels.get(&vs.stream_id)
                                {
                                    let prev = tx_ch.swap(remote_ch, Ordering::Relaxed);
                                    if prev != remote_ch {
                                        debug!(
                                            desc = %desc,
                                            prev_ch = prev,
                                            remote_ch,
                                            "{}",
                                            crate::i18n::tr("retargeted video sender to HMD remote channel + triggered IDR", "已将视频发送器重定向到头显远端通道并触发 IDR 关键帧")
                                        );
                                        let _ = kf_tx.try_send(());
                                    }
                                }
                            }
                        }
                        for aus in &sp.audio_streams {
                            self.bind_speaker_channel(aus);
                        }
                        for es in &sp.event_streams {
                            if let Some(cc) = &es.connection_config {
                                let remote_ch = cc.channel as u8;
                                tracing::debug!(
                                    stream_id = %String::from_utf8_lossy(&es.stream_id),
                                    remote_ch,
                                    dir = cc.direction,
                                    "{}", crate::i18n::tr("HMD remote EventStream channel", "头显远端 EventStream 通道")
                                );
                                if remote_ch > 0 {
                                    self.remote_event_channel = Some(remote_ch);
                                }
                                if remote_ch > 0
                                    && (resp.content_type
                                        == StreamingContentType::KStreamingContentSteamVrApp as i32
                                        || resp.content_type
                                            == StreamingContentType::KStreamingContentOpenXrApp
                                                as i32)
                                {
                                    let prev = self.vr_event_channel;
                                    self.vr_event_channel = Some(remote_ch);
                                    if prev != Some(remote_ch) {
                                        debug!(
                                            prev_ch = ?prev,
                                            remote_ch,
                                            "{}",
                                            crate::i18n::tr("retargeted VR EventStream sender to HMD remote channel", "已将 VR EventStream 发送器重定向到头显远端通道")
                                        );
                                    }
                                }
                            }
                        }
                        if resp.content_type
                            == StreamingContentType::KStreamingContentSteamVrApp as i32
                            || resp.content_type
                                == StreamingContentType::KStreamingContentOpenXrApp as i32
                        {
                            // Re-enable tracking once HMD confirms StreamingSessionDevice / OpenXR is active
                            if self.cfg.enable_face_tracking {
                                let _ = self
                                    .send_face_tracking_state(true, self.cfg.face_tracking_mode)
                                    .await;
                            }
                            if self.should_enable_eye_tracking() {
                                let _ = self.send_eye_tracking_state(true).await;
                            }
                            if self.cfg.enable_hand_tracking {
                                let _ = self.send_hand_tracking_state(true).await;
                            }
                            if self.cfg.enable_body_tracking {
                                let _ = self
                                    .send_body_tracking_state(
                                        true,
                                        self.cfg.body_tracking_alg_mode,
                                        1,
                                    )
                                    .await;
                            }
                        }
                    }
                }
            }
            event_types::CHANGE_CONFIG => {
                if let Ok(ev) = ChangeConfigEvent::decode(em.contents.as_slice()) {
                    debug!(config = %ev.contents, "{}", crate::i18n::tr("HMD ChangeConfigEvent", "收到头显 ChangeConfigEvent"));
                }
            }
            event_types::DYNAMIC_COMMAND => {
                if let Ok(ev) = DynamicCommandEvent::decode(em.contents.as_slice()) {
                    debug!(cmd = %ev.command, "{}", crate::i18n::tr("HMD DynamicCommandEvent", "收到头显 DynamicCommandEvent"));
                }
            }
            event_types::UPDATE_BODY_TRACKER_STATE => {
                if let Ok(ev) = UpdateBodyTrackerStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_body_tracker_state(&ev);
                }
            }
            event_types::UPDATE_BODY_TRACKING_STATE => {
                if let Ok(ev) = UpdateBodyTrackingStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_body_tracking_state(&ev);
                }
            }
            event_types::UPDATE_PERFORMANCE_PANEL_STATE => {
                if let Ok(ev) = crate::proto::ps_rpc::pico_connect::UpdatePerformancePanelStateEvent::decode(em.contents.as_slice()) {
                    self.cfg.performance_panel = ev.open_flag;
                    self.record_telemetry(|st| st.peer_performance_panel = Some(ev.open_flag));
                }
            }
            event_types::DESKTOP_STREAMING_HMD => {
                if let Ok(ev) = DesktopStreamingHmdEvent::decode(em.contents.as_slice()) {
                    debug!(
                        wifi_ch = %ev.wireless_channel,
                        rssi = %ev.wireless_rssi,
                        speed = %ev.wireless_speed,
                        "{}", crate::i18n::tr("DesktopStreamingHmdEvent", "收到桌面串流事件 DesktopStreamingHmdEvent")
                    );
                    self.record_telemetry(|st| st.link_telemetry = Some((Instant::now(), ev)));
                }
            }
            // Descriptor-backed optional messages: consume if received, but do
            // not initiate a request on an unverified headset channel.
            event_types::MOTION_TRACKER_INVENTORY => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionConnectState::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_inventory(ev));
                }
            }
            event_types::MOTION_TRACKER_POWER_KEY => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerPowerKeyEvent::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_power_key(ev.tracker_id, ev.is_long_click));
                }
            }
            event_types::REQUEST_MOTION_TRACKER_COMPLETE => {
                if let Ok(ev) = crate::proto::ps_rpc::RequestMotionTrackerCompleteEvent::decode(em.contents.as_slice()) {
                    // SDK completion is distinct from connected state. Never infer that every granted ID is online.
                    if ev.tracker_ids.len() <= 64 {
                        self.record_telemetry(|st| st.motion_tracker_request = Some(ev));
                    }
                }
            }
            event_types::LOCATE_MOTION_TRACKER_DATA => {
                if let Ok(ev) = crate::proto::ps_rpc::LocateMotionTrackerData::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_locations(&ev));
                    if self.app_connected && self.cfg.enable_body_tracking && self.active_vr.is_some() { self.vr_hub.on_motion_tracker_locations(&ev); }
                }
            }
            event_types::MOTION_TRACKER_CONNECTION_STATE => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerConnectionStateChangedEvent::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_connection(ev.tracker_id, ev.state));
                    if self.app_connected { self.vr_hub.on_motion_tracker_connection(ev.tracker_id, ev.state); }
                }
            }
            event_types::UPDATE_STREAMING_STATISTICS => {
                if let Ok(ev) = UpdateStreamingStatisticsEvent::decode(em.contents.as_slice()) {
                    trace!(ts = ev.timestamp_ms, "{}", crate::i18n::tr("UpdateStreamingStatisticsEvent", "收到串流统计更新 UpdateStreamingStatisticsEvent"));
                    self.record_telemetry(|st| st.stream_telemetry = Some((Instant::now(), ev)));
                }
            }
            event_types::UPDATE_DESKTOP_STREAMING_STATISTICS => {
                if let Ok(ev) =
                    UpdateDesktopStreamingStatisticsEvent::decode(em.contents.as_slice())
                {
                    trace!(
                        fps = ev.frame_rate,
                        bitrate = ev.bitrate_kbps,
                        delay_ms = ev.total_delay,
                        "{}", crate::i18n::tr("UpdateDesktopStreamingStatisticsEvent", "收到桌面串流统计更新 UpdateDesktopStreamingStatisticsEvent")
                    );
                    self.record_desktop_telemetry(|st| st.desktop_telemetry = Some((Instant::now(), ev)));
                }
            }
            event_types::DEVICE_BATTERY_VOLUMES => {
                if let Ok(ev) = DeviceBatteryVolumesEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_battery_volumes(&ev);
                }
            }
            // Desktop peers can use the switch channel instead of a VR event stream.
            // Accept poses only for the focused peer with an active stream.
            event_types::DEVICE_POSE => {
                if self.tracking_focus()
                    && (self.active_vr.is_some() || !self.active_desktop.is_empty())
                    && let Ok(ev) = DevicePoseEvent::decode(em.contents.as_slice())
                {
                    self.vr_hub.on_device_pose(&ev);
                }
            }
            event_types::CONTROLLER_STATE => {
                if let Ok(ev) = ControllerStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_controller_state(&ev);
                }
            }
            event_types::CONTROLLER_BUTTON => {
                if let Ok(ev) = ControllerButtonEvent::decode(em.contents.as_slice()) {
                    if self.tracking_focus() { self.vr_hub.on_controller_button(&ev); }
                    self.dispatch_desktop_controller(&ev, false);
                }
            }
            event_types::CHANGE_AUDIO_PAUSE_STATE => {
                if let Ok(ev) = ChangeAudioPauseStateEvent::decode(em.contents.as_slice()) {
                    self.set_audio_paused(ev.pause_flag);
                    debug!(
                        paused = ev.pause_flag,
                        "{}", crate::i18n::tr("HMD ChangeAudioPauseStateEvent updated", "头显已更新音频暂停状态（ChangeAudioPauseStateEvent）")
                    );
                }
            }
            event_types::CHANGE_AUDIO_STREAM_PARAM => {
                if let Ok(ev) = ChangeAudioStreamParamEvent::decode(em.contents.as_slice()) {
                    for aus in &ev.audio_streams {
                        self.bind_speaker_channel(aus);
                    }
                    debug!(
                        streams = ev.audio_streams.len(),
                        "{}", crate::i18n::tr("HMD ChangeAudioStreamParamEvent updated", "头显已更新音频流参数（ChangeAudioStreamParamEvent）")
                    );
                }
            }
            other => {
                debug!(event_type = %other, len = em.contents.len(), "{}", crate::i18n::tr("unhandled PICOConnect switch event", "未处理的 PICOConnect 开关事件"));
            }
        }
        Ok(())
    }

    async fn handle_vr_event_stream(&mut self, _channel: u8, payload: Bytes) -> anyhow::Result<()> {
        if !self.app_connected || (self.active_vr.is_none() && self.active_desktop.is_empty()) { return Ok(()); }
        let mut em = std::mem::take(&mut self.vr_event_scratch);
        em.clear();
        let decode_res = match decode_rpc(payload) {
            Ok(RpcMessage::Notify { body, .. }) => em.merge(body.as_ref()).map(|()| true),
            Ok(RpcMessage::Request(req)) => em.merge(req.body.as_slice()).map(|()| true),
            Ok(_) => Ok(false),
            Err(e) => {
                self.vr_event_scratch = em;
                return Err(e.into());
            }
        };
        let has_event = match decode_res {
            Ok(v) => v,
            Err(e) => {
                self.vr_event_scratch = em;
                return Err(e.into());
            }
        };
        if has_event {
            self.dispatch_vr_event_message(&em);
        }
        self.vr_event_scratch = em;
        Ok(())
    }

    fn dispatch_vr_event_message(&mut self, em: &EventMessage) {
        let raw_etype = String::from_utf8_lossy(&em.event_type);
        let etype = raw_etype.rsplit('.').next().unwrap_or(raw_etype.as_ref());
        match etype {
            _ if !self.tracking_focus() && etype != event_types::CONTROLLER_BUTTON => return,
            // Descriptor-backed optional messages: consume if received, but do
            // not initiate a request on an unverified headset channel.
            event_types::MOTION_TRACKER_INVENTORY => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionConnectState::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_inventory(ev));
                }
            }
            event_types::MOTION_TRACKER_POWER_KEY => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerPowerKeyEvent::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_power_key(ev.tracker_id, ev.is_long_click));
                }
            }
            event_types::REQUEST_MOTION_TRACKER_COMPLETE => {
                if let Ok(ev) = crate::proto::ps_rpc::RequestMotionTrackerCompleteEvent::decode(em.contents.as_slice()) {
                    // SDK completion is distinct from connected state. Never infer that every granted ID is online.
                    if ev.tracker_ids.len() <= 64 {
                        self.record_telemetry(|st| st.motion_tracker_request = Some(ev));
                    }
                }
            }
            event_types::LOCATE_MOTION_TRACKER_DATA => {
                if let Ok(ev) = crate::proto::ps_rpc::LocateMotionTrackerData::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_locations(&ev));
                    if self.app_connected && self.cfg.enable_body_tracking && self.active_vr.is_some() { self.vr_hub.on_motion_tracker_locations(&ev); }
                }
            }
            event_types::MOTION_TRACKER_CONNECTION_STATE => {
                if let Ok(ev) = crate::proto::ps_rpc::MotionTrackerConnectionStateChangedEvent::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.record_tracker_connection(ev.tracker_id, ev.state));
                    if self.app_connected { self.vr_hub.on_motion_tracker_connection(ev.tracker_id, ev.state); }
                }
            }
            event_types::UPDATE_STREAMING_STATISTICS => {
                if let Ok(ev) = UpdateStreamingStatisticsEvent::decode(em.contents.as_slice()) {
                    self.record_telemetry(|st| st.stream_telemetry = Some((Instant::now(), ev)));
                }
            }
            event_types::UPDATE_DESKTOP_STREAMING_STATISTICS => {
                if let Ok(ev) = UpdateDesktopStreamingStatisticsEvent::decode(em.contents.as_slice()) {
                    self.record_desktop_telemetry(|st| st.desktop_telemetry = Some((Instant::now(), ev)));
                }
            }
            event_types::DEVICE_POSE => {
                self.vr_pose_scratch.clear();
                if self.vr_pose_scratch.merge(em.contents.as_slice()).is_ok() {
                    self.vr_hub.on_device_pose(&self.vr_pose_scratch);
                }
            }
            event_types::VIEW_LOCATIONS => {
                if let Ok(ev) = ViewLocationsEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_view_locations(&ev);
                }
            }
            event_types::CONTROLLER_BUTTON => {
                if let Ok(ev) = ControllerButtonEvent::decode(em.contents.as_slice()) {
                    if self.tracking_focus() { self.vr_hub.on_controller_button(&ev); }
                    // Outside VR and PCH, thumbsticks scroll the streamed desktop.
                    self.dispatch_desktop_controller(&ev, true);
                }
            }
            event_types::CONTROLLER_STATE => {
                if let Ok(ev) = ControllerStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_controller_state(&ev);
                }
            }
            event_types::FOV_CHANGED => {
                if let Ok(ev) = FovChangedEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_fov_changed(&ev);
                }
            }
            event_types::IPD_CHANGED => {
                if let Ok(ev) = IpdChangedEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_ipd_changed(&ev);
                }
            }
            event_types::DEVICE_BATTERY_VOLUMES => {
                if let Ok(ev) = DeviceBatteryVolumesEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_battery_volumes(&ev);
                }
            }
            event_types::FACIAL_SIMULATION_DATA => {
                if let Ok(ev) = FacialSimulationDataEvent::decode(em.contents.as_slice()) {
                    if self.hmd_supports_face_tracking() { self.vr_hub.on_face_tracking(&ev); }
                }
            }
            event_types::EYE_TRACKING_DATA => {
                if self.hmd_supports_eye_tracking()
                    && let Ok(ev) = EyeTrackingDataEvent::decode(em.contents.as_slice())
                {
                    self.vr_hub.on_eye_tracking(&ev);
                }
            }
            event_types::HAND_TRACKING_DATA => {
                if let Ok(ev) = HandJointLocationsEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_hand_tracking(&ev);
                }
            }
            event_types::BODY_JOINT_LOCATIONS => {
                if let Ok(ev) = BodyJointLocationsEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_body_tracking(&ev);
                }
            }
            event_types::UPDATE_BODY_TRACKER_STATE => {
                if let Ok(ev) = UpdateBodyTrackerStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_body_tracker_state(&ev);
                }
            }
            event_types::UPDATE_BODY_TRACKING_STATE => {
                if let Ok(ev) = UpdateBodyTrackingStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_body_tracking_state(&ev);
                }
            }
            event_types::DEVICE_TRACKING_ORIGIN => {
                if let Ok(ev) = DeviceTrackingOriginEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_tracking_origin(&ev);
                }
            }
            event_types::UPDATE_LOCAL_SPACE_HEIGHT => {
                if let Ok(ev) = UpdateLocalSpaceHeightEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_local_space_height(&ev);
                }
            }
            event_types::DEVICE_POSE_ADJUSTMENT => {
                if let Ok(ev) = DevicePoseAdjustmentEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_device_pose_adjustment(&ev);
                }
            }
            other => {
                trace!(event_type = %other, "{}", crate::i18n::tr("VR EventStream event", "VR EventStream 事件"));
            }
        }
    }

    fn desktop_plan(&self, requested: &[DisplayStreamingParam]) -> anyhow::Result<(Rates, Rates)> {
        anyhow::ensure!(self.pending_desktop.is_none(), "Desktop channel negotiation in progress");
        let visible = self.displays_for_hmd(&self.displays);
        let mut demands = self.desktop_demands.clone();
        let mut seen = std::collections::HashSet::new();
        for p in requested {
            anyhow::ensure!(seen.insert(&p.display_id), "Duplicate desktop stream ID: {}", p.display_id);
            let display = visible.iter().find(|d| d.connected && d.display_id == p.display_id);
            let synthetic = self.displays.is_empty() && p.display_id == "1"
                && self.cfg.capture_source == crate::media::encoder::CaptureSource::TestPattern;
            anyhow::ensure!(display.is_some() || synthetic, "Unavailable desktop output {}", p.display_id);
            let host = self.cfg.display_target_kbps(display);
            // USB keeps the lower headset/link ceiling. A TCP request cannot
            // silently replace a configured per-output target or its default.
            let demand = if self.sender.is_usb() {
                desktop_target_kbps(host, p.bitrate_kbps, true, false, false).min(host)
            } else if desktop_peer_limits_enabled() {
                desktop_peer_bitrate(host, p.bitrate_kbps)
            } else { host };
            demands.insert(p.display_id.clone(), demand);
        }
        let rates = budget::allocate(demands.clone(), self.cfg.desktop_cap_kbps())?;
        for (id, &rate) in &rates {
            let Some(active) = self.active_desktop.get(id) else { continue; };
            let vs = self.desktop_video_streams.get(id).ok_or_else(|| anyhow::anyhow!("Missing active output {id}"))?;
            if vs.video_codec_config.as_ref().is_some_and(|c| c.bitrate_kbps == rate as i32) { continue; }
            anyhow::ensure!(active.desktop_encoder.is_some() && vs.video_codec_config.is_some()
                && vs.connection_config.as_ref().is_some_and(|c| c.channel as u8 != 0)
                && self.video_tx_channels.contains_key(&vs.stream_id)
                && self.adaptive_resolutions.contains_key(id), "Cannot rebalance output {id}");
        }
        Ok((demands, rates))
    }

    fn apply_desktop_rates(&mut self, rates: &Rates) -> anyhow::Result<()> {
        let mut changes = Vec::new();
        for (id, &rate) in rates {
            if !self.active_desktop.contains_key(id) { continue; }
            let vs = self.desktop_video_streams.get(id).ok_or_else(|| anyhow::anyhow!("Missing stream for {id}"))?;
            let vcc = vs.video_codec_config.as_ref().ok_or_else(|| anyhow::anyhow!("missing codec for {id}"))?;
            if vcc.bitrate_kbps == rate as i32 { continue; }
            // Use the unpadded content dimensions, not HEVC coded width.
            let size = self.adaptive_resolutions.get(id).ok_or_else(|| anyhow::anyhow!("missing geometry for {id}"))?.current;
            changes.push((rate as i32 > vcc.bitrate_kbps, id, size, vcc.fps as u32, rate));
        }
        // Complete all decreases before committing any increases. Each new
        // worker is gated on actual termination of retired capture tasks.
        changes.sort_unstable();
        for (_, id, (w, h), fps, rate) in changes {
            anyhow::ensure!(self.restart_active_desktop_stream(id, w, h, fps, rate).is_some(),
                "Cannot reconfigure desktop output {id}");
        }
        Ok(())
    }

    fn reconcile_desktop_outputs(&mut self, displays: &[DisplayInfo]) {
        if self.displays == displays { return; }
        let removed: Vec<_> = self.displays.iter().filter(|old| {
            !displays.iter().any(|new| new.connected && new.display_id == old.display_id
                && budget::output_key(old) == budget::output_key(new))
        }).map(|d| d.display_id.clone()).collect();
        self.stop_desktop_video_only(Some(&removed));
    }

    async fn answer_desktop_start(&mut self, start: DeferredStart) -> anyhow::Result<()> {
        let DeferredStart { req, reply_req_id, channel } = start;
        let (result, applied) = match self.start_desktop_streaming(&req.streaming_params).await {
            Ok(applied) => (ok_result(), applied),
            Err(e) => {
                warn!(error = %e, "Desktop Start rejected");
                push_runtime_log(&self.status, format!("Desktop stream request failed: {e}"));
                self.release_idle_desktop();
                (err_result(-1, e.to_string()), Vec::new())
            }
        };
        let resp = StartDisplayStreamingResponse {
            request_id: req.request_id,
            result,
            streaming_params: applied,
        };
        self.reply_event(
            reply_req_id,
            channel,
            event_types::START_DISPLAY_STREAMING_RESP,
            &resp,
        )
        .await?;
        Ok(())
    }

    async fn start_desktop_streaming(
        &mut self,
        requested: &[DisplayStreamingParam],
    ) -> anyhow::Result<Vec<DisplayStreamingParam>> {
        self.start_desktop_with_plan(requested, None).await
    }

    async fn start_desktop_with_plan(
        &mut self,
        requested: &[DisplayStreamingParam],
        plan: Option<(Rates, Rates)>,
    ) -> anyhow::Result<Vec<DisplayStreamingParam>> {
        let mut owned_channels = Vec::new();
        let mut applied_params = Vec::new();
        let mut new_video_streams: Vec<(String, VideoStream)> = Vec::new();

        let mut pending_videos: Vec<PendingDesktopStream> = Vec::new();

        // On Wayland, trigger physical monitor ScreenCast portal in the background if not already
        // pre-warmed at server startup. NEVER await the user's KDE dialog inside PeerSession::run(),
        // or KeepAliveReq replies will stall and the headset will drop the TCP link!
        let use_wayland_portal = crate::desktop::capture::needs_physical_portal(
            self.cfg.capture_source,
            self.cfg.encoder_backend,
        ) || self.displays.iter().any(|d| {
            d.display_type
                == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical as i32
                && {
                    let (backend, _) = self.resolve_display_encoder(Some(&d.display_name));
                    crate::desktop::capture::needs_physical_portal(
                        self.cfg.capture_source,
                        backend,
                    )
                }
        });
        if use_wayland_portal {
            self.vdisp_mgr
                .ensure_physical_monitors_bg(self.displays.clone());
        }

        let params: Vec<DisplayStreamingParam> = if requested.is_empty() {
            vec![DisplayStreamingParam {
                display_id: self.displays_for_hmd(&self.displays)
                    .iter().find(|d| d.connected)
                    .map(|d| d.display_id.clone())
                    .unwrap_or_else(|| "1".to_string()),
                resolution: Some(Resolution {
                    width: 1920.0,
                    height: 1080.0,
                    scale: 1.0,
                }),
                frame_rate: self.cfg.desktop_fps as i32,
                bitrate_kbps: self.cfg.desktop_bitrate_kbps as i32,
                reason: ok_result(),
                capture_resolution: None,
                rotation_clockwise_degree: 0,
            }]
        } else {
            requested.to_vec()
        };

        let conn_type = self.connection_type() as i32;

        // Stage replacement channels without touching old streams. A rejected
        // budget, failed channel reservation or failed RPC leaves them intact.
        let (demands, rates) = match plan {
            Some(plan) => plan,
            None => self.desktop_plan(&params)?,
        };

        let total_desktop_displays = rates.len();

        for p in &params {
            let vch = match self.alloc_channel() {
                Ok(ch) => ch,
                Err(e) => {
                    for ch in owned_channels {
                        self.channel_roles.remove(&ch);
                    }
                    return Err(e);
                }
            };
            owned_channels.push(vch);
            let (kf_tx, kf_rx) = mpsc::channel(1);
            self.channel_roles.insert(
                vch,
                ChannelRole::VideoKeyframeFeedback {
                    keyframe_tx: kf_tx.clone(),
                },
            );

            let physical_name = self.physical_display_name(&p.display_id);
            let (enc_backend, enc_device) = self.resolve_display_encoder(physical_name.as_deref());
            info!(
                display = %p.display_id,
                output = ?physical_name,
                routing = ?self.cfg.encoder_routing,
                ?enc_backend,
                ?enc_device,
                "{}",
                crate::i18n::tr("Resolved desktop stream encoder", "已解析桌面视频流编码器")
            );
            let (width, height, fps, bitrate, mut ap) = self
                .resolve_desktop_stream_params(
                    p,
                    total_desktop_displays,
                    rates[&p.display_id],
                    enc_backend,
                    enc_device.as_deref(),
                )
                .await;

            let desktop_codec = self.desktop_video_codec_for(enc_backend);
            if desktop_codec != self.cfg.codec {
                info!(
                    display = %p.display_id,
                    requested_codec = ?self.cfg.codec,
                    selected_codec = ?desktop_codec,
                    "{}",
                    crate::i18n::tr("downgrading desktop stream from HEVC to H.264 on Intel-only VA-API to avoid B-slice-only hevc_vaapi", "在纯 Intel VA-API 上将桌面流从 HEVC 降级为 H.264，以避免仅支持 B 帧的 hevc_vaapi")
                );
            }
            let geometry = self.desktop_stream_geometry_for(width, enc_backend, enc_device.as_deref());
            let pad_right = geometry.pad_right;
            let stream_width = geometry.coded_width;
            if let Some(res) = ap.resolution.as_mut() {
                res.width = geometry.render_width as f32;
            }
            debug!(display = %p.display_id, content_width = width, coded_width = stream_width,
                render_width = geometry.render_width, height, input_pad = geometry.input_pad,
                "{}", crate::i18n::tr("desktop stream geometry negotiated", "桌面串流几何尺寸协商完成"));

            let stream_id = Uuid::new_v4().to_string().into_bytes();
            let vs = VideoStream {
                stream_id: stream_id.clone(),
                description: p.display_id.as_bytes().to_vec(),
                video_codec_config: Some(self.cfg.protocol_profile(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())).wire_video_codec_config(VideoCodecConfig {
                    video_codec_type: desktop_codec as i32,
                    width: stream_width as i32,
                    height: height as i32,
                    bitrate_kbps: bitrate as i32,
                    fps: fps as i32,
                    slice_enabled: false,
                    gop: fps,
                    bit_depth: if !self.uses_legacy_protocol()
                        && desktop_codec == VideoCodecType::KH265
                        && (crate::desktop::capture::hdr_test_mode()
                            || self.desktop_qsv_10bit_for(enc_backend))
                    {
                        VideoBitDepth::K10Bit as i32
                    } else {
                        VideoBitDepth::K8Bit as i32
                    },
                })),
                connection_config: Some(ConnectionConfig {
                    connection_type: conn_type,
                    addr: Vec::new(),
                    port: 0,
                    direction: Direction::KSend as i32,
                    channel: vch as u32,
                }),
                package_config: Some(PackageConfig {
                    packet_type: self.cfg.headset_package_type(
                        self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
                    ) as i32,
                    rtp_param: None,
                }),
                render_width: geometry.render_width as i32,
                render_height: height as i32,
                effective_width: stream_width as i32,
                effective_height: height as i32,
                alpha_extension: false,
                depth_layout_mode: 0,
                alpha_transmission_mode: 0,
            };
            new_video_streams.push((p.display_id.clone(), vs));

            let enc_cfg = self.desktop_encoder_config_for(
                width,
                height,
                fps,
                bitrate,
                enc_backend,
                enc_device,
            );
            pending_videos.push(PendingDesktopStream {
                display_id: p.display_id.clone(),
                stream_id,
                vch,
                // Wait for HMD SetStreamingSessionParamResponse to bind remote_ch (prevents
                // spraying video onto colliding local channel IDs like 2/6/7 before ACK).
                tx_ch: Arc::new(AtomicU8::new(0)),
                kf_tx,
                enc_cfg,
                pad_right,
                input_pad: geometry.input_pad,
                kf_rx,
            });

            applied_params.push(ap);
        }

        // Reuse existing audio streams if already active (multi-display StartDisplayStreamingRequest!)
        let (pending_audio, audio_streams_for_param) = if !self.active_audio_streams.is_empty() {
            (None, self.active_audio_streams.clone())
        } else {
            let a = match self.prepare_audio_streams() {
                Ok(a) => a,
                Err(e) => {
                    for ch in owned_channels {
                        self.channel_roles.remove(&ch);
                    }
                    return Err(e);
                }
            };
            let streams = a.streams.clone();
            (Some(a), streams)
        };

        // Allocate (or reuse) desktop EventStream — PICO headsets require `event_streams.len() == 1`
        let (desktop_event_stream, newly_allocated_dev_ch) =
            if let Some(es) = self.desktop_event_stream.clone() {
                (es, None)
            } else {
                let ch = match self.alloc_channel() {
                    Ok(c) => c,
                    Err(e) => {
                        for c in owned_channels {
                            self.channel_roles.remove(&c);
                        }
                        if let Some(pa) = &pending_audio {
                            self.rollback_pending_audio(pa);
                        }
                        return Err(e);
                    }
                };
                self.channel_roles.insert(ch, ChannelRole::VrEventStream);

                let es = EventStream {
                    stream_id: Uuid::new_v4().to_string().into_bytes(),
                    connection_config: Some(ConnectionConfig {
                        connection_type: conn_type,
                        addr: Vec::new(),
                        port: 0,
                        direction: Direction::KSendAndReceive as i32,
                        channel: ch as u32,
                    }),
                };
                (es, Some(ch))
            };

        let session_id = self.desktop_session_id.clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string().into_bytes());

        // Build complete active desktop VideoStream list (existing + newly requested displays)
        let mut all_video_streams = Vec::new();
        for (id, vs) in &self.desktop_video_streams {
            if params.iter().any(|p| p.display_id == *id) { continue; }
            let mut vs = vs.clone();
            if let (Some(vcc), Some(&rate)) = (&mut vs.video_codec_config, rates.get(id)) {
                vcc.bitrate_kbps = rate as i32;
            }
            all_video_streams.push(vs);
        }
        for (_, vs) in &new_video_streams {
            all_video_streams.push(vs.clone());
        }
        sort_video_streams_by_display(&mut all_video_streams);

        let session_param = SessionParam {
            session_id,
            description: b"desktop".to_vec(),
            connection_type: conn_type,
            audio_streams: audio_streams_for_param,
            video_streams: all_video_streams,
            event_streams: vec![desktop_event_stream.clone()],
            // Local ABR uses the existing TCP transport; no companion UDP probe.
            udp_probe: None,
        };

        let set_req = SetStreamingSessionParamRequest {
            request_id: Uuid::new_v4().to_string().into_bytes(),
            content_type: StreamingContentType::KStreamingContentDesktop as i32,
            session_param: Some(session_param),
            config_json: self
                .cfg
                .connection_config_json_for(self.dp_announced, self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()))
                .into_bytes(),
            audio_config: Vec::new(),
        };
        if let Err(e) = self
            .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
            .await
        {
            for ch in owned_channels {
                self.channel_roles.remove(&ch);
            }
            if let Some(dev_ch) = newly_allocated_dev_ch {
                self.channel_roles.remove(&dev_ch);
                self.desktop_event_channel = None;
            }
            if let Some(pa) = &pending_audio {
                self.rollback_pending_audio(pa);
            }
            return Err(e);
        }

        // The Start/Change reply acknowledges negotiation, not channel binding.
        // Keep serving the previous streams until the matching switch ACK.
        self.pending_desktop = Some(PendingDesktop {
            queued: Default::default(),
            request_id: set_req.request_id,
            proposal: set_req.session_param.unwrap(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(10),
            demands, rates, streams: new_video_streams, videos: pending_videos,
            audio: pending_audio, event_ch: newly_allocated_dev_ch, changes: Vec::new(),
        });
        Ok(applied_params)
    }

    fn desktop_worker_failed(&mut self, stopped: watch::Receiver<bool>) {
        // A completion can race with a replacement for the very same display.
        let Some(id) = self.active_desktop.iter().find_map(|(id, group)| {
            group.stop_tx.subscribe().same_channel(&stopped).then(|| id.clone())
        }) else { return; };
        push_runtime_log(&self.status, format!("Desktop capture exited for {id}; releasing budget"));
        self.stop_desktop_video_only(Some(&[id]));
        self.release_idle_desktop();
    }

    fn cancel_desktop_plan(&mut self, reason: &str) {
        let Some(plan) = self.pending_desktop.take() else { return; };
        warn!(reason, queued = plan.queued.len(), "Desktop negotiation cancelled");
        for start in plan.queued {
            let em = make_event_message(event_types::START_DISPLAY_STREAMING_RESP, &StartDisplayStreamingResponse {
                request_id: start.req.request_id,
                result: err_result(-1, reason.to_owned()),
                streaming_params: Vec::new(),
            });
            let (ch, bytes) = match start.reply_req_id {
                Some(id) => (start.channel, encode_response_proto(id, 0, &em)),
                None => (self.remote_switch_channel.unwrap_or(start.channel), Bytes::from(em.encode_to_vec())),
            };
            let _ = self.sender.try_send_ctrl(ch, bytes);
        }
        for video in plan.videos { self.channel_roles.remove(&video.vch); }
        if let Some(ch) = plan.event_ch { self.channel_roles.remove(&ch); }
        if let Some(audio) = plan.audio { self.rollback_pending_audio(&audio); }
        push_runtime_log(&self.status, reason);
        self.release_idle_desktop();
    }

    async fn accept_desktop_ack(&mut self, resp: &SetStreamingSessionParamResponse) -> anyhow::Result<()> {
        let Some(plan) = &self.pending_desktop else { return Ok(()); };
        let compact = plan.compact_ack(self, resp);
        debug!(compact, request_match = resp.request_id == plan.request_id,
            session_match = resp.session_param.as_ref().is_some_and(|sp| sp.session_id == plan.proposal.session_id),
            version = self.cfg.reported_app_version(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())),
            usb = self.sender.is_usb(), expected_videos = plan.videos.len(),
            missing_videos = ?resp.session_param.as_ref().map(|sp| plan.missing_videos(sp)),
            video_routes = ?resp.session_param.as_ref().map(|sp| sp.video_streams.iter()
                .filter_map(|v| v.connection_config.as_ref().map(|c| (c.channel, c.direction))).collect::<Vec<_>>()),
            audio_routes = ?resp.session_param.as_ref().map(|sp| sp.audio_streams.iter()
                .filter_map(|v| v.connection_config.as_ref().map(|c| (c.channel, c.direction))).collect::<Vec<_>>()),
            event_routes = ?resp.session_param.as_ref().map(|sp| sp.event_streams.iter()
                .filter_map(|v| v.connection_config.as_ref().map(|c| (c.channel, c.direction))).collect::<Vec<_>>()),
            queued = plan.queued.len(), "Desktop Set reply correlation");
        if !compact && resp.request_id != plan.request_id {
            warn!("Ignoring unrelated desktop Set reply");
            return Ok(());
        }
        if !compact && resp.content_type == StreamingContentType::KStreamingContentUndef as i32 {
            warn!(
                content_type = resp.content_type,
                result = ?resp.result,
                request_match = resp.request_id == plan.request_id,
                session_match = resp.session_param.as_ref().is_some_and(|sp| sp.session_id == plan.proposal.session_id),
                usb = self.sender.is_usb(),
                description = ?resp.session_param.as_ref().map(|sp| String::from_utf8_lossy(&sp.description).into_owned()),
                "Rejected desktop Set reply details"
            );
            self.cancel_desktop_plan("Unrecognized or rejected desktop Set reply");
            return Ok(());
        }
        let channels = match plan.channels(self, resp, self.cfg.uses_experimental_1067_extension(
            self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
        )) {
            Ok(channels) => channels,
            Err(e) => {
                self.cancel_desktop_plan(&format!("Desktop negotiation rejected: {e}"));
                return Ok(());
            }
        };
        // Existing streams keep their remote channel throughout negotiation.
        // Reject a remap instead of letting a still-running producer target a
        // newly assigned screen, even for one frame.
        for (sid, &ch) in &channels {
            if let Some((tx, _)) = self.video_tx_channels.get(sid)
                && tx.load(Ordering::Relaxed) != ch
            {
                self.cancel_desktop_plan("Unexpected desktop channel reassignment");
                return Ok(());
            }
        }
        let mut plan = self.pending_desktop.take().unwrap();
        let mut queued = std::mem::take(&mut plan.queued);
        for video in &plan.videos {
            video.tx_ch.store(channels[&video.stream_id], Ordering::Relaxed);
        }
        self.commit_desktop(plan).await?;
        let sp = resp.session_param.as_ref().unwrap();
        for audio in &sp.audio_streams { self.bind_speaker_channel(audio); }
        if let Some(event) = sp.event_streams.first().and_then(|e| e.connection_config.as_ref()) {
            self.remote_event_channel = Some(event.channel as u8);
        }
        while let Some(start) = queued.pop_front() {
            self.answer_desktop_start(start).await?;
            if let Some(next) = &mut self.pending_desktop {
                next.queued = queued;
                break;
            }
        }
        Ok(())
    }

    async fn commit_desktop(&mut self, plan: PendingDesktop) -> anyhow::Result<()> {
        let PendingDesktop { proposal, demands, rates, streams: new_video_streams,
            videos: pending_videos, audio: pending_audio, event_ch, changes, .. } = plan;
        self.desktop_session_id = Some(proposal.session_id);
        self.desktop_event_stream = proposal.event_streams.into_iter().next();
        if let Some(ch) = event_ch { self.desktop_event_channel = Some(ch); }
        if self.active_desktop.is_empty() { self.open_desktop_input(); }
        for p in &pending_videos {
            if let Some(prev) = self.active_desktop.remove(&p.display_id) {
                prev.stop_desktop();
                for ch in prev.channels { self.channel_roles.remove(&ch); }
            }
            if let Some(old) = self.desktop_video_streams.remove(&p.display_id) {
                if let Some((ch, _)) = self.video_tx_channels.remove(&old.stream_id) {
                    self.sender.clear_desktop_channel(ch.swap(0, Ordering::Relaxed));
                }
            }
        }
        self.apply_desktop_rates(&rates)?;
        for (id, width, height, fps) in changes {
            self.adaptive_resolutions.insert(id.clone(),
                crate::desktop::dynamic_resolution::AdaptiveResolution::new((width,height),Instant::now()));
            self.restart_active_desktop_stream(&id, width, height, fps, rates[&id]);
        }
        self.desktop_demands = demands;
        for (disp_id, vs) in new_video_streams {
            self.desktop_video_streams.insert(disp_id, vs);
        }

        // Spawn video & audio pipelines after SetStreamingSessionParamRequest succeeds
        for pv in pending_videos {
            self.adaptive_resolutions.insert(pv.display_id.clone(), crate::desktop::dynamic_resolution::AdaptiveResolution::new((pv.enc_cfg.width,pv.enc_cfg.height),Instant::now()));
            self.input.set_display_stream_x_scale(
                &pv.display_id,
                pv.enc_cfg.width,
                pv.input_pad,
            );
            self.video_tx_channels
                .insert(pv.stream_id, (Arc::clone(&pv.tx_ch), pv.kf_tx));
            let (d_stop_tx, d_stop_rx) = watch::channel(false);
            let package = self.cfg.media_package(
                self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
            );
            let encoder = crate::transport::tcp::DesktopEncoderObservation::new(package);
            let physical = self.physical_display_name(&pv.display_id);
            let display_id = pv.display_id.clone();
            let source = self.cfg.capture_source;
            let manager = self.vdisp_mgr.clone();
            let sender = self.sender.observing_desktop_encoder(encoder.clone());
            self.desktop_workers.launch(d_stop_rx.clone(), move || spawn_desktop_video_streamer(
                display_id, physical, pv.tx_ch, package, source, manager,
                pv.enc_cfg, pv.pad_right, sender, pv.kf_rx, d_stop_rx,
            ));
            if let Some(prev) = self.active_desktop.insert(
                pv.display_id,
                ActiveStreamGroup {
                    desktop_encoder: Some(encoder),
                    stop_tx: d_stop_tx,
                    channels: vec![pv.vch],
                },
            ) {
                prev.stop_desktop();
                for ch in prev.channels {
                    self.channel_roles.remove(&ch);
                }
            }
        }
        if let Some(pa) = pending_audio {
            self.activate_pending_audio(pa);
        }

        self.sync_stream_activity();
        let _ = self
            .send_mouse_cursor_style(MouseCursorStyle::KMouseCursorStyleDefault)
            .await;
        self.app_connected = true;
        self.update_connected_status();
        push_runtime_log(&self.status, "Desktop streaming started");
        Ok(())
    }

    fn adapt_desktop_resolution(&mut self) {
        use crate::desktop::dynamic_resolution::{Pressure, ladder, network_pressure};
        if self.pending_desktop.is_some() || !self.cfg.desktop_dynamic_resolution || !self.app_connected || self.active_vr.is_some() {
            return;
        }
        let now=Instant::now();
        let gpu=crate::desktop::nvidia_budget::latest_unique();
        let gpu_busy=gpu.as_ref().is_some_and(|g|g.desktop_budget_percent<=70);
        let gpu_healthy=gpu.as_ref().is_some_and(|g|g.desktop_budget_percent>=90
            && g.gpu_percent.is_some_and(|v|v<=75) && g.encoder_percent.is_none_or(|v|v<=70));
        let mut candidates=Vec::new();
        for (id,state) in &mut self.adaptive_resolutions {
            if !self.active_desktop.contains_key(id){continue;}
            let Some(d)=self.displays.iter().find(|d|&d.display_id==id) else{continue;};
            let phys = (d.display_type
                == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical as i32)
                .then_some(d.display_name.as_str());
            let (enc_backend, enc_device) = resolve_display_encoder_with(
                &self.cfg,
                phys,
                crate::media::gpu::nearest_display_selection,
            );
            if !separate_desktop_geometry_for(
                &self.cfg,
                self.hmd_device_info.as_ref().map(|h| h.device_name.as_str()),
                enc_backend,
                enc_device.as_deref(),
            ) {
                continue;
            }
            let Some(vs)=self.desktop_video_streams.get(id) else{continue;};
            let Some(vcc)=vs.video_codec_config.as_ref() else{continue;};
            let Some((tx,_))=self.video_tx_channels.get(&vs.stream_id) else{continue;};
            let ch=tx.load(Ordering::Relaxed);
            if ch==0 {continue;}
            let modes=ladder(d,state.baseline);
            if modes.len()<2 {continue;}
            let net = network_pressure(self.sender.video_network_feedback(&[ch]), now, 30_000);
            let pressure=if gpu_busy || net == Pressure::Busy {Pressure::Busy}
                else if gpu_healthy && (self.sender.is_usb() || net == Pressure::Healthy) {Pressure::Healthy}
                else {Pressure::Unknown};
            if let Some(next)=state.observe(&modes,pressure,now){
                let pixels=u64::from(state.current.0)*u64::from(state.current.1);
                candidates.push((id.clone(),next,vcc.fps.max(15) as u32,vcc.bitrate_kbps.max(4000) as u32,pressure==Pressure::Busy,pixels));
            }
        }
        if self.adaptive_resolution_last_change.is_some_and(|t|now.saturating_duration_since(t)<Duration::from_secs(10)){return;}
        candidates.sort_by_key(|c|(!c.4,if c.4{u64::MAX-c.5}else{c.5},c.0.clone()));
        if let Some((id,(w,h),fps,bitrate,_,_))=candidates.into_iter().next(){
            if self.restart_active_desktop_stream(&id,w,h,fps,bitrate)==Some(true){
                if let Some(state)=self.adaptive_resolutions.get_mut(&id){state.applied((w,h),now);}
                self.adaptive_resolution_last_change=Some(now);
                push_runtime_log(&self.status,format!("Adaptive desktop resolution: {id} -> {w}x{h}"));
            }
        }
    }

    fn sync_stream_activity(&mut self) {
        self.sync_audio_activity();
    }

    async fn resolve_desktop_stream_params(
        &self,
        p: &DisplayStreamingParam,
        total_desktop_displays: usize,
        bitrate: u32,
        enc_backend: EncoderBackend,
        enc_device: Option<&str>,
    ) -> (u32, u32, u32, u32, DisplayStreamingParam) {
        let display = self.displays.iter().find(|d| d.display_id == p.display_id);
        // Aspect-preserving clamp to <= 4096 (and never upscale above actual PipeWire capture
        // resolution, which wastes GPU/CPU bandwidth and adds latency with zero detail gain).
        let (req_w, req_h) = p
            .resolution
            .as_ref()
            .filter(|r| {
                r.width.is_finite() && r.height.is_finite() && r.width > 0.0 && r.height > 0.0
            })
            .map(|r| (r.width as f64, r.height as f64))
            .unwrap_or((1920.0, 1080.0));
        let (mut width, mut height) = if let Some((cw, ch)) =
            self.vdisp_mgr.pipewire_capture_size(&p.display_id).await
        {
            (cw.clamp(320, 4096) & !1, ch.clamp(240, 4096) & !1)
        } else {
            let max_dim = 4096.0_f64;
            let mut downscale = (max_dim / req_w).min(max_dim / req_h).min(1.0);
            if let Some(r) = display
                .filter(|d| {
                    d.display_type
                        == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical
                            as i32
                })
                .and_then(|d| d.current_resolution.as_ref())
                .filter(|r| {
                    r.width.is_finite() && r.height.is_finite() && r.width > 0. && r.height > 0.
                })
            {
                downscale = downscale
                    .min(f64::from(r.width) / req_w)
                    .min(f64::from(r.height) / req_h);
            }
            (
                ((req_w * downscale).round().clamp(320.0, max_dim) as u32) & !1,
                ((req_h * downscale).round().clamp(240.0, max_dim) as u32) & !1,
            )
        };
        // Portal streams can scale to coding-block boundaries. Native
        // screencopy must keep its measured extent and separate right pad.
        if self.cfg.capture_source == CaptureSource::PipeWire
            || (self.cfg.capture_source == CaptureSource::Auto
                && self.vdisp_mgr.pipewire_node_id(&p.display_id).await.is_some()
                && !crate::desktop::capture::prefer_niri_screencopy())
        {
            (width, height) = crate::media::encoder::align_stream_size(
                self.desktop_video_codec_for(enc_backend), width, height);
        }
        if self.separate_desktop_geometry_for(enc_backend, enc_device) {
            // A previously echoed coded width (e.g. 1216) is a bound, not a
            // reason to shrink the active 1200x1920 desktop or change its aspect.
            if let Some(r) = display.and_then(|d| d.current_resolution.as_ref())
                .filter(|r| r.width.is_finite() && r.height.is_finite() && r.width > 0. && r.height > 0.)
            {
                (width, height) = fit_desktop_content(req_w, req_h, r.width as u32, r.height as u32);
            }
        }
        let refresh = display.map_or(0, |d| d.refresh_rate_khz);
        let fps_limit = crate::refresh_rate::effective_desktop_fps_limit(
            self.cfg.desktop_fps,
            total_desktop_displays,
        );
        let host_fps = desktop_stream_fps(refresh, p.frame_rate, fps_limit);
        let fps = if desktop_peer_limits_enabled() {
            desktop_peer_fps(host_fps, p.frame_rate)
        } else { host_fps };
        debug!(display = %p.display_id, peer_fps = p.frame_rate, peer_kbps = p.bitrate_kbps,
            host_fps, actual_fps = fps, actual_kbps = bitrate,
            peer_limits = desktop_peer_limits_enabled(), "desktop negotiated video cadence");
        let mut ap = p.clone();
        ap.frame_rate = if p.frame_rate > 1000 {
            (fps * 1000) as i32
        } else {
            fps as i32
        };
        ap.resolution = Some(Resolution {
            width: width as f32,
            height: height as f32,
            scale: 1.0,
        });
        ap.bitrate_kbps = bitrate as i32;
        ap.reason = ok_result();
        (width, height, fps, bitrate, ap)
    }

    fn resolve_display_encoder(&self, physical_output: Option<&str>) -> (EncoderBackend, Option<String>) {
        let use_smart = std::env::var_os("PICO_SMART_GPU_ROUTING").is_none_or(|v| v != "0");
        resolve_display_encoder_with(
            &self.cfg,
            physical_output,
            move |name| {
                if use_smart {
                    crate::media::gpu::smart_desktop_selection(name)
                } else {
                    crate::media::gpu::nearest_display_selection(name)
                }
            },
        )
    }

    fn resolve_vr_encoder(&self) -> (EncoderBackend, Option<String>) {
        if let Some(sel) = &self.cfg.vr_encoder {
            return normalize_selection(sel);
        }
        if self.cfg.encoder_routing == EncoderRouting::Nearest {
            return (EncoderBackend::Auto, None);
        }
        (self.cfg.encoder_backend, self.cfg.encoder_gpu.clone())
    }

    fn separate_desktop_geometry_for(&self, backend: EncoderBackend, device: Option<&str>) -> bool {
        separate_desktop_geometry_for(
            &self.cfg,
            self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
            backend,
            device,
        )
    }

    fn desktop_stream_geometry_for(
        &self,
        width: u32,
        backend: EncoderBackend,
        device: Option<&str>,
    ) -> DesktopStreamGeometry {
        DesktopStreamGeometry::new(
            width,
            nvenc_hevc_pad_right(width, self.desktop_video_codec_for(backend), backend),
            self.separate_desktop_geometry_for(backend, device),
            desktop_coded_input(std::env::var_os("PICO_DESKTOP_CODED_INPUT").as_deref()),
        )
    }

    fn desktop_video_codec_for(&self, backend: EncoderBackend) -> VideoCodecType {
        desktop_video_codec_for(
            &self.cfg,
            self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
            backend,
        )
    }

    fn desktop_qsv_10bit_for(&self, backend: EncoderBackend) -> bool {
        self.cfg.qsv_color.ten_bit(
            backend,
            self.desktop_video_codec_for(backend),
            !self.uses_legacy_protocol(),
        ) && matches!(self.cfg.capture_source, CaptureSource::Auto | CaptureSource::Screencopy)
    }

    #[cfg(test)]
    fn desktop_qsv_10bit(&self) -> bool {
        let (backend, _) = self.resolve_display_encoder(None);
        self.desktop_qsv_10bit_for(backend)
    }

    fn desktop_encoder_config_for(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        backend: EncoderBackend,
        device: Option<String>,
    ) -> VideoEncoderConfig {
        VideoEncoderConfig {
            width,
            height,
            fps,
            bitrate_kbps,
            codec: self.desktop_video_codec_for(backend),
            backend,
            device,
            gop: fps,
            bit_depth_10: self.desktop_qsv_10bit_for(backend),
            nvenc_vulkan_fallback: self.cfg.nvenc_vulkan_fallback,
            qsv_low_power: self.cfg.qsv_low_power,
            qsv_color: self.cfg.qsv_color,
        }
    }

    #[cfg(test)]
    fn desktop_encoder_config(
        &self,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> VideoEncoderConfig {
        let (backend, device) = self.resolve_display_encoder(None);
        self.desktop_encoder_config_for(width, height, fps, bitrate_kbps, backend, device)
    }

    fn physical_display_name(&self, display_id: &str) -> Option<String> {
        self.displays
            .iter()
            .find(|d| {
                d.display_id == display_id
                    && d.display_type
                        == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical
                            as i32
            })
            .map(|d| d.display_name.clone())
    }

    fn restart_active_desktop_stream(
        &mut self,
        display_id: &str,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Option<bool> {
        let (stream_id, vch, cur_w, cur_h, cur_fps, cur_bitrate, cur_render_w, existing_tx_ch) = self
            .desktop_video_streams
            .get(display_id)
            .and_then(|vs| {
                let vch = vs
                    .connection_config
                    .as_ref()
                    .map(|c| c.channel as u8)
                    .filter(|&c| c > 0)?;
                let codec_cfg = vs.video_codec_config.as_ref()?;
                let (tx_ch, _) = self.video_tx_channels.get(&vs.stream_id)?;
                if !self.active_desktop.contains_key(display_id) {
                    return None;
                }
                Some((
                    vs.stream_id.clone(),
                    vch,
                    codec_cfg.width,
                    codec_cfg.height,
                    codec_cfg.fps,
                    codec_cfg.bitrate_kbps,
                    vs.render_width,
                    Arc::clone(tx_ch),
                ))
            })?;

        let physical_name = self.physical_display_name(display_id);
        let (enc_backend, enc_device) = self.resolve_display_encoder(physical_name.as_deref());
        let geometry = self.desktop_stream_geometry_for(width, enc_backend, enc_device.as_deref());
        let pad_right = geometry.pad_right;
        let stream_width = geometry.coded_width;

        let unchanged = cur_w == stream_width as i32
            && cur_render_w == geometry.render_width as i32
            && cur_h == height as i32
            && cur_fps == fps as i32
            && cur_bitrate == bitrate as i32;
        if unchanged {
            self.input.set_display_stream_x_scale(display_id, width, geometry.input_pad);
            return Some(false);
        }

        // Silence the old capture task BEFORE spawning the replacement so stale packets
        // cannot race onto the preserved HMD remote channel during teardown.
        let active = self.active_desktop.get(display_id)?.desktop_encoder.as_ref()?;
        let current_remote_ch = existing_tx_ch.swap(0, Ordering::Relaxed);
        let encoder = self.sender.restart_desktop_encoder(active, current_remote_ch);
        // Do not attribute a sampling interval spanning an encoder reconfiguration to its new mode.
        self.video_sample = None;
        let new_tx_ch = Arc::new(AtomicU8::new(current_remote_ch));

        let profile = self.cfg.protocol_profile(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()));
        if let Some(vs) = self.desktop_video_streams.get_mut(display_id) {
            if let Some(vcc) = vs.video_codec_config.as_mut() {
                vcc.width = stream_width as i32;
                vcc.height = height as i32;
                vcc.bitrate_kbps = bitrate as i32;
                vcc.fps = fps as i32;
                vcc.gop = fps;
                *vcc = profile.wire_video_codec_config(vcc.clone());
            }
            vs.render_width = geometry.render_width as i32;
            vs.render_height = height as i32;
            vs.effective_width = stream_width as i32;
            vs.effective_height = height as i32;
        }

        let (kf_tx, kf_rx) = mpsc::channel(1);
        let (d_stop_tx, d_stop_rx) = watch::channel(false);
        self.channel_roles.insert(
            vch,
            ChannelRole::VideoKeyframeFeedback {
                keyframe_tx: kf_tx.clone(),
            },
        );
        self.video_tx_channels
            .insert(stream_id.clone(), (Arc::clone(&new_tx_ch), kf_tx));
        if let Some(prev) = self.active_desktop.insert(
            display_id.to_string(),
            ActiveStreamGroup {
                desktop_encoder: Some(encoder.clone()),
                stop_tx: d_stop_tx,
                channels: vec![vch],
            },
        ) {
            let _ = prev.stop_tx.send(true);
        }

        info!(
            display_id = %display_id,
            stream_id = %String::from_utf8_lossy(&stream_id),
            remote_ch = current_remote_ch,
            width,
            height,
            fps,
            bitrate,
            "{}",
            crate::i18n::tr("updating active desktop stream in-place (preserving stream_id)", "正在原地更新活动桌面流（保留 stream_id）")
        );
        let enc_cfg = self.desktop_encoder_config_for(
            width,
            height,
            fps,
            bitrate,
            enc_backend,
            enc_device,
        );
        self.input
            .set_display_stream_x_scale(display_id, width, geometry.input_pad);
        let display_id = display_id.to_string();
        let package = self.cfg.media_package(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()));
        let source = self.cfg.capture_source;
        let manager = self.vdisp_mgr.clone();
        let sender = self.sender.observing_desktop_encoder(encoder);
        self.desktop_workers.launch(d_stop_rx.clone(), move || spawn_desktop_video_streamer(
            display_id, physical_name, new_tx_ch, package, source, manager,
            enc_cfg, pad_right, sender, kf_rx, d_stop_rx,
        ));
        Some(true)
    }

    async fn handle_set_display_resolution(
        &mut self,
        req: SetDisplayResolutionRequest,
    ) -> SetDisplayResolutionResponse {
        self.handle_set_display_mode(req, None).await
    }

    async fn handle_set_display_mode(&mut self, req: SetDisplayResolutionRequest, requested_fps: Option<u32>) -> SetDisplayResolutionResponse {
        self.cancel_desktop_plan("Desktop topology or mode changed");
        let Some(r) = req.resolution.filter(|r| {
            r.width.is_finite()
                && r.height.is_finite()
                && r.width >= 320.0
                && r.height >= 240.0
                && r.width <= 4096.0
                && r.height <= 4096.0
        }) else {
            return SetDisplayResolutionResponse {
                request_id: req.request_id,
                result: err_result(-1, "invalid display resolution"),
                display_id: req.display_id,
                resolution: req.resolution,
            };
        };

        let target_w = ((r.width.round() as u32).clamp(320, 4096)) & !1;
        let target_h = ((r.height.round() as u32).clamp(240, 4096)) & !1;
        let target_scale = if r.scale.is_finite() && r.scale > 0.0 {
            r.scale
        } else {
            1.0
        };

        let is_virtual = self.vdisp_mgr.is_virtual_display(&req.display_id).await;
        let resize_res: anyhow::Result<Option<DisplayInfo>> = if is_virtual {
            self.vdisp_mgr
                .resize_virtual_display_mode(&req.display_id, target_w, target_h, requested_fps)
                .await
                .map(Some)
        } else if let Some(d) = self.displays.iter().find(|d| d.display_id == req.display_id) {
            let output_name = d.display_name.clone();
            let fps = (d.refresh_rate_khz.max(60_000) / 1000) as u32;
            match tokio::task::spawn_blocking(move || {
                crate::desktop::display::set_os_display_resolution(
                    &output_name,
                    target_w,
                    target_h,
                    fps,
                )
            })
            .await
            {
                Ok(Ok(())) => Ok(None),
                Ok(Err(e)) => Err(e),
                Err(e) => Err(anyhow::anyhow!("display resize task panicked: {e}")),
            }
        } else {
            Err(anyhow::anyhow!("unknown display_id: {}", req.display_id))
        };

        if let Err(e) = resize_res {
            warn!(
                display_id = %req.display_id,
                width = target_w,
                height = target_h,
                err = %format!("{e:#}"),
                "{}",
                crate::i18n::tr("SetDisplayResolutionRequest failed", "SetDisplayResolutionRequest 执行失败")
            );
            return SetDisplayResolutionResponse {
                request_id: req.request_id,
                result: err_result(-1, format!("{e:#}")),
                display_id: req.display_id,
                resolution: req.resolution,
            };
        }

        let applied_res = Resolution {
            width: target_w as f32,
            height: target_h as f32,
            scale: target_scale,
        };

        // Re-query OS display geometry so adjacent displays' origins stay accurate after resize.
        let latest_os = tokio::task::spawn_blocking(detect_displays)
            .await
            .unwrap_or_default();
        for d in &mut self.displays {
            if let Some(os_d) = latest_os.iter().find(|o| o.display_name == d.display_name) {
                d.origin_x = os_d.origin_x;
                d.origin_y = os_d.origin_y;
            }
            if d.display_id == req.display_id {
                d.current_resolution = Some(applied_res);
                if let Ok(Some(vinfo)) = &resize_res {
                    d.resolution_list = vinfo.resolution_list.clone();
                    d.refresh_rate_khz = vinfo.refresh_rate_khz;
                    d.current_resolution = vinfo.current_resolution;
                } else if !d.resolution_list.iter().any(|m| {
                    (m.width - applied_res.width).abs() < 1.0
                        && (m.height - applied_res.height).abs() < 1.0
                }) {
                    d.resolution_list.insert(0, applied_res);
                }
            }
        }
        self.sync_displays_to_runtime();

        let layout_ev = UpdateDisplayLayoutEvent {
            display_info: self.displays_for_hmd(&self.displays),
        };
        let _ = self
            .send_switch_notify(event_types::UPDATE_DISPLAY_LAYOUT, &layout_ev)
            .await;
        if !self.uses_legacy_protocol() {
            for d in &self.displays.clone() {
                let (w, h) = d
                    .current_resolution
                    .as_ref()
                    .map(|res| (res.width, res.height))
                    .unwrap_or((1920.0, 1080.0));
                let map_ev = PchWindowMapEvent {
                    container_id: d.display_id.clone(),
                    display_id: d.display_id.clone(),
                    delete: false,
                    desktop_origin_x: d.origin_x,
                    desktop_origin_y: d.origin_y,
                    desktop_width: w,
                    desktop_height: h,
                };
                let _ = self
                    .send_switch_notify(event_types::PCH_WINDOW_MAP, &map_ev)
                    .await;
            }
        }

        if let Some((fps, bitrate)) = self
            .desktop_video_streams
            .get(&req.display_id)
            .and_then(|vs| vs.video_codec_config.as_ref())
            .map(|vcc| (vcc.fps.max(15) as u32, vcc.bitrate_kbps.max(4_000) as u32))
        {
            let actual_hz = self.displays.iter().find(|d| d.display_id == req.display_id).map_or(fps, |d| ((d.refresh_rate_khz + 500)/1000).max(15) as u32);
            let stream_fps = fps.min(actual_hz);
            self.restart_active_desktop_stream(&req.display_id, target_w, target_h, stream_fps, bitrate);
            self.adaptive_resolutions.insert(req.display_id.clone(),crate::desktop::dynamic_resolution::AdaptiveResolution::new((target_w,target_h),Instant::now()));
        }

        push_runtime_log(
            &self.status,
            format!(
                "Display {} resolution -> {}x{}",
                req.display_id, target_w, target_h
            ),
        );
        info!(
            display_id = %req.display_id,
            width = target_w,
            height = target_h,
            "{}",
            crate::i18n::tr("SetDisplayResolutionRequest applied", "已应用 SetDisplayResolutionRequest")
        );
        SetDisplayResolutionResponse {
            request_id: req.request_id,
            result: ok_result(),
            display_id: req.display_id,
            resolution: Some(applied_res),
        }
    }

    /// Apply HMD `ChangeDisplayStreamingParamRequest` updates in-place for active displays.
    ///
    /// Replacing an active display's `stream_id` and sending a fresh
    /// `SetStreamingSessionParamRequest` tears down its `MediaCodec` + `SurfaceTexture` while the
    /// HMD `DesktopActivity` stays bound to the original texture, permanently freezing that
    /// display window. Updating the encoder in-place preserves `stream_id`, local channel `vch`,
    /// and the bound HMD remote channel `tx_ch`.
    async fn change_desktop_streaming_params(
        &mut self,
        requested: &[DisplayStreamingParam],
    ) -> anyhow::Result<Vec<DisplayStreamingParam>> {
        if requested.is_empty() {
            return Ok(Vec::new());
        }

        // Preflight the union, including new screens in a mixed change request.
        // The headset may resize an already-bound display while another
        // display negotiates. Apply only geometry/FPS at its committed rate;
        // the outstanding Set retains exclusive ownership of any rebalance.
        let resizing_live = self.pending_desktop.is_some();
        let (demands, rates) = if let Some(plan) = &self.pending_desktop {
            let [p] = requested else { anyhow::bail!("Desktop negotiation in progress"); };
            let id = &p.display_id;
            anyhow::ensure!(self.active_desktop.contains_key(id)
                && !plan.videos.iter().any(|v| &v.display_id == id)
                && !plan.changes.iter().any(|change| &change.0 == id), "Desktop negotiation in progress");
            let rate = self.desktop_video_streams.get(id).and_then(|v| v.video_codec_config.as_ref())
                .ok_or_else(|| anyhow::anyhow!("No committed codec"))?.bitrate_kbps;
            (Rates::new(), Rates::from([(id.clone(), u32::try_from(rate)?)]))
        } else {
            self.desktop_plan(requested)?
        };
        let new: Vec<_> = requested.iter()
            .filter(|p| !self.active_desktop.contains_key(&p.display_id)).cloned().collect();
        let mut started = HashMap::new();
        if new.is_empty() {
            if !resizing_live {
                self.apply_desktop_rates(&rates)?;
                self.desktop_demands = demands;
            }
        } else {
            // One plan for both existing and newly requested outputs. Never
            // negotiate a different intermediate split for the new subset.
            for p in self.start_desktop_with_plan(&new, Some((demands, rates.clone()))).await? {
                started.insert(p.display_id.clone(), p);
            }
        }
        let mut applied = Vec::with_capacity(requested.len());
        for p in requested {
            if let Some(param) = started.remove(&p.display_id) {
                applied.push(param);
                continue;
            }
            let total_desktop_displays = self.desktop_video_streams.len().max(1);
            let physical_name = self.physical_display_name(&p.display_id);
            let (enc_backend, enc_device) = self.resolve_display_encoder(physical_name.as_deref());
            let (width, height, fps, bitrate, mut applied_param) = self
                .resolve_desktop_stream_params(
                    p,
                    total_desktop_displays,
                    rates[&p.display_id],
                    enc_backend,
                    enc_device.as_deref(),
                )
                .await;
            let geometry = self.desktop_stream_geometry_for(width, enc_backend, enc_device.as_deref());
            if let Some(res) = applied_param.resolution.as_mut() {
                res.width = geometry.render_width as f32;
            }
            if !resizing_live && let Some(plan) = &mut self.pending_desktop {
                plan.changes.push((p.display_id.clone(), width, height, fps));
                applied.push(applied_param);
                continue;
            }
            self.adaptive_resolutions.insert(p.display_id.clone(),crate::desktop::dynamic_resolution::AdaptiveResolution::new((width,height),Instant::now()));
            anyhow::ensure!(self.restart_active_desktop_stream(&p.display_id, width, height, fps, bitrate).is_some(),
                "Desktop stream {} unavailable", p.display_id);
            applied.push(applied_param);
        }
        self.sync_stream_activity();
        Ok(applied)
    }

    async fn start_vr_streaming(
        &mut self,
        content_type: StreamingContentType,
    ) -> anyhow::Result<()> {
        self.cancel_desktop_plan("VR mode changed");
        self.input.reset_joystick_scroll();
        self.stop_vr_streaming();
        let (stop_tx, stop_rx) = watch::channel(false);
        let mut owned_channels = Vec::new();
        let conn_type = self.connection_type() as i32;

        // Reuse persistent EventStream across Desktop <-> Undef <-> SteamVR transitions!
        // HMD StreamingSessionDevice::RebuildEventStreamParam() returns early when it already
        // has 1 local EventStream; changing stream_id later causes BindEventStream() to fail
        // with error 268436501 ("Invalid Stream ID").
        let (event_stream, newly_allocated_ev_ch) =
            if let Some(es) = self.desktop_event_stream.clone() {
                let local_ch = es
                    .connection_config
                    .as_ref()
                    .map(|c| c.channel as u8)
                    .unwrap_or(0);
                self.vr_event_channel = self.remote_event_channel.or(Some(local_ch));
                (es, None)
            } else {
                let ev_ch = self.alloc_channel()?;
                self.channel_roles.insert(ev_ch, ChannelRole::VrEventStream);
                self.desktop_event_channel = Some(ev_ch);
                self.vr_event_channel = self.remote_event_channel.or(Some(ev_ch));
                let es = EventStream {
                    stream_id: Uuid::new_v4().to_string().into_bytes(),
                    connection_config: Some(ConnectionConfig {
                        connection_type: conn_type,
                        addr: Vec::new(),
                        port: 0,
                        direction: Direction::KSendAndReceive as i32,
                        channel: ev_ch as u32,
                    }),
                };
                (es, Some(ev_ch))
            };
        let event_streams = vec![event_stream.clone()];
        let session_id = self
            .desktop_session_id
            .get_or_insert_with(|| Uuid::new_v4().to_string().into_bytes())
            .clone();

        // Official PICO DP-VR Direct Mode: zero video streams over USB/LAN!
        // Video travels directly over DisplayPort 1.4+DSC (5176x2804@90Hz) inside driver_pico_linux.so.
        if self.cfg.dpvr_mode {
            let (dp_w, dp_h) = self.cfg.effective_vr_resolution();
            let dp_mode = self.cfg.effective_dp_mode();
            self.vr_driver_width = dp_w;
            self.vr_driver_height = dp_h;
            self.vr_driver_fps = 90;
            self.vr_hub.set_render_resolution(dp_w, dp_h);
            self.vr_hub.set_refresh_rate(90.0);
            self.vr_hub.set_dp_mode(dp_mode, self.cfg.dpvr_rotation);
            let _ = write_driver_full_config(dp_w, dp_h, 90, dp_mode, self.cfg.dpvr_rotation);

            let (pending_audio, audio_streams_for_param) = if !self.active_audio_streams.is_empty()
            {
                (None, self.active_audio_streams.clone())
            } else {
                match self.prepare_audio_streams() {
                    Ok(a) => {
                        let streams = a.streams.clone();
                        (Some(a), streams)
                    }
                    Err(e) => {
                        self.vr_event_channel = None;
                        if let Some(ch) = newly_allocated_ev_ch {
                            self.channel_roles.remove(&ch);
                            self.desktop_event_channel = None;
                        }
                        for ch in owned_channels {
                            self.channel_roles.remove(&ch);
                        }
                        return Err(e);
                    }
                }
            };

            let session_param = SessionParam {
                session_id,
                description: b"steamvr".to_vec(),
                connection_type: conn_type,
                audio_streams: audio_streams_for_param,
                video_streams: Vec::new(), // DP session must not negotiate video streams
                event_streams,
                udp_probe: None,
            };
            // The PC side goes first: KDE gives up the DP output and the driver leases it. Only
            // then (`dpvr_step`) is the HMD told the DP mode and sent the session parameters,
            // so it re-muxes its DP-in onto a link that no longer changes under it.
            self.release_dp_output_for_vr().await;
            self.dpvr_session_param = Some((content_type as i32, session_param));
            self.dpvr_param_retries = 0;
            self.dpvr_param_retry_at = None;
            self.vr_hub.take_dp_reconnect_request();
            self.dpvr_switch = Some(DpvrSwitch::new(Instant::now()));

            self.desktop_event_stream = Some(event_stream);
            if let Some(pa) = pending_audio {
                self.activate_pending_audio(pa);
            }
            self.active_vr = Some(ActiveStreamGroup {
                desktop_encoder: None,
                stop_tx,
                channels: owned_channels,
            });
            self.vr_gpu_priority = Some(crate::desktop::nvidia_budget::VrPriority::acquire());
            self.sync_stream_activity();
            self.app_connected = true;
            self.update_connected_status();
            push_runtime_log(
                &self.status,
                format!(
                    "DP-VR Direct Mode started (dpMode={dp_mode}, render={}x{} -> DP 5176x2804@90Hz, video_streams=0)",
                    dp_w, dp_h
                ),
            );
            return Ok(());
        }

        // Non-DP-VR streaming mode: explicitly clear any prior DP-VR mode in hub & driver config.
        self.vr_hub.set_dp_mode(0, self.cfg.dpvr_rotation);
        self.vr_hub
            .set_render_resolution(self.vr_driver_width, self.vr_driver_height);
        self.vr_hub.set_refresh_rate(self.vr_driver_fps as f32);
        let _ = write_driver_full_config(
            self.vr_driver_width,
            self.vr_driver_height,
            self.vr_driver_fps,
            0,
            self.cfg.dpvr_rotation,
        );

        // Allocate dual-eye video channels: "left_eye" & "right_eye" (verified from BuildSteamVRVideoStreamParam!)
        let usb_speed = self.sender.usb_link_speed();
        let (per_eye_bitrate, per_eye_ceiling) =
            self.cfg.vr_eye_rates(self.hmd_uses_fixed_aadt_only(), usb_speed);
        if let Some(speed) = usb_speed {
            let requested_total = self.cfg.vr_bitrate_kbps.min(self.cfg.max_vr_bitrate_kbps());
            let start_total = per_eye_bitrate * 2;
            let capped_total = per_eye_ceiling * 2;
            if capped_total < requested_total || start_total < capped_total {
                let speed_label = speed.label();
                let start_mbps = start_total / 1_000;
                let capped_mbps = capped_total / 1_000;
                let requested_mbps = requested_total / 1_000;
                warn!(
                    usb_speed = speed_label,
                    requested_kbps = requested_total,
                    start_kbps = start_total,
                    capped_kbps = capped_total,
                    "{}",
                    crate::tr_fmt!(
                        "USB link protection set VR total bitrate to start at {start_mbps} Mbps (cap {capped_mbps} Mbps, requested {requested_mbps} Mbps) on {speed_label}",
                        "USB 链路保护已将 {speed_label} 上的 VR 总码率设为起步 {start_mbps} Mbps（上限 {capped_mbps} Mbps，请求 {requested_mbps} Mbps）"
                    )
                );
                push_runtime_log(
                    &self.status,
                    crate::tr_fmt!(
                        "USB link protection: VR total bitrate {start_mbps}->{capped_mbps} Mbps ({speed_label})",
                        "USB 链路保护：VR 总码率 {start_mbps}->{capped_mbps} Mbps（{speed_label}）"
                    ),
                );
            }
        }
        let encode_fps = if self.cfg.asw_enabled {
            (self.vr_driver_fps / 2).max(36)
        } else {
            self.vr_driver_fps
        };
        let is_10bit = !self.uses_legacy_protocol() && self.cfg.effective_bit_depth() == 10;
        let bit_depth_proto = if is_10bit {
            VideoBitDepth::K10Bit as i32
        } else {
            VideoBitDepth::K8Bit as i32
        };

        let left_ch = match self.alloc_channel() {
            Ok(ch) => ch,
            Err(e) => {
                self.vr_event_channel = None;
                for ch in owned_channels {
                    self.channel_roles.remove(&ch);
                }
                return Err(e);
            }
        };
        owned_channels.push(left_ch);
        let (left_kf_tx, left_kf_rx) = mpsc::channel(8);
        self.channel_roles.insert(
            left_ch,
            ChannelRole::VideoKeyframeFeedback {
                keyframe_tx: left_kf_tx.clone(),
            },
        );

        let right_ch = match self.alloc_channel() {
            Ok(ch) => ch,
            Err(e) => {
                self.vr_event_channel = None;
                for ch in owned_channels {
                    self.channel_roles.remove(&ch);
                }
                return Err(e);
            }
        };
        owned_channels.push(right_ch);
        let (right_kf_tx, right_kf_rx) = mpsc::channel(8);
        self.channel_roles.insert(
            right_ch,
            ChannelRole::VideoKeyframeFeedback {
                keyframe_tx: right_kf_tx.clone(),
            },
        );

        // Negotiate encoded VR dimensions:
        //   - Modern 20.6.7+ headsets (aadt_mode = 0): ET-AADT + Fixed-AADT Curve 1
        //   - PICO 4 Ultra 10.6.6 (aadt_mode = 1): Fixed-AADT Curve 1 (< 3000) or Curve 2 (>= 3000)
        self.apply_headset_render_resolution();
        let fixed_aadt_only = self.hmd_uses_fixed_aadt_only();
        let aadt_mode = if fixed_aadt_only { 1u32 } else { 0u32 };
        let (render_w, render_h) = self.session_vr_resolution();
        let aadt_large = render_w >= 3000;
        let (enc_w, enc_h) = if aadt_mode == 1 {
            (
                calc_fixed_aadt_dim(render_w, aadt_large),
                calc_fixed_aadt_dim(render_h, aadt_large),
            )
        } else {
            (
                calc_et_aadt_dim(render_w, aadt_large),
                calc_et_aadt_dim(render_h, aadt_large),
            )
        };
        self.vr_hub.set_stream_aadt_mode(aadt_mode);
        self.vr_driver_width = render_w;
        self.vr_driver_height = render_h;
        self.vr_hub.set_render_resolution(render_w, render_h);
        let peer_name = self.hmd_device_info.as_ref().map(|d| d.device_name.as_str());
        let vr_codec = self.cfg.effective_codec_for(peer_name);
        let enc_codec_id = match vr_codec {
            VideoCodecType::KH264 => 1u32,
            VideoCodecType::KH265 => 2u32,
            VideoCodecType::KAv1 => 3u32,
            _ => 2u32,
        };
        let (vr_backend, vr_device) = self.resolve_vr_encoder();
        let use_direct_nvenc = vr_device.is_none() && matches!(
            vr_backend,
            EncoderBackend::Auto | EncoderBackend::Nvenc
        );
        let hub_codec_id = if use_direct_nvenc { enc_codec_id } else { 4 };
        self.vr_hub.set_stream_encoder(hub_codec_id, per_eye_bitrate);
        self.vr_hub.request_vr_keyframe();
        info!(
            render_w,
            render_h,
            enc_w,
            enc_h,
            aadt_large,
            aadt_mode,
            codec = ?vr_codec,
            per_eye_bitrate_kbps = per_eye_bitrate,
            direct_nvenc = use_direct_nvenc,
            ?vr_backend,
            ?vr_device,
            "{}",
            crate::i18n::tr("negotiating VR stereo streams", "正在协商 VR 双目视频流")
        );

        // HMD VideoRenderOpenXR strictly validates SteamVR video stream_ids as "left_eye" & "right_eye";
        // random UUIDs cause SetStreamingSessionParamResponse error 268436501 ("Invalid Stream ID").
        let left_stream_id = b"left_eye".to_vec();
        let right_stream_id = b"right_eye".to_vec();
        // 0 = not bound yet: nothing is sent until SetStreamingSessionParamResponse gives each
        // eye the HMD's remote channel (see video_tx_channels). Frames sent on our local IDs
        // before that can land on a channel the headset uses for something else.
        let left_tx_ch = Arc::new(AtomicU8::new(0));
        let right_tx_ch = Arc::new(AtomicU8::new(0));

        let mut video_streams = Vec::with_capacity(2);
        for (eye_name, vch, stream_id) in [
            ("left_eye", left_ch, left_stream_id.clone()),
            ("right_eye", right_ch, right_stream_id.clone()),
        ] {
            video_streams.push(VideoStream {
                stream_id,
                description: eye_name.as_bytes().to_vec(),
                video_codec_config: Some(self.cfg.protocol_profile(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())).wire_video_codec_config(VideoCodecConfig {
                    video_codec_type: vr_codec as i32,
                    width: enc_w as i32,
                    height: enc_h as i32,
                    bitrate_kbps: per_eye_bitrate as i32,
                    fps: encode_fps as i32,
                    slice_enabled: false,
                    gop: encode_fps,
                    bit_depth: bit_depth_proto,
                })),
                connection_config: Some(ConnectionConfig {
                    connection_type: conn_type,
                    addr: Vec::new(),
                    port: 0,
                    direction: Direction::KSend as i32,
                    channel: vch as u32,
                }),
                package_config: Some(PackageConfig {
                    packet_type: self.cfg.headset_package_type(
                        self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
                    ) as i32,
                    rtp_param: None,
                }),
                // HMD `VideoPostProcessGLES` uses `render_width` (>= 3000 threshold) and `effective_width`
                // to configure `AADTModuleGLES` expansion (Curve 1 vs Curve 2 on 10.6.6, ET+Fixed on 20.6.7+).
                render_width: render_w as i32,
                render_height: render_h as i32,
                effective_width: enc_w as i32,
                effective_height: enc_h as i32,
                alpha_extension: false,
                depth_layout_mode: 0,
                alpha_transmission_mode: 0,
            });
        }

        let (pending_audio, audio_streams_for_param) = if !self.active_audio_streams.is_empty() {
            (None, self.active_audio_streams.clone())
        } else {
            match self.prepare_audio_streams() {
                Ok(a) => {
                    let streams = a.streams.clone();
                    (Some(a), streams)
                }
                Err(e) => {
                    self.vr_event_channel = None;
                    if let Some(ch) = newly_allocated_ev_ch {
                        self.channel_roles.remove(&ch);
                        self.desktop_event_channel = None;
                    }
                    for ch in owned_channels {
                        self.channel_roles.remove(&ch);
                    }
                    return Err(e);
                }
            }
        };

        let vr_video_codec_config = video_streams.first().and_then(|s| s.video_codec_config.clone());
        let session_param = SessionParam {
            session_id,
            description: b"steamvr".to_vec(),
            connection_type: conn_type,
            audio_streams: audio_streams_for_param,
            video_streams,
            event_streams,
            // Local ABR uses the existing TCP transport; no companion UDP probe.
            udp_probe: None,
        };

        let set_req = SetStreamingSessionParamRequest {
            request_id: Uuid::new_v4().to_string().into_bytes(),
            content_type: content_type as i32,
            session_param: Some(session_param),
            config_json: self
                .cfg
                .default_game_config_json_for(
                    self.hmd_device_info.as_ref().map(|d| d.device_name.as_str()),
                )
                .into_bytes(),
            audio_config: Vec::new(),
        };
        if let Err(e) = self
            .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
            .await
        {
            self.vr_event_channel = None;
            if let Some(ch) = newly_allocated_ev_ch {
                self.channel_roles.remove(&ch);
                self.desktop_event_channel = None;
            }
            for ch in owned_channels {
                self.channel_roles.remove(&ch);
            }
            if let Some(pa) = &pending_audio {
                self.rollback_pending_audio(pa);
            }
            return Err(e);
        }

        self.desktop_event_stream = Some(event_stream);

        // Register VR eye stream_ids so SetStreamingSessionParamResponse retargets both eyes
        // to the HMD's allocated remote channels and triggers an immediate IDR!
        let unbound_fallback = [
            (Arc::clone(&left_tx_ch), left_ch, left_kf_tx.clone()),
            (Arc::clone(&right_tx_ch), right_ch, right_kf_tx.clone()),
        ];
        self.video_tx_channels.insert(
            left_stream_id.clone(),
            (Arc::clone(&left_tx_ch), left_kf_tx),
        );
        self.video_tx_channels.insert(
            right_stream_id.clone(),
            (Arc::clone(&right_tx_ch), right_kf_tx),
        );
        self.vr_video_stream_ids = vec![left_stream_id, right_stream_id];
        self.vr_video_codec_config = vr_video_codec_config;
        self.video_sample = None;

        // Only spawn encoders & audio after SetStreamingSessionParamRequest is transmitted
        let per_eye_enc_cfg = VideoEncoderConfig {
            width: enc_w,
            height: enc_h,
            fps: encode_fps,
            bitrate_kbps: per_eye_bitrate,
            codec: vr_codec,
            backend: vr_backend,
            device: vr_device,
            gop: encode_fps,
            bit_depth_10: is_10bit,
            nvenc_vulkan_fallback: true,
            qsv_low_power: self.cfg.qsv_low_power,
            qsv_color: Default::default(),
        };
        // The HMD normally binds both eyes within a few hundred ms. If it never answers, fall back
        // to our own channel ids (what the server sent before binding existed) instead of
        // sending nothing for the whole session.
        {
            let mut stop = stop_rx.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = tokio::time::sleep(VR_BIND_TIMEOUT) => {}
                    _ = stop.wait_for(|s| *s) => return,
                }
                for (tx_ch, local_ch, kf_tx) in unbound_fallback {
                    if tx_ch
                        .compare_exchange(0, local_ch, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        warn!(
                            channel = local_ch,
                            "{}", crate::tr_fmt!("HMD did not bind a VR eye stream within {VR_BIND_TIMEOUT:?}; \
                             sending on the local channel", "头显未在 {VR_BIND_TIMEOUT:?} 内绑定 VR 单眼视频流，改用本地通道发送")
                        );
                        let _ = kf_tx.try_send(());
                    }
                }
            });
        }
        if !self.sender.is_usb() {
            self.vr_abr = Some(VrBitrate {
                control: AdaptiveBitrate::stereo(per_eye_bitrate, per_eye_ceiling),
                initial: per_eye_bitrate,
                channels: [Arc::clone(&left_tx_ch), Arc::clone(&right_tx_ch)],
                bound: [0; 2],
            });
        } else {
            self.usb_vr_guard = Some(UsbVrBitrate {
                control: UsbBitrateGuard::stereo(per_eye_bitrate, per_eye_ceiling),
                channels: [Arc::clone(&left_tx_ch), Arc::clone(&right_tx_ch)],
                bound: [0; 2],
            });
        }
        spawn_vr_stereo_streamer(
            left_tx_ch,
            right_tx_ch,
            self.cfg
                .media_package(self.hmd_device_info.as_ref().map(|d| d.device_name.as_str())),
            self.cfg.vr_frame_source,
            per_eye_enc_cfg,
            Arc::clone(&self.vr_hub),
            self.sender.clone(),
            left_kf_rx,
            right_kf_rx,
            stop_rx.clone(),
        );
        if let Some(pa) = pending_audio {
            self.activate_pending_audio(pa);
        }

        self.active_vr = Some(ActiveStreamGroup {
            desktop_encoder: None,
            stop_tx,
            channels: owned_channels,
        });
        self.vr_gpu_priority = Some(crate::desktop::nvidia_budget::VrPriority::acquire());
        self.sync_stream_activity();
        let _ = self
            .send_mouse_cursor_style(MouseCursorStyle::KMouseCursorStyleDefault)
            .await;
        self.app_connected = true;
        self.update_connected_status();
        push_runtime_log(
            &self.status,
            format!(
                "VR streaming started ({}x{} @{}fps, face_tracking={}, eye_tracking={})",
                self.vr_driver_width,
                self.vr_driver_height,
                self.vr_driver_fps,
                self.cfg.enable_face_tracking,
                self.should_enable_eye_tracking()
            ),
        );
        Ok(())
    }

    fn prepare_audio_streams(&mut self) -> anyhow::Result<PendingAudioStreams> {
        // Stop any existing audio pair first so desktop+VR switches never spawn duplicate pw-cat streams
        self.stop_audio_streams();

        let conn_type = self.connection_type() as i32;
        let codec_cfg = AudioCodecConfig {
            audio_codec_type: AudioCodecType::KPcm as i32,
            channels: AUDIO_CHANNELS,
            sample_depth: AUDIO_SAMPLE_DEPTH,
            sample_rate: AUDIO_SAMPLE_RATE,
        };

        let spk_ch = self.alloc_channel()?;
        self.channel_roles.insert(spk_ch, ChannelRole::AudioSpeaker);

        let mic_ch = match self.alloc_channel() {
            Ok(ch) => ch,
            Err(e) => {
                self.channel_roles.remove(&spk_ch);
                return Err(e);
            }
        };
        let (mic_tx, mic_rx) = mpsc::channel(crate::media::audio::MIC_INBOX_PACKETS);
        self.channel_roles
            .insert(mic_ch, ChannelRole::AudioMicReceiver { mic_tx });

        let streams = vec![
            AudioStream {
                stream_id: Uuid::new_v4().to_string().into_bytes(),
                audio_codec_config: Some(codec_cfg),
                connection_config: Some(ConnectionConfig {
                    connection_type: conn_type,
                    addr: Vec::new(),
                    port: 0,
                    direction: Direction::KSend as i32,
                    channel: spk_ch as u32,
                }),
                package_config: Some(PackageConfig {
                    packet_type: PackageType::KDynamic as i32,
                    rtp_param: None,
                }),
            },
            AudioStream {
                stream_id: Uuid::new_v4().to_string().into_bytes(),
                audio_codec_config: Some(codec_cfg),
                connection_config: Some(ConnectionConfig {
                    connection_type: conn_type,
                    addr: Vec::new(),
                    port: 0,
                    direction: Direction::KReceive as i32,
                    channel: mic_ch as u32,
                }),
                package_config: Some(PackageConfig {
                    packet_type: PackageType::KDynamic as i32,
                    rtp_param: None,
                }),
            },
        ];

        Ok(PendingAudioStreams {
            spk_ch,
            mic_ch,
            mic_rx,
            streams,
        })
    }

    fn rollback_pending_audio(&mut self, pending: &PendingAudioStreams) {
        self.channel_roles.remove(&pending.spk_ch);
        self.channel_roles.remove(&pending.mic_ch);
    }

    fn bind_speaker_channel(&mut self, stream: &AudioStream) {
        let Some(cc) = &stream.connection_config else { return };
        let Ok(remote_ch) = u8::try_from(cc.channel) else {
            warn!(channel = cc.channel, "{}", crate::i18n::tr("headset audio channel exceeds transport channel range", "头显音频通道超出传输通道范围"));
            return;
        };
        if remote_ch == 0 { return; }
        if self.active_audio_streams.iter().any(|a|
            a.stream_id == stream.stream_id && a.connection_config.as_ref()
                .is_some_and(|c| c.direction == Direction::KReceive as i32))
        {
            self.remote_mic_channel = Some((stream.stream_id.clone(), remote_ch));
        }
        if let Some(tx_ch) = self.audio_tx_channels.get(&stream.stream_id) {
            let prev_ch = tx_ch.swap(remote_ch, Ordering::Relaxed);
            if prev_ch != remote_ch {
                self.sender.reset_audio();
                self.sync_audio_activity();
                debug!(
                    prev_ch, remote_ch,
                    stream_id = %String::from_utf8_lossy(&stream.stream_id),
                    "{}", crate::i18n::tr("retargeted audio sender to HMD remote channel", "已将音频发送器重定向到头显远端通道")
                );
            }
        }
    }

    fn set_audio_paused(&self, paused: bool) {
        if self.audio_paused.swap(paused, Ordering::Relaxed) != paused {
            self.sender.reset_audio();
            self.sync_audio_activity();
        }
    }

    fn sync_audio_activity(&self) {
        let Some(audio) = &self.active_audio else {
            self.sender.set_audio_reservation_lanes(0);
            return;
        };
        let idle = self.closing || (self.active_desktop.is_empty() && self.active_vr.is_none());
        let muted = idle || self.audio_paused.load(Ordering::Relaxed)
            || !self.audio_tx_channels.values().any(|ch| ch.load(Ordering::Relaxed) != 0);
        // Count negotiated video lanes, not recently written packets: static
        // desktops and both stereo eyes must keep a stable share.
        let video_lanes = self.active_desktop.len() + self.vr_video_stream_ids.len();
        self.sender.set_audio_reservation_lanes(if muted { 0 } else { video_lanes as u32 });
        // Changing preferences while active affects the next start only.
        // Preserve negotiated channels across video-only transitions.
        let transition = |prev: &mut Option<bool>, suspended: bool, keep_pc| {
            if prev.is_none() == suspended { return false; }
            *prev = (!suspended).then_some(keep_pc);
            true
        };
        if audio.speaker_route.send_if_modified(|prev| transition(prev, muted, self.cfg.audio_keep_pc_output)) {
            self.sender.reset_audio();
        }
        audio.mic_route.send_if_modified(|prev| transition(prev, idle, self.cfg.audio_keep_pc_mic));
    }

    fn activate_pending_audio(&mut self, pending: PendingAudioStreams) {
        let (speaker_route, speaker) = watch::channel(None);
        let (mic_route, mic) = watch::channel(None);
        // Wait for SetStreamingSessionParamResponse to assign HMD's remote RX channel.
        let spk_tx_ch = Arc::new(AtomicU8::new(0));
        if let Some(spk_stream) = pending.streams.first() {
            self.audio_tx_channels
                .insert(spk_stream.stream_id.clone(), Arc::clone(&spk_tx_ch));
        }
        self.active_audio_streams = pending.streams;
        spawn_audio_sender(
            self.sender.clone(),
            spk_tx_ch,
            Arc::clone(&self.audio_paused),
            speaker,
        );
        spawn_audio_receiver(pending.mic_rx, mic, self.sender.is_usb());
        self.active_audio = Some(ActiveAudio {
            speaker_route,
            mic_route,
            channels: [pending.spk_ch, pending.mic_ch],
        });
    }

    /// Displays as reported to the headset: the refresh rate is capped at the desktop frame rate
    /// set in the GUI, so the headset asks for exactly that many frames per second and the
    /// capture, the encoder and the headset run at one rate.
    /// The display list for the headset: monitors not shared in the ScreenCast dialog are
    /// left out (they could only show a placeholder), and refresh rates are capped.
    /// APK forwards these notifications from PC to headset. Only emit changes,
    /// retaining the canonical managed display ID instead of trusting an OS alias.
    async fn notify_display_changes(&mut self, old: &[DisplayInfo], new: &[DisplayInfo]) {
        use crate::proto::ps_rpc::pico_connect::{UpdateDisplayConnectedStateEvent, UpdateDisplayEvent, UpdateMainDisplayEvent};
        let (removed, added, connection_changes) = display_change_sets(old, new);
        for mut d in removed {
            d.connected = false;
            let _ = self.send_switch_notify(event_types::UPDATE_DISPLAY, &UpdateDisplayEvent { add_flag: false, display_info: Some(d.clone()) }).await;
            let _ = self.send_switch_notify(event_types::UPDATE_DISPLAY_CONNECTED_STATE, &UpdateDisplayConnectedStateEvent { display_info: Some(d) }).await;
        }
        for d in added {
            let _ = self.send_switch_notify(event_types::UPDATE_DISPLAY, &UpdateDisplayEvent { add_flag: true, display_info: Some(d.clone()) }).await;
            let _ = self.send_switch_notify(event_types::UPDATE_DISPLAY_CONNECTED_STATE, &UpdateDisplayConnectedStateEvent { display_info: Some(d) }).await;
        }
        for d in connection_changes {
            let _ = self.send_switch_notify(event_types::UPDATE_DISPLAY_CONNECTED_STATE, &UpdateDisplayConnectedStateEvent { display_info: Some(d) }).await;
        }
        let primary = |ds: &[DisplayInfo]| ds.iter().find(|d| d.main_display && d.connected).map(|d| d.display_id.clone());
        if primary(old) != primary(new) {
            let _ = self.send_switch_notify(event_types::UPDATE_MAIN_DISPLAY, &UpdateMainDisplayEvent { display_info: new.to_vec() }).await;
        }
    }

    fn displays_for_hmd(&self, displays: &[DisplayInfo]) -> Vec<DisplayInfo> {
        let shared = self.vdisp_mgr.shared_physical();
        let visible: Vec<DisplayInfo> = displays
            .iter()
            .filter(|d| {
                d.display_type
                    != crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical as i32
                    || shared
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&d.display_id))
            })
            .cloned()
            .collect();
        cap_refresh_rates(&visible, self.cfg.desktop_fps)
    }

    async fn publish_display_layout(&mut self) -> anyhow::Result<()> {
        let event = UpdateDisplayLayoutEvent {
            display_info: self.displays_for_hmd(&self.displays),
        };
        self.send_switch_notify(event_types::UPDATE_DISPLAY_LAYOUT, &event)
            .await?;
        self.sync_pch_window_maps(&event.display_info, false).await
    }

    fn pch_window_map(display: &DisplayInfo) -> PchWindowMapEvent {
        let (width, height) = display
            .current_resolution
            .as_ref()
            .map(|r| (r.width, r.height))
            .unwrap_or((1920.0, 1080.0));
        PchWindowMapEvent {
            container_id: display.display_id.clone(),
            display_id: display.display_id.clone(),
            delete: false,
            desktop_origin_x: display.origin_x,
            desktop_origin_y: display.origin_y,
            desktop_width: width,
            desktop_height: height,
        }
    }

    async fn send_pch_window_map(&mut self, map: PchWindowMapEvent) -> anyhow::Result<()> {
        if self.uses_legacy_protocol() {
            return Ok(());
        }
        let target = match &self.pending_pch_activation {
            Some(pending) => Some(pending.display_id),
            None => self.pch_activated_at.and(self.pch_active_display),
        };
        if map.delete && target.is_some_and(|id| map.display_id.parse::<u64>() == Ok(id)) {
            self.force_release_pch_to_pc().await;
        }
        self.send_switch_notify(event_types::PCH_WINDOW_MAP, &map)
            .await?;
        if map.delete {
            self.pch_window_maps.remove(&map.display_id);
        } else {
            self.pch_window_maps.insert(map.display_id.clone(), map);
            self.pch_maps_sent = true;
        }
        Ok(())
    }

    async fn sync_pch_window_maps(
        &mut self,
        visible: &[DisplayInfo],
        refresh: bool,
    ) -> anyhow::Result<()> {
        let removed: Vec<_> = self
            .pch_window_maps
            .values()
            .filter(|map| {
                !visible
                    .iter()
                    .any(|display| display.display_id == map.display_id)
            })
            .map(|map| PchWindowMapEvent {
                delete: true,
                ..map.clone()
            })
            .collect();
        for map in removed {
            self.send_pch_window_map(map).await?;
        }
        for display in visible {
            let map = Self::pch_window_map(display);
            if refresh || self.pch_window_maps.get(&display.display_id) != Some(&map) {
                self.send_pch_window_map(map).await?;
            }
        }
        Ok(())
    }

    fn primary_pch_display(&self) -> Option<u64> {
        let visible = self.displays_for_hmd(&self.displays);
        let mut mapped = visible.iter().filter_map(|display| {
            let id = display.display_id.parse::<u64>().ok()?;
            (!self.pch_maps_sent || self.pch_window_maps.contains_key(&display.display_id))
                .then_some((display, id))
        });
        let (first, first_id) = mapped.next()?;
        if first.main_display {
            return Some(first_id);
        }
        mapped
            .find(|(display, _)| display.main_display)
            .map(|(_, id)| id)
            .or(Some(first_id))
    }

    fn pch_display_is_visible(&self, id: u64) -> bool {
        !self.pch_maps_sent
            || self.displays_for_hmd(&self.displays).iter().any(|display| {
                display.display_id.parse::<u64>() == Ok(id)
                    && self.pch_window_maps.contains_key(&display.display_id)
            })
    }

    fn stop_audio_streams(&mut self) {
        self.sender.set_audio_reservation_lanes(0);
        self.remote_mic_channel = None;
        for s in self.active_audio_streams.drain(..) {
            self.audio_tx_channels.remove(&s.stream_id);
        }
        if let Some(grp) = self.active_audio.take() {
            grp.speaker_route.send_replace(None);
            grp.mic_route.send_replace(None);
            self.sender.reset_audio();
            for ch in grp.channels {
                self.channel_roles.remove(&ch);
            }
        }
    }

    /// Stop requested desktop video stream(s) (or all desktop video streams if `display_ids` is
    /// `None`) while preserving the desktop `session_id`, `audio_streams`, and `event_stream` so
    /// subsequent `StartDisplayStreamingRequest` calls within the same headset connection never
    /// fail with `268436501: Invalid Stream ID`.
    fn retire_desktop_channel(&mut self, id: &str) {
        if let Some(encoder) = self.active_desktop.get(id).and_then(|g| g.desktop_encoder.as_ref()) {
            encoder.retire();
        }
        if let Some(vs) = self.desktop_video_streams.remove(id)
            && let Some((ch, _)) = self.video_tx_channels.remove(&vs.stream_id)
        {
            self.sender.clear_desktop_channel(ch.swap(0, Ordering::Relaxed));
        }
    }

    fn stop_desktop_video_only(&mut self, display_ids: Option<&[String]>) {
        self.cancel_desktop_plan("Desktop topology or mode changed");
        let mut stopped_any = false;
        match display_ids {
            Some(ids) => {
                for id in ids {
                    self.desktop_demands.remove(id);
                    self.adaptive_resolutions.remove(id);
                    self.input.clear_display_stream_x_scale(id);
                    self.retire_desktop_channel(id);
                    if let Some(grp) = self.active_desktop.remove(id) {
                        grp.stop_desktop();
                        for ch in grp.channels {
                            self.channel_roles.remove(&ch);
                        }
                        stopped_any = true;
                    }
                }
            }
            None => {
                self.desktop_demands.clear();
                self.adaptive_resolutions.clear();
                self.input.clear_all_display_stream_x_scales();
                for id in self.desktop_video_streams.keys().cloned().collect::<Vec<_>>() {
                    self.retire_desktop_channel(&id);
                }
                for (_, grp) in self.active_desktop.drain() {
                    grp.stop_desktop();
                    for ch in grp.channels {
                        self.channel_roles.remove(&ch);
                    }
                    stopped_any = true;
                }
            }
        }
        if stopped_any && !self.desktop_demands.is_empty() {
            if let Err(e) = budget::allocate(self.desktop_demands.clone(), self.cfg.desktop_cap_kbps())
                .and_then(|rates| self.apply_desktop_rates(&rates))
            {
                push_runtime_log(&self.status, format!("Desktop bitrate rebalance failed: {e}"));
            }
        }
        if stopped_any && self.active_desktop.is_empty() {
            // With no desktop left the input timer stops. Release any grab
            // now; retiring just one output does not recreate the pointer.
            self.input.pause_desktop_pointer();
            self.pch_keyboard_pending.clear();
            self.keyboard_sources.clear();
            self.input.release_headset_keys();
            self.record_desktop_telemetry(|st| {
                st.desktop_telemetry = None;
                st.host_desktop_encoders.clear();
            });
        }
        if stopped_any && self.app_connected {
            self.update_connected_status();
        }
        if stopped_any {
            self.sync_stream_activity();
        }
    }

    fn stop_desktop_streaming(&mut self) {
        self.cancel_desktop_plan("Desktop topology or mode changed");
        self.desktop_demands.clear();
        self.adaptive_resolutions.clear();
        self.adaptive_resolution_last_change=None;
        self.record_desktop_telemetry(|st| {
            st.desktop_telemetry = None;
            st.host_desktop_encoders.clear();
        });
        self.input.pause_desktop_pointer();
        self.input.clear_all_display_stream_x_scales();
        if let Some(ch) = self.desktop_event_channel.take() {
            self.channel_roles.remove(&ch);
        }
        self.desktop_event_stream = None;
        self.desktop_session_id = None;
        for id in self.desktop_video_streams.keys().cloned().collect::<Vec<_>>() {
            self.retire_desktop_channel(&id);
        }
        if !self.active_desktop.is_empty() {
            for (_, grp) in self.active_desktop.drain() {
                grp.stop_desktop();
                for ch in grp.channels {
                    self.channel_roles.remove(&ch);
                }
            }
            if self.active_vr.is_none() {
                self.stop_audio_streams();
            }
            if self.app_connected {
                self.update_connected_status();
            }
        }
        self.sync_stream_activity();
    }

    fn stop_vr_streaming(&mut self) {
        self.stop_vr_streaming_keep_audio(false);
    }

    fn stop_vr_streaming_keep_audio(&mut self, keep_audio: bool) {
        self.vr_gpu_priority = None;
        self.record_telemetry(|st| {
            st.stream_telemetry = None;
            st.motion_tracker_locations.clear();
        });
        if self.dpvr_session_param.is_some() {
            release_dpvr_output_owner(self.session_id);
        }
        self.dp_watch_stop.store(true, Ordering::Relaxed);
        self.vr_event_channel = None;
        self.dpvr_session_param = None;
        self.dpvr_param_retry_at = None;
        self.dpvr_param_retries = 0;
        self.vr_video_codec_config = None;
        self.video_sample = None;
        self.dpvr_switch = None;
        for sid in self.vr_video_stream_ids.drain(..) {
            self.video_tx_channels.remove(&sid);
        }
        if self.vr_control.is_some() || (self.status.is_none() && self.vr_hub.held_by(self.session_id)) {
            self.vr_hub.set_stream_encoder(0, 0);
            self.vr_hub.reset_tracking_inputs();
        }
        self.vr_abr = None;
        self.usb_vr_guard = None;
        if let Some(grp) = self.active_vr.take() {
            let _ = grp.stop_tx.send(true);
            for ch in grp.channels {
                self.channel_roles.remove(&ch);
            }
            if self.active_desktop.is_empty() && !keep_audio {
                self.stop_audio_streams();
            }
            if self.app_connected {
                self.update_connected_status();
            }
        }
        self.sync_stream_activity();
        if self.vr_config_dirty {
            self.apply_cfg_to_vr_driver();
        }
    }
}

// The negotiated stream IDs outlive the audio devices' routing leases. None
// suspends a local pipeline; Some(keep_pc) snapshots the current preference
// on each activation; closing the watch channel ends it permanently.
struct ActiveAudio {
    speaker_route: watch::Sender<Option<bool>>,
    mic_route: watch::Sender<Option<bool>>,
    channels: [u8; 2],
}

struct PendingAudioStreams {
    spk_ch: u8,
    mic_ch: u8,
    mic_rx: mpsc::Receiver<Bytes>,
    streams: Vec<AudioStream>,
}

#[cfg(test)]
mod headset_version_tests {
    use super::*;

    #[test]
    fn automatic_version_is_per_peer_and_explicit_version_wins() {
        let mut cfg = ServerConfig::default();
        assert_eq!(cfg.app_info(Some("PICO 4 Ultra")).app_version_name, "10.6.6");
        assert_eq!(cfg.app_info(Some("PICO 4")).app_version_name, DEFAULT_APP_VERSION);
        assert_eq!(cfg.app_info(None).app_version_name, DEFAULT_APP_VERSION);
        assert_eq!(cfg.media_package(Some("PICO 4 Ultra")).kind, PackageType::KDynamic);
        assert_eq!(cfg.media_package(None).kind, PackageType::KDynamicExtension);
        cfg.package_type = PackageType::KRaw;
        assert_eq!(cfg.media_package(Some("PICO 4 Ultra")).kind, PackageType::KRaw);
        cfg.app_version_name = Some(DEFAULT_APP_VERSION.to_owned());
        assert_eq!(cfg.app_info(Some("PICO 4 Ultra")).app_version_name, DEFAULT_APP_VERSION);
        assert!(cfg.protocol_profile(Some("PICO 4 Ultra")).modern());
        assert!(cfg.uses_fixed_aadt(Some("PICO 4 Ultra"))); // hardware independent of version
        cfg.package_type = PackageType::KDynamicExtension;
        cfg.app_version_name = Some("10.6.7".into());
        assert_eq!(cfg.media_package(Some("PICO Space Pro")).kind, PackageType::KDynamic);
        assert!(cfg.media_package(Some("PICO Space Pro")).legacy_dynamic);
        assert!(!cfg.protocol_profile(Some("PICO Space Pro")).modern());
        assert_eq!(cfg.protocol_profile(Some("PICO Space Pro")), ProtocolProfile::Sdk1067);
        assert!(cfg.protocol_profile(Some("PICO Space Pro")).sdk_dynamic_extension());
        assert!(!ProtocolProfile::from_version("10.6.6").sdk_dynamic_extension());
    }

    #[test]
    fn sdk_1067_extension_is_explicit_and_never_enabled_for_1066() {
        let mut cfg = ServerConfig::default();
        cfg.app_version_name = Some("10.6.7".into());
        assert_eq!(cfg.headset_package_type(None), PackageType::KDynamic);
        cfg.experimental_1067_dynamic_extension = true;
        assert!(cfg.uses_experimental_1067_extension(None));
        let format = cfg.media_package(None);
        assert_eq!(format.kind, PackageType::KDynamicExtension);
        assert!(format.legacy_dynamic); // still applies all 10.x media capability restrictions
        cfg.package_type = PackageType::KRaw;
        assert!(!cfg.uses_experimental_1067_extension(None));
        assert_eq!(cfg.media_package(None).kind, PackageType::KRaw);
        cfg.package_type = PackageType::KDynamic;
        assert_eq!(cfg.media_package(None).kind, PackageType::KDynamic);
        cfg.package_type = PackageType::KDynamicExtension;
        cfg.app_version_name = Some("10.6.6".into());
        assert_eq!(cfg.media_package(None).kind, PackageType::KDynamic);
        cfg.app_version_name = Some("10.6.7.1".into());
        assert!(cfg.uses_experimental_1067_extension(None));
        cfg.app_version_name = Some(DEFAULT_APP_VERSION.into());
        assert!(!cfg.uses_experimental_1067_extension(None));
        assert_eq!(cfg.media_package(None).kind, PackageType::KDynamicExtension);
    }

}

#[cfg(test)]
mod peer_version_tests {
    use super::*;

    /// A Wi-Fi session with `name` as the connected headset.
    fn wifi_session(name: &str, cfg: ServerConfig) -> PeerSession {
        let (ctrl, _) = tokio::sync::mpsc::channel(1);
        let (video, _) = tokio::sync::mpsc::channel(1);
        let tx = PeerSender::new(ctrl, video, "test".into(), false);
        let mut s = PeerSession::new(cfg, tx, crate::vr::session::VrTrackingHub::new());
        s.hmd_device_info = Some(DeviceInfo {
            device_name: name.into(),
            ..Default::default()
        });
        s
    }

    #[test]
    fn render_size_device_name_cache_only_changes_on_normalized_identity() {
        let mut cached = None;
        for raw in [None, Some(" PICO 4 Ultra\t"), Some("pico 4 ultra"), Some("A9210"), Some("A9210 "), Some("ßA"), Some("ßa"), None] {
            let previous = cached.clone();
            let expected = raw.map(|s| s.trim().to_ascii_lowercase());
            assert_eq!(update_render_size_device_name(&mut cached, raw), expected != previous);
            assert_eq!(cached, expected);
        }
    }

    fn everything_on() -> ServerConfig {
        ServerConfig {
            pch_enabled: true,
            pch_edge_capture: true,
            desktop_clipboard: true,
            dpvr_mode: true,
            bit_depth_10: true,
            stream_live_gaze: true,
            enable_eye_tracking: true,
            enable_face_tracking: true,
            codec: VideoCodecType::KAv1,
            ..ServerConfig::default()
        }
    }

    #[test]
    fn pch_confirm_wait_counts_from_the_request() {
        let now = tokio::time::Instant::now();
        let deadline = now + PCH_CONFIRM_TIMEOUT - Duration::from_millis(300);
        assert_eq!(pch_confirm_wait(deadline, now), Duration::from_millis(300));
        assert_eq!(
            pch_confirm_wait(now, now + Duration::from_secs(1)),
            PCH_CONFIRM_TIMEOUT
        );
    }

    #[tokio::test]
    async fn pch_timeout_releases_capture_without_a_headset_reply() {
        let mut s = wifi_session("swan", everything_on());
        let (tx, mut commands) = broadcast::channel(4);
        s.tracking_cmd_tx = Some(tx);
        s.remote_switch_channel = Some(7);
        s.app_connected = true;
        let (ctrl, _packets) = mpsc::channel(8);
        let (video, _frames) = mpsc::channel(1);
        s.sender = PeerSender::new(ctrl, video, "test".into(), false);
        let display = DisplayInfo {
            display_id: "1".into(),
            ..Default::default()
        };
        let map = PeerSession::pch_window_map(&display);
        s.displays = vec![display];
        s.pch_window_maps.insert(map.display_id.clone(), map);
        s.apply_tracking_cmd(TrackingControlCmd::SetPchActive {
            active: true,
            show_cursor: false,
        })
        .await
        .unwrap();
        assert!(s.pending_pch_activation.is_some());
        assert!(s.pch_activated_at.is_none());
        let (_peer, rx) = mpsc::channel(1);
        tokio::select! {
            _ = s.run(rx, false) => panic!("session stopped before releasing capture"),
            result = tokio::time::timeout(PCH_CONFIRM_TIMEOUT * 2, commands.recv()) => {
                assert!(matches!(result.unwrap().unwrap(), TrackingControlCmd::ReleasePchCapture { .. }));
            }
        }
    }

    #[tokio::test]
    async fn pch_maps_and_handover_follow_monitor_sharing() {
        use crate::proto::ps_rpc::pico_connect::DisplayType;

        let mut s = wifi_session("swan", everything_on());
        s.app_connected = true;
        s.remote_switch_channel = Some(7);
        s.displays = ["1", "2"]
            .into_iter()
            .map(|id| DisplayInfo {
                display_id: id.into(),
                display_type: DisplayType::KDisplayTypePhysical as i32,
                ..Default::default()
            })
            .collect();
        let (ctrl, mut packets) = mpsc::channel(8);
        let (video, _frames) = mpsc::channel(1);
        s.sender = PeerSender::new(ctrl, video, "test".into(), false);
        let (tx, mut releases) = broadcast::channel(4);
        s.tracking_cmd_tx = Some(tx);

        fn event(packets: &mut mpsc::Receiver<TransportPacket>, kind: &str) -> EventMessage {
            let packet = packets.try_recv().unwrap();
            assert_eq!(packet.channel, 7);
            let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
            assert_eq!(event.event_type, kind.as_bytes());
            event
        }

        s.publish_display_layout().await.unwrap();
        event(&mut packets, event_types::UPDATE_DISPLAY_LAYOUT);
        event(&mut packets, event_types::PCH_WINDOW_MAP);
        event(&mut packets, event_types::PCH_WINDOW_MAP);

        let handover = || TrackingControlCmd::SetPchRequest {
            active: true,
            display_id: 2,
            pos_x: 1.0,
            pos_y: 0.5,
        };
        s.vdisp_mgr.set_shared_physical_for_test(vec!["1".into()]);
        // Reject a crossing queued ahead of the notification that removes the window.
        s.apply_tracking_cmd(handover()).await.unwrap();
        assert!(matches!(
            releases.try_recv().unwrap(),
            TrackingControlCmd::ReleasePchCapture { .. }
        ));
        assert!(packets.try_recv().is_err());

        s.publish_display_layout().await.unwrap();
        let layout = event(&mut packets, event_types::UPDATE_DISPLAY_LAYOUT);
        let layout = UpdateDisplayLayoutEvent::decode(layout.contents.as_slice()).unwrap();
        assert_eq!(layout.display_info.len(), 1);
        assert_eq!(layout.display_info[0].display_id, "1");
        let map = event(&mut packets, event_types::PCH_WINDOW_MAP);
        let map = PchWindowMapEvent::decode(map.contents.as_slice()).unwrap();
        assert_eq!(map.display_id, "2");
        assert!(map.delete);
        assert!(packets.try_recv().is_err());

        s.apply_tracking_cmd(TrackingControlCmd::SetPchRequest {
            active: false,
            display_id: 2,
            pos_x: 1.0,
            pos_y: 0.5,
        })
        .await
        .unwrap();
        let request = event(&mut packets, event_types::PCH_REQUEST);
        let request = PchRequestEvent::decode(request.contents.as_slice()).unwrap();
        assert!(!request.active);
        assert_eq!(request.cursor_screen_object_id, 1);
        event(&mut packets, event_types::INPUT_DEVICE_EVENT);

        s.vdisp_mgr
            .set_shared_physical_for_test(vec!["1".into(), "2".into()]);
        // A newly authorized screen cannot receive a handover until its map has been sent.
        s.apply_tracking_cmd(handover()).await.unwrap();
        assert!(matches!(
            releases.try_recv().unwrap(),
            TrackingControlCmd::ReleasePchCapture { .. }
        ));
        assert!(packets.try_recv().is_err());

        s.publish_display_layout().await.unwrap();
        let layout = event(&mut packets, event_types::UPDATE_DISPLAY_LAYOUT);
        let layout = UpdateDisplayLayoutEvent::decode(layout.contents.as_slice()).unwrap();
        assert_eq!(layout.display_info.len(), 2);
        let map = event(&mut packets, event_types::PCH_WINDOW_MAP);
        let map = PchWindowMapEvent::decode(map.contents.as_slice()).unwrap();
        assert_eq!(map.display_id, "2");
        assert!(!map.delete);
        s.apply_tracking_cmd(handover()).await.unwrap();
        let request = event(&mut packets, event_types::PCH_REQUEST);
        let request = PchRequestEvent::decode(request.contents.as_slice()).unwrap();
        assert!(request.active);
        assert_eq!(request.cursor_screen_object_id, 2);
    }

    #[tokio::test]
    async fn pch_handover_works_before_the_headset_opens_the_desktop() {
        for (cmd, expected) in [
            (
                TrackingControlCmd::SetPchRequest {
                    active: true,
                    display_id: 2,
                    pos_x: 1.0,
                    pos_y: 0.5,
                },
                2,
            ),
            (
                TrackingControlCmd::SetPchActive {
                    active: true,
                    show_cursor: false,
                },
                1,
            ),
        ] {
            let mut s = wifi_session("swan", everything_on());
            s.app_connected = true;
            s.remote_switch_channel = Some(7);
            // Neither displays nor window maps are known yet.
            s.displays.clear();
            let (ctrl, mut packets) = mpsc::channel(8);
            let (video, _frames) = mpsc::channel(1);
            s.sender = PeerSender::new(ctrl, video, "test".into(), false);

            s.apply_tracking_cmd(cmd).await.unwrap();
            let packet = packets.try_recv().unwrap();
            let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
            assert_eq!(event.event_type, event_types::PCH_REQUEST.as_bytes());
            let request = PchRequestEvent::decode(event.contents.as_slice()).unwrap();
            assert!(request.active);
            assert_eq!(request.cursor_screen_object_id, expected);
        }
    }

    #[tokio::test]
    async fn pch_returns_to_the_pc_when_the_active_target_is_unshared() {
        use crate::proto::ps_rpc::pico_connect::DisplayType;

        let mut s = wifi_session("swan", everything_on());
        s.app_connected = true;
        s.remote_switch_channel = Some(7);
        s.displays = ["1", "2", "3"]
            .into_iter()
            .map(|id| DisplayInfo {
                display_id: id.into(),
                display_type: DisplayType::KDisplayTypePhysical as i32,
                ..Default::default()
            })
            .collect();
        let status = Arc::new(RwLock::new(RuntimeState::default()));
        s.status = Some(Arc::clone(&status));
        let (ctrl, mut packets) = mpsc::channel(32);
        let (video, _frames) = mpsc::channel(1);
        s.sender = PeerSender::new(ctrl, video, "test".into(), false);
        let (tx, mut releases) = broadcast::channel(4);
        s.tracking_cmd_tx = Some(tx);
        s.publish_display_layout().await.unwrap();

        s.apply_tracking_cmd(TrackingControlCmd::SetPchRequest {
            active: true,
            display_id: 2,
            pos_x: 1.0,
            pos_y: 0.5,
        })
        .await
        .unwrap();
        let ack = make_event_message(
            event_types::PCH_ACTIVE,
            &PchActiveEvent {
                active: true,
                show_cursor: false,
            },
        );
        s.handle_switch_channel(7, Bytes::from(ack.encode_to_vec()))
            .await
            .unwrap();
        assert!(status.read().unwrap().pch_active);

        // Losing another display leaves the handover alone.
        s.vdisp_mgr
            .set_shared_physical_for_test(vec!["1".into(), "2".into()]);
        s.publish_display_layout().await.unwrap();
        assert!(releases.try_recv().is_err());
        assert!(status.read().unwrap().pch_active);

        while packets.try_recv().is_ok() {}
        s.vdisp_mgr.set_shared_physical_for_test(vec!["1".into()]);
        s.publish_display_layout().await.unwrap();
        assert!(matches!(
            releases.try_recv().unwrap(),
            TrackingControlCmd::ReleasePchCapture { .. }
        ));
        assert!(!s.pch_requested_by_pc);
        assert!(!status.read().unwrap().pch_active);
        // Nothing was awaiting confirmation, so the next crossing is not held back.
        assert!(s.pch_retry_after.is_none());
        let mut reset = None;
        while let Ok(packet) = packets.try_recv() {
            let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
            if event.event_type == event_types::PCH_REQUEST.as_bytes() {
                reset = Some(PchRequestEvent::decode(event.contents.as_slice()).unwrap());
            }
        }
        let reset = reset.expect("the headset is told to give the cursor back");
        assert!(!reset.active);
        assert_eq!(reset.cursor_screen_object_id, 1);
    }

    #[tokio::test]
    async fn pch_reset_before_display_detection_uses_the_legacy_display_id() {
        let mut s = wifi_session("swan", everything_on());
        s.app_connected = true;
        s.remote_switch_channel = Some(7);
        let (ctrl, mut packets) = mpsc::channel(4);
        let (video, _frames) = mpsc::channel(1);
        s.sender = PeerSender::new(ctrl, video, "test".into(), false);

        let ack = make_event_message(
            event_types::PCH_ACTIVE,
            &PchActiveEvent {
                active: true,
                show_cursor: false,
            },
        );
        s.handle_switch_channel(7, Bytes::from(ack.encode_to_vec()))
            .await
            .unwrap();

        let packet = packets.try_recv().unwrap();
        let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
        assert_eq!(event.event_type, event_types::PCH_REQUEST.as_bytes());
        let reset = PchRequestEvent::decode(event.contents.as_slice()).unwrap();
        assert!(!reset.active);
        assert_eq!(reset.cursor_screen_object_id, 1);
        assert!(packets.try_recv().is_err());
    }

    #[tokio::test]
    async fn pch_rejects_a_late_ack_after_its_target_is_unshared() {
        use crate::proto::ps_rpc::pico_connect::DisplayType;

        for publish_before_ack in [true, false] {
            let mut s = wifi_session("swan", everything_on());
            s.app_connected = true;
            s.remote_switch_channel = Some(7);
            s.displays = ["1", "2"]
                .into_iter()
                .map(|id| DisplayInfo {
                    display_id: id.into(),
                    display_type: DisplayType::KDisplayTypePhysical as i32,
                    ..Default::default()
                })
                .collect();
            let status = Arc::new(RwLock::new(RuntimeState::default()));
            s.status = Some(Arc::clone(&status));
            let (ctrl, mut packets) = mpsc::channel(8);
            let (video, _frames) = mpsc::channel(1);
            s.sender = PeerSender::new(ctrl, video, "test".into(), false);
            let (tx, mut releases) = broadcast::channel(4);
            s.tracking_cmd_tx = Some(tx);

            s.publish_display_layout().await.unwrap();
            while packets.try_recv().is_ok() {}
            let handover = |display_id| TrackingControlCmd::SetPchRequest {
                active: true,
                display_id,
                pos_x: 1.0,
                pos_y: 0.5,
            };
            let check_release = |commands: &mut broadcast::Receiver<TrackingControlCmd>| {
                assert!(matches!(
                    commands.try_recv().unwrap(),
                    TrackingControlCmd::ReleasePchCapture { .. }
                ));
            };
            s.apply_tracking_cmd(handover(2)).await.unwrap();
            assert_eq!(s.pending_pch_activation.as_ref().unwrap().display_id, 2);
            assert!(packets.try_recv().is_ok());

            // A second edge cannot replace a request that still awaits confirmation.
            s.apply_tracking_cmd(handover(1)).await.unwrap();
            assert_eq!(s.pending_pch_activation.as_ref().unwrap().display_id, 2);
            assert!(packets.try_recv().is_err());

            s.vdisp_mgr.set_shared_physical_for_test(vec!["1".into()]);
            if publish_before_ack {
                s.publish_display_layout().await.unwrap();
                assert!(s.pending_pch_activation.is_none());
                check_release(&mut releases);

                // A different edge is hit before the old request's ACK arrives.
                s.apply_tracking_cmd(handover(1)).await.unwrap();
                assert!(s.pending_pch_activation.is_none());
                check_release(&mut releases);
            }

            let ack = make_event_message(
                event_types::PCH_ACTIVE,
                &PchActiveEvent {
                    active: true,
                    show_cursor: false,
                },
            );
            let ack = Bytes::from(ack.encode_to_vec());
            s.handle_switch_channel(7, ack.clone()).await.unwrap();

            if !publish_before_ack {
                check_release(&mut releases);
            }
            assert!(releases.try_recv().is_err());
            assert!(s.pending_pch_activation.is_none());
            assert!(s.pch_activated_at.is_none());
            assert!(!s.pch_requested_by_pc);
            assert!(!status.read().unwrap().pch_active);
            let mut reset = false;
            while let Ok(packet) = packets.try_recv() {
                let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
                assert_ne!(event.event_type, event_types::PCH_ACTIVE.as_bytes());
                if event.event_type == event_types::PCH_REQUEST.as_bytes() {
                    let request = PchRequestEvent::decode(event.contents.as_slice()).unwrap();
                    assert!(!request.active);
                    reset = true;
                }
            }
            assert!(reset);

            // Receiving one late ACK does not let a duplicate confirm the next handover.
            s.apply_tracking_cmd(handover(1)).await.unwrap();
            assert!(packets.try_recv().is_err());
            check_release(&mut releases);

            // Show the handover works again after the retry window.
            s.pch_retry_after = Some(tokio::time::Instant::now());
            s.apply_tracking_cmd(handover(1)).await.unwrap();
            let packet = packets.try_recv().unwrap();
            let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
            assert_eq!(event.event_type, event_types::PCH_REQUEST.as_bytes());
            let request = PchRequestEvent::decode(event.contents.as_slice()).unwrap();
            assert!(request.active);
            assert_eq!(request.cursor_screen_object_id, 1);

            s.handle_switch_channel(7, ack.clone()).await.unwrap();
            let activated_at = s.pch_activated_at.unwrap();
            assert!(status.read().unwrap().pch_active);

            // An ACK retry gets the same confirmation without restarting the handover.
            s.handle_switch_channel(7, ack).await.unwrap();
            assert_eq!(s.pch_activated_at, Some(activated_at));
            for _ in 0..2 {
                let packet = packets.try_recv().unwrap();
                let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
                assert_eq!(event.event_type, event_types::PCH_ACTIVE.as_bytes());
                assert!(
                    PchActiveEvent::decode(event.contents.as_slice())
                        .unwrap()
                        .active
                );
            }
            assert!(packets.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn connect10_releases_pch_instead_of_awaiting_confirmation() {
        let mut s = wifi_session("PICO 4 Ultra", everything_on());
        s.app_connected = true;
        let (tx, mut commands) = broadcast::channel(4);
        s.tracking_cmd_tx = Some(tx);
        s.apply_tracking_cmd(TrackingControlCmd::SetPchRequest {
            active: true,
            display_id: 1,
            pos_x: 0.5,
            pos_y: 0.5,
        })
        .await
        .unwrap();
        assert!(s.pending_pch_activation.is_none());
        assert!(!s.pch_requested_by_pc);
        assert!(matches!(
            commands.try_recv().unwrap(),
            TrackingControlCmd::ReleasePchCapture { .. }
        ));
    }

    #[test]
    fn sdk_1067_video_codec_config_omits_modern_wire_tags() {
        let codec = VideoCodecConfig {
            video_codec_type: VideoCodecType::KH265 as i32,
            width: 1920,
            height: 1080,
            bitrate_kbps: 30_000,
            fps: 90,
            slice_enabled: false,
            gop: 90,
            bit_depth: VideoBitDepth::K10Bit as i32,
        };
        let expected = VideoCodecConfig {
            gop: 0, bit_depth: 0, ..codec.clone()
        }.encode_to_vec();
        for version in ["10.6.6", "10.6.7", "10.6.7.1"] {
            let legacy = ProtocolProfile::from_version(version).wire_video_codec_config(codec.clone());
            assert_eq!(legacy.encode_to_vec(), expected);
            assert_eq!(legacy.gop, 0);
            assert_eq!(legacy.bit_depth, 0);
        }
        let modern = ProtocolProfile::Modern20.wire_video_codec_config(codec.clone());
        assert_eq!(modern, codec);
        assert_ne!(modern.encode_to_vec(), expected);
        assert_eq!(codec.gop, 90);
    }

    #[test]
    fn legacy_profile_gates_wire_features_without_erasing_saved_settings() {
        let mut cfg = ServerConfig::default();
        cfg.app_version_name = Some("10.6.7".into());
        cfg.dpvr_mode = true;
        cfg.bit_depth_10 = true;
        cfg.pch_enabled = true;
        cfg.pch_edge_capture = true;
        cfg.stream_live_gaze = true;
        // Clipboard sharing is opt-in; explicitly enable it to test legacy gating.
        assert!(!cfg.desktop_clipboard);
        cfg.desktop_clipboard = true;
        let json: serde_json::Value = serde_json::from_str(&cfg.connection_config_json_for(true, Some("swan"))).unwrap();
        assert_eq!(json["game"]["dpMode"], 0);
        assert_eq!(json["game"]["bitDepth"], 8);
        assert_eq!(json["connect"]["autoKmReverseControl"], false);
        assert_eq!(json["desktop"]["clipboard"], false);
        assert!(cfg.dpvr_mode && cfg.bit_depth_10 && cfg.pch_enabled && cfg.stream_live_gaze && cfg.desktop_clipboard);
        let mut runtime = cfg.clone();
        runtime.restrict_protocol_features(Some("swan"));
        assert!(!runtime.desktop_clipboard && !runtime.dpvr_mode && !runtime.bit_depth_10 && !runtime.pch_enabled && !runtime.pch_edge_capture && !runtime.stream_live_gaze);
        cfg.app_version_name = Some(DEFAULT_APP_VERSION.into());
        let json: serde_json::Value = serde_json::from_str(&cfg.connection_config_json_for(true, Some("swan"))).unwrap();
        assert_eq!(json["connect"]["autoKmReverseControl"], true);
        assert_eq!(json["desktop"]["clipboard"], true);
        assert_ne!(json["game"]["dpMode"], 0);
    }

    #[test]
    fn full_config_push_carries_the_live_clipboard_switch() {
        let (tx, rx) = watch::channel(false);
        let (ctrl, _) = mpsc::channel(1);
        let (video, _) = mpsc::channel(1);
        let sender = PeerSender::new(ctrl, video, "test".into(), false);
        let mut s = PeerSession::new(ServerConfig::default(), sender, VrTrackingHub::new())
            .with_clipboard(rx);
        s.hmd_device_info = Some(DeviceInfo {
            device_name: "swan".into(),
            ..Default::default()
        });
        let json = r#"{"desktop":{"sharpenRate":0.5,"clipboard":true}}"#;
        for enabled in [false, true] {
            tx.send_replace(enabled);
            let v: serde_json::Value =
                serde_json::from_str(&s.sanitize_config_json(json.into())).unwrap();
            assert_eq!(v["desktop"]["clipboard"], enabled);
            assert_eq!(v["desktop"]["sharpenRate"], 0.5);
        }
        s.cfg.app_version_name = Some("10.6.6".into());
        let v: serde_json::Value =
            serde_json::from_str(&s.sanitize_config_json(json.into())).unwrap();
        assert_eq!(v["desktop"]["clipboard"], false);
    }

    #[test]
    fn headset_capability_mappings_match_hardware() {
        assert!(!device_supports_eye_tracking(Some("PICO 4 Ultra")));
        assert!(!device_supports_eye_tracking(Some(" A9210 ")));
        assert!(!device_supports_eye_tracking(Some("p4u")));
        assert!(!device_supports_eye_tracking(Some("PICO 4")));
        assert!(!device_supports_eye_tracking(Some("A8110")));
        assert!(!device_supports_eye_tracking(Some("PICO Neo 3")));
        assert!(!device_supports_eye_tracking(Some("PICO Neo 3 Link")));
        assert!(!device_supports_eye_tracking(Some("A7H10")));
        assert!(device_supports_eye_tracking(Some("PICO 4 Pro")));
        assert!(device_supports_eye_tracking(Some("PICO 4 Enterprise")));
        assert!(device_supports_eye_tracking(Some("PICO Neo 3 Pro Eye")));
        assert!(device_supports_eye_tracking(Some("PICO Space Pro")));
        assert!(device_supports_eye_tracking(None));
        assert!(!device_supports_face_tracking(Some("PICO 4 Ultra")));
        assert!(!device_supports_face_tracking(Some("PICO Neo 3 Pro Eye")));
        assert!(device_supports_face_tracking(Some("PICO 4 Enterprise")));
        assert!(device_supports_face_tracking(None));

        assert!(!device_supports_av1(Some("PICO Neo 3")));
        assert!(!device_supports_av1(Some("PICO 4")));
        assert!(!device_supports_av1(Some("PICO 4 Pro")));
        assert!(!device_supports_av1(Some("PICO 4 Enterprise")));
        assert!(device_supports_av1(Some("PICO 4 Ultra")));
        assert!(device_supports_av1(Some("A9210")));
        assert!(device_supports_av1(Some("PICO Space Pro")));
        assert!(device_supports_av1(None));

        let mut cfg = ServerConfig::default();
        cfg.codec = VideoCodecType::KAv1;
        assert_eq!(cfg.effective_codec_for(Some("PICO 4 Pro")), VideoCodecType::KH265);
        assert_eq!(cfg.effective_codec_for(Some("PICO 4 Ultra")), VideoCodecType::KAv1);
    }
}


/// PICO 4 Ultra per-eye physical panel resolution (its 4320x2160 display split across two eyes).
pub const P4U_PER_EYE_RES: u32 = 2160;
pub const P4U_TCP_DEFAULT_MAX_BITRATE_KBPS: u32 = 120_000;
/// Experimental configurable total VR bitrate ceiling (both eyes).
pub const MAX_VR_BITRATE_KBPS: u32 = 1_200_000;
/// Automatic USB link-speed caps and startup targets for total VR bitrate (both eyes).
pub const USB_HIGH_SPEED_VR_INITIAL_BITRATE_KBPS: u32 = 40_000;
pub const USB_HIGH_SPEED_VR_MAX_BITRATE_KBPS: u32 = 80_000;
pub const USB_UNKNOWN_SPEED_VR_INITIAL_BITRATE_KBPS: u32 = 40_000;
pub const USB_UNKNOWN_SPEED_VR_MAX_BITRATE_KBPS: u32 = 80_000;
pub const USB_SUPERSPEED_FIXED_AADT_VR_INITIAL_BITRATE_KBPS: u32 = 150_000;
pub const USB_SUPERSPEED_FIXED_AADT_VR_MAX_BITRATE_KBPS: u32 = 300_000;
pub const USB_SUPERSPEED_VR_MAX_BITRATE_KBPS: u32 = 600_000;
/// Configurable desktop-over-TCP ceiling, not a network or encoder guarantee.
pub const MAX_DESKTOP_BITRATE_KBPS: u32 = 1_000_000;
pub const DESKTOP_UNLOCKED_MAX_KBPS: u32 = 300_000;
const MAX_USB_DESKTOP_BITRATE_KBPS: u32 = 20_000;

pub(crate) fn desktop_target_kbps(host: u32, peer: i32, usb: bool, native_nvenc: bool, native_qsv: bool) -> u32 {
    let requested = u32::try_from(peer).ok().filter(|&v| v > 0).unwrap_or(host);
    if usb {
        return requested.clamp(4_000, MAX_USB_DESKTOP_BITRATE_KBPS);
    }
    let previous_cap = if native_nvenc { 80_000 } else { 60_000 };
    // A higher host value explicitly opts in. A headset request alone cannot
    // raise the old ceiling for existing configs or exceed the host's opt-in value.
    if host > previous_cap {
        return host.min(MAX_DESKTOP_BITRATE_KBPS);
    }
    let target = if native_nvenc || native_qsv { requested.max(host) } else { requested };
    target.clamp(4_000, previous_cap)
}

/// Compute ET-AADT + Fixed-AADT encoded dimension for modern 20.6.7+ headsets.
pub(crate) fn calc_et_aadt_dim(render_dim: u32, large_size: bool) -> u32 {
    let raw = if large_size {
        (render_dim * 5) / 12
    } else {
        render_dim / 2
    };
    ((raw + 31) & !63).max(320)
}

/// Compute Fixed-AADT encoded dimension for 10.6.6 (PICO 4 Ultra) headsets, matching
/// `AADTProcessorHelper::CalculateAADTResolution` + `AlignValue(..., 64)`.
pub(crate) fn calc_fixed_aadt_dim(render_dim: u32, large_size: bool) -> u32 {
    let raw = if large_size {
        (render_dim * 11) / 20
    } else {
        (render_dim * 2) / 3
    };
    ((raw + 63) & !63).max(320)
}

// This runs before every session select (pose/input/audio as well as control).
// Compare the borrowed name first; only allocate when the normalized name changes.
fn update_render_size_device_name(cached: &mut Option<String>, device: Option<&str>) -> bool {
    let device = device.map(str::trim);
    let unchanged = match (device, cached.as_deref()) {
        (Some(name), Some(old)) => name.eq_ignore_ascii_case(old),
        (None, None) => true,
        _ => false,
    };
    if unchanged {
        return false;
    }
    *cached = device.map(str::to_ascii_lowercase);
    true
}

fn is_p4u_device_name(name: &str) -> bool {
    ["PICO 4 Ultra", "A9210", "P4U"]
        .iter()
        .any(|n| name.trim().eq_ignore_ascii_case(n))
}

fn device_supports_face_tracking(peer_name: Option<&str>) -> bool {
    let Some(raw)=peer_name else {return true;};
    let n=raw.trim();
    // Neo 3 Pro Eye has eye tracking, not facial/lip cameras.
    device_supports_eye_tracking(Some(n)) && !n.eq_ignore_ascii_case("PICO Neo 3 Pro Eye")
}

fn device_supports_eye_tracking(peer_name: Option<&str>) -> bool {
    let Some(raw) = peer_name else {
        return true;
    };
    let n = raw.trim();
    if is_p4u_device_name(n) {
        return false;
    }
    // PICO 4 (non-Pro/Enterprise) and PICO Neo 3 (non-Pro Eye) lack eye-tracking cameras.
    ![
        "PICO 4",
        "A8110",
        "PICO Neo 3",
        "PICO Neo 3 Link",
        "PICO Neo 3 Pro",
        "A7H10",
    ]
    .iter()
    .any(|m| n.eq_ignore_ascii_case(m))
}

/// Official PICO Connect (`DeviceUtil.c().ordinal() >= PICO4S_SERIES`) restricts AV1 decode to
/// PICO 4 Ultra (`PICO4S_SERIES`) and newer (`PICO Space Pro`); older Neo 3 / PICO 4 / 4 Pro
/// headsets do not support AV1 streaming.
pub fn device_supports_av1(peer_name: Option<&str>) -> bool {
    let Some(raw) = peer_name else {
        return true;
    };
    let n = raw.trim().to_ascii_lowercase();
    if n.starts_with("pico neo 3") || n == "a7h10" || n == "a8110" {
        return false;
    }
    if n == "pico 4" || n == "pico 4 pro" || n == "pico 4 enterprise" {
        return false;
    }
    true
}

/// Whether a headset reporting the given PICO Connect app version uses Fixed-AADT expansion
/// (`PipeConfig[0] = 1` / `3`) without ET-AADT (`10.6.6` / PICO 4 Ultra).
fn headset_uses_fixed_aadt_only(reported_app_version: &str) -> bool {
    reported_app_version.starts_with("10.6.")
}

#[cfg(test)]
mod foveated_warp_tests {
    use super::{calc_et_aadt_dim, calc_fixed_aadt_dim, headset_uses_fixed_aadt_only};

    fn fwd_c1(u: f32) -> f32 {
        if u < 0.25 {
            2.0 * u * u
        } else if u <= 0.75 {
            1.5 * (u - 0.25) + 0.125
        } else {
            let t = 1.0 - u;
            1.0 - 2.0 * t * t
        }
    }

    fn inv_c1(v: f32) -> f32 {
        if v <= 0.125 {
            (v * 0.5).max(0.0).sqrt()
        } else if v <= 0.875 {
            (v - 0.125) * (2.0 / 3.0) + 0.25
        } else {
            1.0 - ((1.0 - v) * 0.5).max(0.0).sqrt()
        }
    }

    fn fwd_c2(u: f32) -> f32 {
        let a = (2.0f32 / 11.0) / (0.325 * 0.325);
        if u < 0.325 {
            a * u * u
        } else if u <= 0.675 {
            (u - 0.325) * (20.0 / 11.0) + (2.0 / 11.0)
        } else {
            let t = 1.0 - u;
            1.0 - a * t * t
        }
    }

    fn inv_c2(v: f32) -> f32 {
        let y_lo = 2.0f32 / 11.0;
        let y_hi = 9.0f32 / 11.0;
        let inv_a = 0.325f32 * 0.325 * 5.5;
        if v <= y_lo {
            (v * inv_a).max(0.0).sqrt()
        } else if v <= y_hi {
            (v - y_lo) * 0.55 + 0.325
        } else {
            1.0 - ((1.0 - v) * inv_a).max(0.0).sqrt()
        }
    }

    #[test]
    fn pico_4_ultra_uses_fixed_aadt_only() {
        assert!(headset_uses_fixed_aadt_only("10.6.6"));
        assert!(!headset_uses_fixed_aadt_only(crate::session::DEFAULT_APP_VERSION));
        assert!(!headset_uses_fixed_aadt_only(""));
        assert!(!headset_uses_fixed_aadt_only("10.4.5"));
    }

    #[test]
    fn fixed_aadt_dimensions_match_10_6_6_alignment() {
        assert_eq!(calc_fixed_aadt_dim(2160, false), 1472);
        assert_eq!(calc_fixed_aadt_dim(2208, false), 1472);
        assert_eq!(calc_fixed_aadt_dim(2592, false), 1728);
        assert_eq!(calc_fixed_aadt_dim(3120, true), 1728);
        assert_eq!(calc_fixed_aadt_dim(3480, true), 1920);
        assert_eq!(calc_fixed_aadt_dim(3840, true), 2112);

        // Modern ET-AADT dimensions remain unchanged
        assert_eq!(calc_et_aadt_dim(2592, false), 1280);
        assert_eq!(calc_et_aadt_dim(3840, true), 1600);
    }

    #[test]
    fn fixed_aadt_curves_invert_cleanly() {
        for i in 0..=1000 {
            let u = i as f32 / 1000.0;
            let rt1 = inv_c1(fwd_c1(u));
            assert!(
                (rt1 - u).abs() < 1e-5,
                "Curve 1 round-trip mismatch at u={u}: got {rt1}"
            );
            let rt2 = inv_c2(fwd_c2(u));
            assert!(
                (rt2 - u).abs() < 1e-5,
                "Curve 2 round-trip mismatch at u={u}: got {rt2}"
            );
        }
    }
}

/// Fit the active video to the requested envelope without changing the
/// rotated monitor's aspect ratio. Codec alignment is handled independently.
fn fit_desktop_content(req_w: f64, req_h: f64, native_w: u32, native_h: u32) -> (u32, u32) {
    let nw = f64::from(native_w.max(1));
    let nh = f64::from(native_h.max(1));
    let scale = (req_w / nw).min(req_h / nh).min(4096.0 / nw).min(4096.0 / nh).min(1.0);
    let even = |v: f64, min: f64| ((v / 2.0).round() * 2.0).clamp(min, 4096.0) as u32;
    (even(nw * scale, 320.0), even(nh * scale, 240.0))
}

// PICO's APK can normalize input across the entire padded decoder texture.
// Default to correcting this; users of firmware that already normalizes to
// the cropped active content can explicitly disable the extra correction.
fn desktop_coded_input(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_none_or(|v| v != "0")
}

#[derive(Debug, PartialEq, Eq)]
struct DesktopStreamGeometry {
    coded_width: u32,
    render_width: u32,
    pad_right: u32,
    input_pad: u32,
}
impl DesktopStreamGeometry {
    fn new(width: u32, pad_right: u32, separate: bool, coded_input: bool) -> Self {
        let coded_width = width + pad_right;
        Self {
            coded_width,
            render_width: if separate { width } else { coded_width },
            pad_right,
            // Keep input geometry independent of render geometry: PICO may
            // report coordinates in the padded texture even when rendering the
            // active image. Only apply compensation if actual padding exists.
            input_pad: if !separate || coded_input { pad_right } else { 0 },
        }
    }
}

fn normalize_selection(sel: &EncoderSelection) -> (EncoderBackend, Option<String>) {
    if sel.gpu.as_deref().is_some_and(|s| s.starts_with("GPU-")) {
        return (sel.backend, sel.gpu.clone());
    }
    if sel.backend == EncoderBackend::Auto || sel.gpu.is_some() {
        if let Ok(resolved) = crate::media::gpu::resolve_selection(sel) {
            return resolved;
        }
    }
    (sel.backend, sel.gpu.clone())
}

fn resolve_display_encoder_with<F>(
    cfg: &ServerConfig,
    physical_output: Option<&str>,
    nearest_lookup: F,
) -> (EncoderBackend, Option<String>)
where
    F: FnOnce(&str) -> Option<EncoderSelection>,
{
    if let Some(name) = physical_output {
        if let Some(sel) = cfg.display_encoders.get(name) {
            return normalize_selection(sel);
        }
        if cfg.encoder_routing == EncoderRouting::Nearest
            && let Some(nearest) = nearest_lookup(name)
        {
            return normalize_selection(&nearest);
        }
    }
    (cfg.encoder_backend, cfg.encoder_gpu.clone())
}

pub(crate) fn desktop_video_codec_for(
    cfg: &ServerConfig,
    peer_name: Option<&str>,
    backend: EncoderBackend,
) -> VideoCodecType {
    let base_codec = cfg.effective_codec_for(peer_name);
    if base_codec == VideoCodecType::KH265
        && backend == EncoderBackend::Auto
        && crate::media::encoder::effective_backend(backend) == EncoderBackend::Vaapi
        && crate::desktop::capture::vaapi_hevc_lacks_pframes()
    {
        VideoCodecType::KH264
    } else {
        base_codec
    }
}

fn separate_desktop_geometry_for(
    cfg: &ServerConfig,
    peer_name: Option<&str>,
    backend: EncoderBackend,
    device: Option<&str>,
) -> bool {
    crate::desktop::capture::native_nvenc_device(device)
        && desktop_video_codec_for(cfg, peer_name, backend) == VideoCodecType::KH265
        && crate::desktop::capture::native_desktop_separate_geometry(cfg.capture_source, backend)
}

/// Compute right-side black padding (in pixels) for NVENC HEVC so `coded_width`
/// is 32px-aligned without scaling the desktop content or smearing the right edge.
pub(crate) fn nvenc_hevc_pad_right(width: u32, codec: VideoCodecType, backend: EncoderBackend) -> u32 {
    if codec == VideoCodecType::KH265
        && crate::media::encoder::effective_backend(backend) == EncoderBackend::Nvenc
        && !width.is_multiple_of(32)
    {
        ((width + 31) & !31) - width
    } else {
        0
    }
}

// Diagnostic compatibility mode: keep the saved host targets as upper bounds
// but do not exceed the headset's requested decoding workload. Do not change
// the normal host-driven policy until it is validated on actual headsets.
fn desktop_peer_limits_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PICO_DESKTOP_PEER_LIMITS").is_some_and(|v| v == "1"))
}

fn desktop_peer_fps(host: u32, requested: i32) -> u32 {
    let Ok(rate) = u32::try_from(requested) else { return host; };
    if rate == 0 { return host; }
    let rate = if rate > 1000 { (rate + 500) / 1000 } else { rate };
    host.min(rate.max(15))
}

fn desktop_peer_bitrate(host: u32, requested: i32) -> u32 {
    let Ok(rate) = u32::try_from(requested) else { return host; };
    if rate == 0 { return host; }
    // The desktop budget allocator and GStreamer paths require a 4 Mbps floor.
    host.min(rate.max(budget::FLOOR))
}

#[cfg(test)]
#[test]
fn desktop_peer_limits_handle_millihertz_and_budget_floor() {
    assert_eq!(desktop_peer_fps(90, 30), 30);
    assert_eq!(desktop_peer_fps(90, 60_000), 60);
    assert_eq!(desktop_peer_fps(60, 90), 60);
    assert_eq!(desktop_peer_fps(60, 0), 60);
    assert_eq!(desktop_peer_bitrate(80_000, 9_216), 9_216);
    assert_eq!(desktop_peer_bitrate(20_000, 3_200), 4_000);
    assert_eq!(desktop_peer_bitrate(20_000, 0), 20_000);
}

// Physical output refresh, not the headset's request, sets the default cadence.
// A host ceiling allows trading smoothness for encoder/network headroom.
fn desktop_stream_fps(refresh_mhz: i32, request: i32, limit: u32) -> u32 {
    crate::refresh_rate::desktop_target_fps(refresh_mhz, request, limit)
}

fn sort_video_streams_by_display(streams: &mut [VideoStream]) {
    streams.sort_by(|a, b| {
        let a_num = std::str::from_utf8(&a.description)
            .ok()
            .and_then(|s| s.parse::<u32>().ok());
        let b_num = std::str::from_utf8(&b.description)
            .ok()
            .and_then(|s| s.parse::<u32>().ok());
        (a_num, &a.description).cmp(&(b_num, &b.description))
    });
}

#[cfg(test)]
#[test]
fn desktop_rate_follows_output_with_optional_cap() {
    assert_eq!(desktop_stream_fps(59_997, 30, 0), 60);
    assert_eq!(desktop_stream_fps(165_002, 30, 0), 165);
    assert_eq!(desktop_stream_fps(165_002, 30, 60), 60);
    assert_eq!(desktop_stream_fps(0, 30_000, 0), 30);
    assert_eq!(desktop_stream_fps(0, 0, 0), 60);
}

#[cfg(test)]
mod refresh_cap_tests {
    use super::*;
    #[test]
    fn desktop_tcp_can_reach_one_gigabit_but_usb_stays_capped() {
        assert_eq!(desktop_target_kbps(1_000_000, 0, false, false, false), 1_000_000);
        assert_eq!(desktop_target_kbps(1_000_000, 30_000, false, true, false), 1_000_000);
        assert_eq!(desktop_target_kbps(1_000_000, 30_000, false, false, false), 1_000_000);
        assert_eq!(desktop_target_kbps(912_345, i32::MAX, false, false, true), 912_345);
        assert_eq!(desktop_target_kbps(u32::MAX, 0, false, false, false), 1_000_000);
        assert_eq!(desktop_target_kbps(30_000, i32::MAX, false, true, false), 80_000);
        assert_eq!(desktop_target_kbps(30_000, i32::MAX, false, false, false), 60_000);
        assert_eq!(desktop_target_kbps(1_000_000, 1_000_000, true, false, false), 20_000);
    }

    #[test]
    fn wifi_initial_is_bounded_by_the_selected_stereo_limit() {
        let mut cfg = ServerConfig {
            vr_bitrate_kbps: 970_000,
            p4u_tcp_max_bitrate_kbps: 1_100_000,
            ..Default::default()
        };
        assert_eq!(cfg.wireless_vr_initial_max_kbps(), 970_000);
        assert_eq!(cfg.wireless_vr_initial_kbps(), 970_000);
        cfg.p4u_tcp_max_bitrate_kbps = 912_345;
        assert_eq!(cfg.wireless_vr_initial_kbps(), 912_345);
        assert_eq!(cfg.vr_eye_rates(true, None), (456_172, 485_000));
        assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::SuperSpeed)), (75_000, 150_000));
    }

    #[test]
    fn vr_bitrate_startup_cap_is_specific_to_fixed_aadt_tcp() {
        let mut cfg = ServerConfig::default();
        assert!(cfg.auto_bitrate);
        assert_eq!(cfg.vr_eye_rates(true, None), (60_000, 100_000));
        assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::SuperSpeed)), (75_000, 100_000));
        assert_eq!(cfg.vr_eye_rates(false, None), (100_000, 100_000));
        cfg.vr_bitrate_kbps = 70_000;
        assert_eq!(cfg.vr_eye_rates(true, None), (35_000, 35_000));
        cfg.vr_bitrate_kbps = u32::MAX;
        assert_eq!(cfg.vr_eye_rates(true, None), (60_000, 600_000));
    }

    #[test]
    fn usb_vr_bitrate_protection_caps_by_link_speed_and_headset() {
        let mut cfg = ServerConfig {
            vr_bitrate_kbps: 1_000_000,
            p4u_tcp_max_bitrate_kbps: 100_000,
            ..Default::default()
        };
        assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::HighSpeed)), (20_000, 40_000));
        assert_eq!(cfg.vr_eye_rates(false, Some(UsbLinkSpeed::HighSpeed)), (20_000, 40_000));
        assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::Unknown)), (20_000, 40_000));
        assert_eq!(cfg.vr_eye_rates(false, Some(UsbLinkSpeed::Unknown)), (20_000, 40_000));
        assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::SuperSpeed)), (75_000, 150_000));
        assert_eq!(cfg.vr_eye_rates(false, Some(UsbLinkSpeed::SuperSpeed)), (300_000, 300_000));
        // Lower user bitrate stays respected without applying the Wi-Fi initial limit.
        cfg.vr_bitrate_kbps = 30_000;
        cfg.p4u_tcp_max_bitrate_kbps = 20_000;
        assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::HighSpeed)), (15_000, 15_000));
        assert_eq!(cfg.vr_eye_rates(true, Some(UsbLinkSpeed::SuperSpeed)), (15_000, 15_000));
    }

    pub(super) async fn loopback_stereo() -> (PeerSession, tokio::net::TcpStream, mpsc::Receiver<TransportPacket>) {
        use tokio::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, addr) = listener.accept().await.unwrap();
        let (sender, rx) = crate::transport::tcp::spawn_tcp_transport(stream, addr);
        let hub = VrTrackingHub::new();
        let mut session = PeerSession::new(ServerConfig::default(), sender, hub.clone());
        hub.claim(session.session_id);
        hub.set_stream_encoder(2, 60_000);
        session.vr_abr = Some(VrBitrate {
            control: AdaptiveBitrate::stereo(60_000, 100_000),
            initial: 60_000,
            channels: [Arc::new(AtomicU8::new(7)), Arc::new(AtomicU8::new(8))],
            bound: [0; 2],
        });
        session.adapt_vr_bitrate();
        (session, client, rx)
    }

    fn desktop_ack(s: &PeerSession) -> SetStreamingSessionParamResponse {
        let plan = s.pending_desktop.as_ref().unwrap();
        let mut sp = plan.proposal.clone();
        for (i, stream) in sp.video_streams.iter_mut().enumerate() {
            let cc = stream.connection_config.as_mut().unwrap();
            cc.direction = Direction::KReceive as i32;
            cc.channel = s.video_tx_channels.get(&stream.stream_id)
                .map_or(20 + i as u32, |(ch, _)| ch.load(Ordering::Relaxed) as u32);
        }
        for (i, stream) in sp.audio_streams.iter_mut().enumerate() {
            if let Some(cc) = &mut stream.connection_config {
                cc.channel = 50 + i as u32;
                cc.direction = if cc.direction == Direction::KSend as i32 {
                    Direction::KReceive as i32
                } else { Direction::KSend as i32 };
            }
        }
        sp.audio_streams.retain(|a| a.connection_config.is_some());
        sp.event_streams[0].connection_config.as_mut().unwrap().channel = 60;
        SetStreamingSessionParamResponse {
            request_id: plan.request_id.clone(),
            result: ok_result(),
            session_param: Some(sp),
            content_type: StreamingContentType::KStreamingContentDesktop as i32,
        }
    }

    async fn deliver_ack(s: &mut PeerSession, ack: &SetStreamingSessionParamResponse) {
        let kind = event_types::SET_STREAMING_SESSION_PARAM_RESP;
        s.dispatch_switch_event(kind, &make_event_message(kind, ack), None, 1).await.unwrap();
    }

    #[tokio::test]
    async fn desktop_budget_ack_rejects_partial_stale_duplicate_and_late_replies() {
        let (mut s, _client, _rx) = loopback_stereo().await;
        s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
        s.remote_switch_channel = Some(1);
        let param = DisplayStreamingParam { display_id: "1".into(), ..Default::default() };
        let roles = s.channel_roles.len();
        for case in 0..8 {
            s.start_desktop_streaming(std::slice::from_ref(&param)).await.unwrap();
            let mut ack = desktop_ack(&s);
            assert!(s.active_desktop.is_empty() && s.desktop_demands.is_empty());
            assert!(s.start_desktop_streaming(std::slice::from_ref(&param)).await.is_err());
            let sp = ack.session_param.as_mut().unwrap();
            match case {
                0 => ack.result = err_result(-1, "rejected"),
                1 => sp.video_streams.clear(),
                2 => sp.session_id.clear(),
                3 => sp.video_streams[0].connection_config.as_mut().unwrap().direction = Direction::KSend as i32,
                4 => sp.video_streams[0].connection_config.as_mut().unwrap().channel = 60,
                5 => s.pending_desktop.as_mut().unwrap().deadline = tokio::time::Instant::now(),
                6 => s.stop_desktop_video_only(None),
                _ => {
                    ack.request_id.clear();
                    deliver_ack(&mut s, &ack).await;
                    assert!(s.pending_desktop.is_some());
                    s.stop_desktop_streaming();
                }
            }
            deliver_ack(&mut s, &ack).await;
            assert!(s.pending_desktop.is_none() && s.active_desktop.is_empty());
            assert_eq!(s.channel_roles.len(), roles);
        }
    }

    #[tokio::test]
    async fn desktop_budget_usb_ack_keeps_the_peer_ceiling() {
        let (ctrl, mut requests) = mpsc::channel(10);
        let (video, _rx) = mpsc::channel(2);
        let sender = PeerSender::new(ctrl, video, "usb".into(), true);
        let mut s = PeerSession::new(ServerConfig::default(), sender, VrTrackingHub::new());
        s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
        s.remote_switch_channel = Some(1);
        s.active_audio_streams.push(Default::default());
        s.app_connected = true;
        let kind = event_types::START_DISPLAY_STREAMING_REQ;
        let req = StartDisplayStreamingRequest {
            request_id: "usb".into(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "1".into(), bitrate_kbps: 12_000, ..Default::default()
            }],
        };
        s.dispatch_switch_event(kind, &make_event_message(kind, &req), None, 1).await.unwrap();
        let packet = requests.recv().await.unwrap();
        let em = EventMessage::decode(packet.payload).unwrap();
        let sent = SetStreamingSessionParamRequest::decode(em.contents.as_slice()).unwrap();
        assert_eq!(sent.session_param.unwrap().connection_type, ConnectionType::KConnectionUsb as i32);
        let ack = desktop_ack(&s);
        assert_eq!(ack.request_id, sent.request_id);
        assert!(s.desktop_demands.is_empty());
        deliver_ack(&mut s, &ack).await;
        assert_eq!(s.desktop_demands["1"], 12_000);
        s.stop_desktop_streaming();
    }

    #[tokio::test]
    async fn desktop_budget_partial_ack_reserves_existing_remote_routes() {
        let (mut s, _client, _rx) = loopback_stereo().await;
        s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
        s.remote_switch_channel = Some(1);
        s.remote_pdc_channel = Some(2);
        for id in ["1", "2"] {
            s.displays.push(DisplayInfo {
                display_id: id.into(), display_name: format!("DP-{id}"), connected: true,
                display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
            });
        }
        // Use live routing entries without opening the host audio devices.
        for (id, direction) in [(1, Direction::KSend), (2, Direction::KReceive)] {
            s.active_audio_streams.push(AudioStream {
                stream_id: vec![id], connection_config: Some(ConnectionConfig {
                    direction: direction as i32, ..Default::default()
                }), ..Default::default()
            });
        }
        let speaker = Arc::new(AtomicU8::new(0));
        s.audio_tx_channels.insert(vec![1], speaker.clone());
        let param = |id: &str| DisplayStreamingParam { display_id: id.into(), ..Default::default() };
        s.start_desktop_streaming(&[param("1")]).await.unwrap();
        let first = desktop_ack(&s);
        deliver_ack(&mut s, &first).await;
        let old = s.active_desktop["1"].stop_tx.subscribe();
        let id = s.desktop_video_streams["1"].stream_id.clone();
        s.video_tx_channels.insert(b"eye".to_vec(), (Arc::new(AtomicU8::new(70)), mpsc::channel(1).0));
        s.vr_event_channel = Some(60);
        for (channel, event) in [
            (1, None), (2, None), (20, None), (50, None), (51, None), (60, None),
            (70, None), (60, Some(61)), (21, None), (21, Some(60)),
        ] {
            s.start_desktop_streaming(&[param("2")]).await.unwrap();
            let mut ack = desktop_ack(&s);
            let sp = ack.session_param.as_mut().unwrap();
            sp.audio_streams.clear();
            if let Some(event) = event {
                sp.event_streams[0].connection_config.as_mut().unwrap().channel = event;
            } else {
                sp.event_streams.clear();
            }
            sp.video_streams.iter_mut().find(|v| v.stream_id != id).unwrap()
                .connection_config.as_mut().unwrap().channel = channel;
            deliver_ack(&mut s, &ack).await;
            assert!(s.pending_desktop.is_none());
            assert_eq!(s.active_desktop.contains_key("2"), channel == 21);
            assert_eq!(s.desktop_video_streams["1"].stream_id, id);
            assert!(!*old.borrow());
            assert_eq!(speaker.load(Ordering::Relaxed), 50);
            assert_eq!(s.remote_mic_channel, Some((vec![2], 51)));
            assert_eq!(s.remote_event_channel, Some(60));
            assert_eq!(s.vr_event_channel, Some(60));
        }
        s.stop_desktop_streaming();
    }

    #[tokio::test]
    async fn desktop_budget_two_three_two_and_failed_replacement() {
        let (mut session, _client, _rx) = loopback_stereo().await;
        session.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
        session.cfg.encoder_backend = EncoderBackend::Software;
        session.cfg.codec = VideoCodecType::KH264;
        session.cfg.desktop_budget.independent_kbps = 36_000;
        session.remote_switch_channel = Some(1);
        session.active_audio_streams.push(Default::default()); // no audio device
        let param = |id: &str| DisplayStreamingParam {
            display_id: id.into(), bitrate_kbps: 2_000_000, frame_rate: 15,
            resolution: Some(Resolution { width: 320., height: 240., scale: 1. }), ..Default::default()
        };
        for (id, name, rate) in [("1", "DP-1", 36_000), ("2", "eDP-1", 18_000), ("3", "HDMI-A-1", 9_000)] {
            session.displays.push(DisplayInfo {
                display_id: id.into(), display_name: name.into(), connected: true,
                display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
            });
            session.cfg.desktop_budget.targets.insert(format!("output:{name}"), rate);
        }
        let rates = |s: &PeerSession| s.desktop_video_streams.iter()
            .map(|(id, vs)| (id.clone(), vs.video_codec_config.as_ref().unwrap().bitrate_kbps as u32))
            .collect::<Rates>();
        let applied = session.start_desktop_streaming(&[param("1"), param("2")]).await.unwrap();
        assert_eq!(applied.iter().map(|p| p.bitrate_kbps).collect::<Vec<_>>(), [24_000, 12_000]);
        let ack = desktop_ack(&session);
        deliver_ack(&mut session, &ack).await;
        let initial = rates(&session);
        let old = session.active_desktop["1"].stop_tx.subscribe();
        session.start_desktop_streaming(&[param("1")]).await.unwrap();
        let mut rejected = desktop_ack(&session);
        rejected.result = err_result(-1, "rejected");
        deliver_ack(&mut session, &rejected).await;
        assert!(!*old.borrow());
        assert_eq!(rates(&session), initial);
        assert!(session.start_desktop_streaming(&[param("missing")]).await.is_err());
        let id = session.desktop_video_streams["1"].stream_id.clone();
        let applied = session.change_desktop_streaming_params(&[param("3"), param("1")]).await.unwrap();
        assert_eq!(rates(&session), initial);
        deliver_ack(&mut session, &ack).await;
        assert_eq!(rates(&session), initial);
        let next = desktop_ack(&session);
        deliver_ack(&mut session, &next).await;
        deliver_ack(&mut session, &next).await;
        assert!(*old.borrow());
        session.desktop_worker_failed(old);
        let three = rates(&session);
        assert_eq!(three.values().sum::<u32>(), 36_000);
        assert_eq!(applied[0].bitrate_kbps as u32, three["3"]);
        assert_eq!(applied[1].bitrate_kbps as u32, three["1"]);
        assert_eq!(session.desktop_video_streams["1"].stream_id, id);
        assert!(session.start_desktop_streaming(&[param("2"), param("2")]).await.is_err());
        assert_eq!(rates(&session), three);
        let mut screens = session.displays.clone();
        screens.retain(|d| d.display_id != "3");
        session.reconcile_desktop_outputs(&screens);
        assert_eq!(rates(&session), initial);
        // A channel reservation failure must not evict a working display.
        for channel in 1..=240 {
            session.channel_roles.entry(channel).or_insert(ChannelRole::VrEventStream);
        }
        assert!(session.start_desktop_streaming(&[param("1")]).await.is_err());
        assert_eq!(rates(&session), initial);
        assert_eq!(session.desktop_video_streams["1"].stream_id, id);
        assert_eq!(session.active_desktop.len(), 2);
        let (worker_tx, worker_rx) = watch::channel(false);
        let group = session.active_desktop.get_mut("2").unwrap();
        group.stop_tx.send_replace(true);
        group.stop_tx = worker_tx;
        // Isolate the injected failure from real encoder exits. The default
        // test image can lack FFmpeg; that must not choose which display fails.
        let mut injected_workers = budget::Workers::default();
        injected_workers.launch(worker_rx, || tokio::spawn(async {}));
        let failed = tokio::time::timeout(Duration::from_secs(2), injected_workers.failed())
            .await.unwrap().unwrap();
        assert!(session.active_desktop["2"].stop_tx.subscribe().same_channel(&failed));
        session.desktop_worker_failed(failed);
        assert_eq!(rates(&session)["1"], 36_000);
        assert!(!session.desktop_demands.contains_key("2"));
        session.stop_desktop_video_only(None);
        assert!(session.desktop_demands.is_empty());
    }

    #[tokio::test]
    async fn desktop_undef_correlated_ack_then_overlapping_starts_and_live_change() {
        let (mut s, _client, _rx) = loopback_stereo().await;
        s.cfg.app_version_name = Some("10.6.7".into());
        s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
        s.remote_switch_channel = Some(1);
        s.app_connected = true;
        s.cfg.audio_keep_pc_output = true;
        s.cfg.audio_keep_pc_mic = true;
        let param = |id: &str, fps| DisplayStreamingParam {
            display_id: id.to_owned(), frame_rate: fps, bitrate_kbps: 4608,
            resolution: Some(Resolution { width: 1728., height: 1080., scale: 1.0 }),
            ..Default::default()
        };
        let kind = event_types::START_DISPLAY_STREAMING_REQ;
        for id in ["3", "1", "2"] {
            s.displays.push(DisplayInfo {
                display_id: id.into(), display_name: format!("DP-{id}"), connected: true,
                display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
            });
            let req = StartDisplayStreamingRequest {
                request_id: id.into(), streaming_params: vec![param(id, if id == "3" { 60 } else { 30 })],
            };
            s.handle_pico_connect_event(make_event_message(kind, &req), None, 1).await.unwrap();
            if id == "3" {
                tokio::time::sleep(Duration::from_millis(474)).await;
                let mut ack = desktop_ack(&s);
                ack.content_type = 0;
                ack.result = None;
                let sp = ack.session_param.as_ref().unwrap();
                assert_eq!(sp.description, b"desktop");
                assert_eq!((sp.video_streams.len(), sp.audio_streams.len(), sp.event_streams.len()), (1, 2, 1));
                deliver_ack(&mut s, &ack).await;
                assert!(s.active_desktop.contains_key("3"));
            }
        }
        assert_eq!(s.pending_desktop.as_ref().unwrap().queued.len(), 1);
        let stream = s.desktop_video_streams["3"].stream_id.clone();
        tokio::time::sleep(Duration::from_millis(58)).await;
        let req = ChangeDisplayStreamingParamRequest {
            request_id: "change".into(), streaming_params: vec![param("3", 30)],
        };
        s.handle_pico_connect_event(make_event_message(event_types::CHANGE_DISPLAY_STREAMING_PARAM_REQ, &req), None, 1).await.unwrap();
        assert_eq!(s.desktop_video_streams["3"].video_codec_config.as_ref().unwrap().fps, 30);
        for (id, channel) in [("1", 91), ("2", 92)] {
            let mut ack = desktop_ack(&s);
            ack.content_type = 0;
            ack.result = None;
            let sp = ack.session_param.as_mut().unwrap();
            sp.video_streams.retain(|v| !s.video_tx_channels.contains_key(&v.stream_id));
            sp.video_streams[0].connection_config.as_mut().unwrap().channel = channel;
            deliver_ack(&mut s, &ack).await;
            assert!(s.active_desktop.contains_key(id));
        }
        assert_eq!(s.desktop_video_streams["3"].stream_id, stream);
        assert_eq!(s.active_desktop.len(), 3);
        s.stop_desktop_streaming();
    }

    #[tokio::test]
    async fn desktop_undef_correlated_ack_works_over_usb() {
        let make_usb_session = || {
            let (ctrl, requests) = mpsc::channel(10);
            let (video, _rx) = mpsc::channel(2);
            let sender = PeerSender::new(ctrl, video, "usb".into(), true);
            let mut s = PeerSession::new(ServerConfig::default(), sender, VrTrackingHub::new());
            s.cfg.app_version_name = Some("10.6.7".into());
            s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
            s.remote_switch_channel = Some(1);
            s.app_connected = true;
            s.cfg.audio_keep_pc_output = true;
            s.cfg.audio_keep_pc_mic = true;
            s.active_audio_streams.push(Default::default());
            s.displays.push(DisplayInfo {
                display_id: "2".into(),
                display_name: "eDP-1".into(),
                connected: true,
                display_type: DisplayType::KDisplayTypePhysical as i32,
                ..Default::default()
            });
            (s, requests)
        };
        let req = StartDisplayStreamingRequest {
            request_id: "usb-2".into(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "2".into(),
                frame_rate: 60,
                bitrate_kbps: 9216,
                resolution: Some(Resolution { width: 1728., height: 1080., scale: 1.0 }),
                ..Default::default()
            }],
        };
        let kind = event_types::START_DISPLAY_STREAMING_REQ;

        let (mut s, _requests) = make_usb_session();
        s.handle_pico_connect_event(make_event_message(kind, &req), None, 1).await.unwrap();
        let mut ack = desktop_ack(&s);
        ack.content_type = 0;
        ack.result = None;
        deliver_ack(&mut s, &ack).await;
        assert!(s.pending_desktop.is_none());
        assert!(s.active_desktop.contains_key("2"));
        assert!(s.desktop_demands.contains_key("2"));
        s.stop_desktop_streaming();

        // A negative result must still be rejected even when correlated over USB.
        let (mut s, _requests) = make_usb_session();
        s.handle_pico_connect_event(make_event_message(kind, &req), None, 1).await.unwrap();
        let mut rejected = desktop_ack(&s);
        rejected.content_type = 0;
        rejected.result = err_result(-1, "rejected");
        deliver_ack(&mut s, &rejected).await;
        assert!(s.pending_desktop.is_none());
        assert!(!s.active_desktop.contains_key("2"));
    }

    async fn start_burst(s: &mut PeerSession) {
        s.cfg.app_version_name = Some("10.6.6".into());
        s.cfg.capture_source = crate::media::encoder::CaptureSource::TestPattern;
        s.cfg.encoder_backend = EncoderBackend::Software;
        s.cfg.codec = VideoCodecType::KH264;
        s.cfg.package_type = PackageType::KDynamic;
        s.remote_switch_channel = Some(1);
        s.app_connected = true;
        s.active_audio_streams.push(Default::default());
        let kind = event_types::START_DISPLAY_STREAMING_REQ;
        for (id, w, h, fps, rate) in [
            ("3", 1728., 1080., 60, 9216), ("1", 900., 1440., 30, 3200), ("2", 1728., 1080., 30, 4608),
        ] {
            if id == "1" { tokio::time::sleep(Duration::from_millis(300)).await; }
            s.displays.push(DisplayInfo {
                display_id: id.into(), display_name: format!("DP-{id}"), connected: true,
                display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
            });
            let start = StartDisplayStreamingRequest {
                request_id: id.into(),
                streaming_params: vec![DisplayStreamingParam {
                    display_id: id.into(), bitrate_kbps: rate, frame_rate: fps,
                    resolution: Some(Resolution { width: w, height: h, scale: 1.0 }),
                    ..Default::default()
                }],
            };
            s.handle_pico_connect_event(make_event_message(kind, &start), None, 1).await.unwrap();
        }
        assert_eq!(s.pending_desktop.as_ref().unwrap().queued.len(), 2);
        assert!(s.active_desktop.is_empty());
    }

    fn compact_reply(s: &PeerSession, channel: u32) -> SetStreamingSessionParamResponse {
        let mut ack = desktop_ack(s);
        ack.request_id.clear();
        ack.content_type = 0;
        ack.result = None;
        let sp = ack.session_param.as_mut().unwrap();
        sp.session_id.clear();
        sp.video_streams.retain(|v| !s.video_tx_channels.contains_key(&v.stream_id));
        assert_eq!(sp.video_streams.len(), 1);
        let cc = sp.video_streams[0].connection_config.as_mut().unwrap();
        cc.direction = 0;
        cc.channel = channel;
        sp.event_streams.clear();
        ack
    }

    #[tokio::test]
    async fn desktop_burst_unknown_negative_cancel_and_late_ack_never_launch() {
        for cancel in [false, true] {
            let (mut s, _client, _rx) = loopback_stereo().await;
            start_burst(&mut s).await;
            let ack = compact_reply(&s, 90);
            let mut stale = ack.clone();
            stale.request_id = b"unknown".to_vec();
            deliver_ack(&mut s, &stale).await;
            let mut stale = ack.clone();
            stale.session_param.as_mut().unwrap().video_streams[0].stream_id = b"stale".to_vec();
            deliver_ack(&mut s, &stale).await;
            assert_eq!(s.pending_desktop.as_ref().unwrap().queued.len(), 2);
            if cancel {
                s.stop_desktop_streaming();
            } else {
                let mut rejected = ack.clone();
                rejected.result = err_result(-1, "no");
                deliver_ack(&mut s, &rejected).await;
            }
            let mut late = ack;
            late.session_param.as_mut().unwrap().event_streams.push(EventStream {
                stream_id: vec![1], connection_config: Some(ConnectionConfig { channel: 90, ..Default::default() }),
            });
            deliver_ack(&mut s, &late).await;
            assert_eq!(s.remote_event_channel, None);
            assert!(s.pending_desktop.is_none() && s.active_desktop.is_empty() && s.desktop_demands.is_empty());
        }
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with libx264 and local TCP loopback"]
    async fn desktop_restart_preserves_wire_sequence_with_software_capture_start_burst() {
        use crate::media::dynamic_packet::PicoDynamicHeader;
        use crate::media::encoder::annexb_is_keyframe;
        use tokio::io::AsyncReadExt;
        let (mut s, mut client, _rx) = loopback_stereo().await;
        start_burst(&mut s).await;
        for (id, channel) in [("3", 90), ("1", 91), ("2", 92)] {
            assert_eq!(s.pending_desktop.as_ref().unwrap().videos[0].display_id, id);
            let ack = compact_reply(&s, channel);
            deliver_ack(&mut s, &ack).await;
            assert!(s.active_desktop.contains_key(id));
        }
        assert!(s.pending_desktop.is_none());
        let format = s.cfg.media_package(None);
        let mut ids = Vec::new();
        let mut seen = std::collections::HashSet::new();
        tokio::time::timeout(Duration::from_secs(12), async {
            while seen.len() < 3 || ids.len() < 3 {
                let channel = client.read_u8().await.unwrap();
                let mut bytes = vec![0; client.read_u32().await.unwrap() as usize];
                client.read_exact(&mut bytes).await.unwrap();
                if channel == 1 {
                    let em = EventMessage::decode(bytes.as_slice()).unwrap();
                    if em.event_type == event_types::START_DISPLAY_STREAMING_RESP.as_bytes() {
                        let r = StartDisplayStreamingResponse::decode(em.contents.as_slice()).unwrap();
                        assert_eq!(r.result.unwrap().result_code, 0);
                        assert_eq!(r.streaming_params[0].display_id, r.request_id);
                        ids.push(r.request_id);
                    }
                } else if seen.insert(channel) {
                    assert!((90..=92).contains(&channel));
                    let (_, au) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                    assert_eq!(annexb_is_keyframe(VideoCodecType::KH264, au), Some(true));
                }
            }
        }).await.unwrap();
        assert_eq!(ids, ["3", "1", "2"]);
        s.stop_desktop_streaming();
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with libx264 and local TCP loopback"]
    async fn desktop_restart_preserves_wire_sequence_with_software_capture_1080p60_motion() {
        use crate::media::dynamic_packet::PicoDynamicHeader;
        use crate::media::encoder::CaptureSource;
        use crate::transport::tcp::DesktopEncoderObservation;
        use tokio::io::AsyncReadExt;
        let (mut session, mut client, _rx) = loopback_stereo().await;
        session.cfg.app_version_name = Some("10.6.7".into());
        session.cfg.capture_source = CaptureSource::TestPattern;
        session.cfg.encoder_backend = EncoderBackend::Software;
        session.cfg.codec = VideoCodecType::KH264;
        session.cfg.package_type = PackageType::KDynamic;
        let id = b"test-output".to_vec();
        let format = session.cfg.media_package(None);
        let original = DesktopEncoderObservation::new(format);
        session.desktop_video_streams.insert("test".into(), VideoStream {
            stream_id: id.clone(),
            connection_config: Some(ConnectionConfig { channel: 5, ..Default::default() }),
            video_codec_config: Some(VideoCodecConfig::default()),
            ..Default::default()
        });
        session.active_desktop.insert("test".into(), ActiveStreamGroup {
            stop_tx: watch::channel(false).0, channels: vec![5], desktop_encoder: Some(original),
        });
        session.video_tx_channels.insert(id.clone(), (Arc::new(AtomicU8::new(9)), mpsc::channel(1).0));
        assert_eq!(session.restart_active_desktop_stream("test", 1920, 1080, 60, 20_000), Some(true));
        let mut frames = Vec::new();
        let mut samples = Vec::new();
        let mut prev = 0;
        const COUNT: usize = 120;
        tokio::time::timeout(Duration::from_secs(20), async {
            for _ in 0..COUNT {
                assert_eq!(client.read_u8().await.unwrap(), 9);
                let mut bytes = vec![0; client.read_u32().await.unwrap() as usize];
                client.read_exact(&mut bytes).await.unwrap();
                samples.push(std::time::Instant::now());
                let (head, au) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                assert!(head.frame_index > prev);
                prev = head.frame_index;
                frames.extend_from_slice(au);
            }
        }).await.unwrap();
        session.stop_desktop_streaming();
        // FFmpeg -re may emit an initial half-second burst. Report steady
        // intervals separately; hosted runner timing is not a hardware SLA.
        let mut gaps: Vec<_> = samples[40..].windows(2).map(|t| (t[1] - t[0]).as_micros()).collect();
        gaps.sort_unstable();
        eprintln!("1080p60 TCP: received {COUNT}, span {:?}, post-warmup p50/p95/max gaps (us): {}/{}/{}",
            samples[COUNT-1]-samples[0], gaps[gaps.len()/2], gaps[gaps.len()*95/100], gaps.last().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motion.h264");
        std::fs::write(&path, frames).unwrap();
        let decode = std::process::Command::new("ffmpeg")
            .args(["-v","error","-xerror","-i"]).arg(path)
            .args(["-fps_mode","passthrough","-f","framecrc","-"]).output().unwrap();
        assert!(decode.status.success(), "{}", String::from_utf8_lossy(&decode.stderr));
        let report = String::from_utf8(decode.stdout).unwrap();
        assert!(report.contains("1920x1080"));
        assert_eq!(report.lines().filter(|l| l.starts_with("0,")).count(), COUNT);
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with libx264 and local TCP loopback"]
    async fn desktop_restart_preserves_wire_sequence_with_software_capture() {
        use crate::media::dynamic_packet::PicoDynamicHeader;
        use crate::media::encoder::{CaptureSource, annexb_is_keyframe};
        use crate::transport::tcp::DesktopEncoderObservation;
        use tokio::io::AsyncReadExt;
        let (mut session, mut client, _rx) = loopback_stereo().await;
        session.cfg.app_version_name = Some("10.6.7".into());
        session.cfg.capture_source = CaptureSource::TestPattern;
        session.cfg.encoder_backend = EncoderBackend::Software;
        session.cfg.codec = VideoCodecType::KH264;
        session.cfg.package_type = PackageType::KDynamic;
        let id = b"test-output".to_vec();
        let format = session.cfg.media_package(None);
        let original = DesktopEncoderObservation::new(format);
        session.desktop_video_streams.insert("test".into(), VideoStream {
            stream_id: id.clone(),
            connection_config: Some(ConnectionConfig { channel: 5, ..Default::default() }),
            video_codec_config: Some(VideoCodecConfig::default()),
            ..Default::default()
        });
        session.active_desktop.insert("test".into(), ActiveStreamGroup {
            stop_tx: watch::channel(false).0, channels: vec![5], desktop_encoder: Some(original),
        });
        session.video_tx_channels.insert(id.clone(), (Arc::new(AtomicU8::new(9)), mpsc::channel(1).0));
        let mut previous = 0;
        for rate in [4_000, 6_000, 5_000] {
            assert_eq!(session.restart_active_desktop_stream("test", 320, 240, 15, rate), Some(true));
            assert_eq!(session.desktop_video_streams["test"].stream_id, id);
            let read = async {
                for _ in 0..3 {
                    let channel = client.read_u8().await.unwrap();
                    assert_eq!(channel, 9);
                    let len = client.read_u32().await.unwrap() as usize;
                    let mut bytes = vec![0; len];
                    client.read_exact(&mut bytes).await.unwrap();
                    let (header, au) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                    assert!(header.frame_index > previous);
                    previous = header.frame_index;
                    if annexb_is_keyframe(VideoCodecType::KH264, au) == Some(true) {
                        return;
                    }
                }
                panic!("no fresh IDR");
            };
            tokio::time::timeout(Duration::from_secs(5), read).await.unwrap();
        }
        // Exercise the real switch entry point while libx264 continues sending
        // on the old channel. Neither a pending nor a negative ACK may stop it.
        session.remote_switch_channel = Some(1);
        session.app_connected = true;
        session.active_audio_streams.push(Default::default());
        session.displays.push(DisplayInfo {
            display_id: "test".into(), display_name: "DP-1".into(), connected: true,
            display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
        });
        session.desktop_demands.insert("test".into(), 5_000);
        session.adaptive_resolutions.insert("test".into(),
            crate::desktop::dynamic_resolution::AdaptiveResolution::new((320,240), Instant::now()));
        let req = StartDisplayStreamingRequest {
            request_id: "replace".into(),
            streaming_params: vec![DisplayStreamingParam {
                display_id: "test".into(), bitrate_kbps: 6_000, frame_rate: 15, ..Default::default()
            }],
        };
        let kind = event_types::START_DISPLAY_STREAMING_REQ;
        session.dispatch_switch_event(kind, &make_event_message(kind, &req), None, 1).await.unwrap();
        let mut reject = desktop_ack(&session);
        reject.result = err_result(-1, "rejected");
        for reject_now in [false, true] {
            if reject_now { deliver_ack(&mut session, &reject).await; }
            let read = async {
                let mut frames = 0;
                while frames < 3 {
                    let channel = client.read_u8().await.unwrap();
                    let len = client.read_u32().await.unwrap() as usize;
                    let mut bytes = vec![0; len];
                    client.read_exact(&mut bytes).await.unwrap();
                    if channel == 1 { continue; }
                    assert_eq!(channel, 9);
                    let (header, _) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                    assert!(header.frame_index > previous);
                    previous = header.frame_index;
                    frames += 1;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), read).await.unwrap();
            assert_eq!(session.desktop_video_streams["test"].stream_id, id);
        }
        session.stop_desktop_video_only(None);
    }

    #[tokio::test]
    async fn qsv_desktop_depth_tracks_protocol_without_changing_vr() {
        let (mut session, _client, _rx) = loopback_stereo().await;
        session.cfg.encoder_backend = EncoderBackend::Qsv;
        session.cfg.codec = VideoCodecType::KH265;
        session.cfg.qsv_color.p010 = true;
        session.cfg.qsv_color.full_range = true;
        for (version, ten) in [("10.6.6", false), ("10.6.7", false), ("20.6.7", true)] {
            session.cfg.app_version_name = Some(version.into());
            let enc = session.desktop_encoder_config(900, 1440, 60, 4000);
            assert_eq!(enc.bit_depth_10, ten);
            assert!(enc.qsv_color.full_range);
            assert_eq!(session.cfg.effective_bit_depth(), 8);
        }
        session.cfg.capture_source = CaptureSource::PipeWire;
        assert!(!session.desktop_qsv_10bit());
    }

    #[tokio::test]
    async fn coexisting_clients_discover_together_but_control_each_role_exclusively() {
        use tokio::io::AsyncReadExt;
        async fn exchange(
            session: &mut PeerSession,
            client: &mut tokio::net::TcpStream,
            msg: EventMessage,
            expected: &str,
        ) -> Vec<u8> {
            session
                .handle_switch_channel(1, msg.encode_to_vec().into())
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                assert_eq!(client.read_u8().await.unwrap(), 1);
                let n = client.read_u32().await.unwrap();
                assert!(n < 65536);
                let mut buf = vec![0; n as usize];
                client.read_exact(&mut buf).await.unwrap();
                let reply = EventMessage::decode(buf.as_slice()).unwrap();
                assert_eq!(reply.event_type, expected.as_bytes());
                reply.contents
            })
            .await
            .unwrap()
        }

        let (mut a, mut ac, _ar) = loopback_stereo().await;
        let (mut b, mut bc, _br) = loopback_stereo().await;
        let st = Arc::new(RwLock::new(RuntimeState::default()));
        let hub = VrTrackingHub::new();
        for s in [&mut a, &mut b] {
            s.status = Some(st.clone());
            s.vr_hub = hub.clone();
            assert!(!s.try_control(Control::Desktop));
            assert!(!s.try_control(Control::SteamVr));
        }

        // Both raw switch channels get a successful discovery reply before
        // either client connects. No host capture, real input or driver launch.
        let discover = make_event_message(
            event_types::APPLY_CONNECT_PERMISSION_REQ,
            &ApplyConnectPermissionRequest::default(),
        );
        let (ra, rb) = tokio::join!(
            exchange(
                &mut a,
                &mut ac,
                discover.clone(),
                event_types::APPLY_CONNECT_PERMISSION_RESP
            ),
            exchange(
                &mut b,
                &mut bc,
                discover,
                event_types::APPLY_CONNECT_PERMISSION_RESP
            ),
        );
        for bytes in [ra, rb] {
            let reply = ApplyConnectPermissionResponse::decode(bytes.as_slice()).unwrap();
            assert_eq!(reply.result.unwrap().result_code, 0);
        }
        assert!(st.read().unwrap().connected_peers.is_empty());
        for (s, client) in [(&mut a, &mut ac), (&mut b, &mut bc)] {
            let msg = make_event_message(
                event_types::CONNECT_TO_EXTERNAL_DEVICE_REQ,
                &ConnectToExternalDeviceRequest::default(),
            );
            let bytes =
                exchange(s, client, msg, event_types::CONNECT_TO_EXTERNAL_DEVICE_RESP).await;
            let resp = ConnectToExternalDeviceResponse::decode(bytes.as_slice()).unwrap();
            assert_eq!(resp.result.unwrap().result_code, 0);
        }
        assert!(a.try_control(Control::Desktop));
        a.active_desktop.insert(
            "1".into(),
            ActiveStreamGroup {
                desktop_encoder: None,
                stop_tx: watch::channel(false).0,
                channels: vec![],
            },
        );
        a.update_connected_status();
        assert!(b.try_control(Control::SteamVr));
        assert!(b.tracking_focus());
        assert!(!a.tracking_focus());
        assert!(a.try_control(Control::Desktop)); // another window, same client
        {
            let st = st.read().unwrap();
            assert_eq!(st.connected_peers.len(), 2);
            assert_eq!(st.desktop_peer().unwrap().session_id, a.session_id);
            assert_eq!(st.connected_peer.as_ref().unwrap().session_id, b.session_id);
        }

        let msg = make_event_message(
            event_types::START_DISPLAY_STREAMING_REQ,
            &StartDisplayStreamingRequest {
                request_id: "window".into(),
                ..Default::default()
            },
        );
        let bytes = exchange(
            &mut b,
            &mut bc,
            msg,
            event_types::START_DISPLAY_STREAMING_RESP,
        )
        .await;
        let reply = StartDisplayStreamingResponse::decode(bytes.as_slice()).unwrap();
        assert_eq!(reply.request_id, "window");
        assert_ne!(reply.result.unwrap().result_code, 0);
        let msg = make_event_message(
            event_types::STOP_STEAMVR_DRIVER_REQ,
            &StopSteamVrDriverRequest {
                request_id: "driver".into(),
                ..Default::default()
            },
        );
        let bytes = exchange(&mut a, &mut ac, msg, event_types::STOP_STEAMVR_DRIVER_RESP).await;
        let reply = StopSteamVrDriverResponse::decode(bytes.as_slice()).unwrap();
        assert_eq!(reply.request_id, "driver");
        assert_ne!(reply.result.unwrap().result_code, 0);
        assert!(!a.try_control(Control::SteamVr));
        assert!(!b.try_control(Control::Desktop));

        b.app_connected = false;
        b.clear_connected_status();
        assert!(a.tracking_focus());
        assert!(a.try_control(Control::SteamVr));
        assert_eq!(st.read().unwrap().desktop_slot.available_permits(), 0);
        a.stop_desktop_video_only(None);
        a.release_idle_desktop();
        assert_eq!(st.read().unwrap().desktop_slot.available_permits(), 1);
        assert_eq!(st.read().unwrap().vr_slot.available_permits(), 0);
        a.release_vr_control();
        assert_eq!(st.read().unwrap().vr_slot.available_permits(), 1);
    }

    #[tokio::test]
    async fn audio_routes_track_active_video_without_losing_negotiated_channels() {
        let (mut session, _client, _rx) = loopback_stereo().await;
        let (speaker_route, speaker) = watch::channel(None);
        let (mic_route, mic) = watch::channel(None);
        let info = AudioStream {
            stream_id: vec![1],
            connection_config: Some(ConnectionConfig {channel: 8, ..Default::default()}),
            ..Default::default()
        };
        session.active_audio = Some(ActiveAudio {speaker_route, mic_route, channels: [3,4]});
        session.active_audio_streams.push(info.clone());
        session.audio_tx_channels.insert(vec![1], Arc::new(AtomicU8::new(0)));
        let group = || ActiveStreamGroup {
            desktop_encoder: None, stop_tx: watch::channel(false).0, channels: vec![],
        };
        session.active_desktop.insert("a".into(), group());
        session.active_desktop.insert("b".into(), group());
        session.sync_audio_activity();
        assert!(speaker.borrow().is_none() && mic.borrow().is_some());
        session.bind_speaker_channel(&info);
        assert!(speaker.borrow().is_some());
        session.stop_desktop_video_only(Some(&["a".into()]));
        assert!(speaker.borrow().is_some());
        session.set_audio_paused(true);
        assert!(speaker.borrow().is_none());
        session.set_audio_paused(false);
        assert!(speaker.borrow().is_some());
        session.stop_desktop_video_only(None);
        assert!(speaker.borrow().is_none() && mic.borrow().is_none());
        assert_eq!(session.active_audio_streams[0].stream_id, vec![1]);
        session.apply_tracking_cmd(TrackingControlCmd::SetAudioRouting {
            keep_pc_output: true, keep_pc_mic: true,
        }).await.unwrap();
        session.active_desktop.insert("a".into(), group());
        session.sync_audio_activity();
        assert_eq!((*speaker.borrow(), *mic.borrow()), (Some(true), Some(true)));
        assert_eq!(session.active_audio.as_ref().unwrap().channels, [3, 4]);
        session.apply_tracking_cmd(TrackingControlCmd::SetAudioRouting {
            keep_pc_output: false, keep_pc_mic: false,
        }).await.unwrap();
        session.sync_audio_activity();
        assert_eq!((*speaker.borrow(), *mic.borrow()), (Some(true), Some(true)));
        assert!(speaker.borrow().is_some() && mic.borrow().is_some());
        session.active_vr = Some(group());
        session.stop_desktop_video_only(None);
        assert!(speaker.borrow().is_some());
        session.stop_vr_streaming_keep_audio(true);
        assert!(speaker.borrow().is_none() && mic.borrow().is_none());
        session.stop_audio_streams();
        assert!(speaker.has_changed().is_err() && mic.has_changed().is_err());
    }

    #[tokio::test]
    async fn desktop_switch_pose_requires_active_stream_and_tracking_focus() {
        use crate::proto::ps_rpc::{DevicePose, DeviceType, Quaternion, SideType};
        let (mut session, _client, _rx) = loopback_stereo().await;
        session.app_connected = true;
        let msg = make_event_message("ps_rpc.DevicePoseEvent", &DevicePoseEvent {
            pose_arr: vec![DevicePose {
                device_type: DeviceType::KDeviceTypeHandController as i32,
                hand_side: Some(SideType::KSideRight as i32),
                active: true,
                rotation: Some(Quaternion { y: 0.6, w: 0.8, ..Default::default() }),
                ..Default::default()
            }],
            ..Default::default()
        });
        let packet = || msg.encode_to_vec().into();
        session.handle_switch_channel(1, packet()).await.unwrap();
        assert!(!session.vr_hub.snapshot().right_controller_pose.active);
        session.active_desktop.insert("1".into(), ActiveStreamGroup {
            desktop_encoder: None,
            stop_tx: watch::channel(false).0,
            channels: vec![],
        });
        session.vr_hub.claim(session.session_id + 1);
        session.handle_switch_channel(1, packet()).await.unwrap();
        assert!(!session.vr_hub.snapshot().right_controller_pose.active);
        session.vr_hub.claim(session.session_id);
        session.handle_switch_channel(1, packet()).await.unwrap();
        let snap = session.vr_hub.snapshot();
        assert!(!snap.left_controller_pose.active);
        assert!(snap.right_controller_pose.active);
        assert_eq!(snap.right_controller_pose.orientation, [0., 0.6, 0., 0.8]);
    }

    #[tokio::test]
    async fn headset_keyboard_on_v10_switch_is_scoped_to_active_desktops() {
        use crate::desktop::input::{decode_reports, emulated_input};
        use std::io::Read;

        // Synthetic switch frames: keyboard events encoded using the original 10.6.6
        // headset and 10.6.7 PC descriptors, not a round trip through our own schema.
        const SHIFT: &[u8] = b"\x12\x10InputDeviceEvent\x1a\x06\x08\x04\x10\x36\x18\x01";
        const A_DOWN: &[u8] = b"\x12\x10InputDeviceEvent\x1a\x06\x08\x04\x10\x1e\x18\x01";
        const A_UP: &[u8] = b"\x12\x10InputDeviceEvent\x1a\x04\x08\x04\x10\x1e";

        for version in ["10.6.6", "10.6.7"] {
            let (mut session, _client, _rx) = loopback_stereo().await;
            let (input, mut capture) = emulated_input();
            session.input = input;
            let status = Arc::new(RwLock::new(RuntimeState::default()));
            session.status = Some(status.clone());
            session.cfg.app_version_name = Some(version.into());
            session.cfg.pch_enabled = true;
            session.cfg.restrict_protocol_features(None);
            assert!(!session.cfg.pch_enabled);
            session.app_connected = true;
            session.handle_switch_channel(1, A_DOWN.into()).await.unwrap();
            assert!(session.keyboard_sources.is_empty());
            for id in ["1", "2"] {
                session.active_desktop.insert(
                    id.into(),
                    ActiveStreamGroup {
                        desktop_encoder: None,
                        stop_tx: watch::channel(false).0,
                        channels: vec![],
                    },
                );
            }
            session.handle_switch_channel(1, SHIFT.into()).await.unwrap();
            session.stop_desktop_video_only(Some(&["1".into()]));
            session.handle_switch_channel(1, A_DOWN.into()).await.unwrap();
            session.handle_switch_channel(1, A_UP.into()).await.unwrap();
            session.stop_desktop_video_only(None);
            session.handle_switch_channel(1, SHIFT.into()).await.unwrap();
            assert!(session.keyboard_sources.is_empty());
            drop(session);

            let state = status.read().unwrap();
            let mut messages = state
                .logs
                .iter()
                .filter(|s| s.contains("HMD InputDeviceEvent:"));
            assert!(messages
                .next()
                .unwrap()
                .ends_with("HMD InputDeviceEvent: kInputDeviceKeyboardUInput"));
            assert!(messages.next().is_none());
            let mut buf = Vec::new();
            capture.read_to_end(&mut buf).unwrap();
            let keys: Vec<_> = decode_reports(&buf).filter(|e| e.0 == 1).collect();
            assert_eq!(
                keys,
                [(1, 54, 1), (1, 30, 1), (1, 30, 0), (1, 54, 0)],
                "{version}"
            );
        }
    }

    #[tokio::test]
    async fn stick_flick_live_calibration_consumes_target_and_rebinds_without_reopening_input() {
        use crate::desktop::input::{emulated_input, decode_reports, STICK_FIRST};
        use std::io::Read;
        let (mut session, _client, _rx) = loopback_stereo().await;
        let (input, mut capture) = emulated_input();
        session.input = input;
        session.active_desktop.insert("1".into(), ActiveStreamGroup {
            desktop_encoder: None, stop_tx: watch::channel(false).0, channels: vec![],
        });
        let cal = FlickCalibration::new(0);
        let mut tuning = DesktopInputTuning { stick_flick: [true; 2], ..Default::default() };
        let (tx, rx) = watch::channel((Some(tuning.clone()), None, Some(cal.clone())));
        session = session.with_desktop_input(rx);
        for (index, hand) in [SideType::KSideLeft, SideType::KSideRight, SideType::KSideLeft].into_iter().enumerate() {
            if index == 2 {
                assert_eq!(cal.measured_ms(), Some([300, 400]));
                tuning.stick_flick_limits_ms = cal.suggested_ms().unwrap();
                assert_eq!(tuning.stick_flick_limits_ms, [325, 425]);
                tuning.set_binding(0, STICK_FIRST + 3, &[30]);
                tx.send_replace((Some(tuning.clone()), None, None));
                let rx = session.desktop_input_rx.as_mut().unwrap();
                rx.changed().await.unwrap();
                let settings = rx.borrow_and_update().clone();
                session.apply_desktop_input(settings);
            }
            let (peak, end) = if index == 1 { (200, 450) } else { (300, 700) };
            for (ms, joystick_x) in [(0, 0.), (peak, 0.91), (end, 0.)] {
                let ev = ControllerButtonEvent {
                    active: true, hand_side: hand as i32, timestamp_ms: 1 + index as i64 * 1000 + ms,
                    joystick_x, ..Default::default()
                };
                let packet = EventMessage { contents: ev.encode_to_vec(), ..Default::default() };
                session.dispatch_switch_event(event_types::CONTROLLER_BUTTON, &packet, None, 1).await.unwrap();
            }
        }
        drop(session);
        let mut buf = Vec::new();
        capture.read_to_end(&mut buf).unwrap();
        let keys: Vec<_> = decode_reports(&buf).filter(|e| e.0 == 1).collect();
        assert_eq!(keys, [(1, 106, 1), (1, 106, 0), (1, 30, 1), (1, 30, 0)]);
    }

    #[tokio::test]
    async fn cursor_policy_updates_the_connected_session_without_restarting_input() {
        let (mut session, _client, _rx) = loopback_stereo().await;
        for policy in [CursorPolicy::OnInput, CursorPolicy::Always] {
            session.apply_tracking_cmd(TrackingControlCmd::SetCursorPolicy(policy)).await.unwrap();
            assert_eq!(session.cfg.cursor_policy, Some(policy));
            assert_eq!(session.input.cursor_policy(), policy);
            assert!(session.cfg.desktop_input_tuning.is_none());
        }
    }

    #[tokio::test]
    async fn stereo_drop_drives_encoder_and_switch_off_restores_initial_rate() {
        let (mut session, _client, _rx) = loopback_stereo().await;
        let hub = Arc::clone(&session.vr_hub);
        // No await: the single-threaded writer cannot drain the right eye.
        for _ in 0..4 {
            assert!(session.sender.try_send_video_frame(8, Bytes::from_static(b"eye"), false));
        }
        assert!(!session.sender.try_send_video_frame(8, Bytes::from_static(b"eye"), false));
        session.adapt_vr_bitrate();
        let snap = hub.snapshot();
        assert_eq!((snap.enc_codec, snap.enc_bitrate_kbps, snap.enc_force_idr_seq), (2, 45_000, 0));
        session.set_auto_bitrate(false);
        assert_eq!(hub.snapshot().enc_bitrate_kbps, 60_000);
        assert!(!session.cfg.auto_bitrate);
        session.set_auto_bitrate(true);
        session.adapt_vr_bitrate();
        assert_eq!(hub.snapshot().enc_bitrate_kbps, 60_000);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "real-time TCP backpressure and recovery; run on an unloaded host"]
    async fn stereo_loopback_backs_off_and_recovers_after_receiver_stall() {
        let (mut session, mut client, _rx) = loopback_stereo().await;
        socket2::SockRef::from(&client).set_recv_buffer_size(128 * 1024).unwrap();
        // Stop consuming bytes long enough to block the socket, then let
        // TCP drain at full speed. No mocked queue state or TCP_INFO.
        let reader = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            tokio::io::copy(&mut client, &mut tokio::io::sink()).await.unwrap()
        });
        let mut frames = tokio::time::interval(Duration::from_millis(10));
        frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let start = Instant::now();
        let mut sampled = start;
        let mut rate = 60_000;
        let mut low = rate;
        let mut recovered = false;
        let mut frame = 0;
        while start.elapsed() < Duration::from_secs(8) {
            frames.tick().await;
            // Synthetic 100 fps eyes follow the actual per-eye encoder target.
            let payload = Bytes::from(vec![0; rate as usize * 10 / 8]);
            for ch in [7, 8] {
                session.sender.try_send_video_frame(ch, payload.clone(), frame % 20 == 0);
            }
            frame += 1;
            if sampled.elapsed() < crate::transport::tcp::TCP_INFO_POLL_INTERVAL {
                continue;
            }
            sampled = Instant::now();
            session.adapt_vr_bitrate();
            rate = session.vr_hub.snapshot().enc_bitrate_kbps;
            eprintln!("{:?}: {rate} kbps/eye", start.elapsed());
            low = low.min(rate);
            if start.elapsed() > Duration::from_secs(1) && rate > low {
                recovered = true;
                break;
            }
        }
        reader.abort();
        assert!(low < 60_000, "the stalled socket must drive a backoff");
        assert!(recovered, "fresh stereo writes must allow a probe");
    }

    #[test]
    fn experimental_vr_bitrate_ceiling_is_1200_mbps() {
        let mut cfg = ServerConfig::default();
        for codec in [VideoCodecType::KH264, VideoCodecType::KH265, VideoCodecType::KAv1] {
            cfg.codec = codec;
            assert_eq!(cfg.max_vr_bitrate_kbps(), 1_200_000);
        }
        assert_eq!(cfg.p4u_tcp_max_bitrate_kbps, 120_000);
    }


    fn display(id: &str, khz: i32) -> DisplayInfo {
        DisplayInfo {
            display_id: id.into(),
            refresh_rate_khz: khz,
            ..Default::default()
        }
    }

    #[test]
    fn reported_refresh_rate_follows_the_desktop_frame_rate() {
        let out = cap_refresh_rates(
            &[display("1", 240_000), display("2", 60_000), display("3", 0)],
            90,
        );
        let rates: Vec<i32> = out.iter().map(|d| d.refresh_rate_khz).collect();
        assert_eq!(rates, [90_000, 60_000, 90_000]);
        assert_eq!(out[0].display_id, "1");

        let auto = cap_refresh_rates(
            &[
                display("1", 240_000),
                display("2", 120_006),
                display("3", 60_002),
                display("4", 0),
            ],
            0,
        );
        let auto_rates: Vec<i32> = auto.iter().map(|d| d.refresh_rate_khz).collect();
        assert_eq!(auto_rates, [240_000, 120_006, 60_002, 60_000]);
    }

    #[test]
    fn padded_input_compensation_is_default_and_independent_of_render_geometry() {
        use std::ffi::OsStr;
        assert!(desktop_coded_input(None));
        assert!(desktop_coded_input(Some(OsStr::new("1"))));
        assert!(!desktop_coded_input(Some(OsStr::new("0"))));
        let geometry = DesktopStreamGeometry::new(1200, 16, true, desktop_coded_input(None));
        assert_eq!(geometry.render_width, 1200);
        assert_eq!(geometry.coded_width, 1216);
        assert_eq!(geometry.input_pad, 16);
        assert_eq!(DesktopStreamGeometry::new(2560, 0, true, desktop_coded_input(None)).input_pad, 0);
    }

    #[test]
    fn native_portrait_geometry_keeps_all_pixels_and_black_padding() {
        for requested in [1200., 1216.] {
            assert_eq!(fit_desktop_content(requested, 1920., 1200, 1920), (1200, 1920));
        }
        assert_eq!(fit_desktop_content(600., 960., 1200, 1920), (600, 960));
        assert_eq!(fit_desktop_content(2560., 1600., 2560, 1600), (2560, 1600));
        let pad = nvenc_hevc_pad_right(1200, VideoCodecType::KH265, EncoderBackend::Nvenc);
        assert_eq!(DesktopStreamGeometry::new(1200, pad, true, false), DesktopStreamGeometry {
            coded_width: 1216, render_width: 1200, pad_right: 16, input_pad: 0,
        });
        assert_eq!(DesktopStreamGeometry::new(1200, pad, true, true).input_pad, 16);
        assert_eq!(DesktopStreamGeometry::new(1200, pad, false, false), DesktopStreamGeometry {
            coded_width: 1216, render_width: 1216, pad_right: 16, input_pad: 16,
        });
        assert_eq!(DesktopStreamGeometry::new(2560, 0, true, false), DesktopStreamGeometry {
            coded_width: 2560, render_width: 2560, pad_right: 0, input_pad: 0,
        });
    }

    #[test]
    fn nvenc_hevc_pads_non_32_aligned_portrait_width_to_32() {
        assert_eq!(
            nvenc_hevc_pad_right(1200, VideoCodecType::KH265, EncoderBackend::Nvenc),
            16
        );
        assert_eq!(
            nvenc_hevc_pad_right(1080, VideoCodecType::KH265, EncoderBackend::Nvenc),
            8
        );
        assert_eq!(
            nvenc_hevc_pad_right(1920, VideoCodecType::KH265, EncoderBackend::Nvenc),
            0
        );
        assert_eq!(
            nvenc_hevc_pad_right(1200, VideoCodecType::KH264, EncoderBackend::Nvenc),
            0
        );
        assert_eq!(
            nvenc_hevc_pad_right(1200, VideoCodecType::KH265, EncoderBackend::Vaapi),
            0
        );
    }
}


/// Membership changes are different from a connected-state transition of an existing output.
/// Stable protocol IDs (not list positions) define identity.
fn display_change_sets(old: &[DisplayInfo], new: &[DisplayInfo]) -> (Vec<DisplayInfo>, Vec<DisplayInfo>, Vec<DisplayInfo>) {
    let removed = old.iter().filter(|o| !new.iter().any(|n| n.display_id == o.display_id)).cloned().collect();
    let added = new.iter().filter(|n| !old.iter().any(|o| o.display_id == n.display_id)).cloned().collect();
    let changed = new.iter().filter(|n| old.iter().any(|o| o.display_id == n.display_id && o.connected != n.connected)).cloned().collect();
    (removed, added, changed)
}

#[cfg(test)]
#[test]
fn display_membership_and_connection_changes_are_distinct() {
    let d = |id: &str, connected| DisplayInfo { display_id: id.into(), connected, ..Default::default() };
    let old = vec![d("2", true), d("1003", true), d("4", true)];
    let new = vec![d("1004", true), d("2", true), d("4", false)];
    let (removed, added, changed) = display_change_sets(&old, &new);
    assert_eq!(removed.iter().map(|d| d.display_id.as_str()).collect::<Vec<_>>(), vec!["1003"]);
    assert_eq!(added.iter().map(|d| d.display_id.as_str()).collect::<Vec<_>>(), vec!["1004"]);
    assert_eq!(changed.iter().map(|d| (d.display_id.as_str(), d.connected)).collect::<Vec<_>>(), vec![("4", false)]);
    let (removed, added, changed) = display_change_sets(&new, &new);
    assert!(removed.is_empty() && added.is_empty() && changed.is_empty());
}

// APK VideoRenderOpenXR::UpdatePerformanceData @ 0x4ba54c compares the
// repeated-item count against 0x17, and translates 20 labels plus 3 footer values.
// Slot 4 is overwritten by the HMD's own no-repeat FPS counter at 0x4ba910.
// The other labels are ours, arranged around the renderer's positional warnings;
// they are not claimed to be the original Windows panel's labels.
fn performance_panel_from_telemetry(st: &crate::runtime::RuntimeState, now: Instant) -> Option<crate::proto::ps_rpc::pico_connect::UpdatePerformancePanelDataEvent> {
    use crate::proto::ps_rpc::pico_connect::{PerformancePanelItem, UpdatePerformancePanelDataEvent};
    let fresh = |at: &Instant| now.saturating_duration_since(*at) < Duration::from_secs(5);
    let desktop = st.desktop_telemetry.as_ref().filter(|(at,_)| fresh(at)).map(|(_,ev)| ev);
    let stats = st.stream_telemetry.as_ref().filter(|(at,_)| fresh(at)).map(|(_,ev)| ev);
    let stream = stats.and_then(|ev| ev.video_stream_stats.first());
    let link = st.link_telemetry.as_ref().filter(|(at,_)| fresh(at)).map(|(_,ev)| ev);
    let unknown = || "--".to_owned();
    let number = |n: Option<i64>, suffix: &str| n.filter(|n| *n > 0).map(|n| format!("{n}{suffix}")).unwrap_or_else(unknown);
    let metric = |d: Option<i64>, v: Option<i64>| d.or(v);
    let bitrate = metric(desktop.map(|d| d.bitrate_kbps), stream.map(|v| v.bitrate_kbps));
    let fps = metric(desktop.map(|d| d.frame_rate),stream.map(|v| v.frame_rate));
    let gpu = stats.map(|v| v.gpu_device_type.as_str()).filter(|v| !v.is_empty()).unwrap_or("--");
    let entries = [
        ("Bitrate", bitrate.filter(|v| *v>0).map(|v|format!("{:.1} Mbps",v as f64/1000.0)).unwrap_or_else(unknown)),
        ("Total latency", number(metric(desktop.map(|d|d.total_delay),stream.map(|v|v.total_delay))," ms")),
        ("Video streams", stats.map(|s|s.video_stream_stats.len().to_string()).unwrap_or_else(unknown)),
        ("Resolution", stream.filter(|s|s.width>0&&s.height>0).map(|s|format!("{}x{}",s.width,s.height)).unwrap_or_else(unknown)),
        ("HMD FPS", unknown()), // HMD replaces locally
        ("Render", number(metric(desktop.map(|d|d.game_render_time_cost),stream.map(|v|v.game_render_time_cost))," ms")),
        ("Link speed", link.map(|l|if l.wireless_speed.is_empty(){l.usb_speed.clone()}else{l.wireless_speed.clone()}).filter(|s|!s.is_empty()).unwrap_or_else(unknown)),
        ("Reported FPS", number(fps,"")),
        ("Network", link.map(|l|l.wireless_channel.clone()).filter(|s|!s.is_empty()).unwrap_or_else(unknown)),
        ("Encode", number(metric(desktop.map(|d|d.encode_time_cost),stream.map(|v|v.encode_time_cost))," ms")),
        ("GPU usage", number(stats.map(|s|i64::from(s.gpu_total_usage)).filter(|v|*v<=100),"%")),
        ("Wi-Fi frequency",link.map(|l|l.wireless_frequency.clone()).filter(|s|!s.is_empty()).unwrap_or_else(unknown)),
        ("USB type",link.map(|l|l.usb_type.clone()).filter(|s|!s.is_empty()).unwrap_or_else(unknown)),
        ("Transport", number(metric(desktop.map(|d|d.transport_delay),stream.map(|v|v.transport_delay))," ms")),
        ("GPU memory", number(stats.map(|s|i64::from(s.gpu_memory_usage)).filter(|v|*v<=100),"%")),
        ("USB speed",link.map(|l|l.usb_speed.clone()).filter(|s|!s.is_empty()).unwrap_or_else(unknown)),
        ("Wi-Fi RSSI",link.map(|l|l.wireless_rssi.clone()).filter(|s|!s.is_empty()).unwrap_or_else(unknown)),
        ("Decode", number(metric(desktop.map(|d|d.decode_time_cost),stream.map(|v|v.decode_time_cost))," ms")),
        ("GPU encode", number(stats.map(|s|i64::from(s.gpu_encode_usage)).filter(|v|*v<=100),"%")),
        ("Source", if desktop.is_some() {"Desktop".into()} else if stream.is_some() {"Video stream 1".into()} else {unknown()}),
        ("Footer 1", format!("GPU: {gpu}")),
        ("Footer 2", "PICO Connect Linux".into()),
        ("Footer 3", if desktop.is_some() || stream.is_some() {"Peer telemetry".into()} else {"Waiting for telemetry".into()}),
    ];
    Some(UpdatePerformancePanelDataEvent { timestamp_ms: now_ms(), items: entries.into_iter().map(|(name,value)| PerformancePanelItem { item_name: name.into(), item_value: value }).collect() })
}

#[cfg(test)]
#[test]
fn performance_panel_does_not_report_stale_or_unmeasured_values() {
    let mut st = crate::runtime::RuntimeState::default();
    let now = Instant::now();
    let empty = performance_panel_from_telemetry(&st, now).unwrap();
    assert_eq!(empty.items.len(), 23);
    assert_eq!(empty.items[7].item_value, "--");
    st.desktop_telemetry = Some((now, UpdateDesktopStreamingStatisticsEvent { frame_rate: 90, bitrate_kbps: 30000, ..Default::default() }));
    let panel = performance_panel_from_telemetry(&st, now).unwrap();
    assert_eq!(panel.items.len(), 23);
    assert_eq!(panel.items[7].item_value, "90");
    assert_eq!(panel.items[0].item_value, "30.0 Mbps");
    assert_eq!(performance_panel_from_telemetry(&st, now + Duration::from_secs(6)).unwrap().items[7].item_value, "--");
}

fn apply_stream_codec_statistics(
    report: &mut crate::proto::ps_rpc::pico_connect::VideoStreamStatisticData,
    codec: Option<&VideoCodecConfig>,
) {
    if let Some(codec) = codec {
        report.width = i64::from(codec.width.max(0));
        report.height = i64::from(codec.height.max(0));
        report.video_codec_type = codec.video_codec_type;
    }
}

#[cfg(test)]
#[test]
fn sdk_1067_statistics_use_negotiated_coded_size_and_codec() {
    let mut report = crate::proto::ps_rpc::pico_connect::VideoStreamStatisticData {
        frame_rate: 83, bitrate_kbps: 29100, ..Default::default()
    };
    apply_stream_codec_statistics(&mut report, None);
    assert_eq!((report.width, report.height, report.video_codec_type), (0, 0, 0));
    apply_stream_codec_statistics(&mut report, Some(&VideoCodecConfig {
        width: 1216, height: 1920, video_codec_type: VideoCodecType::KH265 as i32, fps: 90,
        ..Default::default()
    }));
    assert_eq!((report.width, report.height), (1216, 1920));
    assert_eq!(report.video_codec_type, VideoCodecType::KH265 as i32);
    assert_eq!((report.frame_rate, report.bitrate_kbps), (83, 29100));
    assert_eq!(report.total_delay, 0);
}

fn sampled_video_rate(old_frames:u64,old_bytes:u64,frames:u64,bytes:u64,seconds:f64)->(i64,i64) {
    if !seconds.is_finite() || seconds <= 0.0 { return (0,0); }
    ((frames.saturating_sub(old_frames) as f64 / seconds).round() as i64, (bytes.saturating_sub(old_bytes) as f64 * 0.008 / seconds).round() as i64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PowerSupplyEntry {
    kind: String,
    scope: String,
    online: Option<bool>,
}

fn classify_ac_power(entries: &[PowerSupplyEntry]) -> bool {
    let mut has_system_battery = false;
    for e in entries {
        if e.scope.eq_ignore_ascii_case("Device") {
            continue;
        }
        if matches!(
            e.kind.as_str(),
            "Mains" | "USB" | "USB_DCP" | "USB_CDP" | "USB_ACA" | "USB_C" | "USB_PD" | "USB_PD_DRP"
        ) {
            if e.online == Some(true) {
                return true;
            }
        } else if e.kind.eq_ignore_ascii_case("Battery") {
            has_system_battery = true;
        }
    }
    !has_system_battery
}

fn uevent_is_power_supply(payload: &[u8]) -> bool {
    payload.split(|&b| b == 0).any(|tok| tok == b"SUBSYSTEM=power_supply")
}

#[cfg(target_os = "linux")]
fn read_host_ac_power_sysfs() -> bool {
    let Ok(rd) = std::fs::read_dir("/sys/class/power_supply") else {
        return true;
    };
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let p = item.path();
        let kind = std::fs::read_to_string(p.join("type")).unwrap_or_default().trim().to_owned();
        if kind.is_empty() {
            continue;
        }
        let scope = std::fs::read_to_string(p.join("scope")).unwrap_or_default().trim().to_owned();
        let online = std::fs::read_to_string(p.join("online"))
            .ok()
            .and_then(|s| match s.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            });
        entries.push(PowerSupplyEntry { kind, scope, online });
    }
    classify_ac_power(&entries)
}

#[cfg(target_os = "linux")]
struct AcPowerCache {
    ac_online: Arc<std::sync::atomic::AtomicBool>,
    event_driven: bool,
    fallback: std::sync::Mutex<(Instant, bool)>,
}

#[cfg(target_os = "linux")]
fn spawn_ac_power_uevent_watcher(ac_online: Arc<std::sync::atomic::AtomicBool>) -> bool {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return false;
    }
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_pid = 0;
    addr.nl_groups = 1; // kernel uevents multicast group
    let rc = unsafe {
        libc::bind(
            sock.as_raw_fd(),
            (&addr as *const libc::sockaddr_nl).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return false;
    }
    // Use a dedicated daemon OS thread sleeping in blocking recv so it does not
    // depend on any particular tokio runtime lifetime (safe across multi-runtime tests).
    std::thread::Builder::new()
        .name("ac-power-uevent".into())
        .spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                let n = unsafe { libc::recv(sock.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    // ENOBUFS can happen under heavy uevent bursts; refresh state defensively.
                    if err.raw_os_error() == Some(libc::ENOBUFS) {
                        ac_online.store(read_host_ac_power_sysfs(), Ordering::Release);
                        continue;
                    }
                    break;
                }
                if n > 0 && uevent_is_power_supply(&buf[..n as usize]) {
                    ac_online.store(read_host_ac_power_sysfs(), Ordering::Release);
                }
            }
        })
        .is_ok()
}

#[cfg(target_os = "linux")]
fn host_ac_power_connected() -> bool {
    const FALLBACK_TTL: Duration = Duration::from_secs(15);
    static CACHE: std::sync::OnceLock<AcPowerCache> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        let initial = read_host_ac_power_sysfs();
        let ac_online = Arc::new(std::sync::atomic::AtomicBool::new(initial));
        let event_driven = spawn_ac_power_uevent_watcher(Arc::clone(&ac_online));
        AcPowerCache {
            ac_online,
            event_driven,
            fallback: std::sync::Mutex::new((Instant::now(), initial)),
        }
    });
    if cache.event_driven {
        return cache.ac_online.load(Ordering::Acquire);
    }
    let mut guard = cache.fallback.lock().unwrap();
    if guard.0.elapsed() >= FALLBACK_TTL {
        let val = read_host_ac_power_sysfs();
        *guard = (Instant::now(), val);
    }
    guard.1
}

#[cfg(not(target_os = "linux"))]
fn host_ac_power_connected() -> bool {
    true
}

#[cfg(test)]
#[test]
fn uevent_power_supply_filter_matches_subsystem_tokens() {
    assert!(uevent_is_power_supply(
        b"change@/devices/platform/AC/power_supply/AC\0ACTION=change\0SUBSYSTEM=power_supply\0POWER_SUPPLY_ONLINE=1\0"
    ));
    assert!(!uevent_is_power_supply(
        b"add@/devices/pci0000:00/usb1\0ACTION=add\0SUBSYSTEM=usb\0"
    ));
    assert!(!uevent_is_power_supply(
        b"change@/foo\0SUBSYSTEM=power_supply_extra\0"
    ));
}

#[cfg(test)]
#[test]
fn measured_video_rate_is_delta_not_configured_target() {
    assert_eq!(sampled_video_rate(100,1000,190,15_001_000,1.0),(90,120000));
    assert_eq!(sampled_video_rate(100,1000,100,1000,1.0),(0,0));
    assert_eq!(sampled_video_rate(100,1000,1,1,1.0),(0,0));
}

#[cfg(test)]
#[test]
fn ac_power_classification_distinguishes_mains_battery_and_peripherals() {
    let e = |kind: &str, scope: &str, online: Option<bool>| PowerSupplyEntry {
        kind: kind.into(),
        scope: scope.into(),
        online,
    };
    // Desktop PC with no system battery (only a wireless mouse battery)
    assert!(classify_ac_power(&[e("Battery", "Device", Some(true))]));
    assert!(classify_ac_power(&[]));
    // Laptop on AC power
    assert!(classify_ac_power(&[
        e("Mains", "", Some(true)),
        e("Battery", "System", None),
        e("Battery", "Device", Some(true)),
    ]));
    // Laptop on battery power
    assert!(!classify_ac_power(&[
        e("Mains", "", Some(false)),
        e("Battery", "System", None),
        e("Battery", "Device", Some(true)),
    ]));
}

#[cfg(test)]
#[tokio::test]
async fn publishes_measured_vr_stats_on_remote_control_channel() {
    let (ctrl, mut rx) = mpsc::channel(1);
    let (video, _video_rx) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "test".into(), false);
    let mut session = PeerSession::new(ServerConfig::default(), tx.clone(), VrTrackingHub::new());
    session.cfg.app_version_name = Some("10.6.6".into());
    session.app_connected = true;
    session.remote_switch_channel = Some(7);
    session.active_vr = Some(ActiveStreamGroup {
        stop_tx: watch::channel(false).0,
        channels: vec![3],
        desktop_encoder: None,
    });
    let id = b"left_eye".to_vec();
    session.vr_video_stream_ids.push(id.clone());
    session
        .video_tx_channels
        .insert(id.clone(), (Arc::new(AtomicU8::new(3)), mpsc::channel(1).0));
    session.video_sample = Some((
        Instant::now() - Duration::from_secs(1),
        HashMap::from([(id, (3, 0, 0))]),
    ));
    assert!(tx.try_send_video(3, Bytes::from(vec![0; 1000])));
    assert!(!tx.try_send_video(3, Bytes::from(vec![0; 1000])));
    session.publish_stream_statistics().unwrap();
    let packet = rx.try_recv().unwrap();
    assert_eq!(packet.channel, 7);
    let event = crate::proto::ps_rpc::EventMessage::decode(packet.payload).unwrap();
    assert_eq!(
        event.event_type,
        event_types::UPDATE_STREAMING_STATISTICS.as_bytes()
    );
    let stats = UpdateStreamingStatisticsEvent::decode(event.contents.as_slice()).unwrap();
    let stream = &stats.video_stream_stats[0];
    assert_eq!(stream.description, b"VR eye 1");
    assert_eq!((stream.frame_rate, stream.bitrate_kbps), (1, 8));
}

/// Fields of official PICO Connect 20.6.7.8, without per-stream data.
#[cfg(test)]
#[tokio::test]
async fn modern_headsets_get_the_official_fields_while_vr_streams() {
    let (ctrl, mut rx) = mpsc::channel(1);
    let (video, _video_rx) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "test".into(), true);
    let mut session = PeerSession::new(ServerConfig::default(), tx, VrTrackingHub::new());
    session.cfg.auto_bitrate = true;
    session.cfg.asw_enabled = true;
    session.app_connected = true;
    session.remote_switch_channel = Some(7);
    session.publish_stream_statistics().unwrap();
    assert!(rx.try_recv().is_err(), "nothing without a VR stream");

    session.active_vr = Some(ActiveStreamGroup {
        stop_tx: watch::channel(false).0,
        channels: vec![],
        desktop_encoder: None,
    });
    session.publish_stream_statistics().unwrap();
    let packet = rx.try_recv().unwrap();
    let event = crate::proto::ps_rpc::EventMessage::decode(packet.payload).unwrap();
    let stats = UpdateStreamingStatisticsEvent::decode(event.contents.as_slice()).unwrap();
    assert!(stats.timestamp_ms > 0 && stats.use_wire_network_flag);
    assert!(stats.video_stream_stats.is_empty());
    assert!(!stats.auto_bitrate && !stats.enable_interpolated_frame);
}

#[cfg(test)]
#[test]
fn usb_protocol_tracks_handshake_model_and_respects_overrides() {
    let (ctrl, _) = mpsc::channel(1);
    let (video, _) = mpsc::channel(1);
    let tx = PeerSender::new(ctrl, video, "usb".into(), true);
    let mut s = PeerSession::new(ServerConfig::default(), tx, VrTrackingHub::new())
        .with_rpc_first_dial(true);
    assert!(!s.uses_legacy_protocol());
    for (name, expected_legacy) in [
        ("A9210", true),
        ("PICO 4 Ultra", true),
        ("swan", false),
        ("unknown", false),
    ] {
        s.hmd_device_info = Some(DeviceInfo {
            device_name: name.into(),
            ..Default::default()
        });
        s.cfg.app_version_name = None;
        assert_eq!(s.uses_legacy_protocol(), expected_legacy, "{name}");
        assert_eq!(
            s.cfg.media_package(Some(name)).legacy_dynamic,
            expected_legacy,
            "{name}"
        );
        s.cfg.app_version_name = Some(DEFAULT_APP_VERSION.into());
        assert!(!s.uses_legacy_protocol(), "{name} override modern");
        s.cfg.app_version_name = Some("10.6.6".into());
        assert!(s.uses_legacy_protocol(), "{name} override 10.6.6");
    }
}

#[cfg(test)]
mod dpvr_switch_tests {
    use super::*;
    use crate::vr::session::{DP_STATUS_NO_LEASE, DP_STATUS_NO_VR_MODE, DP_STATUS_SCANOUT};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn announces_once_the_output_is_leased_and_settled() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        assert_eq!(
            sw.step(t0, Some((DP_STATUS_NO_LEASE, 0)), false),
            DpvrAction::None
        );
        assert_eq!(
            sw.step(t0 + ms(200), Some((DP_STATUS_SCANOUT, 1)), false),
            DpvrAction::None
        );
        assert_eq!(
            sw.step(t0 + ms(600), Some((DP_STATUS_NO_VR_MODE, 1)), false),
            DpvrAction::Announce
        );
    }

    #[test]
    fn announces_without_waiting_when_no_driver_reports() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        assert_eq!(sw.step(t0 + ms(400), None, false), DpvrAction::None);
        assert_eq!(sw.step(t0 + ms(500), None, false), DpvrAction::Announce);
    }

    #[test]
    fn waits_up_to_the_timeout_for_the_lease() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        let waiting = Some((DP_STATUS_NO_LEASE, 0));
        assert_eq!(sw.step(t0 + ms(5000), waiting, false), DpvrAction::None);
        assert_eq!(sw.step(t0 + ms(9900), waiting, false), DpvrAction::None);
        assert_eq!(
            sw.step(t0 + ms(10_000), waiting, false),
            DpvrAction::Announce
        );
    }

    #[test]
    fn restarts_a_running_output_only_together_with_the_switch() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        let up = Some((DP_STATUS_SCANOUT, 5));
        assert_eq!(
            sw.step(t0 + ms(500), up, false),
            DpvrAction::RelinkAndAnnounce
        );
        let mut t = t0 + ms(500);
        while t < t0 + Duration::from_secs(30) {
            t += ms(100);
            assert_eq!(sw.step(t, up, false), DpvrAction::None);
        }
    }

    #[test]
    fn re_announces_while_the_connector_lacks_the_vr_mode() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        let stale = Some((DP_STATUS_NO_VR_MODE, 0));
        assert_eq!(sw.step(t0 + ms(500), stale, false), DpvrAction::Announce);
        let mut t = t0 + ms(500);
        let mut actions = Vec::new();
        while t < t0 + Duration::from_secs(30) {
            t += ms(100);
            let a = sw.step(t, stale, false);
            if a != DpvrAction::None {
                actions.push(a);
            }
        }
        // Withdraw + announce, at most twice; no relink without a picture.
        assert_eq!(
            actions,
            [
                DpvrAction::Withdraw,
                DpvrAction::Announce,
                DpvrAction::Withdraw,
                DpvrAction::Announce
            ]
        );
    }

    #[test]
    fn manual_reconnect_relinks_or_re_announces() {
        let t0 = Instant::now();
        let mut sw = DpvrSwitch::new(t0);
        assert_eq!(
            sw.step(t0 + ms(500), Some((DP_STATUS_SCANOUT, 1)), false),
            DpvrAction::RelinkAndAnnounce
        );
        assert_eq!(
            sw.step(t0 + ms(800), Some((DP_STATUS_SCANOUT, 1)), true),
            DpvrAction::Relink
        );
        assert_eq!(
            sw.step(t0 + ms(900), Some((DP_STATUS_NO_VR_MODE, 1)), true),
            DpvrAction::Withdraw
        );
        assert_eq!(
            sw.step(t0 + ms(2500), Some((DP_STATUS_NO_VR_MODE, 1)), false),
            DpvrAction::Announce
        );
    }
}

#[cfg(test)]
mod encoder_routing_tests {
    use super::*;

    fn test_displays() -> Vec<DisplayInfo> {
        vec![
            DisplayInfo {
                display_id: "1".into(),
                display_name: "eDP-1".into(),
                display_type: DisplayType::KDisplayTypePhysical as i32,
                refresh_rate_khz: 165_000,
                ..Default::default()
            },
            DisplayInfo {
                display_id: "2".into(),
                display_name: "HDMI-A-1".into(),
                display_type: DisplayType::KDisplayTypePhysical as i32,
                refresh_rate_khz: 120_000,
                ..Default::default()
            },
            DisplayInfo {
                display_id: "virtual-1".into(),
                display_name: "virtual-1".into(),
                display_type: DisplayType::KDisplayTypePicoVirtual as i32,
                refresh_rate_khz: 90_000,
                ..Default::default()
            },
        ]
    }

    #[test]
    fn nearest_routing_and_manual_overrides_follow_precedence() {
        let mut cfg = ServerConfig::default();
        cfg.encoder_backend = EncoderBackend::Qsv;
        cfg.encoder_gpu = Some("/dev/dri/renderD128".into());
        cfg.encoder_routing = EncoderRouting::Nearest;
        cfg.display_encoders.insert(
            "DP-1".into(),
            EncoderSelection::new(EncoderBackend::Vaapi, Some("/dev/dri/renderD128".into())),
        );

        let fake_nearest = |out: &str| match out {
            "HDMI-A-1" | "DP-1" => Some(EncoderSelection::new(EncoderBackend::Nvenc, None)),
            "eDP-1" => Some(EncoderSelection::new(
                EncoderBackend::Qsv,
                Some("/dev/dri/renderD128".into()),
            )),
            _ => None,
        };

        // Explicit manual override wins over Nearest policy.
        let (b_dp1, _) = resolve_display_encoder_with(&cfg, Some("DP-1"), fake_nearest);
        assert_eq!(b_dp1, EncoderBackend::Vaapi);

        // Nearest policy picks NVENC for HDMI-A-1 and QSV for eDP-1.
        let (b_hdmi, g_hdmi) = resolve_display_encoder_with(&cfg, Some("HDMI-A-1"), fake_nearest);
        assert_eq!((b_hdmi, g_hdmi.as_deref()), (EncoderBackend::Nvenc, None));
        let (b_edp, g_edp) = resolve_display_encoder_with(&cfg, Some("eDP-1"), fake_nearest);
        assert_eq!(b_edp, EncoderBackend::Qsv);
        assert!(g_edp.is_some());

        // Virtual / unmatched displays fall back to global config.
        let (b_virt, _) = resolve_display_encoder_with(&cfg, None, fake_nearest);
        assert_eq!(b_virt, EncoderBackend::Qsv);
    }

    #[tokio::test]
    async fn mixed_gpu_displays_and_independent_vr_resolve_independently() {
        let (mut session, _client, _rx) = refresh_cap_tests::loopback_stereo().await;
        session.displays = test_displays();
        session.cfg.app_version_name = Some("20.6.7".into());
        session.cfg.codec = VideoCodecType::KH265;
        session.cfg.qsv_color.p010 = true;
        session.cfg.encoder_backend = EncoderBackend::Qsv;
        session.cfg.encoder_gpu = Some("/dev/dri/renderD128".into());
        session.cfg.encoder_routing = EncoderRouting::Nearest;
        session.cfg.display_encoders.insert(
            "HDMI-A-1".into(),
            EncoderSelection::new(EncoderBackend::Nvenc, None),
        );
        session.cfg.display_encoders.insert(
            "eDP-1".into(),
            EncoderSelection::new(
                EncoderBackend::Qsv,
                Some("/dev/dri/renderD128".into()),
            ),
        );

        let edp_cfg = session.desktop_encoder_config_for(
            1728,
            1080,
            165,
            30_000,
            EncoderBackend::Qsv,
            Some("/dev/dri/renderD128".into()),
        );
        assert_eq!(edp_cfg.backend, EncoderBackend::Qsv);
        assert!(edp_cfg.bit_depth_10);

        let hdmi_cfg = session.desktop_encoder_config_for(
            1920,
            1080,
            120,
            30_000,
            EncoderBackend::Nvenc,
            None,
        );
        assert_eq!(hdmi_cfg.backend, EncoderBackend::Nvenc);
        assert!(!hdmi_cfg.bit_depth_10);

        // VR resolves independently in Nearest mode (Auto / Nvenc, even while global fallback is QSV).
        let (vr_b, vr_d) = session.resolve_vr_encoder();
        assert_eq!((vr_b, vr_d), (EncoderBackend::Auto, None));

        // Explicit VR override also isolates VR from desktop/global.
        session.cfg.vr_encoder = Some(EncoderSelection::new(EncoderBackend::Nvenc, None));
        assert_eq!(session.resolve_vr_encoder(), (EncoderBackend::Nvenc, None));
    }
}
