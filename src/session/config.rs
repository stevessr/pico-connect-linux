use super::*;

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
    pub tuning: crate::media::encoder::PerformanceTuning,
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
    /// VR sharpening intensity `0..=100` (default: 20).
    pub sharpen_rate: u32,
    /// Desktop sharpening intensity `0..=100` (official default: 0).
    pub desktop_sharpen_rate: u32,
    /// Display gamma `0.5..=1.5` (official default: 1.0; neutralized to 1.0 on 10.6.x).
    pub gamma: f32,
    /// Color mode (`"default"`, `"vivid"`, `"bright"`, `"natural"`; forced to `"default"` on 10.6.x).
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
    /// Default refresh rate (Hz) for newly created virtual displays (default 90, clamped 60..=165).
    pub virtual_display_fps: u32,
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
    pub(super) fn wire_video_codec_config(self, mut codec: VideoCodecConfig) -> VideoCodecConfig {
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
            tuning: Default::default(),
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
            virtual_display_fps: crate::desktop::virtual_display::DEFAULT_VIRTUAL_DISPLAY_FPS,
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
    pub(super) fn vr_eye_rates(&self, fixed_aadt: bool, usb_speed: Option<UsbLinkSpeed>) -> (u32, u32) {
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
        if let Some(v) = self.app_version_name.as_deref() {
            return v;
        }
        match self.protocol {
            crate::headset::ProtocolMode::Connect10 => {
                if peer_name.is_some_and(is_p4u_device_name) {
                    "10.6.6"
                } else {
                    crate::headset::PeerProtocol::Connect10.app_version_name()
                }
            }
            crate::headset::ProtocolMode::Modern => DEFAULT_APP_VERSION,
            crate::headset::ProtocolMode::Auto => {
                if peer_name.is_some_and(is_p4u_device_name) {
                    "10.6.6"
                } else {
                    DEFAULT_APP_VERSION
                }
            }
        }
    }

    /// Resolve the advertised `PICOConnectAppInfo.app_version_name`, incorporating Channel 0
    /// `ServiceInfo.service_version` when no explicit version override is set.
    pub fn reported_app_version_for_service(
        &self,
        peer_name: Option<&str>,
        hmd_service_version: Option<&str>,
    ) -> String {
        if let Some(v) = self.app_version_name.as_deref() {
            return v.to_owned();
        }
        match self.protocol {
            crate::headset::ProtocolMode::Connect10 => {
                self.reported_app_version(peer_name).to_owned()
            }
            crate::headset::ProtocolMode::Modern => crate::headset::PeerProtocol::Modern
                .app_version_name_for_service(hmd_service_version),
            crate::headset::ProtocolMode::Auto => {
                let base = self.reported_app_version(peer_name);
                match hmd_service_version.and_then(crate::headset::PeerProtocol::from_service_version)
                {
                    Some(crate::headset::PeerProtocol::Connect10) => "10.6.6".to_owned(),
                    Some(crate::headset::PeerProtocol::Modern) if base == DEFAULT_APP_VERSION => {
                        crate::headset::PeerProtocol::Modern
                            .app_version_name_for_service(hmd_service_version)
                    }
                    _ => base.to_owned(),
                }
            }
        }
    }

    /// Allocation-free protocol profile resolution matching
    /// `ProtocolProfile::from_version(&self.reported_app_version_for_service(peer_name, hmd_service_version))`.
    pub fn protocol_profile_for_service(
        &self,
        peer_name: Option<&str>,
        hmd_service_version: Option<&str>,
    ) -> ProtocolProfile {
        if let Some(v) = self.app_version_name.as_deref() {
            return ProtocolProfile::from_version(v);
        }
        match self.protocol {
            crate::headset::ProtocolMode::Connect10 => {
                ProtocolProfile::from_version(self.reported_app_version(peer_name))
            }
            crate::headset::ProtocolMode::Modern => ProtocolProfile::Modern20,
            crate::headset::ProtocolMode::Auto => {
                if peer_name.is_some_and(is_p4u_device_name) {
                    return ProtocolProfile::Legacy10;
                }
                if hmd_service_version
                    .and_then(crate::headset::PeerProtocol::from_service_version)
                    == Some(crate::headset::PeerProtocol::Connect10)
                {
                    ProtocolProfile::Legacy10
                } else {
                    ProtocolProfile::Modern20
                }
            }
        }
    }

    pub fn protocol_profile(&self, peer_name: Option<&str>) -> ProtocolProfile {
        ProtocolProfile::from_version(self.reported_app_version(peer_name))
    }

    /// Apply wire-compatible settings to a runtime copy, not the user's saved preferences.
    pub fn restrict_protocol_features(&mut self, peer_name: Option<&str>) {
        self.restrict_protocol_features_for(self.protocol_profile(peer_name));
    }

    pub fn restrict_protocol_features_for(&mut self, profile: ProtocolProfile) {
        if !profile.modern() {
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

    pub(super) fn uses_experimental_1067_extension(&self, peer_name: Option<&str>) -> bool {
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
        let modern = self.protocol_profile(peer_name).modern();
        let bit_depth = if modern { self.effective_bit_depth() } else { 8 };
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
        // Verified in 10.6.6 libstreaming_server.so: AADTModuleGLES::UpdatePicConfig and
        // OesCopyModuleImpl::UpdateImageProcessingParam only apply sharpening; bright/saturation/
        // contrast/gamma are unused in shaders, and VideoRenderOpenXR::ParseImageParam ignores
        // colorMode ("vivid"/"natural" do not exist). Keep legacy 10.x wire values neutral.
        let effective_gamma = if !modern {
            1.0
        } else if self.dpvr_mode {
            dpvr_gamma as f64
        } else {
            0.9 * (gamma as f64)
        };
        let effective_saturation = if modern { 1.2 } else { 1.0 };
        let effective_color = if !modern {
            "default"
        } else if self.dpvr_mode {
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
            "saturation": effective_saturation,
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
        let modern = self.protocol_profile(peer_name).modern();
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
