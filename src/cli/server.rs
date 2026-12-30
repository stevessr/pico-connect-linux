use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use tracing::info;
use uuid::Uuid;

use pico_connect_linux::i18n::Locale;
use pico_connect_linux::media::encoder::{CaptureSource, EncoderBackend};
use pico_connect_linux::media::gpu::EncoderRouting;
use pico_connect_linux::proto::ps_rpc::package_config::PackageType;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use pico_connect_linux::runtime::{NetworkPriority, RuntimeState, start_server_runtime};
use pico_connect_linux::session::{ServerConfig, default_device_name};
use pico_connect_linux::vr::face_tracking::{FaceTrackingMode, VrcftOutputMode};
use pico_connect_linux::vr::session::{VrFrameSource, VrTrackingHub};
use pico_connect_linux::vr::steamvr_install::HandGestures;

use super::args::{
    Args, CaptureArg, CodecArg, EncoderArg, EncoderRoutingArg, NetworkPriorityArg, PackageArg,
    ProtocolArg, VrSourceArg,
};

fn build_server_config(args: Args) -> ServerConfig {
    let face_mode = match args.face_mode {
        1 => FaceTrackingMode::FaceOnly,
        2 => FaceTrackingMode::HybridFaceAndLips,
        4 => FaceTrackingMode::FaceAndLips,
        8 => FaceTrackingMode::LipsOnly,
        _ => FaceTrackingMode::HybridFaceAndLips,
    };

    ServerConfig {
        protocol: match args.protocol {
            ProtocolArg::Auto => pico_connect_linux::headset::ProtocolMode::Auto,
            ProtocolArg::Modern => pico_connect_linux::headset::ProtocolMode::Modern,
            ProtocolArg::Connect10 => pico_connect_linux::headset::ProtocolMode::Connect10,
        },
        service_id: format!("xre_{}", &Uuid::new_v4().to_string()[..8]),
        device_id: Uuid::new_v4().to_string(),
        device_name: args.name.unwrap_or_else(default_device_name),
        app_version_name: args.app_version,
        device_os_type: args.os_type,
        codec: match args.codec {
            CodecArg::H264 => VideoCodecType::KH264,
            CodecArg::H265 => VideoCodecType::KH265,
            CodecArg::Av1 => VideoCodecType::KAv1,
        },
        encoder_backend: match args.encoder {
            EncoderArg::Auto => EncoderBackend::Auto,
            EncoderArg::Nvenc => EncoderBackend::Nvenc,
            EncoderArg::Vaapi => EncoderBackend::Vaapi,
            EncoderArg::Vulkan => EncoderBackend::Vulkan,
            EncoderArg::Qsv => EncoderBackend::Qsv,
            EncoderArg::Vpl => EncoderBackend::Vpl,
            EncoderArg::Svt => EncoderBackend::Svt,
            EncoderArg::Software => EncoderBackend::Software,
        },
        encoder_gpu: args.encoder_gpu,
        encoder_routing: match args.encoder_routing {
            EncoderRoutingArg::Global => EncoderRouting::Global,
            EncoderRoutingArg::Nearest => EncoderRouting::Nearest,
        },
        display_encoders: args.display_encoder.into_iter().collect::<BTreeMap<_, _>>(),
        vr_encoder: args.vr_encoder,
        capture_source: match args.capture {
            CaptureArg::Auto => CaptureSource::Auto,
            CaptureArg::X11 => CaptureSource::X11,
            CaptureArg::Screencopy => CaptureSource::Screencopy,
            CaptureArg::Pipewire => CaptureSource::PipeWire,
            CaptureArg::Test => CaptureSource::TestPattern,
        },
        desktop_fps: args.desktop_fps,
        desktop_dynamic_resolution: args.desktop_dynamic_resolution,
        desktop_clipboard: args.desktop_clipboard,
        desktop_hdr: pico_connect_linux::desktop::hdr::DesktopHdr {
            enabled: !args.no_desktop_hdr,
            min_nits: args.desktop_hdr_min_nits,
            max_nits: args.desktop_hdr_max_nits,
            hdr10: !args.desktop_hdr_sdr,
        }
        .sanitized(),
        nvenc_vulkan_fallback: !args.no_nvenc_vulkan_fallback,
        qsv_low_power: !args.no_qsv_low_power,
        qsv_color: pico_connect_linux::media::encoder::QsvColor {
            bt601: args.qsv_bt601,
            full_range: args.qsv_full_range,
            p010: args.qsv_p010,
        },
        tuning: Default::default(),
        desktop_budget: Default::default(),
        desktop_bitrate_kbps: args
            .desktop_bitrate
            .clamp(5_000, pico_connect_linux::session::MAX_DESKTOP_BITRATE_KBPS),
        desktop_bitrate_unlock: args.desktop_bitrate_unlock,
        vr_width: args.vr_width,
        vr_height: args.vr_height,
        vr_fps: args.vr_fps,
        vr_bitrate_kbps: args.vr_bitrate,
        p4u_tcp_max_bitrate_kbps: pico_connect_linux::session::P4U_TCP_DEFAULT_MAX_BITRATE_KBPS,
        vr_resolution_preset: match args.vr_width {
            2160 if args.vr_height == 2160 => "p4u",
            0..=1800 => "smooth",
            1801..=2050 => "sd",
            2051..=2400 => "hd",
            2401..=2850 => "ultra",
            2851..=3300 => "uhd",
            3301..=3900 => "uhdplus",
            3901..=4750 => "legend",
            _ => "legendplus",
        }
        .to_string(),
        bit_depth_10: args.bit_depth_10,
        desktop_touch: args.touch_input,
        cursor_policy: args.cursor_policy,
        asw_enabled: args.asw,
        stream_live_gaze: !args.no_stream_live_gaze,
        super_resolution: args.super_resolution,
        sharpen_rate: args.sharpen_rate.min(100),
        desktop_sharpen_rate: args.desktop_sharpen.min(100),
        gamma: if args.gamma.is_finite() {
            args.gamma.clamp(0.5, 1.5)
        } else {
            1.0
        },
        color_mode: args.color_mode,
        auto_bitrate: args.auto_bitrate,
        frame_buffer: args.frame_buffer && !args.no_frame_buffer,
        performance_panel: args.performance_panel,
        pch_enabled: !args.no_pch,
        pch_edge_capture: !args.no_edge_capture,
        pch_edge: pico_connect_linux::desktop::pch_portal::PchEdge::All,
        experimental_niri_pch: args.experimental_niri_pch,
        sync_layout_to_os: true,
        package_type: match args.package {
            // Auto: default to kDynamicExtension and let the session downgrade to kDynamic for
            // 10.x headsets unless 10.6.7 DynamicExtension is explicitly selected.
            PackageArg::Auto => PackageType::KDynamicExtension,
            PackageArg::DynamicExtension => PackageType::KDynamicExtension,
            PackageArg::Dynamic => PackageType::KDynamic,
            PackageArg::Raw => PackageType::KRaw,
        },
        experimental_1067_dynamic_extension: matches!(args.package, PackageArg::DynamicExtension),
        vr_frame_source: match args.vr_source {
            VrSourceArg::Auto => VrFrameSource::Auto,
            VrSourceArg::Steamvr => VrFrameSource::SteamVrOnly,
            VrSourceArg::Test => VrFrameSource::TestScene,
        },
        enable_face_tracking: !args.no_face_tracking,
        face_tracking_mode: face_mode,
        vrcft_output_mode: VrcftOutputMode::VrcftStandalone,
        vrcft_eye_range_deg: 30.0,
        vrcft_eye_sync: true,
        enable_eye_tracking: !args.no_eye_tracking,
        enable_hand_tracking: !args.no_hand_tracking,
        enable_body_tracking: args.body_tracking,
        body_tracking_alg_mode: 1,
        body_tracker_mask: 0xFF,
        tracking_origin: match args.tracking_origin.trim().to_ascii_lowercase().as_str() {
            "eye" | "eye_level" => pico_connect_linux::vr::session::TrackingOriginLevel::EyeLevel,
            "stage" | "stage_level" => {
                pico_connect_linux::vr::session::TrackingOriginLevel::StageLevel
            }
            _ => pico_connect_linux::vr::session::TrackingOriginLevel::FloorLevel,
        },
        local_space_height: 0.0,
        height_offset_m: args.height_offset.clamp(-2.0, 2.0),
        hmd_pose_adjustment: Default::default(),
        left_ctrl_pose_adjustment: Default::default(),
        right_ctrl_pose_adjustment: Default::default(),
        hand_gestures: HandGestures {
            smoothing: !args.no_hand_smoothing,
            dashboard: !args.no_hand_gestures,
            click_stabilize: !args.no_hand_gestures,
            fist_grip: !args.no_hand_gestures,
        },
        dpvr_mode: args.dpvr,
        dpvr_clarity_mode: args.dpvr_clarity.clamp(1, 3),
        dpvr_color_mode: "default".to_string(),
        dpvr_gamma: 1.0,
        dpvr_rotation: args.dpvr_rotation.min(3),
        osc_enabled: !args.no_osc,
        audio_keep_pc_output: args.keep_pc_audio,
        audio_keep_pc_mic: args.keep_pc_mic,
        primary_display: args.primary_display,
        max_virtual_displays: args.max_virtual_displays.clamp(1, 31),
        virtual_display_fps: args.virtual_display_fps.clamp(60, 165),
        touch_enabled: if args.no_touch {
            Some(false)
        } else if args.touch || args.touch_output.is_some() {
            Some(true)
        } else {
            None
        },
        touch_output: if args.no_touch {
            None
        } else {
            args.touch_output
        },
        back_button_key: args.back_button_key.0,
        desktop_input_tuning: None,
        network_priority: if args.no_usb
            && !matches!(args.network_priority, NetworkPriorityArg::WiredFirst)
        {
            NetworkPriority::WirelessOnly
        } else {
            match args.network_priority {
                NetworkPriorityArg::WiredFirst => NetworkPriority::WiredFirst,
                NetworkPriorityArg::WirelessFirst => NetworkPriority::WirelessFirst,
                NetworkPriorityArg::WiredOnly => NetworkPriority::WiredOnly,
                NetworkPriorityArg::WirelessOnly => NetworkPriority::WirelessOnly,
            }
        },
        osc_target: args.osc_target,
    }
}

pub(super) async fn run_server(mut args: Args, locale: Locale) -> anyhow::Result<()> {
    let port = args.port;
    let enable_usb = !args.no_usb;
    let ipc_path = args.vr_ipc_socket.take().unwrap_or_else(|| {
        std::env::var("XDG_RUNTIME_DIR")
            .map(|d| PathBuf::from(d).join("pico-connect-vr.sock"))
            .unwrap_or_else(|_| PathBuf::from("/tmp/pico-connect-vr.sock"))
    });
    let cfg = build_server_config(args);

    let vr_hub = VrTrackingHub::new();
    let status = Arc::new(RwLock::new(RuntimeState::default()));

    let handle = start_server_runtime(
        cfg,
        port,
        enable_usb,
        Some(ipc_path),
        true,
        vr_hub,
        status,
    )
    .await?;

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        signal = tokio::signal::ctrl_c() => signal?,
        _ = terminate.recv() => {},
    }
    info!(
        "{}",
        locale.text("shutting down pico-connect-linux", "正在关闭 pico-connect-linux")
    );
    handle.shutdown().await
}
