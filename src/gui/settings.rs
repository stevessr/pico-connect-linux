//! GUI settings kept across launches in `$XDG_CONFIG_HOME/pico-connect-linux/gui.json`.
//!
//! Every frame the GUI compares a [`Settings`] snapshot with the last one written and saves
//! it shortly after it stops changing, so no control needs its own save call. Missing or
//! unknown fields fall back to the defaults, so older and newer files both load.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use pico_connect_linux::desktop::hdr::DesktopHdr;
use pico_connect_linux::desktop::pch_portal::PchEdge;
use pico_connect_linux::desktop::input::{CursorPolicy, DesktopInputTuning};
use pico_connect_linux::headset::ProtocolMode;
use pico_connect_linux::media::encoder::{CaptureSource, EncoderBackend};
use pico_connect_linux::media::gpu::{EncoderRouting, EncoderSelection};
use pico_connect_linux::proto::ps_rpc::package_config::PackageType;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use pico_connect_linux::runtime::NetworkPriority;
use pico_connect_linux::session::ServerConfig;
use pico_connect_linux::vr::face_tracking::{FaceTrackingMode, VrcftOutputMode};
use pico_connect_linux::vr::session::{
    PoseAdjustment, TrackingOriginLevel, VrFrameSource,
};
use pico_connect_linux::vr::steamvr_install::HandGestures;

use crate::state::{DEFAULT_PORT, Gui, Lang};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub lang: Option<String>,
    // Host
    pub device_name: String,
    pub app_version_name: Option<String>,
    pub device_os_type: String,
    pub port: u16,
    pub usb: bool,
    pub network_priority: NetworkPriority,
    pub protocol: ProtocolMode,
    // Encoding and streaming
    pub codec: i32,
    pub bit_depth_10: bool,
    pub encoder_backend: EncoderBackend,
    pub encoder_gpu: Option<String>,
    pub encoder_routing: EncoderRouting,
    pub display_encoders: BTreeMap<String, EncoderSelection>,
    pub vr_encoder: Option<EncoderSelection>,
    pub package_type: i32,
    pub experimental_1067_dynamic_extension: bool,
    pub capture_source: CaptureSource,
    pub desktop_fps: u32,
    pub desktop_dynamic_resolution: bool,
    pub desktop_clipboard: bool,
    pub desktop_hdr: DesktopHdr,
    pub nvenc_vulkan_fallback: bool,
    pub qsv_low_power: bool,
    pub qsv_color: pico_connect_linux::media::encoder::QsvColor,
    pub tuning: pico_connect_linux::media::encoder::PerformanceTuning,
    #[serde(alias = "desktop_bitrate_max_kbps")]
    pub desktop_bitrate_kbps: u32,
    pub desktop_bitrate_unlock: bool,
    pub desktop_budget: pico_connect_linux::desktop::budget::DesktopBudget,
    pub vr_width: u32,
    pub vr_height: u32,
    pub vr_fps: u32,
    pub vr_bitrate_kbps: u32,
    pub p4u_tcp_max_bitrate_kbps: u32,
    pub vr_resolution_preset: String,
    pub vr_frame_source: VrFrameSource,
    // Picture
    pub asw_enabled: bool,
    pub stream_live_gaze: bool,
    pub super_resolution: bool,
    pub auto_bitrate: bool,
    pub frame_buffer: bool,
    pub performance_panel: bool,
    pub sharpen_rate: u32,
    pub desktop_sharpen_rate: u32,
    pub gamma: f32,
    pub color_mode: String,
    // Audio
    pub audio_keep_pc_output: bool,
    pub audio_keep_pc_mic: bool,
    // Desktop and input
    pub pch_enabled: bool,
    pub sync_layout_to_os: bool,
    pub desktop_touch: bool,
    pub cursor_policy: Option<CursorPolicy>,
    pub primary_display: Option<String>,
    pub max_virtual_displays: usize,
    pub virtual_display_fps: u32,
    pub touch_enabled: Option<bool>,
    pub touch_output: Option<String>,
    pub back_button_key: Option<u16>,
    pub experimental_niri_pch: bool,
    pub desktop_input_tuning: Option<DesktopInputTuning>,
    pub edge_capture: bool,
    pub edge: PchEdge,
    // DP-VR
    pub dpvr_mode: bool,
    pub dpvr_clarity_mode: u32,
    pub dpvr_rotation: u32,
    // Face, eyes, hands
    pub face_tracking: bool,
    pub face_tracking_mode: FaceTrackingMode,
    pub eye_tracking: bool,
    pub hand_tracking: bool,
    pub body_tracking: bool,
    pub body_tracking_alg_mode: i32,
    pub body_tracker_mask: u32,
    pub tracking_origin: TrackingOriginLevel,
    pub local_space_height: f32,
    pub height_offset_m: f32,
    pub hmd_pose_adjustment: PoseAdjustment,
    pub left_ctrl_pose_adjustment: PoseAdjustment,
    pub right_ctrl_pose_adjustment: PoseAdjustment,
    pub hand_gestures: HandGestures,
    pub vrcft_output_mode: VrcftOutputMode,
    pub vrcft_eye_range_deg: f32,
    pub vrcft_eye_sync: bool,
    pub osc_enabled: bool,
    pub osc_target: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings::capture_config(&ServerConfig::default(), None, DEFAULT_PORT, true)
    }
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("pico-connect-linux").join("gui.json"))
}

impl Settings {
    fn capture_config(c: &ServerConfig, lang: Option<Lang>, port: u16, usb: bool) -> Self {
        Settings {
            lang: lang.map(|l| if l == Lang::Zh { "zh" } else { "en" }.to_owned()),
            device_name: c.device_name.clone(),
            app_version_name: c.app_version_name.clone(),
            device_os_type: c.device_os_type.clone(),
            port,
            usb,
            network_priority: c.network_priority,
            protocol: c.protocol,
            codec: c.codec as i32,
            bit_depth_10: c.bit_depth_10,
            encoder_backend: c.encoder_backend,
            encoder_gpu: c.encoder_gpu.clone(),
            encoder_routing: c.encoder_routing,
            display_encoders: c.display_encoders.clone(),
            vr_encoder: c.vr_encoder.clone(),
            package_type: c.package_type as i32,
            experimental_1067_dynamic_extension: c.experimental_1067_dynamic_extension,
            capture_source: c.capture_source,
            desktop_fps: c.desktop_fps,
            desktop_dynamic_resolution: c.desktop_dynamic_resolution,
            desktop_clipboard: c.desktop_clipboard,
            desktop_hdr: c.desktop_hdr,
            nvenc_vulkan_fallback: c.nvenc_vulkan_fallback,
            qsv_low_power: c.qsv_low_power,
            qsv_color: c.qsv_color,
            tuning: c.tuning,
            desktop_bitrate_kbps: c.desktop_bitrate_kbps,
            desktop_bitrate_unlock: c.desktop_bitrate_unlock,
            desktop_budget: c.desktop_budget.clone(),
            vr_width: c.vr_width,
            vr_height: c.vr_height,
            vr_fps: c.vr_fps,
            vr_bitrate_kbps: c.vr_bitrate_kbps,
            p4u_tcp_max_bitrate_kbps: c.p4u_tcp_max_bitrate_kbps,
            vr_resolution_preset: c.vr_resolution_preset.clone(),
            vr_frame_source: c.vr_frame_source,
            asw_enabled: c.asw_enabled,
            stream_live_gaze: c.stream_live_gaze,
            super_resolution: c.super_resolution,
            auto_bitrate: c.auto_bitrate,
            frame_buffer: c.frame_buffer,
            performance_panel: c.performance_panel,
            sharpen_rate: c.sharpen_rate,
            desktop_sharpen_rate: c.desktop_sharpen_rate,
            gamma: c.gamma,
            color_mode: c.color_mode.clone(),
            audio_keep_pc_output: c.audio_keep_pc_output,
            audio_keep_pc_mic: c.audio_keep_pc_mic,
            pch_enabled: c.pch_enabled,
            sync_layout_to_os: c.sync_layout_to_os,
            desktop_touch: c.desktop_touch,
            cursor_policy: c.cursor_policy,
            primary_display: c.primary_display.clone(),
            max_virtual_displays: c.max_virtual_displays,
            virtual_display_fps: c.virtual_display_fps,
            touch_enabled: c.touch_enabled,
            touch_output: c.touch_output.clone(),
            back_button_key: c.back_button_key,
            experimental_niri_pch: c.experimental_niri_pch,
            desktop_input_tuning: c.desktop_input_tuning.clone(),
            edge_capture: c.pch_edge_capture,
            edge: c.pch_edge,
            dpvr_mode: c.dpvr_mode,
            dpvr_clarity_mode: c.dpvr_clarity_mode,
            dpvr_rotation: c.dpvr_rotation,
            face_tracking: c.enable_face_tracking,
            face_tracking_mode: c.face_tracking_mode,
            eye_tracking: c.enable_eye_tracking,
            hand_tracking: c.enable_hand_tracking,
            body_tracking: c.enable_body_tracking,
            body_tracking_alg_mode: c.body_tracking_alg_mode,
            body_tracker_mask: c.body_tracker_mask,
            tracking_origin: c.tracking_origin,
            local_space_height: c.local_space_height,
            height_offset_m: c.height_offset_m,
            hmd_pose_adjustment: c.hmd_pose_adjustment,
            left_ctrl_pose_adjustment: c.left_ctrl_pose_adjustment,
            right_ctrl_pose_adjustment: c.right_ctrl_pose_adjustment,
            hand_gestures: c.hand_gestures,
            vrcft_output_mode: c.vrcft_output_mode,
            vrcft_eye_range_deg: c.vrcft_eye_range_deg,
            vrcft_eye_sync: c.vrcft_eye_sync,
            osc_enabled: c.osc_enabled,
            osc_target: c.osc_target.to_string(),
        }
    }

    /// The settings the GUI currently shows.
    pub fn capture(g: &Gui) -> Self {
        Settings::capture_config(&g.cfg, Some(g.lang), g.bind_port, g.enable_usb)
    }

    /// Put these settings into the GUI (before the server starts).
    pub fn apply(&self, g: &mut Gui) {
        let d = ServerConfig::default();
        let c = &mut g.cfg;
        c.protocol = self.protocol;
        c.device_name = self.device_name.clone();
        c.app_version_name = self.app_version_name.as_ref().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        c.device_os_type = self.device_os_type.clone();
        c.codec = VideoCodecType::try_from(self.codec).unwrap_or(d.codec);
        c.bit_depth_10 = self.bit_depth_10;
        c.encoder_backend = self.encoder_backend;
        c.encoder_gpu = self.encoder_gpu.clone();
        c.encoder_routing = self.encoder_routing;
        c.display_encoders = self
            .display_encoders
            .iter()
            .filter_map(|(k, v)| {
                let k = k.trim();
                (!k.is_empty()).then(|| (k.to_owned(), v.clone()))
            })
            .collect();
        c.vr_encoder = self.vr_encoder.clone();
        c.package_type = PackageType::try_from(self.package_type).unwrap_or(d.package_type);
        c.experimental_1067_dynamic_extension = self.experimental_1067_dynamic_extension;
        c.capture_source = self.capture_source;
        c.desktop_fps = if self.desktop_fps == 0 { 0 } else { self.desktop_fps.clamp(30, pico_connect_linux::refresh_rate::MAX_DESKTOP_FPS) };
        c.desktop_dynamic_resolution = self.desktop_dynamic_resolution;
        c.desktop_clipboard = self.desktop_clipboard;
        // No GUI switch: used whenever it can work (the Streaming page shows whether it can).
        c.desktop_hdr = DesktopHdr {
            enabled: true,
            ..self.desktop_hdr.sanitized()
        };
        c.nvenc_vulkan_fallback = self.nvenc_vulkan_fallback;
        c.qsv_low_power = self.qsv_low_power;
        c.qsv_color = self.qsv_color;
        c.tuning = self.tuning;
        c.desktop_budget = self.desktop_budget.clone();
        c.desktop_budget.normalize();
        c.desktop_bitrate_kbps = self.desktop_bitrate_kbps.clamp(5_000, pico_connect_linux::session::MAX_DESKTOP_BITRATE_KBPS);
        c.desktop_bitrate_unlock = self.desktop_bitrate_unlock;
        c.vr_width = self.vr_width.clamp(320, 8192) & !1;
        c.vr_height = self.vr_height.clamp(320, 8192) & !1;
        c.vr_fps = self.vr_fps;
        c.vr_bitrate_kbps = self.vr_bitrate_kbps.clamp(20_000, c.max_vr_bitrate_kbps());
        c.p4u_tcp_max_bitrate_kbps = self.p4u_tcp_max_bitrate_kbps.clamp(20_000, c.wireless_vr_initial_max_kbps());
        c.vr_resolution_preset = self.vr_resolution_preset.clone();
        c.vr_frame_source = self.vr_frame_source;
        c.asw_enabled = self.asw_enabled;
        c.stream_live_gaze = self.stream_live_gaze;
        c.super_resolution = self.super_resolution;
        c.auto_bitrate = self.auto_bitrate;
        c.frame_buffer = self.frame_buffer;
        c.performance_panel = self.performance_panel;
        c.sharpen_rate = self.sharpen_rate.min(100);
        c.desktop_sharpen_rate = self.desktop_sharpen_rate.min(100);
        c.gamma = if self.gamma.is_finite() {
            self.gamma.clamp(0.5, 1.5)
        } else {
            d.gamma
        };
        c.color_mode = self.color_mode.clone();
        c.audio_keep_pc_output = self.audio_keep_pc_output;
        c.audio_keep_pc_mic = self.audio_keep_pc_mic;
        c.pch_enabled = self.pch_enabled;
        c.sync_layout_to_os = self.sync_layout_to_os;
        c.desktop_touch = self.desktop_touch;
        c.cursor_policy = self.cursor_policy;
        c.primary_display = self.primary_display.as_ref().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        c.max_virtual_displays = self.max_virtual_displays.clamp(1, 31);
        c.virtual_display_fps = self.virtual_display_fps.clamp(60, 165);
        g.virtual_fps = c.virtual_display_fps;
        c.touch_enabled = self.touch_enabled;
        c.touch_output = self.touch_output.as_ref().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        c.back_button_key = self.back_button_key.filter(|v| (1..=248).contains(v));
        c.experimental_niri_pch = self.experimental_niri_pch;
        c.desktop_input_tuning = self.desktop_input_tuning.clone().map(DesktopInputTuning::normalized);
        c.pch_edge_capture = self.edge_capture;
        c.pch_edge = self.edge;
        c.dpvr_mode = self.dpvr_mode;
        c.dpvr_clarity_mode = self.dpvr_clarity_mode.clamp(1, 3);
        c.dpvr_rotation = self.dpvr_rotation.min(3);
        c.enable_face_tracking = self.face_tracking;
        c.face_tracking_mode = self.face_tracking_mode;
        c.enable_eye_tracking = self.eye_tracking;
        c.enable_hand_tracking = self.hand_tracking;
        c.enable_body_tracking = self.body_tracking;
        c.network_priority = self.network_priority;
        c.body_tracking_alg_mode = self.body_tracking_alg_mode;
        c.body_tracker_mask = self.body_tracker_mask;
        c.tracking_origin = self.tracking_origin;
        c.local_space_height = self.local_space_height;
        c.height_offset_m = self.height_offset_m;
        c.hmd_pose_adjustment = self.hmd_pose_adjustment;
        c.left_ctrl_pose_adjustment = self.left_ctrl_pose_adjustment;
        c.right_ctrl_pose_adjustment = self.right_ctrl_pose_adjustment;
        c.hand_gestures = self.hand_gestures;
        c.vrcft_output_mode = self.vrcft_output_mode;
        c.vrcft_eye_range_deg = self.vrcft_eye_range_deg.clamp(0.0, 90.0);
        c.vrcft_eye_sync = self.vrcft_eye_sync;
        c.osc_enabled = self.osc_enabled;
        c.osc_target = self
            .osc_target
            .parse::<SocketAddr>()
            .unwrap_or(d.osc_target);
        g.clamp_bitrate();

        g.bind_port = self.port;
        g.enable_usb = g.cfg.network_priority != NetworkPriority::WirelessOnly && self.usb;
        match self.lang.as_deref() {
            Some("zh") => g.lang = Lang::Zh,
            Some("en") => g.lang = Lang::En,
            _ => {}
        }
        if !g.demo {
            g.lang.sync_locale();
        }
        g.sync_fields();
    }

    pub fn load() -> Option<Self> {
        let bytes = std::fs::read(path()?).ok()?;
        match serde_json::from_slice(&bytes) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(err = %e, "{}", pico_connect_linux::i18n::tr("ignoring unreadable GUI settings", "忽略无法读取的 GUI 设置"));
                None
            }
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let p = path().ok_or_else(|| std::io::Error::other("No XDG_CONFIG_HOME or HOME"))?;
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(p, serde_json::to_vec_pretty(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_json() {
        let s = Settings {
            nvenc_vulkan_fallback: false,
            qsv_low_power: false,
            protocol: ProtocolMode::Connect10,
            desktop_clipboard: true,
            edge: PchEdge::Left,
            encoder_backend: EncoderBackend::Qsv,
            qsv_color: pico_connect_linux::media::encoder::QsvColor { bt601: true, full_range: true, p010: true },
            tuning: pico_connect_linux::media::encoder::PerformanceTuning::performance(),
            encoder_gpu: Some("0000:00:02.0".into()),
            encoder_routing: EncoderRouting::Nearest,
            display_encoders: BTreeMap::from([
                ("HDMI-A-1".into(), EncoderSelection::new(EncoderBackend::Nvenc, None)),
                ("eDP-1".into(), EncoderSelection::new(EncoderBackend::Qsv, Some("0000:00:02.0".into()))),
            ]),
            vr_encoder: Some(EncoderSelection::new(EncoderBackend::Nvenc, Some("0000:01:00.0".into()))),
            face_tracking_mode: FaceTrackingMode::LipsOnly,
            capture_source: CaptureSource::PipeWire,
            codec: VideoCodecType::KAv1 as i32,
            app_version_name: Some("10.6.7".into()),
            experimental_1067_dynamic_extension: true,
            p4u_tcp_max_bitrate_kbps: 90_000,
            max_virtual_displays: 10,
            virtual_display_fps: 75,
            touch_enabled: Some(true),
            cursor_policy: Some(CursorPolicy::OnInput),
            touch_output: Some("DP-1".into()),
            back_button_key: None,
            desktop_input_tuning: Some(DesktopInputTuning { shared: pico_connect_linux::desktop::input::StickProfile { scroll_speed: 1.7, stick_points: vec![[0.4, 0.2], [0.8, 0.9]], ..Default::default() }, ..Default::default() }),
            ..Default::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"edge\":\"left\""));
        assert!(json.contains("\"capture_source\":\"pipe_wire\""));
        assert!(serde_json::from_str::<Settings>(&json).unwrap() == s);
    }

    #[test]
    fn partial_or_unknown_fields_fall_back_to_defaults() {
        let s: Settings = serde_json::from_str(r#"{"vr_fps": 120, "future_option": 1}"#).unwrap();
        assert_eq!(s.vr_fps, 120);
        assert!(s.nvenc_vulkan_fallback);
        assert!(s.qsv_low_power);
        assert_eq!(s.qsv_color, Default::default());
        assert_eq!(s.tuning, Default::default());
        let legacy_tuning: Settings = serde_json::from_str(
            r#"{"tuning": {"cross_gpu_dmabuf": "vulkan", "vkraw_async": true}}"#,
        )
        .unwrap();
        assert!(legacy_tuning.tuning.vkraw_async);
        assert_eq!(
            legacy_tuning.tuning.cross_gpu_dmabuf,
            pico_connect_linux::media::encoder::CrossGpuDmabufMode::Vulkan
        );
        assert_eq!(
            legacy_tuning.tuning.vr_perf_profile,
            pico_connect_linux::media::encoder::VrPerfProfile::Balanced
        );
        assert_eq!(
            legacy_tuning.tuning.tcp_busy_poll,
            pico_connect_linux::media::encoder::TcpBusyPollMode::Balanced
        );
        assert!(legacy_tuning.tuning.pin_pcores);
        assert!(legacy_tuning.tuning.rt_priority);
        assert!(legacy_tuning.tuning.precise_frame_wait);
        assert!(legacy_tuning.tuning.intra_refresh);
        assert!(s.auto_bitrate);
        assert!(!serde_json::from_str::<Settings>(r#"{"auto_bitrate":false}"#).unwrap().auto_bitrate);
        assert!(!s.desktop_clipboard);
        assert_eq!(s.protocol, ProtocolMode::Auto);
        assert!(s.edge_capture);
        assert!(!s.experimental_1067_dynamic_extension);
        assert_eq!(s.edge, PchEdge::All);
        assert_eq!(s.p4u_tcp_max_bitrate_kbps, 120_000);
        assert_eq!(s.virtual_display_fps, 90);
        assert_eq!(s.touch_enabled, None);
        assert_eq!(s.cursor_policy, None);
        assert_eq!(s.desktop_input_tuning, None);
        assert_eq!(s.encoder_routing, EncoderRouting::Global);
        assert!(s.display_encoders.is_empty());
        assert_eq!(s.vr_encoder, None);
        assert_eq!(s.desktop_hdr, DesktopHdr::default());
        let s: Settings = serde_json::from_str(r#"{"desktop_hdr": {"max_nits": 210.0}}"#).unwrap();
        assert!(s.desktop_hdr.enabled && s.desktop_hdr.hdr10);
        assert_eq!(
            (s.desktop_hdr.min_nits, s.desktop_hdr.max_nits),
            (0.0, 210.0)
        );
        assert!(serde_json::from_str::<Settings>(r#"{"edge": "diagonal"}"#).is_err());
    }

    #[test]
    fn desktop_target_accepts_fork_and_upstream_settings() {
        let old: Settings = serde_json::from_str(r#"{"desktop_bitrate_kbps": 30000}"#).unwrap();
        assert_eq!(old.desktop_bitrate_kbps, 30_000);
        let new: Settings = serde_json::from_str(r#"{"desktop_bitrate_max_kbps": 20000}"#).unwrap();
        assert_eq!(new.desktop_bitrate_kbps, 20_000);
    }
}
