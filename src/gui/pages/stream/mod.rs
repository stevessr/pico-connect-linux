use rune::{El, row};
use rune_kit::{Button, ButtonVariant, Kit};

mod bitrate;
pub(crate) use bitrate::Bitrate;
mod budget;
mod desktop;
mod encoding;
mod gamut;
mod shared;
mod vr;

use pico_connect_linux::media::encoder::EncoderBackend;
use pico_connect_linux::media::gpu::EncoderRouting;
use pico_connect_linux::proto::ps_rpc::package_config::PackageType;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;

use crate::state::Gui;
// Re-imported in scope for child modules (`budget.rs` uses `super::*`).
use crate::ui::{explained, group, info, item, muted, slider_item, switch};

type Panel = (&'static str, &'static str, El);

fn mbps_to_kbps(value: f64, min: u32, max: u32) -> u32 {
    ((value * 1000.0).round() as u32).clamp(min, max)
}

pub fn show_wifi_cap(s: &Gui) -> bool {
    !s.modern_protocol() || s.cfg.uses_fixed_aadt(s.peer_name())
        || (s.cfg.app_version_name.is_none() && s.peer_name().is_none())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamTab {
    Vr,
    Desktop,
    Shared,
}

impl StreamTab {
    pub const ALL: [Self; 3] = [Self::Vr, Self::Desktop, Self::Shared];

    pub fn label(self, s: &Gui) -> &'static str {
        match self {
            Self::Vr => "VR",
            Self::Desktop => s.t("桌面", "Desktop"),
            Self::Shared => s.t("配置", "Configuration"),
        }
    }

    pub fn panels(self, s: &Gui, k: &Kit, layer: &mut Vec<El>) -> Vec<Panel> {
        match self {
            Self::Vr => vr::vr_panels(s, k, layer),
            Self::Desktop => desktop::desktop_panels(s, k, layer),
            Self::Shared => shared::shared_panels(s, k, layer),
        }
    }
}

pub fn view(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> crate::ui::PageContent {
    let actions = row()
        .gap(10.0)
        .child(Button::new(s.t("载入 P4U 推荐配置", "Load P4U baseline"))
            .variant(ButtonVariant::Outline)
            .on_press(|s: &mut Gui| s.request(crate::feedback::Action::Baseline))
            .build(k).key("load-profile"))
        .child(
            Button::new(s.t("同步画质到头显", "Send picture settings"))
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut Gui| s.push_config_with_toast())
                .build(k).key("push-picture"),
        );

    crate::ui::page(
        k,
        s.stream_tab.label(s),
        Some(actions),
        s.stream_tab.panels(s, k, layer),
    )
}

pub(crate) fn apply_profile(s: &mut Gui) {
    // Keep the user-selected protocol version; loading a tuning preset is independent.
    s.cfg.codec = VideoCodecType::KH265;
    s.cfg.bit_depth_10 = false;
    s.cfg.encoder_backend = EncoderBackend::Auto;
    s.cfg.encoder_gpu = None;
    s.cfg.encoder_routing = EncoderRouting::Global;
    s.cfg.display_encoders.clear();
    s.cfg.vr_encoder = None;
    s.cfg.package_type = PackageType::KDynamicExtension; // Automatically falls back on 10.6.6 / 10.6.7.
    s.cfg.experimental_1067_dynamic_extension = false;
    s.cfg.vr_width = pico_connect_linux::session::P4U_PER_EYE_RES;
    s.cfg.vr_height = pico_connect_linux::session::P4U_PER_EYE_RES;
    s.cfg.vr_resolution_preset = "p4u".into();
    s.cfg.vr_fps = 90;
    s.cfg.vr_bitrate_kbps = pico_connect_linux::session::P4U_TCP_DEFAULT_MAX_BITRATE_KBPS;
    s.cfg.p4u_tcp_max_bitrate_kbps = pico_connect_linux::session::P4U_TCP_DEFAULT_MAX_BITRATE_KBPS;
    s.cfg.dpvr_mode = false;
    s.cfg.asw_enabled = false;
    s.cfg.frame_buffer = false;
    s.cfg.stream_live_gaze = false;
    s.cfg.enable_eye_tracking = false;
    s.cfg.enable_face_tracking = false;
    s.cfg.enable_hand_tracking = true;
    s.cfg.desktop_fps = pico_connect_linux::refresh_rate::DEFAULT_DESKTOP_FPS;
    s.cfg.nvenc_vulkan_fallback = true;
    s.cfg.qsv_low_power = true;
    s.cfg.qsv_color = Default::default();
    s.cfg.desktop_bitrate_kbps = 30_000;
    s.cfg.desktop_budget = Default::default();
    s.clamp_bitrate();
    s.sync_fields();
}
