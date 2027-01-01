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

use bytes::Bytes;
use prost::Message;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, info, trace, warn};
use uuid::Uuid;

use crate::desktop::capture::spawn_desktop_video_streamer;
use crate::desktop::display::{
    apply_os_display_layout_async, detect_displays, detect_logical_rects, fill_missing_display_rects,
    set_pico_hmd_outputs_enabled,
};
use crate::desktop::input::VirtualInputDevice;
use crate::desktop::pch_portal::PchEdge;
use crate::desktop::virtual_display::VirtualDisplayManager;
use crate::headset::{Features, HeadsetModel, PeerProtocol, ProtocolMode};
use crate::vr::aadt::{StreamWarp, unofficial_settings};
use crate::media::audio::{
    AUDIO_CHANNELS, AUDIO_SAMPLE_DEPTH, AUDIO_SAMPLE_RATE, AudioRouting, spawn_audio_receiver,
    spawn_audio_sender,
};
use crate::media::dynamic_packet::{
    CONTROL_REQUEST_KEYFRAME, VideoPacketFormat, parse_control_packet,
};
use crate::media::encoder::{CaptureSource, EncoderBackend, VideoEncoderConfig};
use crate::proto::ps_rpc::audio_codec_config::AudioCodecType;
use crate::proto::ps_rpc::package_config::PackageType;
use crate::proto::ps_rpc::pico_connect::{
    AddVirtualDisplayRequest, AddVirtualDisplayResponse, ApplyConnectPermissionRequest,
    ApplyConnectPermissionResponse, ChangeConfigEvent, ChangeDisplayStreamingParamRequest,
    ChangeDisplayStreamingParamResponse, ChangeDisplayWindowLayoutEvent, ChangeFrameRateEvent,
    ChangeHalfFrameRateFlagEvent, CloseDisplayRequest, CloseDisplayResponse,
    ConnectToExternalDeviceRequest, ConnectToExternalDeviceResponse, DesktopStreamingHmdEvent,
    DisconnectFromPeerDeviceRequest, DisconnectFromPeerDeviceResponse, DisplayInfo,
    DisplayStreamingParam, DisplayType, DynamicCommandEvent, GetSteamVrStateRequest,
    GetSteamVrStateResponse, InitializeSteamVrDriverRequest, InitializeSteamVrDriverResponse,
    InputDeviceEvent, InputDeviceType, LaunchDisplayRequest, LaunchDisplayResponse,
    LaunchSteamVrRequest, LaunchSteamVrResponse, MotionEvent, MultiMotionEvent, MultipleTouchEvent,
    OperateGameEnvCheckEvent, PchActiveEvent, PchEnableEvent, PchRequestEvent, PchWindowMapEvent,
    PicoConnectAppInfo, PicoConnectStateType, ResetConnectPermissionEvent, Resolution,
    SetDisplayResolutionRequest, SetDisplayResolutionResponse, SetPrivacyModeRequest,
    SetPrivacyModeResponse, SetStreamingSessionParamRequest, SetStreamingSessionParamResponse,
    StartDisplayDetectRequest, StartDisplayDetectResponse, StartDisplayStreamingRequest,
    StartDisplayStreamingResponse, StartSteamVrDriverRequest, StartSteamVrDriverResponse,
    StartSteamVrStreamingRequest, StartSteamVrStreamingResponse, SteamVrState,
    StopDisplayDetectRequest, StopDisplayDetectResponse, StopDisplayStreamingRequest,
    StopDisplayStreamingResponse, StopSteamVrDriverRequest, StopSteamVrDriverResponse,
    StopSteamVrStreamingRequest, StopSteamVrStreamingResponse, StreamingContentType,
    UpdateDesktopStreamingStatisticsEvent, UpdateDeviceStateEvent, UpdateDisplayEvent,
    UpdateDisplayLayoutEvent, UpdateGameEnvStateEvent, UpdateSteamVrStateEvent,
    UpdateStreamingStatisticsEvent, XrShellInputButtonEvent,
};
use crate::proto::ps_rpc::video_codec_config::{VideoBitDepth, VideoCodecType};
use crate::proto::ps_rpc::{
    AllocateSwitchChannelEvent, AudioCodecConfig, AudioStream, BodyJointLocationsEvent,
    ChangeBodyTrackingStateEvent, ChangeEyeTrackingStateEvent, ChangeFaceTrackingStateEvent,
    ChangeHandTrackingStateEvent, ClockSyncReq, ClockSyncResp, CompatibleConnectPeerServiceReq,
    CompatibleConnectPeerServiceResp, CompatibleServiceEventNotify, ConnectPeerServiceReq,
    ConnectPeerServiceResp, ConnectionConfig, ConnectionType, ControllerButtonEvent,
    ControllerStateEvent, ControllerVibrationEvent, CreateSessionReq, CreateSessionResp,
    DeviceBatteryVolumesEvent, DeviceInfo, DevicePoseEvent, Direction, DisconnectPeerServiceReq,
    DisconnectPeerServiceResp, EventMessage, EventStream, EyeTrackingDataEvent,
    FacialSimulationDataEvent, FovChangedEvent, HandJointLocationsEvent, IpdChangedEvent,
    KeepAliveReq, KeepAliveResp, PackageConfig, ReleaseSwitchChannelEvent, ServiceInfo,
    SessionParam, StreamingServiceType, UpdateSessionStateReq, UpdateSessionStateResp,
    VideoCodecConfig, VideoStream, ViewLocationsEvent,
};
use crate::proto::{err_result, event_types, make_event_message, ok_result};
use crate::rpc::wire::{
    RpcMessage, decode_rpc, encode_notify_proto, encode_request_proto, encode_response_proto,
    event_cmd, streaming_cmd,
};
use crate::runtime::{
    ConnectedPeerInfo, PortalDialogGuard, RuntimeState, TrackingControlCmd, push_runtime_log,
};
use crate::transport::{CHANNEL_RPC_MAIN, TransportPacket, tcp::PeerSender};
use crate::vr::face_tracking::{FaceTrackingMode, VrcftOutputMode};
use crate::vr::session::{VrFrameSource, VrTrackingHub, spawn_vr_stereo_streamer};
use crate::vr::steamvr_install::write_driver_full_config;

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
    /// PICO Connect protocol: per headset (`Auto`) or forced.
    pub protocol: ProtocolMode,
    pub service_id: String,
    pub device_id: String,
    pub device_name: String,
    /// Advertised OS type (`"Windows"` enables BOTH Desktop & VR modes on PICO headsets).
    pub device_os_type: String,
    pub codec: VideoCodecType,
    pub encoder_backend: EncoderBackend,
    pub capture_source: CaptureSource,
    pub desktop_fps: u32,
    /// Share new regular clipboard offers in both directions. Always opt-in.
    pub desktop_clipboard: bool,
    /// HDR desktop of physical monitors and its calibration (`desktop::hdr`). Followed live
    /// through `desktop::hdr::set_live`, which the runtime seeds from here.
    pub desktop_hdr: crate::desktop::hdr::DesktopHdr,
    pub desktop_bitrate_kbps: u32,
    /// Wi-Fi desktop streams use `desktop_bitrate_kbps` up to
    /// [`DESKTOP_UNLOCKED_MAX_KBPS`] instead of at most the headset's request and 60 Mbps.
    pub desktop_bitrate_unlock: bool,
    pub vr_width: u32,
    pub vr_height: u32,
    pub vr_fps: u32,
    pub vr_bitrate_kbps: u32,
    /// Official PICO Connect VR resolution preset key (`"smooth"`, `"sd"`, `"hd"`, `"ultra"`,
    /// `"uhd"`, `"uhdplus"`, `"legend"`, `"legendplus"`).
    pub vr_resolution_preset: String,
    /// Enable 10-bit HEVC encoding (`VideoBitDepth::K10Bit`, only active when codec is H.265).
    pub bit_depth_10: bool,
    /// Desktop touch input mode: headset presses become touches (KDE), hover does not move
    /// the mouse.
    pub desktop_touch: bool,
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
    /// Dynamic / auto bitrate flag (`game.autoBitrate`).
    /// NOTE: Currently forwarded in `config_json` only. Official companion `UdpProbeSession`
    /// (`SessionParam.udp_probe`) + dynamic mid-stream encoder bitrate ABR (`AbrSessionRuntime`)
    /// is not yet implemented; Wi-Fi TCP congestion recovery currently uses Linux `TCP_INFO` +
    /// stale video queue purging + IDR keyframe resync in `transport::tcp`.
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
    /// When true, layout changes from HMD (`ChangeDisplayWindowLayoutEvent`) or GUI are also
    /// applied to the Linux desktop via `kscreen-doctor` (KDE Wayland) or `xrandr` (X11).
    pub sync_layout_to_os: bool,
    pub package_type: PackageType,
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
    /// Camera-based full body tracking: the headset streams its body skeleton and the server
    /// maps it onto 8 SteamVR generic trackers (see `vr::session::BODY_TRACKER_BD_JOINTS`).
    pub enable_body_tracking: bool,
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
/// How long the headset may take to confirm a PCH request before input goes back to Linux.
/// Leaves room for Wi-Fi power-save wakeups and a slow first activation.
const PCH_CONFIRM_TIMEOUT: Duration = Duration::from_millis(2500);

/// Time since the PCH request whose confirmation is due at `deadline`.
fn pch_confirm_wait(deadline: tokio::time::Instant, now: tokio::time::Instant) -> Duration {
    PCH_CONFIRM_TIMEOUT.saturating_sub(deadline.saturating_duration_since(now))
}

/// What the DP-VR switch pacing wants the session to do.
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
    let cap = (fps.clamp(15, 240) * 1000) as i32;
    displays
        .iter()
        .cloned()
        .map(|mut d| {
            if d.refresh_rate_khz <= 0 || d.refresh_rate_khz > cap {
                d.refresh_rate_khz = cap;
            }
            d
        })
        .collect()
}

/// Space Pro creates every new `RemoteDesktop` container at a default `2560x1440` box and only
/// resizes it to the display's calculated size ~600 ms after `onResume`, while its multi-display
/// reconnect launcher places the first side window ~300 ms after focus. When the main anchor
/// display is wider than `2560`, advertising it temporarily at width `2560` in
/// `StartDisplayDetectResponse` lets us publish the real resolution via `UpdateDisplayLayoutEvent`
/// as soon as the main display starts streaming (~100 ms), prompting Space Pro's live layout
/// handler (`handleDisplayLayoutChanged`) to resize the anchor before the first side window is
/// placed. Other headsets do not place windows this way and get the real size from the start.
fn prepare_initial_hmd_displays(
    model: HeadsetModel,
    mut displays: Vec<DisplayInfo>,
) -> (Vec<DisplayInfo>, Option<String>) {
    if model != HeadsetModel::PicoSpacePro || displays.len() <= 1 {
        return (displays, None);
    }
    let mut nudged_id = None;
    for d in &mut displays {
        if !d.main_display {
            continue;
        }
        if let Some(res) = d.current_resolution.as_mut()
            && res.width.is_finite()
            && res.height.is_finite()
            && res.width > 2560.0
            && res.height > 0.0
        {
            let scaled_h = ((res.height as f64 * (2560.0 / res.width as f64)).round() as u32 & !1)
                .max(240) as f32;
            res.width = 2560.0;
            res.height = scaled_h;
            d.resolution_list = vec![*res];
            nudged_id = Some(d.display_id.clone());
        }
        break;
    }
    (displays, nudged_id)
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

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            protocol: ProtocolMode::Auto,
            service_id: format!("xre_{}", &Uuid::new_v4().to_string()[..8]),
            device_id: Uuid::new_v4().to_string(),
            device_name: default_device_name(),
            device_os_type: "Windows".to_string(),
            codec: VideoCodecType::KH265,
            encoder_backend: EncoderBackend::Auto,
            capture_source: CaptureSource::Auto,
            desktop_fps: 60,
            desktop_clipboard: false,
            desktop_hdr: crate::desktop::hdr::DesktopHdr::default(),
            // A ceiling on the headset's request, which is 60 Mbps or more: keep it unlimited
            // by default (Wi-Fi caps at 60 Mbps anyway).
            desktop_bitrate_kbps: 60_000,
            desktop_bitrate_unlock: false,
            vr_width: 3840,
            vr_height: 3840,
            vr_fps: 90,
            vr_bitrate_kbps: 200_000,
            vr_resolution_preset: "uhdplus".to_string(),
            bit_depth_10: false,
            desktop_touch: false,
            asw_enabled: false,
            stream_live_gaze: true,
            super_resolution: false,
            sharpen_rate: 20,
            desktop_sharpen_rate: 0,
            gamma: 1.0,
            color_mode: "default".to_string(),
            auto_bitrate: false,
            frame_buffer: true,
            performance_panel: false,
            pch_enabled: true,
            pch_edge_capture: true,
            pch_edge: PchEdge::All,
            sync_layout_to_os: true,
            package_type: PackageType::KDynamicExtension,
            vr_frame_source: VrFrameSource::Auto,
            enable_face_tracking: true,
            face_tracking_mode: FaceTrackingMode::HybridFaceAndLips,
            vrcft_output_mode: VrcftOutputMode::VrcftStandalone,
            vrcft_eye_range_deg: 30.0,
            vrcft_eye_sync: true,
            enable_eye_tracking: true,
            enable_hand_tracking: true,
            // Opt-in: needs open space in front of the headset and a calibration pass there.
            enable_body_tracking: false,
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

    /// Official PICO Connect v20.6.7 maximum VR bitrate per codec (`E(codec)` in `index.js`):
    /// - AVC (H.264): 1000 Mbps (`1_000_000` kbps)
    /// - HEVC (H.265) / AV1: 600 Mbps (`600_000` kbps)
    pub fn max_vr_bitrate_kbps(&self) -> u32 {
        match self.codec {
            VideoCodecType::KH264 => 1_000_000,
            _ => 600_000,
        }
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

    /// Official PICO Connect v20.6.7 `PICOConnectAppInfo` schema (verified from Electron `app.asar`):
    /// `app_version_code: 10`, `platform_type: "win32" | "darwin"`, `memory_size: "<N> GB"`.
    pub fn app_info(&self) -> PicoConnectAppInfo {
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
            app_version_name: PeerProtocol::Modern.app_version_name().to_string(),
            platform_type,
            platform_version_name: "10.0.22631".to_string(),
            cpu_model: "Linux x86_64".to_string(),
            memory_size: "32 GB".to_string(),
            graphics_card: "NVIDIA/Linux GPU".to_string(),
            device_id: self.device_id.as_bytes().to_vec(),
        }
    }

    fn video_packet_format(&self, protocol: PeerProtocol) -> VideoPacketFormat {
        if protocol == PeerProtocol::Connect10 && self.package_type != PackageType::KRaw {
            VideoPacketFormat::Pico4Dynamic
        } else {
            self.package_type.into()
        }
    }

    fn peer_app_info(
        &self,
        protocol: PeerProtocol,
        hmd_service_version: Option<&str>,
    ) -> PicoConnectAppInfo {
        PicoConnectAppInfo {
            // Both 10.6.x and 20.x compare the first two version parts before connecting
            // (20.x shows a version-mismatch dialog if major.minor differs).
            app_version_name: protocol.app_version_name_for_service(hmd_service_version),
            ..self.app_info()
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
    pub fn default_game_config_value(&self) -> serde_json::Value {
        let codec_str = match self.codec {
            VideoCodecType::KH265 => "hevc",
            VideoCodecType::KAv1 => "av1",
            _ => "avc",
        };
        let (vr_w, vr_h) = self.effective_vr_resolution();
        let mbps = (self.vr_bitrate_kbps / 1000).clamp(20, self.max_vr_bitrate_kbps() / 1000);
        let bit_depth = self.effective_bit_depth();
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
        let ft_mode = if self.enable_face_tracking {
            self.face_tracking_mode as i32
        } else {
            0
        };
        let body_joints = [0, 1, 2, 4, 5, 9, 10, 11, 16, 17, 18, 19, 20, 21]
            .into_iter()
            .map(|jt| serde_json::json!({ "jointType": jt, "enableFlag": false }))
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
            "asw": self.asw_enabled && !self.dpvr_mode,
            "superResolution": self.super_resolution,
            "dpMode": self.effective_dp_mode(),
            "faceTrackingMode": ft_mode,
            "faceTrackingTransferProtocol": if self.enable_face_tracking { 2 } else { 0 },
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
                "left": { "x": 0, "y": 0, "z": 0, "pitch": 0, "yaw": 0, "roll": 0 },
                "right": { "x": 0, "y": 0, "z": 0, "pitch": 0, "yaw": 0, "roll": 0 }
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

    /// Full config for connection-level events (`ApplyConnectPermissionResponse`,
    /// `ConnectToExternalDeviceResponse`, `UpdateDeviceStateEvent`).
    ///
    /// The HMD runs `ApplyPeerDpModeFromConfig` on `/game/dpMode` from the permission response and
    /// from `UpdateDeviceStateEvent`: `SetDynamicLinkMode(0)` re-muxes its Type-C DP-in lanes and
    /// toggles HPD, which on this link repeatedly wedged or killed the USB CSP device right after
    /// connecting. So announce `dpMode = 0` while connecting and only announce the real DP mode
    /// (via `UpdateDeviceStateEvent`) when a DP-VR session actually starts.
    pub fn connection_config_json(&self, announce_dp: bool) -> String {
        let mut v: serde_json::Value =
            serde_json::from_str(&self.default_config_json()).unwrap_or_default();
        if !announce_dp && let Some(game) = v.get_mut("game").and_then(|g| g.as_object_mut()) {
            game.insert("dpMode".to_string(), serde_json::json!(0));
        }
        v.to_string()
    }

    /// Exact official PICO Connect v20.6.7 wire `config_json_string` schema (`game`, `desktop`,
    /// `connect`, `audio`), verified directly from `InitializePICOConnectInfoEvent` in official
    /// `PICOConnect-v20.6.7.8` Electron `app.asar` (`lp(e)` / `up(e)` / `pp(e)`).
    pub fn default_config_json(&self) -> String {
        let desk_sharpen = (self.desktop_sharpen_rate.min(95) as f64) / 100.0;

        serde_json::json!({
            "game": self.default_game_config_value(),
            "desktop": {
                "sharpenRate": desk_sharpen,
                "mipmapBias": -0.25,
                "clipboard": self.desktop_clipboard && self.protocol != ProtocolMode::Connect10,
                "privacyMode": false
            },
            "connect": {
                "autoConnect": true,
                "verification": false,
                "token": "",
                "confirmWirelessConnect": false,
                "autoKmReverseControl": self.pch_enabled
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

struct ActiveStreamGroup {
    stop_tx: watch::Sender<bool>,
    channels: Vec<u8>,
}

struct PendingPchActivation {
    display_id: u64,
    deadline: tokio::time::Instant,
}

/// Manages a single connected PICO XR headset over TCP or USB.
pub struct PeerSession {
    panel: panel::PanelStats,
    session_id: u64,
    cfg: ServerConfig,
    sender: PeerSender,
    vr_hub: Arc<VrTrackingHub>,
    status: Option<Arc<RwLock<RuntimeState>>>,
    vdisp_mgr: VirtualDisplayManager,
    haptic_rx: Option<broadcast::Receiver<ControllerVibrationEvent>>,
    tracking_cmd_rx: Option<broadcast::Receiver<TrackingControlCmd>>,
    tracking_cmd_tx: Option<broadcast::Sender<TrackingControlCmd>>,
    pch_input_rx: Option<broadcast::Receiver<InputDeviceEvent>>,
    /// True while PC's Wayland InputCapture holds the cursor and requested PCH handover to HMD.
    pch_requested_by_pc: bool,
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
    desktop_event_channel: Option<u8>,
    remote_event_channel: Option<u8>,
    desktop_session_id: Option<Vec<u8>>,
    desktop_event_stream: Option<EventStream>,
    desktop_video_streams: HashMap<String, VideoStream>,
    vr_video_stream_ids: Vec<Vec<u8>>,
    vr_event_channel: Option<u8>,
    connection_id: String,
    hmd_device_info: Option<DeviceInfo>,
    /// Channel 0 `ServiceInfo.service_version` reported by the headset (e.g. `"2.5.7.5"` for 20.7.5,
    /// `"2.5.6.7"` for 20.6.7), used to match the advertised `PICOConnectAppInfo.app_version_name`.
    hmd_service_version: Option<String>,
    /// This outbound Wi-Fi connection skipped the `PRC1` hello because the headset dropped
    /// an earlier one (or the protocol was forced to 10.6).
    rpc_first_dial: bool,
    channel_roles: HashMap<u8, ChannelRole>,
    displays: Vec<DisplayInfo>,
    /// Main anchor display whose initial `StartDisplayDetectResponse` width was transiently capped
    /// to `2560` so an early `UpdateDisplayLayoutEvent` triggers an immediate live anchor resize.
    pending_anchor_layout_refresh: Option<String>,
    /// PCH window mappings successfully sent to this headset.
    pch_window_maps: BTreeMap<String, PchWindowMapEvent>,
    /// True once any mapping was sent. The headset only gets them when it opens the desktop;
    /// until then a handover cannot be checked against them and must still go through.
    pch_maps_sent: bool,
    active_desktop: HashMap<String, ActiveStreamGroup>,
    active_vr: Option<ActiveStreamGroup>,
    active_audio: Option<ActiveStreamGroup>,
    active_audio_streams: Vec<AudioStream>,
    /// Remote TX channel handles keyed by `stream_id`, updated when `SetStreamingSessionParamResponse`
    /// returns the HMD's allocated remote RX channel numbers.
    video_tx_channels: HashMap<Vec<u8>, (Arc<AtomicU8>, mpsc::Sender<()>)>,
    audio_tx_channels: HashMap<Vec<u8>, Arc<AtomicU8>>,
    vr_driver_width: u32,
    vr_driver_height: u32,
    vr_driver_fps: u32,
    vr_config_dirty: bool,
    /// DP-VR as the user set it; `cfg.dpvr_mode` is off while this headset cannot do it.
    dpvr_wanted: bool,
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

mod panel;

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
        Self::with_runtime_input(
            cfg,
            sender,
            vr_hub,
            status,
            haptic_rx,
            tracking_cmd_rx,
            stop_rx,
            |displays, desktop_touch| {
                let mut input = VirtualInputDevice::try_open();
                input.set_layout(displays);
                input.set_touch_mode(desktop_touch);
                input
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_runtime_input(
        cfg: ServerConfig,
        sender: PeerSender,
        vr_hub: Arc<VrTrackingHub>,
        status: Option<Arc<RwLock<RuntimeState>>>,
        haptic_rx: Option<broadcast::Receiver<ControllerVibrationEvent>>,
        tracking_cmd_rx: Option<broadcast::Receiver<TrackingControlCmd>>,
        stop_rx: Option<watch::Receiver<bool>>,
        open_input: impl FnOnce(&[DisplayInfo], bool) -> VirtualInputDevice,
    ) -> Self {
        let (eff_w, eff_h) = cfg.effective_vr_resolution();
        let dpvr_wanted = cfg.dpvr_mode;
        let vr_w = (eff_w.clamp(320, 8192)) & !1;
        let vr_h = (eff_h.clamp(320, 8192)) & !1;
        let vr_fps = cfg.effective_vr_fps();
        let initial_displays = status
            .as_ref()
            .and_then(|s| s.read().ok().map(|g| g.displays.clone()))
            .unwrap_or_default();
        let input = open_input(&initial_displays, cfg.desktop_touch);
        Self {
            session_id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            cfg,
            sender,
            vr_hub,
            status,
            vdisp_mgr: VirtualDisplayManager::new(),
            haptic_rx,
            tracking_cmd_rx,
            tracking_cmd_tx: None,
            pch_input_rx: None,
            pch_requested_by_pc: false,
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
            panel: Default::default(),
            remote_switch_channel: None,
            desktop_event_channel: None,
            remote_event_channel: None,
            desktop_session_id: None,
            desktop_event_stream: None,
            desktop_video_streams: HashMap::new(),
            vr_video_stream_ids: Vec::new(),
            vr_event_channel: None,
            connection_id: Uuid::new_v4().to_string(),
            hmd_device_info: None,
            hmd_service_version: None,
            rpc_first_dial: false,
            channel_roles: HashMap::new(),
            displays: initial_displays,
            pending_anchor_layout_refresh: None,
            pch_window_maps: BTreeMap::new(),
            pch_maps_sent: false,
            active_desktop: HashMap::new(),
            active_vr: None,
            active_audio: None,
            active_audio_streams: Vec::new(),
            video_tx_channels: HashMap::new(),
            audio_tx_channels: HashMap::new(),
            vr_driver_width: vr_w,
            vr_driver_height: vr_h,
            vr_driver_fps: vr_fps,
            vr_config_dirty: false,
            dpvr_wanted,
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

    fn apply_cfg_to_vr_driver(&mut self) {
        let (eff_w, eff_h) = self.cfg.effective_vr_resolution();
        let eff_fps = self.cfg.effective_vr_fps();
        let dp_mode = self.cfg.effective_dp_mode();
        self.vr_driver_width = eff_w;
        self.vr_driver_height = eff_h;
        self.vr_driver_fps = eff_fps;
        self.vr_config_dirty = false;
        if !self.vr_hub.held_by(self.session_id) {
            // Another headset is connected; its session applies the settings.
            return;
        }
        self.vr_hub.set_render_resolution(eff_w, eff_h);
        self.vr_hub.set_dp_mode(dp_mode, self.cfg.dpvr_rotation);
        self.vr_hub.set_refresh_rate(eff_fps as f32);
        let _ = write_driver_full_config(eff_w, eff_h, eff_fps, dp_mode, self.cfg.dpvr_rotation);
    }

    /// Mark an outbound Wi-Fi connection that was dialed without the `PRC1` hello.
    pub fn with_rpc_first_dial(mut self, rpc_first: bool) -> Self {
        self.rpc_first_dial = rpc_first && !self.sender.is_usb();
        self
    }

    /// USB and Wi-Fi use the same model hints. Only Wi-Fi can supply a PRC1 fallback.
    pub fn protocol(&self) -> PeerProtocol {
        let model = self
            .hmd_device_info
            .as_ref()
            .map(|d| HeadsetModel::from_device_name(&d.device_name))
            .unwrap_or_default();
        self.cfg.protocol.resolve(model, self.rpc_first_dial)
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

    pub(crate) fn with_clipboard(mut self, mut rx: watch::Receiver<bool>) -> Self {
        // The config snapshot may predate an outbound TCP handshake or a UI toggle.
        let enabled = *rx.borrow_and_update();
        self.cfg.desktop_clipboard = enabled && rx.has_changed().is_ok();
        self.clipboard_rx = Some(rx);
        self
    }

    fn clipboard_connected(&self) -> bool {
        self.app_connected && self.peer_connected && !self.closing && !self.connect10()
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

    pub fn with_virtual_displays(mut self, vdisp_mgr: VirtualDisplayManager) -> Self {
        self.vdisp_mgr = vdisp_mgr;
        self
    }

    pub fn with_pch_input(mut self, pch_input_rx: broadcast::Receiver<InputDeviceEvent>) -> Self {
        self.pch_input_rx = Some(pch_input_rx);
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
        {
            guard.displays = self.displays.clone();
            guard.displays_revision = guard.displays_revision.wrapping_add(1);
        }
    }

    fn update_connected_status(&self) {
        if !self.app_connected || self.closing {
            return;
        }
        self.vr_hub.claim(self.session_id);
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            let (hmd_name, hmd_os) = self
                .hmd_device_info
                .as_ref()
                .map(|d| (d.device_name.clone(), d.device_os_type.clone()))
                .unwrap_or_else(|| ("PICO HMD".to_string(), "Android".to_string()));
            let hmd_model = crate::headset::HeadsetModel::from_device_name(&hmd_name);
            let protocol = self.protocol();
            guard.connected_peer = Some(ConnectedPeerInfo {
                session_id: self.session_id,
                hmd_name,
                hmd_model,
                protocol,
                hmd_os,
                peer_addr: self.sender.peer_addr().to_string(),
                is_usb: self.sender.is_usb(),
                desktop_streaming: !self.active_desktop.is_empty(),
                vr_streaming: self.active_vr.is_some(),
            });
            guard.pch_available = self.pch_available();
        }
    }

    /// Whether the edge barrier may hand the PC's keyboard and mouse to this headset.
    fn pch_available(&self) -> bool {
        self.cfg.pch_enabled && !self.connect10()
    }

    /// Tell the edge barrier whether this session, if it is the connected one, takes PCH.
    fn publish_pch_available(&self) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard.connected_peer.as_ref().map(|p| p.session_id) == Some(self.session_id)
        {
            guard.pch_available = self.pch_available();
        }
    }

    fn clear_connected_status(&self) {
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard.connected_peer.as_ref().map(|p| p.session_id) == Some(self.session_id)
        {
            guard.connected_peer = None;
        }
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

    /// Tell the VR hub the headset model (controller pose offsets follow it) and turn off what
    /// this headset cannot do.
    fn sync_controller_model(&mut self) {
        if let Some(d) = &self.hmd_device_info {
            self.vr_hub.set_hmd_device_name(&d.device_name);
        }
        self.restrict_features();
    }

    /// Warn about VR settings the headset's official client does not offer.
    fn log_unofficial_settings(&self) {
        if !self.app_connected || self.cfg.dpvr_mode {
            return;
        }
        for (msg, _) in unofficial_settings(
            self.protocol(),
            (self.cfg.vr_width, self.cfg.vr_height),
            self.cfg.vr_fps,
            self.cfg.codec,
            self.cfg.vr_bitrate_kbps,
        ) {
            warn!("{msg}");
            push_runtime_log(&self.status, format!("⚠ {msg}"));
        }
    }

    fn hmd_model(&self) -> HeadsetModel {
        self.hmd_device_info
            .as_ref()
            .map(|d| HeadsetModel::from_device_name(&d.device_name))
            .unwrap_or_default()
    }

    fn features(&self) -> Features {
        Features::of(self.hmd_model(), self.protocol())
    }

    fn connect10(&self) -> bool {
        self.protocol() == PeerProtocol::Connect10
    }

    /// Switch off, on this session's copy of the settings (never the saved ones), what the
    /// headset lacks or PICO Connect 10.6 does not carry (see [`Features::of`]).
    fn restrict_features(&mut self) {
        let f = self.features();
        let c = &mut self.cfg;
        c.desktop_clipboard &= f.clipboard;
        c.pch_enabled &= f.pch;
        c.pch_edge_capture &= f.pch;
        // Not one-way: the headset may only be recognised later.
        c.dpvr_mode = self.dpvr_wanted && f.dpvr;
        c.bit_depth_10 &= f.ten_bit;
        c.stream_live_gaze &= f.live_gaze;
        c.enable_eye_tracking &= f.eye_tracking;
        c.enable_face_tracking &= f.face_tracking;
        c.enable_body_tracking &= f.body_tracking;
        if !f.av1 && c.codec == VideoCodecType::KAv1 {
            c.codec = VideoCodecType::KH265;
        }
        self.publish_pch_available();
    }

    /// Codec settings as sent to the headset: the 10.6 descriptor has no `gop` / `bit_depth`.
    fn wire_codec_config(&self, mut codec: VideoCodecConfig) -> VideoCodecConfig {
        if self.connect10() {
            codec.gop = 0;
            codec.bit_depth = VideoBitDepth::K8Bit as i32;
        }
        codec
    }

    /// A GUI config push as 10.6 can take it: no DP mode, 8-bit, no PCH or clipboard.
    fn restrict_config_json(&self, contents: String) -> String {
        let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&contents) else {
            return contents;
        };
        if !self.connect10() {
            // An older queued picture-settings broadcast cannot re-enable sharing.
            if let Some(flag) = json.pointer_mut("/desktop/clipboard") {
                *flag = self
                    .clipboard_rx
                    .as_ref()
                    .map_or(self.cfg.desktop_clipboard, |rx| *rx.borrow())
                    .into();
                return json.to_string();
            }
            return contents;
        }
        let mut set = |section: &str, key: &str, v: serde_json::Value| {
            if let Some(o) = json.get_mut(section).and_then(|v| v.as_object_mut()) {
                o.insert(key.into(), v);
            }
        };
        set("game", "dpMode", 0.into());
        set("game", "bitDepth", 8.into());
        set("connect", "autoKmReverseControl", false.into());
        set("desktop", "clipboard", false.into());
        json.to_string()
    }

    fn connection_type(&self) -> ConnectionType {
        if self.sender.is_usb() {
            ConnectionType::KConnectionUsb
        } else {
            ConnectionType::KConnectionTcp
        }
    }

    /// Run the session event loop until the peer disconnects.
    /// If `initiate_handshake` is true (e.g. outbound TCP connection), proactively sends
    /// `ConnectPeerServiceReq` on channel 0.
    ///
    /// Returns the protocol used if the headset answered the handshake (`ConnectPeerService`),
    /// which the runtime uses to decide whether the next dial to this headset skips `PRC1`.
    pub async fn run(
        mut self,
        mut rx: mpsc::Receiver<TransportPacket>,
        initiate_handshake: bool,
    ) -> Option<PeerProtocol> {
        info!(peer = %self.sender.peer_addr(), initiate = initiate_handshake, rpc_first = self.rpc_first_dial, "starting PICO peer session");

        let rpc_first = self.rpc_first_dial;
        // The peer may request our config before providing its device info.
        self.cfg.desktop_clipboard &= !self.connect10();
        if rpc_first && initiate_handshake {
            // 10.6.6 can dispatch cmd 101 before HandleServiceDetected registers the
            // TCP connection. Allow registration, then bound the switch negotiation.
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        if initiate_handshake && let Err(e) = self.send_connect_peer_service_req().await {
            warn!("failed sending initial ConnectPeerServiceReq: {e}");
            return None;
        }

        let now = tokio::time::Instant::now();
        let switch_deadline = now + Duration::from_secs(8);
        // A headset on the other protocol may neither answer nor hang up. Give up after 8 s
        // so the runtime can redial it the other way.
        let mut waiting_for_switch = initiate_handshake && !self.sender.is_usb();
        let mut keepalive_tick =
            tokio::time::interval_at(now + Duration::from_secs(5), Duration::from_secs(5));
        let mut usb_retry_tick =
            tokio::time::interval_at(now + Duration::from_millis(400), Duration::from_millis(800));
        let mut clocksync_tick =
            tokio::time::interval_at(now + Duration::from_secs(3), Duration::from_secs(3));
        let mut joystick_scroll_tick = tokio::time::interval(Duration::from_millis(16));
        let mut panel_tick = tokio::time::interval(panel::PERIOD);
        panel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut dpvr_tick = tokio::time::interval(Duration::from_millis(100));
        dpvr_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut shared_monitors = self.vdisp_mgr.subscribe_shared();
        joystick_scroll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut clock_seq: u32 = 1;

        let mut haptic_rx = self.haptic_rx.take();
        let mut tracking_cmd_rx = self.tracking_cmd_rx.take();
        let mut pch_input_rx = self.pch_input_rx.take();
        let mut stop_rx = self.stop_rx.take();
        let mut transport_resync_rx = self.sender.subscribe_resync();
        let mut clipboard_tick = tokio::time::interval(Duration::from_millis(100));
        clipboard_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            if self.clipboard.is_some() && !self.clipboard_connected() {
                self.clipboard = None;
            }
            tokio::select! {
                change = async { self.clipboard_rx.as_mut().unwrap().changed().await }, if self.clipboard_rx.is_some() => {
                    // Even off -> on coalesced by watch is a new authorization epoch.
                    self.clipboard = None;
                    self.cfg.desktop_clipboard = change.is_ok() && !self.connect10()
                        && *self.clipboard_rx.as_mut().unwrap().borrow_and_update();
                    if change.is_err() { self.clipboard_rx = None; }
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
                        info!(peer = %self.sender.peer_addr(), "stopping peer session on shutdown");
                        break;
                    }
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
                            for role in self.channel_roles.values() {
                                if let ChannelRole::VideoKeyframeFeedback { keyframe_tx } = role {
                                    let _ = keyframe_tx.try_send(());
                                    triggered += 1;
                                }
                            }
                            if triggered > 0 {
                                info!(
                                    peer = %self.sender.peer_addr(),
                                    streams = triggered,
                                    "triggered IDR keyframe resync after TCP congestion purge or reconnect"
                                );
                            }
                        }
                        Err(_) => {
                            transport_resync_rx = None;
                        }
                    }
                }
                pkt = rx.recv() => {
                    match pkt {
                        Some(p) => {
                            if let Err(e) = self.handle_packet(p).await {
                                warn!(peer = %self.sender.peer_addr(), "packet handling error: {e}");
                            }
                        }
                        None => {
                            info!(peer = %self.sender.peer_addr(), "peer session disconnected");
                            push_runtime_log(
                                &self.status,
                                format!("HMD disconnected ({})", self.sender.peer_addr()),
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
                            let _ = self.send_haptic_event(&ev).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            trace!(skipped = n, "haptic broadcast lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            haptic_rx = None;
                        }
                    }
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
                            // A live settings change must not switch a missing feature back on.
                            self.restrict_features();
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            debug!(skipped = n, "tracking control command broadcast lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            tracking_cmd_rx = None;
                        }
                    }
                }
                pinp = async {
                    if let Some(rx) = pch_input_rx.as_mut() {
                        rx.recv().await
                    } else {
                        std::future::pending::<Result<InputDeviceEvent, broadcast::error::RecvError>>().await
                    }
                } => {
                    match pinp {
                        Ok(ev) => {
                            if self.app_connected && self.pch_requested_by_pc && self.pending_pch_activation.is_none() {
                                let _ = self.send_switch_notify(event_types::INPUT_DEVICE_EVENT, &ev).await;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            trace!(skipped = n, "PCH input broadcast lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            pch_input_rx = None;
                        }
                    }
                }
                _ = tokio::time::sleep_until(switch_deadline), if waiting_for_switch => {
                    waiting_for_switch = false;
                    if self.remote_switch_channel.is_none() && !self.app_connected {
                        warn!(peer = %self.sender.peer_addr(), "Wi-Fi switch negotiation timed out, allowing rediscovery");
                        break;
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
                    debug!(peer = %self.sender.peer_addr(), "retrying ConnectPeerServiceReq on USB CSP link");
                    if self.send_connect_peer_service_req().await.is_err() {
                        break;
                    }
                }
                _ = panel_tick.tick() => {
                    if let Err(e) = self.publish_stream_statistics() {
                        debug!(err = %e, "stream statistics update failed");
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
                _ = keepalive_tick.tick() => {
                    if self.peer_connected {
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
                }
                Ok(()) = shared_monitors.changed() => {
                    // The user (re)chose the monitors to share: update the headset's list.
                    if self.peer_connected && !self.displays.is_empty() {
                        info!(shared = ?self.vdisp_mgr.shared_physical(), "shared monitors changed: updating the headset's display list");
                        if let Err(e) = self.publish_display_layout().await {
                            warn!("UpdateDisplayLayoutEvent: {e}");
                        }
                    }
                }
                _ = joystick_scroll_tick.tick(),
                    if (self.input.joystick_scroll_active() || self.input.pointer_release_pending())
                        && self.accepts_desktop_controller() =>
                {
                    self.input.tick_click_release();
                    self.input.tick_joystick_scroll();
                }
                // Connect 10.6.6 reports unknown cmd_id 3002. Keep responding to inbound sync.
                _ = clocksync_tick.tick(), if self.protocol() == PeerProtocol::Modern => {
                    if self.peer_connected {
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
        }

        self.closing = true;
        self.clipboard = None;
        self.release_pch_on_disconnect();
        self.stop_desktop_streaming();
        self.stop_vr_streaming();
        self.stop_audio_streams();
        self.restore_dp_output().await;
        // A quick reconnect can start the next session before this one finishes closing; its
        // encoder, inputs and battery readings are not ours to clear then.
        if self.vr_hub.release(self.session_id) {
            self.vr_hub.set_stream_encoder(0, 0);
            self.vr_hub.reset_tracking_inputs();
            self.vr_hub.reset_device_batteries();
        }
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
            && guard.connected_peer.as_ref().map(|p| p.session_id) == Some(self.session_id)
        {
            guard.connected_peer = None;
        }
        self.peer_connected.then(|| self.protocol())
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
                "dp-no-release flag present: leaving PICO DP output to KDE during DP-VR (test mode)"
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
                        info!(outputs = ?changed, "released PICO DP output from KDE desktop for DP-VR lease");
                        push_runtime_log(
                            &status,
                            format!(
                                "DP-VR: disabled {} in KDE so SteamVR can lease it",
                                changed.join(", ")
                            ),
                        );
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => debug!("PICO DP output release check failed: {e}"),
                    Err(e) => warn!("release PICO DP output task failed: {e}"),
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
                info!(outputs = ?changed, "restored PICO DP output to KDE desktop");
            }
            Ok(Err(e)) => warn!("failed to restore PICO DP output: {e}"),
            Err(e) => warn!("restore PICO DP output task failed: {e}"),
        }
    }

    async fn dpvr_step(&mut self) {
        let Some(sw) = self.dpvr_switch.as_mut() else {
            return;
        };
        let report = self.vr_hub.dp_driver_status();
        let manual = self.vr_hub.take_dp_reconnect_request();
        if manual {
            info!(?report, "DP reconnect requested from the GUI");
        }
        match sw.step(Instant::now(), report, manual) {
            DpvrAction::None => {}
            DpvrAction::Announce => {
                info!(?report, "PC DP output ready; switching the HMD to DP-VR");
                self.dp_announced = false;
                self.announce_dp_mode(true).await;
                self.resend_dpvr_session_param().await;
            }
            DpvrAction::RelinkAndAnnounce => {
                info!(
                    ?report,
                    "PC DP output ready; restarting it and switching the HMD to DP-VR"
                );
                self.vr_hub.request_dp_relink();
                self.dp_announced = false;
                self.announce_dp_mode(true).await;
                self.resend_dpvr_session_param().await;
            }
            DpvrAction::Withdraw => {
                warn!(
                    ?report,
                    "DP connector still lacks the DP-VR mode; re-announcing the DP mode to the HMD"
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
                    "restarting the DP output so the HMD sees a fresh link start"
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
            config_json_string: self.cfg.connection_config_json(announce),
        };
        match self
            .send_switch_notify(event_types::UPDATE_DEVICE_STATE, &ev)
            .await
        {
            Ok(()) => info!(
                dp_mode = if announce {
                    self.cfg.effective_dp_mode()
                } else {
                    0
                },
                "announced DP mode to HMD via UpdateDeviceStateEvent"
            ),
            Err(e) => warn!("failed sending UpdateDeviceStateEvent (DP mode): {e}"),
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
        info!(
            attempt = self.dpvr_param_retries,
            "re-sending DP-VR SetStreamingSessionParamRequest"
        );
        if let Err(e) = self
            .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
            .await
        {
            warn!("failed re-sending DP-VR SetStreamingSessionParamRequest: {e}");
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
        if let Some(tx) = &self.tracking_cmd_tx {
            let _ = tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos: None });
        }
        let was_active = self.pch_requested_by_pc;
        self.pch_requested_by_pc = false;
        self.pch_activated_at = None;
        self.cancel_pending_pch_activation();
        self.pch_left_pc_window = false;
        if let Some(st) = &self.status
            && let Ok(mut guard) = st.write()
        {
            guard.pch_active = false;
        }
        if was_active {
            let req_ev = PchRequestEvent {
                cursor_screen_object_id: self.primary_pch_display().unwrap_or(1),
                mouse_position_x: 0.5,
                mouse_position_y: 0.5,
                active: false,
            };
            let _ = self
                .send_switch_notify(event_types::PCH_REQUEST, &req_ev)
                .await;
        }
        info!(
            was_active,
            "forced PCH cursor release back to Linux desktop"
        );
    }

    fn release_pch_on_disconnect(&mut self) {
        self.input.release_buttons();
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
            warn!(?e, "failed to release headset input device after PCH");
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
            if self.connect10()
                || !self.cfg.pch_enabled
                || self.portal_dialog_active()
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
            guard.pch_active = false;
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
            guard.pch_active = false;
        }

        // Map `(display_id, norm_x, norm_y)` back to Wayland logical `(x, y)` inset by 24px
        // from all outer monitor edges so releasing InputCapture doesn't bounce back into a 1px barrier.
        let cursor_pos = self
            .displays
            .iter()
            .find(|d| d.display_id == display_id)
            .and_then(|d| {
                let mut rects = detect_logical_rects();
                fill_missing_display_rects(&mut rects, &self.displays);
                rects.get(&d.display_name).map(|lr| {
                    let raw_x = lr.x as f64 + (norm_x.clamp(0.0, 1.0) as f64) * (lr.width as f64);
                    let raw_y = lr.y as f64 + (norm_y.clamp(0.0, 1.0) as f64) * (lr.height as f64);
                    let inset_x = (24.0_f64).min((lr.width as f64) * 0.25);
                    let inset_y = (24.0_f64).min((lr.height as f64) * 0.25);
                    let tx = raw_x.clamp(lr.x as f64 + inset_x, (lr.x + lr.width) as f64 - inset_x);
                    let ty =
                        raw_y.clamp(lr.y as f64 + inset_y, (lr.y + lr.height) as f64 - inset_y);
                    (tx, ty)
                })
            });

        info!(
            display_id,
            norm_x,
            norm_y,
            ?cursor_pos,
            "HMD cursor re-entered PC window -> returning cursor focus to Linux desktop"
        );
        if let Some(tx) = &self.tracking_cmd_tx {
            let _ = tx.send(TrackingControlCmd::ReleasePchCapture { cursor_pos });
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

    fn portal_dialog_active(&self) -> bool {
        self.status
            .as_ref()
            .and_then(|status| status.read().ok())
            .is_some_and(|status| status.portal_dialog_active())
    }

    async fn apply_tracking_cmd(&mut self, cmd: TrackingControlCmd) -> anyhow::Result<()> {
        match cmd {
            TrackingControlCmd::SetFaceTracking { enable, mode } => {
                self.cfg.enable_face_tracking = enable;
                self.cfg.face_tracking_mode = mode;
                self.send_face_tracking_state(enable, mode).await?;
            }
            TrackingControlCmd::SetEyeTracking { enable } => {
                self.cfg.enable_eye_tracking = enable;
                self.send_eye_tracking_state(enable).await?;
            }
            TrackingControlCmd::SetHandTracking { enable } => {
                self.cfg.enable_hand_tracking = enable;
                if !enable {
                    self.vr_hub.set_hand_tracking_active(false);
                }
                self.send_hand_tracking_state(enable).await?;
            }
            TrackingControlCmd::SetBodyTracking { enable } => {
                self.cfg.enable_body_tracking = enable;
                if !enable {
                    self.vr_hub.set_body_tracking_active(false);
                }
                self.send_body_tracking_state(enable).await?;
            }
            TrackingControlCmd::PushConfigJson(contents) => {
                let contents = self.restrict_config_json(contents);
                let ev = ChangeConfigEvent { contents };
                self.send_switch_notify(event_types::CHANGE_CONFIG, &ev)
                    .await?;
                info!("pushed live ChangeConfigEvent to HMD");
            }
            TrackingControlCmd::SetHalfFrameRate(flag) => {
                self.cfg.asw_enabled = flag;
                if !self.cfg.dpvr_mode {
                    let ev = ChangeHalfFrameRateFlagEvent {
                        half_frame_rate_flag: flag,
                    };
                    self.send_switch_notify(event_types::CHANGE_HALF_FRAME_RATE_FLAG, &ev)
                        .await?;
                    info!(
                        asw = flag,
                        "sent ChangeHalfFrameRateFlagEvent (SSW/ASW) to HMD"
                    );
                }
            }
            TrackingControlCmd::SetPchEnabled(enable) => {
                self.cfg.pch_enabled = enable;
                let ev = PchEnableEvent { enable };
                self.send_switch_notify(event_types::PCH_ENABLE, &ev)
                    .await?;
                info!(
                    enable,
                    "sent PCHEnableEvent (mouse/keyboard sharing) to HMD"
                );
            }
            TrackingControlCmd::SetPchActive { active, .. } => {
                let main_display_id = self.primary_pch_display();
                let request = PchRequestEvent {
                    cursor_screen_object_id: main_display_id.unwrap_or(1),
                    mouse_position_x: 1.0,
                    mouse_position_y: 0.5,
                    active,
                };
                let visible = self.pch_display_is_visible(request.cursor_screen_object_id);
                self.request_pch_handover(request, visible).await?;
            }
            TrackingControlCmd::SetPchRequest {
                active,
                display_id,
                pos_x,
                pos_y,
            } => {
                let visible = self.pch_display_is_visible(display_id);
                let request = PchRequestEvent {
                    cursor_screen_object_id: if visible {
                        display_id
                    } else {
                        self.primary_pch_display().unwrap_or(1)
                    },
                    mouse_position_x: if visible { pos_x } else { 0.5 },
                    mouse_position_y: if visible { pos_y } else { 0.5 },
                    active,
                };
                self.request_pch_handover(request, visible).await?;
            }
            TrackingControlCmd::ReleasePchCapture { .. } => {
                if self.pch_requested_by_pc && self.portal_dialog_active() {
                    self.force_release_pch_to_pc().await;
                }
            }
            TrackingControlCmd::SendPchInput(ev) => {
                self.send_switch_notify(event_types::INPUT_DEVICE_EVENT, &ev)
                    .await?;
            }
            TrackingControlCmd::UpdateDisplayLayout(displays) => {
                let prev_visible = self.displays_for_hmd(&self.displays);
                self.displays = displays.clone();
                if self.cfg.sync_layout_to_os {
                    match apply_os_display_layout_async(displays.clone()).await {
                        Ok(msg) => push_runtime_log(&self.status, msg),
                        Err(e) => warn!("apply_os_display_layout_async failed: {e}"),
                    }
                }
                self.sync_displays_to_runtime();
                let new_visible = self.displays_for_hmd(&self.displays);
                let removed_ids: Vec<String> = prev_visible
                    .iter()
                    .filter(|old| !new_visible.iter().any(|cur| cur.display_id == old.display_id))
                    .map(|old| old.display_id.clone())
                    .collect();
                if !removed_ids.is_empty() {
                    self.stop_desktop_video_only(Some(&removed_ids));
                    for old in prev_visible
                        .iter()
                        .filter(|old| removed_ids.contains(&old.display_id))
                    {
                        let ev = UpdateDisplayEvent {
                            add_flag: false,
                            display_info: Some(old.clone()),
                        };
                        self.send_switch_notify(event_types::UPDATE_DISPLAY, &ev)
                            .await?;
                    }
                }
                for cur in &new_visible {
                    if !prev_visible.iter().any(|old| old.display_id == cur.display_id) {
                        let ev = UpdateDisplayEvent {
                            add_flag: true,
                            display_info: Some(cur.clone()),
                        };
                        self.send_switch_notify(event_types::UPDATE_DISPLAY, &ev)
                            .await?;
                    }
                }
                self.publish_display_layout().await?;
            }
            TrackingControlCmd::SetTouchInput(enable) => {
                self.cfg.desktop_touch = enable;
                self.input.set_touch_mode(enable);
            }
            TrackingControlCmd::SetSyncLayoutToOs(enable) => {
                self.cfg.sync_layout_to_os = enable;
                info!(enable, "updated sync_layout_to_os");
            }
            TrackingControlCmd::SetAudioRouting {
                keep_pc_output,
                keep_pc_mic,
            } => {
                self.cfg.audio_keep_pc_output = keep_pc_output;
                self.cfg.audio_keep_pc_mic = keep_pc_mic;
                info!(
                    keep_pc_output,
                    keep_pc_mic, "updated audio routing (next stream start)"
                );
            }
            TrackingControlCmd::SteamVrDriverStateChanged(connected) => {
                if !connected && self.active_vr.is_some() {
                    // SteamVR quit, not the headset: its audio streams are still open, and a
                    // restarted SteamVR reuses them, so the audio keeps running.
                    self.stop_vr_streaming_keep_audio(true);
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
                    info!(connected, ?state, "pushed UpdateSteamVRStateEvent to HMD");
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
                self.dpvr_wanted = dpvr_mode;
                self.cfg.dpvr_mode = dpvr_mode && self.features().dpvr;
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
                self.log_unofficial_settings();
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
                        config_json_string: self.cfg.connection_config_json(self.dp_announced),
                    };
                    if let Err(e) = self
                        .send_switch_notify(event_types::UPDATE_DEVICE_STATE, &ev)
                        .await
                    {
                        warn!("failed sending UpdateDeviceStateEvent after config change: {e}");
                    }
                }
                info!(
                    dpvr = self.cfg.dpvr_mode,
                    dp_mode = self.cfg.effective_dp_mode(),
                    w = self.vr_driver_width,
                    h = self.vr_driver_height,
                    fps = self.vr_driver_fps,
                    deferred = self.vr_config_dirty,
                    "updated live VR/DP-VR session config"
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
        let enable = enable && self.features().face_tracking;
        let ev = ChangeFaceTrackingStateEvent {
            enable_flag: enable,
            facial_simulation_mode: if enable { mode as i32 } else { 0 },
        };
        // Verified against HMD `SwitchPicoConnectDevice::ProcessPeerChangeFaceTrackingStateEvent`:
        // state toggle events MUST be sent on the PICO Connect Switch channel (not VR EventStream).
        self.send_switch_notify(event_types::CHANGE_FACE_TRACKING_STATE, &ev)
            .await?;
        info!(
            enable,
            mode = ?mode,
            wire_mode = ev.facial_simulation_mode,
            "sent ChangeFaceTrackingStateEvent on Switch channel"
        );
        Ok(())
    }

    async fn send_eye_tracking_state(&mut self, enable: bool) -> anyhow::Result<()> {
        let enable = enable && self.features().eye_tracking;
        let ev = ChangeEyeTrackingStateEvent {
            enable_flag: enable,
        };
        // Verified against HMD `SwitchPicoConnectDevice::ProcessPeerChangeEyeTrackingStateEvent`.
        self.send_switch_notify(event_types::CHANGE_EYE_TRACKING_STATE, &ev)
            .await?;
        info!(enable, "sent ChangeEyeTrackingStateEvent on Switch channel");
        Ok(())
    }

    async fn send_hand_tracking_state(&mut self, enable: bool) -> anyhow::Result<()> {
        let ev = ChangeHandTrackingStateEvent {
            enable_flag: enable,
        };
        // Verified against HMD `SwitchPicoConnectDevice::ProcessPeerChangeHandTrackingStateEvent`.
        self.send_switch_notify(event_types::CHANGE_HAND_TRACKING_STATE, &ev)
            .await?;
        info!(
            enable,
            "sent ChangeHandTrackingStateEvent on Switch channel"
        );
        Ok(())
    }

    async fn send_body_tracking_state(&mut self, enable: bool) -> anyhow::Result<()> {
        let enable = enable && self.features().body_tracking;
        let ev = ChangeBodyTrackingStateEvent {
            enable_flag: enable,
            // OpenXR `XR_BD_body_tracking` joint set numbering: 1 = full body joints (the
            // headset's own value for its 24-joint skeleton; we map 8 trackers off it).
            body_joint_set: 1,
            // No measured skeleton: let the headset use its own bone lengths.
            bone_length: None,
            alg_mode: 0,
        };
        self.send_switch_notify(event_types::CHANGE_BODY_TRACKING_STATE, &ev)
            .await?;
        info!(
            enable,
            "sent ChangeBodyTrackingStateEvent on Switch channel"
        );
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
        info!(channel = ch, "allocated local PICOConnect switch channel");
        Ok(ch)
    }

    async fn tx_switch_channel(&mut self) -> anyhow::Result<u8> {
        if let Some(ch) = self.remote_switch_channel {
            return Ok(ch);
        }
        self.ensure_switch_channel_allocated().await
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
        info!(
            channel = remote_ch,
            "sent ResetConnectPermissionEvent (Init Connect Permission) on PICOConnect switch channel"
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
                info!(
                    switch_type = %ev.switch_type,
                    channel = ev.channel_id,
                    "HMD allocated remote switch channel"
                );
                let is_pico_connect = ev
                    .switch_type
                    .eq_ignore_ascii_case(event_types::SWITCH_TYPE_PICO_CONNECT)
                    || ev.switch_type.eq_ignore_ascii_case("pico_connect");
                if is_pico_connect && ev.channel_id > 0 && ev.channel_id < 254 {
                    self.remote_switch_channel = Some(ev.channel_id as u8);
                    return Ok(true);
                }
            }
            event_types::RELEASE_SWITCH_CHANNEL => {
                let ev = ReleaseSwitchChannelEvent::decode(em.contents.as_slice())?;
                info!(
                    switch_type = %ev.switch_type,
                    channel = ev.channel_id,
                    "HMD released remote switch channel"
                );
                if ev.channel_id > 0 && ev.channel_id < 254 {
                    let ch = ev.channel_id as u8;
                    if self.remote_switch_channel == Some(ch) {
                        self.remote_switch_channel = None;
                    }
                }
            }
            other => debug!(event_type = %other, "unhandled Channel 0 service event"),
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
        // PICO Connect 10.6 has no mouse/keyboard sharing (PCH): drop its events.
        if self.connect10()
            && matches!(
                event_type,
                event_types::PCH_ENABLE
                    | event_types::PCH_ACTIVE
                    | event_types::PCH_REQUEST
                    | event_types::PCH_WINDOW_MAP
                    | event_types::MOUSE_CURSOR_STYLE
                    | event_types::INPUT_DEVICE_EVENT
            )
        {
            return Ok(());
        }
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
                    "ignoring packet on unmapped channel"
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
                        info!(
                            hmd = ?c.device_info.as_ref().map(|d| &d.device_name),
                            os = ?c.device_info.as_ref().map(|d| &d.device_os_type),
                            device_version = ?c.device_info.as_ref().map(|d| &d.device_version),
                            service_version = ?c.service_info.as_ref().map(|s| &s.service_version),
                            conn_id = %c.connection_id,
                            is_other_pc,
                            "Peer ConnectPeerServiceReq"
                        );
                        if is_other_pc {
                            debug!(peer = %self.sender.peer_addr(), "ignoring ConnectPeerServiceReq from another PC host");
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
                        info!(device_name = %c.device_name, "HMD CompatibleConnectPeerServiceReq");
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
                        info!(reason = d.reason_code, "HMD DisconnectPeerServiceReq");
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
                                "KeepAliveReq on USB before ConnectPeerServiceResp"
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
                            trace!(ts = ka.timestamp, "KeepAliveReq");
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
                                warn!("failed sending ResetConnectPermissionEvent: {e}");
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
                        debug!(cmd_id = other, "unhandled Channel 0 request");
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
                            "ignoring ConnectPeerServiceResp from another PC host"
                        );
                        return Ok(());
                    }
                    info!(
                        hmd = ?c.device_info.as_ref().map(|d| &d.device_name),
                        device_version = ?c.device_info.as_ref().map(|d| &d.device_version),
                        service_version = ?c.service_info.as_ref().map(|s| &s.service_version),
                        "ConnectPeerServiceResp accepted (standby discovery link ready)"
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
                    info!(protocol = ?self.protocol(), rpc_first = self.rpc_first_dial, "PICO Connect protocol for this headset");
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
                    self.vr_hub.update_clock_offset(offset);
                    trace!(seq = cs.sequence, offset_us = offset, "ClockSync updated");
                }
            }
            RpcMessage::Notify { cmd_id, body } => match cmd_id {
                streaming_cmd::PROCESS_SERVICE_NOTIFY => {
                    let em = EventMessage::decode(body.as_ref())?;
                    if self.handle_channel0_service_event(&em)? {
                        let _ = self.ensure_switch_channel_allocated().await;
                        if let Err(e) = self.send_reset_connect_permission().await {
                            warn!("failed sending ResetConnectPermissionEvent: {e}");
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
                _ => trace!(cmd_id, "ignored Channel 0 notify"),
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
                "received raw EventMessage on PICOConnect switch channel"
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
                    "switch RPC response"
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
        match etype {
            // ======================== HANDSHAKE & PERMISSION ========================
            event_types::APPLY_CONNECT_PERMISSION_REQ => {
                let req = ApplyConnectPermissionRequest::decode(em.contents.as_slice())?;
                info!(
                    hmd = ?req.device_info.as_ref().map(|d| &d.device_name),
                    "ApplyConnectPermissionRequest -> auto-approved"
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
                let app_info = self
                    .cfg
                    .peer_app_info(self.protocol(), self.hmd_service_version.as_deref());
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
                    config_json_string: self.cfg.connection_config_json(self.dp_announced),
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
                    hmd_app_version = ?req.app_info.as_ref().map(|a| &a.app_version_name),
                    protocol = ?self.protocol(),
                    local_addr = %req.local_address,
                    "ConnectToExternalDeviceRequest -> connected!"
                );
                if req.hmd_device_info.is_some() {
                    self.hmd_device_info = req.hmd_device_info;
                    self.sync_controller_model();
                }
                self.app_connected = true;
                // The server starts with the saved DP-VR setting; turn it off for a headset
                // without it, unless another one is still using it.
                let vr_in_use = self.status.as_ref().is_some_and(|st| {
                    st.read()
                        .is_ok_and(|g| g.connected_peer.as_ref().is_some_and(|p| p.vr_streaming))
                });
                self.update_connected_status();
                if self.dpvr_wanted && !self.features().dpvr && self.active_vr.is_none() {
                    (self.vr_driver_width, self.vr_driver_height) =
                        self.cfg.effective_vr_resolution();
                    self.vr_driver_fps = self.cfg.effective_vr_fps();
                    if !vr_in_use {
                        self.apply_cfg_to_vr_driver();
                    }
                }
                self.log_unofficial_settings();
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
                    config_json_str: self.cfg.connection_config_json(self.dp_announced),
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
                info!(reason = ?req.reason, "DisconnectFromPeerDeviceRequest");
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
                let mut displays = if cached.is_empty() {
                    detect.await.unwrap_or_default()
                } else {
                    match tokio::time::timeout(Duration::from_secs(1), detect).await {
                        Ok(Ok(d)) if !d.is_empty() => d,
                        Ok(_) => cached,
                        Err(_) => {
                            warn!(
                                cached = cached.len(),
                                "display detection still blocked after 1s (KWin busy with DP hotplug?), answering with cached displays"
                            );
                            cached
                        }
                    }
                };
                self.vdisp_mgr.merge_virtual_displays(&mut displays).await;
                self.displays = displays;
                self.sync_displays_to_runtime();
                info!(
                    count = self.displays.len(),
                    displays = ?self.displays.iter().map(|d| (
                        &d.display_id,
                        &d.display_name,
                        d.main_display,
                        (d.origin_x, d.origin_y),
                        d.current_resolution.as_ref().map(|r| (r.width, r.height, r.scale))
                    )).collect::<Vec<_>>(),
                    "StartDisplayDetectRequest"
                );
                let (detect_displays, nudged_anchor) = prepare_initial_hmd_displays(
                    self.hmd_model(),
                    self.displays_for_hmd(&self.displays),
                );
                self.pending_anchor_layout_refresh = nudged_anchor;
                let resp = StartDisplayDetectResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    display_infos: detect_displays,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::START_DISPLAY_DETECT_RESP,
                    &resp,
                )
                .await?;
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
                let fps_cap = self.cfg.desktop_fps.clamp(15, 240);
                let fps = if req.frame_rate > 0 {
                    (req.frame_rate as u32).min(fps_cap)
                } else {
                    fps_cap
                }
                .max(15);
                // Opening a KDE ScreenCast portal dialog requires desktop pointer interaction:
                // unconditionally release PCH capture first and suppress re-capture until closed.
                let _portal_guard = PortalDialogGuard::new(self.status.clone());
                self.force_release_pch_to_pc().await;
                let resp = match self.vdisp_mgr.create_virtual_display(1920, 1080, fps).await {
                    Ok((vdisp, _node_id)) => {
                        let new_id = vdisp.display_id.clone();
                        let detect = tokio::task::spawn_blocking(detect_displays);
                        let mut displays =
                            match tokio::time::timeout(Duration::from_secs(1), detect).await {
                                Ok(Ok(d)) if !d.is_empty() => d,
                                _ => self
                                    .displays
                                    .iter()
                                    .filter(|d| {
                                        d.display_type != DisplayType::KDisplayTypePicoVirtual as i32
                                    })
                                    .cloned()
                                    .collect(),
                            };
                        self.vdisp_mgr.merge_virtual_displays(&mut displays).await;
                        self.displays = displays;
                        self.sync_displays_to_runtime();
                        let vdisp = self
                            .displays_for_hmd(&self.displays)
                            .into_iter()
                            .find(|d| d.display_id == new_id)
                            .unwrap_or(vdisp);
                        push_runtime_log(
                            &self.status,
                            format!("Created virtual display: {}", vdisp.display_name),
                        );
                        AddVirtualDisplayResponse {
                            request_id: req.request_id,
                            result: ok_result(),
                            display_info: Some(vdisp),
                        }
                    }
                    Err(e) => {
                        warn!("AddVirtualDisplayRequest rejected or failed: {e}");
                        push_runtime_log(
                            &self.status,
                            format!("Virtual display creation cancelled/failed: {e}"),
                        );
                        AddVirtualDisplayResponse {
                            request_id: req.request_id,
                            result: err_result(
                                -1,
                                format!("Virtual display creation cancelled or failed: {e}"),
                            ),
                            display_info: None,
                        }
                    }
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::ADD_VIRTUAL_DISPLAY_RESP,
                    &resp,
                )
                .await?;
                if resp.display_info.is_some() {
                    self.publish_display_layout().await?;
                }
            }
            event_types::CLOSE_DISPLAY_REQ => {
                let req = CloseDisplayRequest::decode(em.contents.as_slice())?;
                let mut closed = Vec::new();
                for did in &req.display_id {
                    if self.vdisp_mgr.close_virtual_display(did).await {
                        self.stop_desktop_video_only(Some(std::slice::from_ref(did)));
                        if let Some(pos) = self.displays.iter().position(|d| d.display_id == *did) {
                            closed.push(self.displays.remove(pos));
                        }
                        push_runtime_log(&self.status, format!("Closed virtual display: {did}"));
                    }
                }
                if !closed.is_empty() {
                    let detect = tokio::task::spawn_blocking(detect_displays);
                    if let Ok(Ok(mut displays)) =
                        tokio::time::timeout(Duration::from_secs(1), detect).await
                        && !displays.is_empty()
                    {
                        self.vdisp_mgr.merge_virtual_displays(&mut displays).await;
                        self.displays = displays;
                    }
                    self.sync_displays_to_runtime();
                }
                let resp = CloseDisplayResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    display_id: req.display_id,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::CLOSE_DISPLAY_RESP,
                    &resp,
                )
                .await?;
                // Notify the headset to remove each closed virtual display from its repository;
                // without UpdateDisplayEvent(add_flag=false), Space Pro keeps closed virtual
                // displays around as zombies and misplaces subsequent virtual displays.
                for removed in &closed {
                    let ev = UpdateDisplayEvent {
                        add_flag: false,
                        display_info: Some(removed.clone()),
                    };
                    self.send_switch_notify(event_types::UPDATE_DISPLAY, &ev)
                        .await?;
                }
                if !closed.is_empty() {
                    self.publish_display_layout().await?;
                }
            }
            event_types::SET_DISPLAY_RESOLUTION_REQ => {
                let req = SetDisplayResolutionRequest::decode(em.contents.as_slice())?;
                let resp = SetDisplayResolutionResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    display_id: req.display_id,
                    resolution: req.resolution,
                };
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
                    "StartDisplayStreamingRequest"
                );
                let applied = self.start_desktop_streaming(&req.streaming_params).await?;
                let resp = StartDisplayStreamingResponse {
                    request_id: req.request_id,
                    result: ok_result(),
                    streaming_params: applied,
                };
                self.reply_event(
                    reply_req_id,
                    channel,
                    event_types::START_DISPLAY_STREAMING_RESP,
                    &resp,
                )
                .await?;
                if let Some(anchor_id) = self.pending_anchor_layout_refresh.as_deref()
                    && req
                        .streaming_params
                        .iter()
                        .any(|p| p.display_id == anchor_id)
                {
                    let anchor_id = self
                        .pending_anchor_layout_refresh
                        .take()
                        .unwrap_or_default();
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    info!(
                        display_id = %anchor_id,
                        "publishing real display layout after initial anchor stream start"
                    );
                    if let Err(e) = self.publish_display_layout().await {
                        warn!(
                            ?e,
                            "failed to publish real layout after anchor stream start"
                        );
                    }
                }
            }
            event_types::CHANGE_DISPLAY_STREAMING_PARAM_REQ => {
                let req = ChangeDisplayStreamingParamRequest::decode(em.contents.as_slice())?;
                let applied = self.start_desktop_streaming(&req.streaming_params).await?;
                let resp = ChangeDisplayStreamingParamResponse {
                    request_id: req.request_id,
                    result: ok_result(),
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
                info!(
                    stop_all = req.stop_all_flag,
                    ids = ?req.display_ids,
                    "StopDisplayStreamingRequest"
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
                    let remaining_videos: Vec<VideoStream> =
                        self.desktop_video_streams.values().cloned().collect();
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
                            .connection_config_json(self.dp_announced)
                            .into_bytes(),
                        audio_config: Vec::new(),
                    };
                    if let Err(e) = self
                        .send_switch_request(event_types::SET_STREAMING_SESSION_PARAM_REQ, &set_req)
                        .await
                    {
                        warn!(
                            ?e,
                            "failed to send SetStreamingSessionParamRequest on StopDisplayStreamingRequest"
                        );
                    } else {
                        info!(
                            content_type = next_content_type,
                            remaining_videos = self.desktop_video_streams.len(),
                            "sent SetStreamingSessionParamRequest after StopDisplayStreamingRequest"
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
                    result: ok_result(),
                    privacy_mode: req.privacy_mode,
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
                            let well_inside = ev.normalized_x > 0.03
                                && ev.normalized_x < 0.97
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
            event_types::INPUT_DEVICE_EVENT => {
                if !self.pch_requested_by_pc
                    && let Ok(ev) = InputDeviceEvent::decode(em.contents.as_slice())
                {
                    self.input.handle_input_device(&ev);
                }
            }
            event_types::XR_SHELL_INPUT_BUTTON => {
                if let Ok(ev) = XrShellInputButtonEvent::decode(em.contents.as_slice()) {
                    debug!(
                        source_type = ev.source_type,
                        button_id = ev.button_id,
                        active = ev.active,
                        "HMD XRShellInputButtonEvent"
                    );
                    if self.pch_requested_by_pc && ev.source_type == 99 && !ev.active {
                        // HMD PSSDisplayRepository `inDisplayRegion false`: cursor left all PC display windows.
                        self.pch_left_pc_window = true;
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
                info!(
                    operation = op,
                    "OperateGameEnvCheckEvent -> reporting game environment ready (OK)"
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
                let driver_connected = self
                    .status
                    .as_ref()
                    .and_then(|s| s.read().ok().map(|g| g.steamvr_driver_connected))
                    .unwrap_or(false);
                info!(
                    driver_connected,
                    "LaunchSteamVRRequest -> launching/connecting Linux SteamVR"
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
                    // Launch SteamVR on Linux in the background; when `driver_pico_linux.so`
                    // connects to `vr-bridge.sock`, `SteamVrDriverStateChanged(true)` will push
                    // `UpdateSteamVRStateEvent(Connected)` to the headset automatically.
                    let _ = std::process::Command::new("steam")
                        .arg("steam://rungameid/250820")
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn();
                }
            }
            event_types::INITIALIZE_STEAMVR_DRIVER_REQ => {
                let req = InitializeSteamVrDriverRequest::decode(em.contents.as_slice())?;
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
                    "InitializeSteamVRDriverRequest"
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
                info!("StartSteamVRDriverRequest");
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
                info!("StopSteamVRDriverRequest");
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
                info!("StartSteamVRStreamingRequest -> launching dual-eye VR session");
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
                    if self.cfg.enable_eye_tracking {
                        let _ = self.send_eye_tracking_state(true).await;
                    }
                    if self.cfg.enable_hand_tracking {
                        let _ = self.send_hand_tracking_state(true).await;
                    }
                    if self.cfg.enable_body_tracking {
                        let _ = self.send_body_tracking_state(true).await;
                    }
                }
            }
            event_types::STOP_STEAMVR_STREAMING_REQ => {
                let req = StopSteamVrStreamingRequest::decode(em.contents.as_slice())?;
                info!("StopSteamVRStreamingRequest");
                // Keep the audio streams in the session parameters below: removing them makes the
                // headset drop its audio receive stream, and its player stays on the removed
                // stream after the desktop re-adds one, so the headset is silent from then on.
                // The desktop streaming that follows reuses them.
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
                            .connection_config_json(self.dp_announced)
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
                        info!(
                            requested = ev.frame_rate,
                            "ignoring ChangeFrameRateEvent in DP-VR mode (pinned to 90Hz)"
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
                        info!(fps = self.vr_driver_fps, "VR frame rate updated");
                    }
                }
            }
            event_types::CHANGE_HALF_FRAME_RATE_FLAG => {
                if let Ok(ev) = ChangeHalfFrameRateFlagEvent::decode(em.contents.as_slice()) {
                    self.cfg.asw_enabled = ev.half_frame_rate_flag;
                    info!(
                        asw = ev.half_frame_rate_flag,
                        "HMD ChangeHalfFrameRateFlagEvent"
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
                        match apply_os_display_layout_async(self.displays.clone()).await {
                            Ok(msg) => push_runtime_log(
                                &self.status,
                                format!("HMD layout change -> {msg}"),
                            ),
                            Err(e) => warn!("sync HMD display layout to OS failed: {e}"),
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
                    info!(
                        count = ev.window_layouts.len(),
                        "HMD updated display window layout"
                    );
                    self.sync_displays_to_runtime();
                }
            }
            event_types::PCH_ENABLE => {
                if let Ok(ev) = PchEnableEvent::decode(em.contents.as_slice()) {
                    self.cfg.pch_enabled = ev.enable;
                    self.publish_pch_available();
                    info!(enable = ev.enable, "HMD PCHEnableEvent");
                }
            }
            event_types::PCH_ACTIVE => {
                if let Ok(ev) = PchActiveEvent::decode(em.contents.as_slice()) {
                    info!(
                        active = ev.active,
                        show_cursor = ev.show_cursor,
                        pch_requested_by_pc = self.pch_requested_by_pc,
                        "HMD PCHActiveEvent"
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
                                    guard.pch_active = true;
                                }
                                info!(waited_ms, "confirmed PCH activation");
                            }
                        } else {
                            // Reset unsolicited or late PREPARE messages so the headset
                            // can accept the next PCHRequestEvent(active=true).
                            let reset_req = PchRequestEvent {
                                cursor_screen_object_id: self.primary_pch_display().unwrap_or(1),
                                mouse_position_x: 0.5,
                                mouse_position_y: 0.5,
                                active: false,
                            };
                            let _ = self
                                .send_switch_notify(event_types::PCH_REQUEST, &reset_req)
                                .await;
                            debug!("reset unsolicited HMD PCH PREPARE state to INACTIVE");
                        }
                    } else {
                        // HMD exited reverse control (e.g. cursor moved back onto a PC desktop window!)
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
                        guard.pch_active = ev.active;
                    }
                    debug!(
                        active = ev.active,
                        x = ev.mouse_position_x,
                        y = ev.mouse_position_y,
                        "HMD PCHRequestEvent"
                    );
                }
            }
            event_types::PCH_WINDOW_MAP => {
                if let Ok(ev) = PchWindowMapEvent::decode(em.contents.as_slice()) {
                    debug!(display = %ev.display_id, delete = ev.delete, "HMD PCHWindowMapEvent");
                }
            }

            // ======================== MISC / TELEMETRY ========================
            event_types::SET_STREAMING_SESSION_PARAM_RESP => {
                if let Ok(resp) = SetStreamingSessionParamResponse::decode(em.contents.as_slice()) {
                    info!(
                        content_type = resp.content_type,
                        result = ?resp.result,
                        has_session_param = resp.session_param.is_some(),
                        desc = ?resp.session_param.as_ref().map(|sp| String::from_utf8_lossy(&sp.description).to_string()),
                        videos = resp.session_param.as_ref().map(|sp| sp.video_streams.len()).unwrap_or(0),
                        audios = resp.session_param.as_ref().map(|sp| sp.audio_streams.len()).unwrap_or(0),
                        events = resp.session_param.as_ref().map(|sp| sp.event_streams.len()).unwrap_or(0),
                        "HMD SetStreamingSessionParamResponse"
                    );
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
                                "HMD rejected DP-VR session param (DP-VR signal not up yet?), retrying in 1s"
                            );
                        } else {
                            warn!("HMD kept rejecting DP-VR session param; giving up");
                            push_runtime_log(
                                &self.status,
                                "DP-VR: HMD rejected the session (no DP-VR signal?)".to_string(),
                            );
                        }
                    }
                    if let Some(sp) = resp.session_param {
                        for vs in &sp.video_streams {
                            if let Some(cc) = &vs.connection_config {
                                let remote_ch = cc.channel as u8;
                                let desc = String::from_utf8_lossy(&vs.description);
                                let sid = String::from_utf8_lossy(&vs.stream_id);
                                info!(
                                    stream_id = %sid,
                                    desc = %desc,
                                    remote_ch,
                                    dir = cc.direction,
                                    "HMD remote VideoStream channel"
                                );
                                if remote_ch > 0
                                    && let Some((tx_ch, kf_tx)) =
                                        self.video_tx_channels.get(&vs.stream_id)
                                {
                                    let prev = tx_ch.swap(remote_ch, Ordering::Relaxed);
                                    if prev != remote_ch {
                                        info!(
                                            desc = %desc,
                                            prev_ch = prev,
                                            remote_ch,
                                            "retargeted video sender to HMD remote channel + triggered IDR"
                                        );
                                        let _ = kf_tx.try_send(());
                                    }
                                }
                            }
                        }
                        for aus in &sp.audio_streams {
                            if let Some(cc) = &aus.connection_config {
                                let remote_ch = cc.channel as u8;
                                info!(
                                    stream_id = %String::from_utf8_lossy(&aus.stream_id),
                                    remote_ch,
                                    dir = cc.direction,
                                    "HMD remote AudioStream channel"
                                );
                                if remote_ch > 0
                                    && let Some(tx_ch) = self.audio_tx_channels.get(&aus.stream_id)
                                {
                                    let prev = tx_ch.swap(remote_ch, Ordering::Relaxed);
                                    if prev != remote_ch {
                                        info!(
                                            prev_ch = prev,
                                            remote_ch,
                                            "retargeted audio sender to HMD remote channel"
                                        );
                                    }
                                }
                            }
                        }
                        for es in &sp.event_streams {
                            if let Some(cc) = &es.connection_config {
                                let remote_ch = cc.channel as u8;
                                info!(
                                    stream_id = %String::from_utf8_lossy(&es.stream_id),
                                    remote_ch,
                                    dir = cc.direction,
                                    "HMD remote EventStream channel"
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
                                        info!(
                                            prev_ch = ?prev,
                                            remote_ch,
                                            "retargeted VR EventStream sender to HMD remote channel"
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
                            if self.cfg.enable_eye_tracking {
                                let _ = self.send_eye_tracking_state(true).await;
                            }
                            if self.cfg.enable_hand_tracking {
                                let _ = self.send_hand_tracking_state(true).await;
                            }
                            if self.cfg.enable_body_tracking {
                                let _ = self.send_body_tracking_state(true).await;
                            }
                        }
                    }
                }
            }
            event_types::CHANGE_CONFIG => {
                if let Ok(ev) = ChangeConfigEvent::decode(em.contents.as_slice()) {
                    debug!(config = %ev.contents, "HMD ChangeConfigEvent");
                }
            }
            event_types::DYNAMIC_COMMAND => {
                if let Ok(ev) = DynamicCommandEvent::decode(em.contents.as_slice()) {
                    debug!(cmd = %ev.command, "HMD DynamicCommandEvent");
                }
            }
            event_types::DESKTOP_STREAMING_HMD => {
                if let Ok(ev) = DesktopStreamingHmdEvent::decode(em.contents.as_slice()) {
                    debug!(
                        wifi_ch = %ev.wireless_channel,
                        rssi = %ev.wireless_rssi,
                        speed = %ev.wireless_speed,
                        "DesktopStreamingHmdEvent"
                    );
                }
            }
            event_types::UPDATE_PERFORMANCE_PANEL_STATE => {
                if let Ok(ev) =
                    crate::proto::ps_rpc::pico_connect::UpdatePerformancePanelStateEvent::decode(
                        em.contents.as_slice(),
                    )
                {
                    self.cfg.performance_panel = ev.open_flag;
                }
            }
            event_types::UPDATE_STREAMING_STATISTICS => {
                if let Ok(ev) = UpdateStreamingStatisticsEvent::decode(em.contents.as_slice()) {
                    trace!(ts = ev.timestamp_ms, "UpdateStreamingStatisticsEvent");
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
                        "UpdateDesktopStreamingStatisticsEvent"
                    );
                }
            }
            event_types::DEVICE_BATTERY_VOLUMES => {
                if let Ok(ev) = DeviceBatteryVolumesEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_battery_volumes(&ev);
                }
            }
            event_types::CONTROLLER_STATE => {
                if let Ok(ev) = ControllerStateEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_controller_state(&ev);
                }
            }
            event_types::CONTROLLER_BUTTON => {
                if self.accepts_desktop_controller()
                    && let Ok(ev) = ControllerButtonEvent::decode(em.contents.as_slice())
                {
                    self.input.record_niri_trigger(&ev);
                }
            }
            other => {
                info!(event_type = %other, len = em.contents.len(), "unhandled PICOConnect switch event");
            }
        }
        Ok(())
    }

    fn accepts_desktop_controller(&self) -> bool {
        self.active_vr.is_none() && !self.active_desktop.is_empty() && !self.pch_requested_by_pc
    }

    async fn handle_vr_event_stream(&mut self, _channel: u8, payload: Bytes) -> anyhow::Result<()> {
        let em = match decode_rpc(payload)? {
            RpcMessage::Notify { body, .. } => EventMessage::decode(body.as_ref())?,
            RpcMessage::Request(req) => EventMessage::decode(req.body.as_slice())?,
            _ => return Ok(()),
        };
        let raw_etype = String::from_utf8_lossy(&em.event_type);
        let etype = raw_etype.rsplit('.').next().unwrap_or(raw_etype.as_ref());
        match etype {
            event_types::DEVICE_POSE => {
                if let Ok(ev) = DevicePoseEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_device_pose(&ev);
                }
            }
            event_types::VIEW_LOCATIONS => {
                if let Ok(ev) = ViewLocationsEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_view_locations(&ev);
                }
            }
            event_types::CONTROLLER_BUTTON => {
                if let Ok(ev) = ControllerButtonEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_controller_button(&ev);
                    // Outside VR and PCH, thumbsticks scroll the streamed desktop.
                    if self.accepts_desktop_controller() {
                        self.input.handle_controller_button(&ev);
                    }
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
                    self.vr_hub.on_face_tracking(&ev);
                }
            }
            event_types::EYE_TRACKING_DATA => {
                if let Ok(ev) = EyeTrackingDataEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_eye_tracking(&ev);
                }
            }
            event_types::HAND_TRACKING_DATA => {
                if let Ok(ev) = HandJointLocationsEvent::decode(em.contents.as_slice()) {
                    self.vr_hub.on_hand_tracking(&ev);
                }
            }
            event_types::BODY_JOINT_LOCATIONS => {
                if let Ok(ev) = BodyJointLocationsEvent::decode(em.contents.as_slice())
                    // In-flight skeleton events must not resurrect trackers after FBT was
                    // switched off; `set_body_tracking_active(false)` already cleared them.
                    && self.cfg.enable_body_tracking
                {
                    self.vr_hub.on_body_tracking(&ev);
                }
            }
            other => {
                trace!(event_type = %other, "VR EventStream event");
            }
        }
        Ok(())
    }

    /// The HDR source for desktop stream `display_id`: a physical monitor that runs HDR, with
    /// desktop HDR on and `pico-kms-fd` allowed to read scanout buffers. Virtual displays and
    /// everything else keep their usual capture.
    async fn desktop_hdr_source(
        &self,
        display_id: &str,
    ) -> Option<crate::desktop::kms_hdr::KmsHdrSource> {
        let hdr = crate::desktop::hdr::current();
        if !hdr.enabled {
            return None;
        }
        let name = self
            .displays
            .iter()
            .find(|d| {
                d.display_id == display_id
                    && d.display_type
                        == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical
                            as i32
            })
            .map(|d| d.display_name.clone())?;
        let codec = self.cfg.codec;
        let probe_name = name.clone();
        let probe = tokio::task::spawn_blocking(move || {
            crate::desktop::kms_hdr::probe(&probe_name, codec, hdr.hdr10)
        });
        match tokio::time::timeout(Duration::from_secs(3), probe).await {
            Ok(Ok(Ok(src))) => {
                info!(display = %display_id, connector = %name, scanout = %src.format, output = if src.hdr10 { "HDR10" } else { "SDR" }, "desktop HDR: streaming the scanout buffer mapped for the headset");
                Some(src)
            }
            Ok(Ok(Err(why))) => {
                info!(display = %display_id, connector = %name, "desktop HDR not used: {why}");
                None
            }
            _ => {
                warn!(display = %display_id, connector = %name, "desktop HDR probe did not finish");
                None
            }
        }
    }

    async fn start_desktop_streaming(
        &mut self,
        requested: &[DisplayStreamingParam],
    ) -> anyhow::Result<Vec<DisplayStreamingParam>> {
        let mut owned_channels = Vec::new();
        let mut applied_params = Vec::new();
        let mut new_video_streams: Vec<(String, VideoStream)> = Vec::new();

        struct PendingDesktopStream {
            display_id: String,
            stream_id: Vec<u8>,
            vch: u8,
            tx_ch: Arc<AtomicU8>,
            kf_tx: mpsc::Sender<()>,
            enc_cfg: VideoEncoderConfig,
            kf_rx: mpsc::Receiver<()>,
            kms_hdr: Option<crate::desktop::kms_hdr::KmsHdrSource>,
        }
        let mut pending_videos: Vec<PendingDesktopStream> = Vec::new();

        // On Wayland, trigger physical monitor ScreenCast portal in the background if not already
        // pre-warmed at server startup. NEVER await the user's KDE dialog inside PeerSession::run(),
        // or KeepAliveReq replies will stall and the headset will drop the TCP link!
        let use_wayland_portal =
            crate::desktop::capture::needs_physical_portal(self.cfg.capture_source);
        if use_wayland_portal {
            self.vdisp_mgr
                .ensure_physical_monitors_bg(self.displays.clone());
        }

        let params: Vec<DisplayStreamingParam> = if requested.is_empty() {
            vec![DisplayStreamingParam {
                display_id: self
                    .displays
                    .first()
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

        // Only replace displays explicitly re-requested; keep other active displays running!
        for p in &params {
            if let Some(prev) = self.active_desktop.remove(&p.display_id) {
                let _ = prev.stop_tx.send(true);
                for ch in prev.channels {
                    self.channel_roles.remove(&ch);
                }
            }
            if let Some(old_vs) = self.desktop_video_streams.remove(&p.display_id) {
                self.video_tx_channels.remove(&old_vs.stream_id);
            }
        }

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
            let (kf_tx, kf_rx) = mpsc::channel(8);
            self.channel_roles.insert(
                vch,
                ChannelRole::VideoKeyframeFeedback {
                    keyframe_tx: kf_tx.clone(),
                },
            );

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
            let (width, height) =
                if let Some((cw, ch)) = self.vdisp_mgr.pipewire_capture_size(&p.display_id).await {
                    (cw.clamp(320, 4096) & !1, ch.clamp(240, 4096) & !1)
                } else {
                    let (max_w, max_h) = self
                        .displays
                        .iter()
                        .find(|d| d.display_id == p.display_id)
                        .and_then(|d| d.current_resolution.as_ref())
                        .filter(|r| {
                            r.width.is_finite()
                                && r.height.is_finite()
                                && r.width >= 320.0
                                && r.height >= 240.0
                        })
                        .map(|r| ((r.width as f64).min(4096.0), (r.height as f64).min(4096.0)))
                        .unwrap_or((4096.0, 4096.0));
                    let downscale = if req_w > max_w || req_h > max_h {
                        (max_w / req_w).min(max_h / req_h)
                    } else {
                        1.0
                    };
                    (
                        ((req_w * downscale).round().clamp(320.0, max_w) as u32) & !1,
                        ((req_h * downscale).round().clamp(240.0, max_h) as u32) & !1,
                    )
                };
            let (width, height) = if self.connect10() {
                // The official 10.6 client rounds the desktop up to 64 whatever the codec.
                (width.next_multiple_of(64), height.next_multiple_of(64))
            } else {
                crate::media::encoder::align_stream_size(self.cfg.codec, width, height)
            };
            // `DisplayStreamingParam.frame_rate` may be in millihertz (e.g. 240000, 160006, 60000)
            // Never above the user's desktop frame rate (the headset asks for the refresh rate we
            // reported, which is capped to it already; older clients may still ask for more).
            let fps_cap = self.cfg.desktop_fps.clamp(15, 240);
            let fps = if p.frame_rate > 1000 {
                (p.frame_rate as u32 + 500) / 1000
            } else if p.frame_rate > 0 {
                p.frame_rate as u32
            } else {
                fps_cap
            }
            .clamp(15, fps_cap);
            let usb = self.sender.is_usb();
            let vr = self.active_vr.is_some();
            let bitrate = desktop_stream_bitrate(
                self.cfg.desktop_bitrate_kbps,
                self.cfg.desktop_bitrate_unlock,
                usb,
                vr,
                p.bitrate_kbps,
            );
            info!(
                display = %p.display_id,
                requested_kbps = p.bitrate_kbps,
                setting_kbps = self.cfg.desktop_bitrate_kbps,
                unlock = self.cfg.desktop_bitrate_unlock,
                usb,
                vr,
                bitrate_kbps = bitrate,
                "desktop stream bitrate"
            );

            // A physical monitor running HDR is streamed from its scanout when the helper may
            // read it (10-bit only with HDR10 output); everything else keeps its 8-bit capture.
            let kms_hdr = self.desktop_hdr_source(&p.display_id).await;
            let ten_bit = kms_hdr.as_ref().is_some_and(|k| k.hdr10)
                || crate::desktop::capture::hdr_test_mode();

            let stream_id = Uuid::new_v4().to_string().into_bytes();
            let vs = VideoStream {
                stream_id: stream_id.clone(),
                description: p.display_id.as_bytes().to_vec(),
                video_codec_config: Some(self.wire_codec_config(VideoCodecConfig {
                    video_codec_type: self.cfg.codec as i32,
                    width: width as i32,
                    height: height as i32,
                    bitrate_kbps: bitrate as i32,
                    fps: fps as i32,
                    slice_enabled: false,
                    gop: fps,
                    bit_depth: if ten_bit {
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
                    packet_type: self.cfg.video_packet_format(self.protocol()).wire_type() as i32,
                    rtp_param: None,
                }),
                render_width: width as i32,
                render_height: height as i32,
                effective_width: width as i32,
                effective_height: height as i32,
                alpha_extension: false,
                depth_layout_mode: 0,
                alpha_transmission_mode: 0,
            };
            new_video_streams.push((p.display_id.clone(), vs));

            let enc_cfg = VideoEncoderConfig {
                width,
                height,
                fps,
                bitrate_kbps: bitrate,
                codec: self.cfg.codec,
                backend: self.cfg.encoder_backend,
                gop: fps,
                bit_depth_10: false,
            };
            pending_videos.push(PendingDesktopStream {
                display_id: p.display_id.clone(),
                stream_id,
                vch,
                tx_ch: Arc::new(AtomicU8::new(vch)),
                kf_tx,
                enc_cfg,
                kf_rx,
                kms_hdr,
            });

            let mut ap = p.clone();
            ap.resolution = Some(Resolution {
                width: width as f32,
                height: height as f32,
                scale: 1.0,
            });
            ap.reason = ok_result();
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
                self.desktop_event_channel = Some(ch);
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

        let session_id = self
            .desktop_session_id
            .get_or_insert_with(|| Uuid::new_v4().to_string().into_bytes())
            .clone();

        // Build complete active desktop VideoStream list (existing + newly requested displays)
        let mut all_video_streams: Vec<VideoStream> =
            self.desktop_video_streams.values().cloned().collect();
        for (_, vs) in &new_video_streams {
            all_video_streams.push(vs.clone());
        }

        let session_param = SessionParam {
            session_id,
            description: b"desktop".to_vec(),
            connection_type: conn_type,
            audio_streams: audio_streams_for_param,
            video_streams: all_video_streams,
            event_streams: vec![desktop_event_stream.clone()],
            // Deferred: companion UdpProbeSession + dynamic encoder bitrate ABR not yet implemented.
            udp_probe: None,
        };

        let set_req = SetStreamingSessionParamRequest {
            request_id: Uuid::new_v4().to_string().into_bytes(),
            content_type: StreamingContentType::KStreamingContentDesktop as i32,
            session_param: Some(session_param),
            config_json: self
                .cfg
                .connection_config_json(self.dp_announced)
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

        self.desktop_event_stream = Some(desktop_event_stream);
        for (disp_id, vs) in new_video_streams {
            self.desktop_video_streams.insert(disp_id, vs);
        }

        // Spawn video & audio pipelines after SetStreamingSessionParamRequest succeeds
        for pv in pending_videos {
            self.video_tx_channels
                .insert(pv.stream_id, (Arc::clone(&pv.tx_ch), pv.kf_tx));
            let (d_stop_tx, d_stop_rx) = watch::channel(false);
            spawn_desktop_video_streamer(
                pv.display_id.clone(),
                self.displays
                    .iter()
                    .find(|d| {
                        d.display_id == pv.display_id
                            && d.display_type
                                == crate::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical as i32
                    })
                    .map(|d| d.display_name.clone()),
                pv.kms_hdr,
                pv.tx_ch,
                self.cfg.video_packet_format(self.protocol()),
                self.cfg.capture_source,
                self.vdisp_mgr.clone(),
                pv.enc_cfg,
                self.sender.clone(),
                pv.kf_rx,
                d_stop_rx,
            );
            if let Some(prev) = self.active_desktop.insert(
                pv.display_id,
                ActiveStreamGroup {
                    stop_tx: d_stop_tx,
                    channels: vec![pv.vch],
                },
            ) {
                let _ = prev.stop_tx.send(true);
                for ch in prev.channels {
                    self.channel_roles.remove(&ch);
                }
            }
        }
        if let Some(pa) = pending_audio {
            self.activate_pending_audio(pa);
        }

        self.app_connected = true;
        self.update_connected_status();
        push_runtime_log(&self.status, "Desktop streaming started");
        Ok(applied_params)
    }

    async fn start_vr_streaming(
        &mut self,
        content_type: StreamingContentType,
    ) -> anyhow::Result<()> {
        self.input.reset_niri_drag();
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
                stop_tx,
                channels: owned_channels,
            });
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
        let clamped_vr_bitrate = self.cfg.vr_bitrate_kbps.min(self.cfg.max_vr_bitrate_kbps());
        let per_eye_bitrate = (clamped_vr_bitrate / 2).max(5_000);
        let encode_fps = if self.cfg.asw_enabled {
            (self.vr_driver_fps / 2).max(36)
        } else {
            self.vr_driver_fps
        };
        let is_10bit = self.cfg.effective_bit_depth() == 10;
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

        // The headset expands the encoded `effective_width` back to `render_width` with the
        // warp of its protocol (see `StreamWarp`).
        let render_w = self.vr_driver_width.clamp(320, 8192) & !1;
        let render_h = self.vr_driver_height.clamp(320, 8192) & !1;
        let warp = StreamWarp::of(self.protocol());
        let (enc_w, enc_h) = warp.encoded_size(render_w, render_h);
        self.vr_driver_width = render_w;
        self.vr_driver_height = render_h;
        self.vr_hub.set_render_resolution(render_w, render_h);
        let enc_codec_id = match self.cfg.codec {
            VideoCodecType::KH264 => 1u32,
            VideoCodecType::KH265 => 2u32,
            VideoCodecType::KAv1 => 3u32,
            _ => 2u32,
        };
        let use_direct_nvenc = matches!(
            self.cfg.encoder_backend,
            EncoderBackend::Auto | EncoderBackend::Nvenc
        );
        self.vr_hub.set_stream_warp(warp);
        self.vr_hub.set_stream_encoder(
            if use_direct_nvenc { enc_codec_id } else { 4 },
            per_eye_bitrate,
        );
        self.vr_hub.request_vr_keyframe();
        info!(
            render_w,
            render_h,
            enc_w,
            enc_h,
            ?warp,
            codec = ?self.cfg.codec,
            per_eye_bitrate_kbps = per_eye_bitrate,
            direct_nvenc = use_direct_nvenc,
            "negotiating foveated VR stereo streams"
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
                video_codec_config: Some(self.wire_codec_config(VideoCodecConfig {
                    video_codec_type: self.cfg.codec as i32,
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
                    packet_type: self.cfg.video_packet_format(self.protocol()).wire_type() as i32,
                    rtp_param: None,
                }),
                render_width: self.vr_driver_width as i32,
                render_height: self.vr_driver_height as i32,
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

        self.panel.vr_codec = video_streams.first().and_then(|v| v.video_codec_config.clone());
        let session_param = SessionParam {
            session_id,
            description: b"steamvr".to_vec(),
            connection_type: conn_type,
            audio_streams: audio_streams_for_param,
            video_streams,
            event_streams,
            // Deferred: companion UdpProbeSession + dynamic encoder bitrate ABR not yet implemented.
            udp_probe: None,
        };

        let set_req = SetStreamingSessionParamRequest {
            request_id: Uuid::new_v4().to_string().into_bytes(),
            content_type: content_type as i32,
            session_param: Some(session_param),
            config_json: self.cfg.default_game_config_json().into_bytes(),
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

        // Only spawn encoders & audio after SetStreamingSessionParamRequest is transmitted
        let per_eye_enc_cfg = VideoEncoderConfig {
            width: enc_w,
            height: enc_h,
            fps: encode_fps,
            bitrate_kbps: per_eye_bitrate,
            codec: self.cfg.codec,
            backend: self.cfg.encoder_backend,
            gop: encode_fps,
            bit_depth_10: is_10bit,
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
                            "HMD did not bind a VR eye stream within {VR_BIND_TIMEOUT:?}; \
                             sending on the local channel"
                        );
                        let _ = kf_tx.try_send(());
                    }
                }
            });
        }
        spawn_vr_stereo_streamer(
            left_tx_ch,
            right_tx_ch,
            self.cfg.video_packet_format(self.protocol()),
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
            stop_tx,
            channels: owned_channels,
        });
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
                self.cfg.enable_eye_tracking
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
        let (mic_tx, mic_rx) = mpsc::channel(64);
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

    fn activate_pending_audio(&mut self, pending: PendingAudioStreams) {
        let (stop_tx, stop_rx) = watch::channel(false);
        let spk_tx_ch = Arc::new(AtomicU8::new(pending.spk_ch));
        if let Some(spk_stream) = pending.streams.first() {
            self.audio_tx_channels
                .insert(spk_stream.stream_id.clone(), Arc::clone(&spk_tx_ch));
        }
        self.active_audio_streams = pending.streams;
        let routing = AudioRouting {
            keep_pc_output: self.cfg.audio_keep_pc_output,
            keep_pc_mic: self.cfg.audio_keep_pc_mic,
        };
        spawn_audio_sender(self.sender.clone(), spk_tx_ch, stop_rx.clone(), routing);
        spawn_audio_receiver(pending.mic_rx, stop_rx, routing);
        self.active_audio = Some(ActiveStreamGroup {
            stop_tx,
            channels: vec![pending.spk_ch, pending.mic_ch],
        });
    }

    /// Displays as reported to the headset: the refresh rate is capped at the desktop frame rate
    /// set in the GUI, so the headset asks for exactly that many frames per second and the
    /// capture, the encoder and the headset run at one rate.
    /// The display list for the headset: monitors not shared in the ScreenCast dialog are
    /// left out (they could only show a placeholder), and refresh rates are capped.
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
        if self.connect10() {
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
        for s in self.active_audio_streams.drain(..) {
            self.audio_tx_channels.remove(&s.stream_id);
        }
        if let Some(grp) = self.active_audio.take() {
            let _ = grp.stop_tx.send(true);
            for ch in grp.channels {
                self.channel_roles.remove(&ch);
            }
        }
    }

    /// Stop requested desktop video stream(s) (or all desktop video streams if `display_ids` is
    /// `None`) while preserving the desktop `session_id`, `audio_streams`, and `event_stream` so
    /// subsequent `StartDisplayStreamingRequest` calls within the same headset connection never
    /// fail with `268436501: Invalid Stream ID`.
    fn stop_desktop_video_only(&mut self, display_ids: Option<&[String]>) {
        let mut stopped_any = false;
        match display_ids {
            Some(ids) => {
                for id in ids {
                    if let Some(vs) = self.desktop_video_streams.remove(id) {
                        self.video_tx_channels.remove(&vs.stream_id);
                    }
                    if let Some(grp) = self.active_desktop.remove(id) {
                        let _ = grp.stop_tx.send(true);
                        for ch in grp.channels {
                            self.channel_roles.remove(&ch);
                        }
                        stopped_any = true;
                    }
                }
            }
            None => {
                for (_, vs) in self.desktop_video_streams.drain() {
                    self.video_tx_channels.remove(&vs.stream_id);
                }
                for (_, grp) in self.active_desktop.drain() {
                    let _ = grp.stop_tx.send(true);
                    for ch in grp.channels {
                        self.channel_roles.remove(&ch);
                    }
                    stopped_any = true;
                }
            }
        }
        // The click-release timer is disabled once the last display stops.
        if stopped_any && self.active_desktop.is_empty() {
            self.input.release_buttons();
        }
        if stopped_any && self.app_connected {
            self.update_connected_status();
        }
    }

    fn stop_desktop_streaming(&mut self) {
        self.input.release_buttons();
        self.pending_anchor_layout_refresh = None;
        if let Some(ch) = self.desktop_event_channel.take() {
            self.channel_roles.remove(&ch);
        }
        self.desktop_event_stream = None;
        self.desktop_session_id = None;
        for (_, vs) in self.desktop_video_streams.drain() {
            self.video_tx_channels.remove(&vs.stream_id);
        }
        if !self.active_desktop.is_empty() {
            for (_, grp) in self.active_desktop.drain() {
                let _ = grp.stop_tx.send(true);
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
    }

    fn stop_vr_streaming(&mut self) {
        self.stop_vr_streaming_keep_audio(false);
    }

    fn stop_vr_streaming_keep_audio(&mut self, keep_audio: bool) {
        if self.dpvr_session_param.is_some() {
            release_dpvr_output_owner(self.session_id);
        }
        self.dp_watch_stop.store(true, Ordering::Relaxed);
        self.vr_event_channel = None;
        self.dpvr_session_param = None;
        self.dpvr_param_retry_at = None;
        self.dpvr_param_retries = 0;
        self.dpvr_switch = None;
        for sid in self.vr_video_stream_ids.drain(..) {
            self.video_tx_channels.remove(&sid);
        }
        if self.vr_hub.held_by(self.session_id) {
            self.vr_hub.set_stream_encoder(0, 0);
            self.vr_hub.reset_tracking_inputs();
        }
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
        if self.vr_config_dirty {
            self.apply_cfg_to_vr_driver();
        }
    }
}

struct PendingAudioStreams {
    spk_ch: u8,
    mic_ch: u8,
    mic_rx: mpsc::Receiver<Bytes>,
    streams: Vec<AudioStream>,
}

/// Desktop bitrate on USB: DP+USB-A adapter cables often link at USB 2.0, and 60 Mbps saturates
/// the gadget FIFO and stalls control packets like OperateGameEnvCheckEvent during VR transitions.
pub const DESKTOP_USB_MAX_KBPS: u32 = 20_000;
/// Desktop bitrate on Wi-Fi, and the most while VR is streaming too.
pub const DESKTOP_WIFI_MAX_KBPS: u32 = 60_000;
/// Desktop bitrate on Wi-Fi with the bitrate unlocked.
pub const DESKTOP_UNLOCKED_MAX_KBPS: u32 = 300_000;

/// Bitrate for a desktop stream. Normally the headset's request (about 200 Mbps from a PICO 4
/// Ultra) capped by the setting and the link's limit. Unlocked, the setting itself up to
/// 300 Mbps on Wi-Fi, but not on USB and not while VR is streaming (the headset stops desktop
/// streams before VR starts, so that is only a safeguard).
fn desktop_stream_bitrate(
    setting_kbps: u32,
    unlock: bool,
    usb: bool,
    vr: bool,
    requested_kbps: i32,
) -> u32 {
    let unlocked = unlock && !usb && !vr;
    let max = if usb {
        DESKTOP_USB_MAX_KBPS
    } else if unlocked {
        DESKTOP_UNLOCKED_MAX_KBPS
    } else {
        DESKTOP_WIFI_MAX_KBPS
    };
    let limit = setting_kbps.clamp(4_000, max);
    match u32::try_from(requested_kbps) {
        Ok(req) if req > 0 && !unlocked => req.clamp(4_000, limit),
        _ => limit,
    }
}

#[cfg(test)]
mod desktop_controller_wire_tests {
    use super::*;
    use crate::desktop::input::niri_drag_tests::{Op, buttons, device, set_time};
    use crate::proto::controller_buttons::TRIGGER_CLICK;

    const SWITCH: u8 = 11;
    const EVENTS: u8 = 12;

    async fn packet<M: Message>(session: &mut PeerSession, channel: u8, kind: &str, body: &M) {
        let event = make_event_message(kind, body);
        let payload = if channel == SWITCH {
            Bytes::from(event.encode_to_vec())
        } else {
            encode_notify_proto(event_cmd::NOTIFY_EVENT, &event)
        };
        session
            .handle_packet(TransportPacket { channel, payload })
            .await
            .unwrap();
    }

    async fn motion(session: &mut PeerSession, display: &str, action: i32, x: f32) {
        packet(
            session,
            SWITCH,
            event_types::MOTION_EVENT,
            &MotionEvent {
                device_id: 100001,
                display_id: display.into(),
                action_event: action,
                normalized_x: x,
                normalized_y: 0.5,
                ..Default::default()
            },
        )
        .await;
    }

    #[tokio::test]
    async fn desktop_switch_and_event_stream_preserve_the_same_niri_grab() {
        for (initial_channel, end) in [
            (SWITCH, 0),
            (EVENTS, 0),
            (SWITCH, 1),
            (SWITCH, 2),
            (SWITCH, 3),
        ] {
            let (ctrl, _ctrl_rx) = tokio::sync::mpsc::channel(8);
            let (video, _video_rx) = tokio::sync::mpsc::channel(8);
            let sender = PeerSender::new(ctrl, video, "test".into(), false);
            let (input, ops) = device(true);
            let mut session = PeerSession::with_runtime_input(
                ServerConfig::default(),
                sender,
                VrTrackingHub::new(),
                None,
                None,
                None,
                None,
                |_, _| input,
            );
            session.app_connected = true;
            session.local_switch_channel = Some(SWITCH);
            session
                .channel_roles
                .insert(SWITCH, ChannelRole::PicoConnectSwitch);
            session
                .channel_roles
                .insert(EVENTS, ChannelRole::VrEventStream);
            for id in ["1", "2"] {
                session.active_desktop.insert(
                    id.into(),
                    ActiveStreamGroup {
                        stop_tx: watch::channel(false).0,
                        channels: vec![],
                    },
                );
            }
            let now = Instant::now();
            set_time(now, 0);
            let mut trigger = ControllerButtonEvent {
                hand_side: crate::proto::ps_rpc::SideType::KSideLeft as i32,
                timestamp_ms: 100,
                active: true,
                state: TRIGGER_CLICK,
                ..Default::default()
            };
            packet(
                &mut session,
                initial_channel,
                event_types::CONTROLLER_BUTTON,
                &trigger,
            )
            .await;
            set_time(now, 35);
            motion(&mut session, "1", 0, 0.5).await;
            set_time(now, 1200);
            motion(&mut session, "1", 2, 0.95).await;
            motion(&mut session, "1", 1, 0.95).await;
            assert_eq!(
                buttons(&ops),
                [Op::Left(true)],
                "controller channel {initial_channel}"
            );
            assert!(session.input.pointer_release_pending());
            match end {
                0 => {
                    motion(&mut session, "2", 0, 0.5).await;
                    assert!(!session.input.pointer_release_pending());
                    trigger.state = 0;
                    trigger.timestamp_ms = 101;
                    let release_channel = if initial_channel == SWITCH {
                        EVENTS
                    } else {
                        SWITCH
                    };
                    packet(
                        &mut session,
                        release_channel,
                        event_types::CONTROLLER_BUTTON,
                        &trigger,
                    )
                    .await;
                }
                1 => {
                    session.stop_desktop_video_only(Some(&["1".into()]));
                    assert_eq!(buttons(&ops), [Op::Left(true)]);
                    session.stop_desktop_video_only(Some(&["2".into()]));
                }
                2 => {
                    let display = DisplayInfo {
                        display_id: "1".into(),
                        ..Default::default()
                    };
                    let map = PeerSession::pch_window_map(&display);
                    session.displays = vec![display];
                    session.pch_window_maps.insert(map.display_id.clone(), map);
                    session
                        .apply_tracking_cmd(TrackingControlCmd::SetPchActive {
                            active: true,
                            show_cursor: false,
                        })
                        .await
                        .unwrap();
                }
                _ => session.release_pch_on_disconnect(),
            }
            assert_eq!(buttons(&ops), [Op::Left(true), Op::Left(false)]);
            assert!(!session.input.pointer_release_pending());
        }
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
    fn usb_protocol_tracks_handshake_model_and_respects_overrides() {
        let (ctrl, _) = mpsc::channel(1);
        let (video, _) = mpsc::channel(1);
        let tx = PeerSender::new(ctrl, video, "usb".into(), true);
        let mut s = PeerSession::new(ServerConfig::default(), tx, VrTrackingHub::new())
            .with_rpc_first_dial(true);
        // USB never uses the TCP PRC1 fallback, including before identification.
        assert_eq!(s.protocol(), PeerProtocol::Modern);
        for (name, expected) in [
            ("A9210", PeerProtocol::Connect10),
            ("PICO 4", PeerProtocol::Connect10),
            ("PICO 4 Pro", PeerProtocol::Connect10),
            ("swan", PeerProtocol::Modern),
            ("unknown", PeerProtocol::Modern),
        ] {
            s.hmd_device_info = Some(DeviceInfo {
                device_name: name.into(),
                ..Default::default()
            });
            s.cfg.protocol = ProtocolMode::Auto;
            assert_eq!(s.protocol(), expected, "{name}");
            assert_eq!(
                s.cfg.video_packet_format(s.protocol()) == VideoPacketFormat::Pico4Dynamic,
                expected == PeerProtocol::Connect10
            );
            s.cfg.protocol = ProtocolMode::Modern;
            assert_eq!(s.protocol(), PeerProtocol::Modern);
            s.cfg.protocol = ProtocolMode::Connect10;
            assert_eq!(s.protocol(), PeerProtocol::Connect10);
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
    fn dpvr_needs_a_recognised_space_pro_on_20_x() {
        let on = |name: &str, protocol| {
            let mut s = wifi_session(name, ServerConfig { protocol, ..everything_on() });
            s.sync_controller_model();
            s.cfg.dpvr_mode
        };
        assert!(on("swan", ProtocolMode::Auto));
        assert!(!on("swan", ProtocolMode::Connect10));
        assert!(!on("PICO 4", ProtocolMode::Modern));
        assert!(!on("something else", ProtocolMode::Modern));

        // A command that arrives before the headset is known does not turn DP-VR off for good.
        let mut s = wifi_session("", everything_on());
        s.restrict_features();
        assert!(!s.cfg.dpvr_mode);
        s.hmd_device_info.as_mut().unwrap().device_name = "swan".into();
        s.sync_controller_model();
        assert!(s.cfg.dpvr_mode);

        // A standby link leaves the connected headset's DP mode alone.
        let hub = Arc::clone(&s.vr_hub);
        hub.claim(s.session_id);
        s.apply_cfg_to_vr_driver();
        let dp_mode = hub.snapshot().dp_mode;
        assert_ne!(dp_mode, 0);
        let mut standby = wifi_session("PICO 4", everything_on());
        standby.session_id = s.session_id + 1000;
        standby.vr_hub = Arc::clone(&hub);
        standby.sync_controller_model();
        standby.apply_cfg_to_vr_driver();
        assert_eq!(hub.snapshot().dp_mode, dp_mode);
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
    async fn update_display_layout_notifies_headset_when_virtual_display_added_or_removed() {
        let mut s = wifi_session("swan", everything_on());
        s.cfg.sync_layout_to_os = false;
        s.app_connected = true;
        s.remote_switch_channel = Some(7);
        let phys = DisplayInfo {
            display_id: "1".into(),
            display_name: "HDMI-A-1".into(),
            display_type: DisplayType::KDisplayTypePhysical as i32,
            main_display: true,
            connected: true,
            origin_x: 0.0,
            origin_y: 0.0,
            current_resolution: Some(Resolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            }),
            ..Default::default()
        };
        let virt = DisplayInfo {
            display_id: "1001".into(),
            display_name: "pico-v1".into(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            connected: true,
            origin_x: 3840.0,
            origin_y: 0.0,
            current_resolution: Some(Resolution {
                width: 3840.0,
                height: 2160.0,
                scale: 1.0,
            }),
            ..Default::default()
        };
        s.displays = vec![phys.clone()];
        let (ctrl, mut packets) = mpsc::channel(16);
        let (video, _frames) = mpsc::channel(1);
        s.sender = PeerSender::new(ctrl, video, "test".into(), false);

        fn recv_event(packets: &mut mpsc::Receiver<TransportPacket>, kind: &str) -> EventMessage {
            let packet = packets.try_recv().unwrap();
            assert_eq!(packet.channel, 7);
            let event = EventMessage::decode(packet.payload.as_ref()).unwrap();
            assert_eq!(event.event_type, kind.as_bytes());
            event
        }

        // Adding a virtual display emits UpdateDisplayEvent(add=true), layout, and PCH maps.
        s.apply_tracking_cmd(TrackingControlCmd::UpdateDisplayLayout(vec![
            phys.clone(),
            virt.clone(),
        ]))
        .await
        .unwrap();
        let added = recv_event(&mut packets, event_types::UPDATE_DISPLAY);
        let added = UpdateDisplayEvent::decode(added.contents.as_slice()).unwrap();
        assert!(added.add_flag);
        assert_eq!(added.display_info.unwrap().display_id, "1001");
        let layout = recv_event(&mut packets, event_types::UPDATE_DISPLAY_LAYOUT);
        let layout = UpdateDisplayLayoutEvent::decode(layout.contents.as_slice()).unwrap();
        assert_eq!(layout.display_info.len(), 2);
        recv_event(&mut packets, event_types::PCH_WINDOW_MAP);
        recv_event(&mut packets, event_types::PCH_WINDOW_MAP);
        assert!(packets.try_recv().is_err());

        // Removing the virtual display emits UpdateDisplayEvent(add=false), layout, and map delete.
        s.apply_tracking_cmd(TrackingControlCmd::UpdateDisplayLayout(vec![phys]))
            .await
            .unwrap();
        let removed = recv_event(&mut packets, event_types::UPDATE_DISPLAY);
        let removed = UpdateDisplayEvent::decode(removed.contents.as_slice()).unwrap();
        assert!(!removed.add_flag);
        assert_eq!(removed.display_info.unwrap().display_id, "1001");
        let layout = recv_event(&mut packets, event_types::UPDATE_DISPLAY_LAYOUT);
        let layout = UpdateDisplayLayoutEvent::decode(layout.contents.as_slice()).unwrap();
        assert_eq!(layout.display_info.len(), 1);
        let map = recv_event(&mut packets, event_types::PCH_WINDOW_MAP);
        let map = PchWindowMapEvent::decode(map.contents.as_slice()).unwrap();
        assert_eq!(map.display_id, "1001");
        assert!(map.delete);
        assert!(packets.try_recv().is_err());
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
        let mut s = wifi_session("PICO 4", everything_on());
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
    fn connected_session_publishes_whether_it_takes_pch() {
        let status = Arc::new(RwLock::new(RuntimeState::default()));
        let mut s = wifi_session("swan", everything_on());
        s.status = Some(Arc::clone(&status));
        s.app_connected = true;
        s.update_connected_status();
        assert!(status.read().unwrap().pch_available);

        s.cfg.pch_enabled = false;
        s.restrict_features();
        assert!(!status.read().unwrap().pch_available);

        // Another session's settings never touch the connected headset's flag.
        let mut other = wifi_session("swan", everything_on());
        other.status = Some(Arc::clone(&status));
        other.restrict_features();
        assert!(!status.read().unwrap().pch_available);

        let mut old = wifi_session("PICO 4", everything_on());
        old.status = Some(Arc::clone(&status));
        old.app_connected = true;
        old.update_connected_status();
        assert!(!status.read().unwrap().pch_available);
    }

    #[test]
    fn older_headsets_switch_off_what_they_cannot_use() {
        let mut s = wifi_session("PICO 4", everything_on());
        s.restrict_features();
        let c = &s.cfg;
        assert!(!c.desktop_clipboard);
        assert!(!c.pch_enabled && !c.pch_edge_capture && !c.dpvr_mode && !c.bit_depth_10);
        assert!(!c.stream_live_gaze && !c.enable_eye_tracking && !c.enable_face_tracking);
        assert_eq!(c.codec, VideoCodecType::KH265);

        let codec = s.wire_codec_config(VideoCodecConfig {
            gop: 90,
            bit_depth: VideoBitDepth::K10Bit as i32,
            ..Default::default()
        });
        assert_eq!(
            (codec.gop, codec.bit_depth),
            (0, VideoBitDepth::K8Bit as i32)
        );

        let json = r#"{"game":{"dpMode":1,"bitDepth":10},"connect":{"autoKmReverseControl":true},"desktop":{"clipboard":true}}"#;
        let v: serde_json::Value =
            serde_json::from_str(&s.restrict_config_json(json.into())).unwrap();
        assert_eq!(v["game"]["dpMode"], 0);
        assert_eq!(v["game"]["bitDepth"], 8);
        assert_eq!(v["connect"]["autoKmReverseControl"], false);
        assert_eq!(v["desktop"]["clipboard"], false);
    }

    #[test]
    fn space_pro_keeps_everything() {
        let mut s = wifi_session("swan", everything_on());
        s.restrict_features();
        assert_eq!(s.cfg.codec, VideoCodecType::KAv1);
        assert!(
            s.cfg.pch_enabled && s.cfg.dpvr_mode && s.cfg.bit_depth_10 && s.cfg.stream_live_gaze
        );
        let json = r#"{"game":{"bitDepth":10}}"#;
        assert_eq!(s.restrict_config_json(json.into()), json);
        let codec = s.wire_codec_config(VideoCodecConfig {
            gop: 90,
            ..Default::default()
        });
        assert_eq!(codec.gop, 90);
    }

    #[test]
    fn full_config_push_carries_the_live_clipboard_switch() {
        let (tx, rx) = watch::channel(false);
        let mut s = wifi_session("swan", everything_on()).with_clipboard(rx);
        s.restrict_features();
        let json = r#"{"desktop":{"sharpenRate":0.5,"clipboard":true}}"#;
        for enabled in [false, true] {
            tx.send_replace(enabled);
            let v: serde_json::Value =
                serde_json::from_str(&s.restrict_config_json(json.into())).unwrap();
            assert_eq!(v["desktop"]["clipboard"], enabled);
            assert_eq!(v["desktop"]["sharpenRate"], 0.5);
        }
    }

    #[test]
    fn connect10_uses_the_48_byte_header_unless_raw() {
        let mut cfg = ServerConfig::default();
        assert_eq!(
            cfg.video_packet_format(PeerProtocol::Modern).wire_type(),
            PackageType::KDynamicExtension
        );
        assert_eq!(
            cfg.video_packet_format(PeerProtocol::Connect10),
            VideoPacketFormat::Pico4Dynamic
        );
        cfg.package_type = PackageType::KRaw;
        assert_eq!(
            cfg.video_packet_format(PeerProtocol::Connect10).wire_type(),
            PackageType::KRaw
        );
    }

    #[test]
    fn advertised_version_follows_the_protocol() {
        let cfg = ServerConfig::default();
        assert_eq!(
            cfg.peer_app_info(PeerProtocol::Modern, None)
                .app_version_name,
            "20.6.7.8"
        );
        assert_eq!(
            cfg.peer_app_info(PeerProtocol::Modern, Some("2.5.7.5"))
                .app_version_name,
            "20.7.5.1"
        );
        assert_eq!(
            cfg.peer_app_info(PeerProtocol::Modern, Some("2.5.6.7"))
                .app_version_name,
            "20.6.7.8"
        );
        assert_eq!(
            cfg.peer_app_info(PeerProtocol::Connect10, None)
                .app_version_name,
            "10.6.7"
        );
        assert_eq!(
            cfg.peer_app_info(PeerProtocol::Connect10, Some("2.5.7.5"))
                .platform_type,
            cfg.app_info().platform_type
        );
    }
}

#[cfg(test)]
mod desktop_bitrate_tests {
    use super::*;

    #[test]
    fn unlocked_wifi_uses_the_setting_up_to_300() {
        assert_eq!(
            desktop_stream_bitrate(250_000, true, false, false, 204_800),
            250_000
        );
        assert_eq!(
            desktop_stream_bitrate(400_000, true, false, false, 204_800),
            300_000
        );
        assert_eq!(
            desktop_stream_bitrate(30_000, true, false, false, 204_800),
            30_000
        );
    }

    #[test]
    fn locked_stays_at_60_and_follows_a_lower_request() {
        assert_eq!(
            desktop_stream_bitrate(250_000, false, false, false, 204_800),
            60_000
        );
        assert_eq!(
            desktop_stream_bitrate(60_000, false, false, false, 40_000),
            40_000
        );
        assert_eq!(
            desktop_stream_bitrate(30_000, false, false, false, 0),
            30_000
        );
    }

    #[test]
    fn usb_and_vr_cap_the_unlocked_bitrate() {
        assert_eq!(
            desktop_stream_bitrate(250_000, true, true, false, 204_800),
            20_000
        );
        assert_eq!(
            desktop_stream_bitrate(250_000, true, false, true, 204_800),
            60_000
        );
    }
}

#[cfg(test)]
mod refresh_cap_tests {
    use super::*;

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
    }

    #[test]
    fn initial_multi_display_detect_nudges_wide_main_display_only() {
        let wide_main = DisplayInfo {
            display_id: "1".into(),
            main_display: true,
            current_resolution: Some(Resolution {
                width: 3072.0,
                height: 1920.0,
                scale: 1.0,
            }),
            ..Default::default()
        };
        let side = DisplayInfo {
            display_id: "201".into(),
            main_display: false,
            current_resolution: Some(Resolution {
                width: 2304.0,
                height: 1440.0,
                scale: 1.0,
            }),
            ..Default::default()
        };

        let (out, nudged) = prepare_initial_hmd_displays(
            HeadsetModel::PicoSpacePro,
            vec![side.clone(), wide_main.clone()],
        );
        assert_eq!(nudged.as_deref(), Some("1"));
        assert_eq!(out[0].current_resolution.unwrap().width, 2304.0);
        assert_eq!(out[1].current_resolution.unwrap().width, 2560.0);
        assert_eq!(out[1].current_resolution.unwrap().height, 1600.0);

        // A single display is untouched.
        let (single_out, single_nudged) =
            prepare_initial_hmd_displays(HeadsetModel::PicoSpacePro, vec![wide_main.clone()]);
        assert_eq!(single_nudged, None);
        assert_eq!(single_out[0].current_resolution.unwrap().width, 3072.0);

        // So is every other headset.
        for model in [
            HeadsetModel::Pico4Ultra,
            HeadsetModel::Pico4,
            HeadsetModel::Unknown,
        ] {
            let (out, nudged) =
                prepare_initial_hmd_displays(model, vec![side.clone(), wide_main.clone()]);
            assert_eq!(nudged, None);
            assert_eq!(out[1].current_resolution.unwrap().width, 3072.0);
        }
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
