use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell as ClapShell, generate};
use clap_complete_nushell::Nushell;
use tracing::info;
use uuid::Uuid;

use pico_connect_linux::desktop::input::{CursorPolicy, parse_back_button_key};
use pico_connect_linux::desktop::virtual_display::{
    DEFAULT_MAX_VIRTUAL_DISPLAYS, VirtualDisplayManager,
};
use pico_connect_linux::i18n::Locale;
use pico_connect_linux::media::encoder::{CaptureSource, EncoderBackend};
use pico_connect_linux::media::gpu::{EncoderRouting, EncoderSelection};
use pico_connect_linux::proto::ps_rpc::package_config::PackageType;
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use pico_connect_linux::runtime::{NetworkPriority, RuntimeState, start_server_runtime};
use pico_connect_linux::session::{ServerConfig, default_device_name};
use pico_connect_linux::vr::face_tracking::{FaceTrackingMode, VrcftOutputMode};
use pico_connect_linux::vr::session::{VrFrameSource, VrTrackingHub};
use pico_connect_linux::vr::steamvr_install::{
    HandGestures, inspect_steamvr_status, install_and_register_steamvr, unregister_steamvr,
    write_driver_full_config,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BackButtonKeyArg(Option<u16>);

fn parse_back_button_key_arg(raw: &str) -> Result<BackButtonKeyArg, String> {
    parse_back_button_key(raw).map(BackButtonKeyArg)
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ProtocolArg {
    /// Per headset: PICO 4 / 4 Ultra use 10.6, PICO Space Pro uses 20
    Auto,
    /// PICO Connect 20.x
    Modern,
    /// PICO Connect 10.6.x (PICO 4, PICO 4 Ultra)
    Connect10,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CodecArg {
    H264,
    H265,
    Av1,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum EncoderArg {
    Auto,
    Nvenc,
    Vaapi,
    Vulkan,
    Qsv,
    Vpl,
    Svt,
    Software,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum EncoderRoutingArg {
    Global,
    Nearest,
}

fn parse_backend_name(raw: &str) -> Result<EncoderBackend, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(EncoderBackend::Auto),
        "nvenc" => Ok(EncoderBackend::Nvenc),
        "vaapi" => Ok(EncoderBackend::Vaapi),
        "vulkan" => Ok(EncoderBackend::Vulkan),
        "qsv" => Ok(EncoderBackend::Qsv),
        "vpl" => Ok(EncoderBackend::Vpl),
        "svt" | "svt_hevc" | "svt-hevc" => Ok(EncoderBackend::Svt),
        "software" | "sw" => Ok(EncoderBackend::Software),
        other => Err(pico_connect_linux::tr_fmt!(
            "unknown encoder backend '{other}' (expected auto, nvenc, qsv, vpl, vaapi, vulkan, svt, software)",
            "未知的编码器后端 '{other}'（应为 auto、nvenc、qsv、vpl、vaapi、vulkan、svt 或 software）"
        )),
    }
}

fn parse_encoder_selection(raw: &str) -> Result<EncoderSelection, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(pico_connect_linux::i18n::tr(
            "encoder selection cannot be empty",
            "编码器选择不能为空",
        ).into());
    }
    let (backend_str, gpu) = match trimmed.split_once(':') {
        Some((b, g)) => {
            let gpu = g.trim();
            if gpu.is_empty() {
                return Err(pico_connect_linux::tr_fmt!(
                    "missing GPU after ':' in '{raw}'",
                    "'{raw}' 中 ':' 后缺少 GPU 标识"
                ));
            }
            (b, Some(gpu.to_owned()))
        }
        None => (trimmed, None),
    };
    let backend = parse_backend_name(backend_str)?;
    Ok(EncoderSelection::new(backend, gpu))
}

fn parse_display_encoder(raw: &str) -> Result<(String, EncoderSelection), String> {
    let (output, spec) = raw
        .split_once('=')
        .ok_or_else(|| pico_connect_linux::tr_fmt!(
            "expected OUTPUT=BACKEND[:GPU], got '{raw}'",
            "应为 OUTPUT=BACKEND[:GPU] 格式，实际收到 '{raw}'"
        ))?;
    let output = output.trim();
    if output.is_empty() {
        return Err(pico_connect_linux::tr_fmt!(
            "missing display output name before '=' in '{raw}'",
            "'{raw}' 中 '=' 前缺少显示器输出名称"
        ));
    }
    let sel = parse_encoder_selection(spec)?;
    Ok((output.to_owned(), sel))
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CaptureArg {
    Auto,
    X11,
    Pipewire,
    Screencopy,
    Test,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PackageArg {
    Auto,
    DynamicExtension,
    Dynamic,
    Raw,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum VrSourceArg {
    Auto,
    Steamvr,
    Test,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum NetworkPriorityArg {
    WiredFirst,
    WirelessFirst,
    WiredOnly,
    WirelessOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CompletionShellArg {
    Bash,
    Zsh,
    Fish,
    #[value(alias = "nu", alias = "nsh")]
    Nushell,
    Powershell,
    Elvish,
}

#[derive(Debug, Parser)]
#[command(
    name = "pico-connect-linux",
    about = "Linux PICO Connect (v20.6.7) Desktop, SteamVR Direct-Mode & Face Tracking protocol server"
)]
struct Args {
    /// Device name shown inside PICO Connect on the headset (defaults to `<hostname> (Linux)`)
    #[arg(long)]
    name: Option<String>,

    /// Advertised PICO Connect desktop application version (e.g. 10.6.6 for a 10.6.6 headset)
    #[arg(long)]
    app_version: Option<String>,

    /// Advertised OS type ("Windows" unlocks BOTH Desktop & VR modes on PICO headsets)
    #[arg(long, default_value = "Windows")]
    os_type: String,

    /// TCP service port to bind (default 56137 for firewall rules; 0 = OS ephemeral port)
    #[arg(long, default_value_t = 56137)]
    port: u16,

    /// Video codec (default H.265 / HEVC for sharp high-resolution VR & Desktop)
    #[arg(long, value_enum, default_value_t = CodecArg::H265)]
    codec: CodecArg,

    /// Hardware/software encoder backend
    #[arg(long, value_enum, default_value_t = EncoderArg::Auto)]
    encoder: EncoderArg,

    /// Encoding GPU PCI address (0000:00:02.0) or DRM node (/dev/dri/renderD128)
    #[arg(long)]
    encoder_gpu: Option<String>,

    /// GPU routing policy across physical displays and VR (global = one GPU for all; nearest = per-display DRM GPU + independent VR GPU)
    #[arg(long, value_enum, default_value_t = EncoderRoutingArg::Global)]
    encoder_routing: EncoderRoutingArg,

    /// Per-display encoder/GPU override as OUTPUT=BACKEND[:GPU] (repeatable, e.g. HDMI-A-1=nvenc, eDP-1=qsv:0000:00:02.0)
    #[arg(long = "display-encoder", value_name = "OUTPUT=BACKEND[:GPU]", value_parser = parse_display_encoder)]
    display_encoder: Vec<(String, EncoderSelection)>,

    /// Independent VR encoder/GPU override as BACKEND[:GPU] (e.g. nvenc, qsv:0000:00:02.0, auto)
    #[arg(long, value_name = "BACKEND[:GPU]", value_parser = parse_encoder_selection)]
    vr_encoder: Option<EncoderSelection>,

    /// Desktop capture backend
    #[arg(long, value_enum, default_value_t = CaptureArg::Auto)]
    capture: CaptureArg,

    /// Primary display output name (e.g. eDP-1, DP-1, HDMI-A-1; defaults to built-in eDP-* display on niri/DRM)
    #[arg(long)]
    primary_display: Option<String>,

    /// Video packetization mode (explicit dynamic-extension opts into experimental TLV for --app-version 10.6.7)
    #[arg(long, value_enum, default_value_t = PackageArg::Auto)]
    package: PackageArg,

    /// Desktop FPS ceiling (default 0 = follow each display, up to 240)
    #[arg(long, default_value_t = pico_connect_linux::refresh_rate::DEFAULT_DESKTOP_FPS)]
    desktop_fps: u32,

    /// Share new text, HTML, RTF and image clipboard offers in both directions (PICO Connect 20).
    #[arg(long)]
    desktop_clipboard: bool,

    /// Stream HDR physical monitors as SDR (no scanout capture through pico-kms-fd)
    #[arg(long)]
    no_desktop_hdr: bool,

    /// Desktop HDR: signal level shown as black on the headset, nits
    #[arg(long, default_value_t = 0.0)]
    desktop_hdr_min_nits: f32,

    /// Desktop HDR: brightness limit, the signal level shown as full panel white, nits
    #[arg(long, default_value_t = 320.0)]
    desktop_hdr_max_nits: f32,

    /// Desktop HDR: send the mapped picture as SDR instead of HDR10 (headset HDR mode off)
    #[arg(long)]
    desktop_hdr_sdr: bool,

    /// Most desktop bitrate (kbps) given to the headset's request (Wi-Fi allows up to 60000,
    /// USB 20000)
    #[arg(long, default_value_t = 60_000)]
    desktop_bitrate: u32,

    /// Wi-Fi desktop streams use --desktop-bitrate up to 300000 instead of at most the
    /// headset's request and 60000 (not on USB, not while VR is streaming)
    #[arg(long)]
    desktop_bitrate_unlock: bool,

    /// Experimental adaptive encoded desktop resolution
    #[arg(long)]
    desktop_dynamic_resolution: bool,

    /// Disable desktop NVENC Vulkan conversion; try SHM RGB, then external encoding
    #[arg(long)]
    no_nvenc_vulkan_fallback: bool,

    /// Disable QSV high-efficiency bypass (VDENC); use standard QSV pipeline
    #[arg(long)]
    no_qsv_low_power: bool,

    /// Use the BT.601 matrix instead of BT.709 on native QSV desktops
    #[arg(long)]
    qsv_bt601: bool,

    /// Use full instead of limited YUV range on native QSV desktops
    #[arg(long)]
    qsv_full_range: bool,

    /// Use 10-bit P010 SDR for QSV HEVC desktops (modern protocol only)
    #[arg(long)]
    qsv_p010: bool,

    /// VR per-eye width (up to 8192; 3840 -> 1600 ET-AADT native 4K-class fovea sharpness)
    #[arg(long, default_value_t = 3840)]
    vr_width: u32,

    /// VR per-eye height (up to 8192; 3840 -> 1600 ET-AADT native 4K-class fovea sharpness)
    #[arg(long, default_value_t = 3840)]
    vr_height: u32,

    /// VR target FPS (72 / 90 / 120)
    #[arg(long, default_value_t = 90)]
    vr_fps: u32,

    /// VR total bitrate ceiling across both eyes in kbps (experimental maximum 1,200,000)
    #[arg(long, default_value_t = 200_000)]
    vr_bitrate: u32,

    /// Enable 10-bit HEVC encoding (effective when --codec h265)
    #[arg(long)]
    bit_depth_10: bool,

    /// Desktop touch input: headset presses become touches (KDE)
    #[arg(long)]
    touch_input: bool,

    /// Enable SSW / ASW half-frame-rate interpolation on headset
    #[arg(long)]
    asw: bool,

    /// Wi-Fi VR: keep the sharp (foveated) region in the centre instead of following the gaze
    #[arg(long)]
    no_stream_live_gaze: bool,

    /// Enable headset-side Super Resolution
    #[arg(long)]
    super_resolution: bool,

    /// VR sharpening intensity (0..100, default 20 for clean detail without micro-shimmer)
    #[arg(long, default_value_t = 20)]
    sharpen_rate: u32,

    /// Desktop sharpening intensity (0..100, official default 0)
    #[arg(long, default_value_t = 0)]
    desktop_sharpen: u32,

    /// Display gamma (0.5..1.5, official default 1.0)
    #[arg(long, default_value_t = 1.0)]
    gamma: f32,

    /// Color mode (default, vivid, bright, natural)
    #[arg(long, default_value = "default")]
    color_mode: String,

    /// Adapt VR bitrate on TCP (default on; use --auto-bitrate=false for fixed bitrate)
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, require_equals = true,
        default_value_t = true, default_missing_value = "true")]
    auto_bitrate: bool,

    /// Enable frame buffering on headset (off by default to avoid 2-frame latency/jitter)
    #[arg(long)]
    frame_buffer: bool,

    /// Disable frame buffering (kept for compatibility; off is already default)
    #[arg(long)]
    no_frame_buffer: bool,

    /// Show headset performance overlay panel
    #[arg(long)]
    performance_panel: bool,

    /// Disable PC-to-HMD reverse keyboard/mouse sharing (PCH)
    #[arg(long)]
    no_pch: bool,

    /// Do not arm Wayland edge crossing (moving the mouse past a desktop edge into the headset)
    #[arg(long)]
    no_edge_capture: bool,

    /// [Experimental] Enable PC-to-HMD reverse keyboard/mouse sharing on niri (prefers Wayland native Plan A, falls back to evdev EVIOCGRAB Plan B)
    #[arg(long, alias = "niri-pch")]
    experimental_niri_pch: bool,

    /// Opt in to native single-contact touch input on niri instead of the mouse pointer (off by default)
    #[arg(long, conflicts_with = "no_touch")]
    touch: bool,

    /// Force mouse pointer mode even when PICO_TOUCH_OUTPUT is set (default is already mouse pointer)
    #[arg(long, conflicts_with = "touch")]
    no_touch: bool,

    /// Target niri output for native touch (e.g. eDP-1, DP-1, or auto for adaptive routing; implies --touch)
    #[arg(long, value_name = "OUTPUT", conflicts_with = "no_touch")]
    touch_output: Option<String>,

    /// Follow the headset ray on hover or only during clicks, drags and scrolling
    #[arg(long, value_enum)]
    cursor_policy: Option<CursorPolicy>,

    /// Key mapped from the controller Back button in desktop mode (e.g. esc, backspace, back, enter, none, or evdev keycode 1..=248)
    #[arg(long, value_name = "KEY", default_value = "esc", value_parser = parse_back_button_key_arg)]
    back_button_key: BackButtonKeyArg,

    /// VR frame source (auto = SteamVR Direct-Mode / Vulkan SHM with 6DoF test scene fallback)
    #[arg(long, value_enum, default_value_t = VrSourceArg::Auto)]
    vr_source: VrSourceArg,

    /// Disable PICO Face Tracking
    #[arg(long)]
    no_face_tracking: bool,

    /// PICO Face Tracking mode (1=Face52, 2=HybridFace+Lips+Eye, 4=Face+Lips, 8=LipsOnly)
    #[arg(long, default_value_t = 2)]
    face_mode: i32,

    /// Disable PICO Eye Tracking
    #[arg(long)]
    no_eye_tracking: bool,

    /// Disable PICO Hand Tracking passthrough (enabled by default for Space Pro / controller-less mode)
    #[arg(long)]
    no_hand_tracking: bool,

    /// Turn off One Euro smoothing of bare hands and their ray in the SteamVR driver
    #[arg(long)]
    no_hand_smoothing: bool,

    /// Enable PICO Body Tracking (Motion Tracker 24-joint FBT -> 8 SteamVR generic trackers)
    #[arg(long)]
    body_tracking: bool,

    /// Tracking origin level (eye, floor, stage)
    #[arg(long, value_name = "ORIGIN", default_value = "floor")]
    tracking_origin: String,

    /// VR play-space height offset in meters
    #[arg(long, default_value_t = 0.0)]
    height_offset: f32,

    /// Turn off the bare-hand gestures in the SteamVR driver (left palm-up pinch for the
    /// Dashboard, steady pinch clicks, fist as grip); the headset's own pinch values are used
    #[arg(long)]
    no_hand_gestures: bool,

    /// Enable lossless DisplayPort Direct Mode (DP-VR: 5176x2804@90Hz via Vulkan DRM Lease, no video encoding)
    #[arg(long)]
    dpvr: bool,

    /// DP-VR clarity mode (1 = 2800x2588, 2 = 4200x3882 AADT, 3 = 5600x5176 ET-AADT)
    #[arg(long, default_value_t = 3)]
    dpvr_clarity: u32,

    /// DP-VR eye panel rotation inside 5176x2800 frame (0 = 90 CW, 1 = 90 CCW, 2 = 0 deg, 3 = 180 deg)
    #[arg(long, default_value_t = 0)]
    dpvr_rotation: u32,

    /// VRChat OSC UDP target for face & eye tracking
    #[arg(long, default_value = "127.0.0.1:9000")]
    osc_target: SocketAddr,

    /// Disable VRChat OSC forwarding
    #[arg(long)]
    no_osc: bool,

    /// While streaming, keep playing audio on the PC's own output too (default: headset only)
    #[arg(long)]
    keep_pc_audio: bool,

    /// While streaming, keep the PC's default microphone (default: use the headset microphone)
    #[arg(long)]
    keep_pc_mic: bool,

    /// Disable automatic USB bulk watcher
    #[arg(long)]
    no_usb: bool,

    /// Network priority policy (default wired-first: Ethernet LAN, then USB, then Wi-Fi)
    #[arg(long, value_enum, default_value_t = NetworkPriorityArg::WiredFirst)]
    network_priority: NetworkPriorityArg,

    /// PICO Connect protocol to speak with headsets
    #[arg(long, value_enum, default_value_t = ProtocolArg::Auto)]
    protocol: ProtocolArg,

    /// Path for the local Unix socket streaming 6DoF + Face/Eye tracking JSON lines
    #[arg(long)]
    vr_ipc_socket: Option<PathBuf>,

    /// Install & register SteamVR Linux OpenVR driver and exit
    #[arg(long)]
    install_steamvr: bool,

    /// Also install optional legacy Vulkan implicit capture layer when used with --install-steamvr
    #[arg(long)]
    with_vk_layer: bool,

    /// Unregister SteamVR Linux OpenVR driver and exit
    #[arg(long)]
    unregister_steamvr: bool,

    /// Maximum number of virtual displays allowed (default 3; can be raised up to 31)
    #[arg(long, global = true, default_value_t = DEFAULT_MAX_VIRTUAL_DISPLAYS)]
    max_virtual_displays: usize,

    /// Generate shell completions (bash, zsh, fish, nushell/nsh, powershell, elvish) and exit
    #[arg(long, value_enum, value_name = "SHELL")]
    completions: Option<CompletionShellArg>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Manage niri virtual displays (list, create, delete)
    #[command(alias = "vd")]
    VirtualDisplay {
        #[command(subcommand)]
        action: VirtualDisplayCmd,
    },
}

#[derive(Debug, Subcommand)]
enum VirtualDisplayCmd {
    /// List virtual displays and their current state
    #[command(alias = "ls")]
    List,
    /// Create and enable a virtual display (optional WxH, defaults to 1920x1080)
    Create {
        /// Resolution as WxH (e.g. 2560x1440)
        #[arg(value_name = "WxH", default_value = "1920x1080")]
        resolution: String,
    },
    /// Disable a virtual display (e.g. Virtual-1), or all active virtual displays if omitted
    #[command(alias = "off")]
    Disable {
        /// Optional output name (e.g. Virtual-1 or 1); omit to disable all
        #[arg(value_name = "OUTPUT")]
        output: Option<String>,
    },
    /// Delete a virtual display (e.g. Virtual-3), or remove all virtual displays if omitted
    #[command(alias = "rm")]
    Delete {
        /// Optional output name (e.g. Virtual-3 or 3); omit to delete all
        #[arg(value_name = "OUTPUT")]
        output: Option<String>,
    },
}

fn parse_resolution_arg(spec: &str, locale: Locale) -> anyhow::Result<(u32, u32)> {
    let trimmed = spec.trim();
    let (w_str, h_str) = trimmed.split_once(['x', 'X']).ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            match locale {
                Locale::En => format!("invalid resolution '{spec}'; expected WxH (e.g. 1920x1080)"),
                Locale::ZhCn => format!("无效分辨率 '{spec}'；应为 宽x高 格式（例如 1920x1080）"),
            }
        )
    })?;
    let w: u32 = w_str.trim().parse().map_err(|_| {
        anyhow::anyhow!(
            "{}",
            match locale {
                Locale::En => format!("invalid width in resolution '{spec}'"),
                Locale::ZhCn => format!("分辨率 '{spec}' 中的宽度无效"),
            }
        )
    })?;
    let h: u32 = h_str.trim().parse().map_err(|_| {
        anyhow::anyhow!(
            "{}",
            match locale {
                Locale::En => format!("invalid height in resolution '{spec}'"),
                Locale::ZhCn => format!("分辨率 '{spec}' 中的高度无效"),
            }
        )
    })?;
    anyhow::ensure!(
        (320..=4096).contains(&w) && (240..=4096).contains(&h),
        "{}",
        match locale {
            Locale::En => {
                format!("resolution {w}x{h} out of supported range (320..=4096 x 240..=4096)")
            }
            Locale::ZhCn => {
                format!("分辨率 {w}x{h} 超出支持范围 (320..=4096 x 240..=4096)")
            }
        }
    );
    Ok((w & !1, h & !1))
}

const ZH_CN_ARG_HELP: &[(&str, &str)] = &[
    ("name", "在头显端 PICO 互联中显示的设备名称（默认为 `<主机名> (Linux)`）"),
    ("app_version", "对外通告的 PICO 互联桌面端版本号（例如针对 10.6.6 头显使用 10.6.6）"),
    ("os_type", "对外通告的操作系统类型（\"Windows\" 可在 PICO 头显上同时解锁桌面串流与 VR 模式）"),
    ("port", "绑定的 TCP 服务端口（默认 56137，便于配置防火墙规则；0 = 由系统分配临时端口）"),
    ("codec", "视频编码格式（默认 H.265 / HEVC，以获得清晰的高分辨率 VR 与桌面画质）"),
    ("encoder", "硬件/软件编码器后端"),
    ("encoder_gpu", "编码显卡 PCI 地址（0000:00:02.0）或 DRM 节点（/dev/dri/renderD128）"),
    ("encoder_routing", "多显卡调度策略（global = 全局统一；nearest = 按显示器物理接口就近分配，VR 独立使用渲染卡）"),
    ("display_encoder", "按显示器单独指定编码器与显卡，格式为 OUTPUT=BACKEND[:GPU]（可重复，例如 HDMI-A-1=nvenc、eDP-1=qsv:0000:00:02.0）"),
    ("vr_encoder", "独立指定 VR 编码器与显卡，格式为 BACKEND[:GPU]（例如 nvenc、qsv:0000:00:02.0、auto）"),
    ("capture", "桌面捕获后端"),
    ("primary_display", "主显示器输出名称（例如 eDP-1、DP-1、HDMI-A-1；在 niri/DRM 上默认使用内置 eDP-* 显示器）"),
    ("package", "视频分包模式（配合 --app-version 10.6.7 显式选择 dynamic-extension 可启用实验性 TLV）"),
    ("desktop_fps", "桌面串流帧率上限（默认 0 = 分别跟随各显示器，最高 240）"),
    ("desktop_clipboard", "双向共享新的文本、HTML、RTF 和图片剪贴板内容（PICO 互联 20）"),
    ("no_desktop_hdr", "将 HDR 物理显示器按 SDR 串流（不通过 pico-kms-fd 捕获扫描输出）"),
    ("desktop_hdr_min_nits", "桌面 HDR：头显上显示为纯黑的信号亮度（尼特）"),
    ("desktop_hdr_max_nits", "桌面 HDR：亮度上限，头显上显示为满幅纯白的信号亮度（尼特）"),
    ("desktop_hdr_sdr", "桌面 HDR：将映射后的画面按 SDR 发送而非 HDR10（关闭头显 HDR 模式）"),
    ("desktop_bitrate", "桌面串流允许分配给头显请求的最大码率（kbps；Wi-Fi 最高 60000，USB 为 20000）"),
    ("desktop_bitrate_unlock", "Wi-Fi 桌面串流允许使用最高 300000 kbps 的 --desktop-bitrate，而不再受限于头显请求与 60000（不适用于 USB，也不在 VR 串流期间生效）"),
    ("desktop_dynamic_resolution", "实验性自适应桌面编码分辨率"),
    ("no_nvenc_vulkan_fallback", "关闭桌面 NVENC Vulkan 转换；尝试共享内存 RGB，失败仍可使用外部编码器"),
    ("no_qsv_low_power", "关闭 QSV 高效能旁路（VDENC），改用标准 QSV 编码管线"),
    ("qsv_bt601", "原生 QSV 桌面使用 BT.601 矩阵（默认 BT.709）"),
    ("qsv_full_range", "原生 QSV 桌面使用全范围 YUV（默认有限范围）"),
    ("qsv_p010", "QSV HEVC 桌面使用 10 位 P010 SDR（仅现代协议）"),
    ("vr_width", "VR 单眼宽度（最高 8192；3840 -> 1600 ET-AADT 原生 4K 级中心注视点清晰度）"),
    ("vr_height", "VR 单眼高度（最高 8192；3840 -> 1600 ET-AADT 原生 4K 级中心注视点清晰度）"),
    ("vr_fps", "VR 目标帧率（72 / 90 / 120）"),
    ("vr_bitrate", "VR 双眼总码率上限（kbps；实验性最高 1,200,000）"),
    ("bit_depth_10", "启用 10-bit HEVC 编码（仅在 --codec h265 时生效）"),
    ("touch_input", "桌面触屏输入：头显按压作为触摸事件发送（KDE）"),
    ("asw", "在头显端启用 SSW / ASW 半帧率插帧"),
    ("no_stream_live_gaze", "无线 VR：将高清晰度注视点区域固定在画面中心，而不随视线移动"),
    ("super_resolution", "启用头显端超分辨率"),
    ("sharpen_rate", "VR 锐化强度（0..100，默认 20 以保留清晰细节且避免微闪烁）"),
    ("desktop_sharpen", "桌面锐化强度（0..100，官方默认 0）"),
    ("gamma", "显示 Gamma（0.5..1.5，官方默认 1.0）"),
    ("color_mode", "色彩模式（default、vivid、bright、natural）"),
    ("auto_bitrate", "TCP VR 动态码率（默认开启；--auto-bitrate=false 固定码率）"),
    ("frame_buffer", "启用头显端帧缓冲（默认关闭以避免 2 帧延迟与抖动）"),
    ("no_frame_buffer", "禁用帧缓冲（仅为兼容保留；默认已关闭）"),
    ("performance_panel", "显示头显性能统计浮窗"),
    ("no_pch", "禁用 PC 到头显的反向键鼠共享（PCH）"),
    ("no_edge_capture", "不启用 Wayland 屏幕边缘穿越（鼠标移出桌面边缘进入头显）"),
    ("experimental_niri_pch", "实验性开启 niri 下的 PC 到头显键鼠反向共享（优先 Wayland 原生方案 A，失败时退化为 evdev 方案 B）"),
    ("touch", "主动开启 niri 下的原生单指触摸输入，替代鼠标指针（默认关闭）"),
    ("no_touch", "强制使用鼠标指针模式，忽略 PICO_TOUCH_OUTPUT（默认即为鼠标指针模式）"),
    ("touch_output", "指定 niri 下原生触摸输入的目标显示器输出名称（例如 eDP-1、DP-1，或 auto 自适应路由；会自动启用 --touch）"),
    ("cursor_policy", "电脑光标跟随头显射线：always 始终跟随，on-input 仅在点击、拖动或滚动时跟随"),
    ("back_button_key", "桌面模式下手柄返回键映射的按键（如 esc、backspace、back、enter、none 或 evdev 键码 1..=248，默认为 esc）"),
    ("vr_source", "VR 画面源（auto = SteamVR 直连模式 / Vulkan 共享内存，失败时回退至 6DoF 测试场景）"),
    ("no_face_tracking", "禁用 PICO 面部追踪"),
    ("face_mode", "PICO 面部追踪模式（1=Face52, 2=混合面部+唇部+眼动, 4=面部+唇部, 8=仅唇部）"),
    ("no_eye_tracking", "禁用 PICO 眼动追踪"),
    ("no_hand_tracking", "禁用 PICO 手势追踪透传（针对 Space Pro / 无手柄模式默认启用）"),
    ("no_hand_smoothing", "关闭 SteamVR 驱动中裸手及其射线的 One Euro 平滑防抖"),
    ("body_tracking", "启用 PICO 体感追踪（Motion Tracker 24 关节全身追踪 -> 8 个 SteamVR 通用追踪器）"),
    ("tracking_origin", "追踪原点模式（eye、floor、stage）"),
    ("height_offset", "VR 游玩空间高度微调（米）"),
    ("no_hand_gestures", "关闭 SteamVR 驱动中的裸手手势（左手掌心朝上捏合打开菜单、稳定捏合点击、握拳作为握把）；改用头显自身的捏合值"),
    ("dpvr", "启用无损 DisplayPort 直连模式（DP-VR：通过 Vulkan DRM Lease 输出 5176x2804@90Hz，无需视频编码）"),
    ("dpvr_clarity", "DP-VR 清晰度档位（1 = 2800x2588, 2 = 4200x3882 AADT, 3 = 5600x5176 ET-AADT）"),
    ("dpvr_rotation", "DP-VR 5176x2800 帧内单眼面板旋转方向（0 = 顺时针 90°, 1 = 逆时针 90°, 2 = 0°, 3 = 180°）"),
    ("osc_target", "用于面部与眼动追踪的 VRChat OSC UDP 目标地址"),
    ("no_osc", "禁用 VRChat OSC 转发"),
    ("keep_pc_audio", "串流时同时保留电脑本机音频输出（默认仅头显输出）"),
    ("keep_pc_mic", "串流时保留电脑默认麦克风（默认切换为头显麦克风）"),
    ("no_usb", "禁用自动 USB 批量传输监听"),
    ("network_priority", "网络优先策略（默认 wired-first：有线 LAN → USB → Wi-Fi）"),
    ("protocol", "与头显通信时使用的 PICO 互联协议（auto、modern、connect10）"),
    ("vr_ipc_socket", "输出 6DoF 与面部/眼动追踪 JSON Lines 的本地 Unix 套接字路径"),
    ("install_steamvr", "安装并注册 SteamVR Linux OpenVR 驱动后退出"),
    ("with_vk_layer", "与 --install-steamvr 联用时，同时安装可选的传统 Vulkan 隐式捕获层"),
    ("unregister_steamvr", "注销 SteamVR Linux OpenVR 驱动后退出"),
    ("max_virtual_displays", "允许的最大虚拟显示器数量（默认 3，最高可设为 31）"),
    ("completions", "生成指定 Shell 的自动补全脚本（bash、zsh、fish、nushell/nsh、powershell、elvish）后退出"),
];

fn generate_completions<W: std::io::Write>(
    shell: CompletionShellArg,
    cmd: &mut clap::Command,
    out: &mut W,
) {
    let bin_name = "pico-connect-linux";
    match shell {
        CompletionShellArg::Bash => generate(ClapShell::Bash, cmd, bin_name, out),
        CompletionShellArg::Zsh => generate(ClapShell::Zsh, cmd, bin_name, out),
        CompletionShellArg::Fish => generate(ClapShell::Fish, cmd, bin_name, out),
        CompletionShellArg::Powershell => generate(ClapShell::PowerShell, cmd, bin_name, out),
        CompletionShellArg::Elvish => generate(ClapShell::Elvish, cmd, bin_name, out),
        CompletionShellArg::Nushell => generate(Nushell, cmd, bin_name, out),
    }
}

fn build_command(locale: Locale) -> clap::Command {
    let mut cmd = Args::command();
    if locale != Locale::ZhCn {
        return cmd;
    }

    cmd = cmd
        .about("Linux 端 PICO 互联 (v20.6.7) 桌面串流、SteamVR 直连模式与面部追踪协议服务端")
        .help_template("{about-with-newline}\n用法: {usage}\n\n{all-args}{after-help}")
        .subcommand_help_heading("子命令")
        .disable_help_flag(true)
        .arg(
            clap::Arg::new("help")
                .short('h')
                .long("help")
                .global(true)
                .action(clap::ArgAction::Help)
                .help("打印帮助信息")
                .help_heading("选项"),
        );

    for (id, help) in ZH_CN_ARG_HELP {
        cmd = cmd.mut_arg(*id, |a| a.help(*help).help_heading("选项"));
    }

    cmd = cmd.mut_subcommand("virtual-display", |sub| {
        sub.about("管理 niri 虚拟显示器（list、create、delete）")
            .help_template("{about-with-newline}\n用法: {usage}\n\n{all-args}{after-help}")
            .subcommand_help_heading("子命令")
            .mut_subcommand("list", |s| {
                s.about("列出虚拟显示器及其当前状态")
                    .help_template("{about-with-newline}\n用法: {usage}\n\n{all-args}{after-help}")
            })
            .mut_subcommand("create", |s| {
                s.about("创建并启用虚拟显示器（可选 宽x高，默认 1920x1080）")
                    .help_template("{about-with-newline}\n用法: {usage}\n\n{all-args}{after-help}")
                    .mut_arg("resolution", |a| {
                        a.help("分辨率，格式为 宽x高（例如 2560x1440）")
                            .help_heading("参数")
                    })
            })
            .mut_subcommand("disable", |s| {
                s.about("禁用指定虚拟显示器（例如 Virtual-1）；省略则禁用全部")
                    .help_template("{about-with-newline}\n用法: {usage}\n\n{all-args}{after-help}")
                    .mut_arg("output", |a| {
                        a.help("可选输出名称（例如 Virtual-1 或 1）；省略则禁用全部")
                            .help_heading("参数")
                    })
            })
            .mut_subcommand("delete", |s| {
                s.about("删除指定虚拟显示器（例如 Virtual-3）；省略则删除全部")
                    .help_template("{about-with-newline}\n用法: {usage}\n\n{all-args}{after-help}")
                    .mut_arg("output", |a| {
                        a.help("可选输出名称（例如 Virtual-3 或 3）；省略则删除全部")
                            .help_heading("参数")
                    })
            })
    });

    cmd
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    pico_connect_linux::desktop::gst_pipeline::run_if_requested();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "pico_connect_linux=info".into()),
        )
        .init();

    let locale = Locale::detect();
    Locale::set_current(locale);
    let matches = build_command(locale).get_matches();
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    if let Some(shell) = args.completions {
        let mut cmd = build_command(locale);
        generate_completions(shell, &mut cmd, &mut std::io::stdout());
        return Ok(());
    }

    if args.install_steamvr {
        let dp_mode = if args.dpvr {
            args.dpvr_clarity.clamp(1, 3)
        } else {
            0
        };
        let (eff_w, eff_h) = match dp_mode {
            1 => (2800, 2588),
            2 => (4200, 3882),
            3 => (5600, 5176),
            _ => (
                args.vr_width.clamp(320, 8192) & !1,
                args.vr_height.clamp(320, 8192) & !1,
            ),
        };
        let eff_fps = if dp_mode > 0 {
            90
        } else {
            args.vr_fps.clamp(30, 144)
        };
        let _ = write_driver_full_config(eff_w, eff_h, eff_fps, dp_mode, args.dpvr_rotation);
        let msg = install_and_register_steamvr(args.with_vk_layer)?;
        match locale {
            Locale::En => println!("{msg}"),
            Locale::ZhCn => {
                if msg.contains("Vulkan") {
                    println!("SteamVR 驱动已安装并注册（同时安装了可选的回退 Vulkan 捕获层）");
                } else {
                    println!("SteamVR 驱动已安装并注册（内置原生直连模式 API）");
                }
            }
        }
        let st = inspect_steamvr_status();
        match locale {
            Locale::En => {
                println!("Driver dir: {}", st.driver_dir.display());
                println!("Registered: {}", st.driver_registered);
            }
            Locale::ZhCn => {
                println!("驱动目录: {}", st.driver_dir.display());
                println!("已注册: {}", if st.driver_registered { "是" } else { "否" });
            }
        }
        return Ok(());
    }
    if args.unregister_steamvr {
        let msg = unregister_steamvr()?;
        match locale {
            Locale::En => println!("{msg}"),
            Locale::ZhCn => println!("已注销 SteamVR 驱动及 Vulkan 捕获层"),
        }
        return Ok(());
    }
    if let Some(Commands::VirtualDisplay { action }) = &args.command {
        match action {
            VirtualDisplayCmd::List => {
                let items = VirtualDisplayManager::list_niri_virtual_displays()?;
                if items.is_empty() {
                    println!(
                        "{}",
                        locale.text("No virtual displays found in niri", "niri 中未找到虚拟显示器")
                    );
                } else {
                    for (name, active) in items {
                        match active {
                            Some((w, h, mhz, x, y)) => {
                                let hz = mhz as f64 / 1000.0;
                                let state = locale.text("enabled", "已启用");
                                println!("{name}\t{state}\t{w}x{h}@{hz:.3}Hz\tpos=({x},{y})");
                            }
                            None => {
                                let state = locale.text("disabled", "已禁用");
                                println!("{name}\t{state}");
                            }
                        }
                    }
                }
            }
            VirtualDisplayCmd::Create { resolution } => {
                let (w, h) = parse_resolution_arg(resolution, locale)?;
                let info = VirtualDisplayManager::create_niri_virtual_display_standalone(
                    w,
                    h,
                    60,
                    args.max_virtual_displays,
                )
                .await?;
                match locale {
                    Locale::En => {
                        println!("Created virtual display: {} ({w}x{h})", info.display_name)
                    }
                    Locale::ZhCn => {
                        println!("已创建虚拟显示器: {} ({w}x{h})", info.display_name)
                    }
                }
            }
            VirtualDisplayCmd::Disable { output } => {
                let disabled =
                    VirtualDisplayManager::disable_niri_virtual_displays(output.as_deref())?;
                if disabled.is_empty() {
                    println!(
                        "{}",
                        locale.text("No active virtual displays to disable", "没有可禁用的活动虚拟显示器")
                    );
                } else {
                    match locale {
                        Locale::En => println!("Disabled virtual display(s): {}", disabled.join(", ")),
                        Locale::ZhCn => println!("已禁用虚拟显示器: {}", disabled.join(", ")),
                    }
                }
            }
            VirtualDisplayCmd::Delete { output } => {
                let removed = VirtualDisplayManager::delete_niri_virtual_displays(output.as_deref())?;
                if removed.is_empty() {
                    println!(
                        "{}",
                        locale.text("No active virtual displays to delete", "没有可删除的活动虚拟显示器")
                    );
                } else {
                    match locale {
                        Locale::En => println!("Deleted virtual display(s): {}", removed.join(", ")),
                        Locale::ZhCn => println!("已删除虚拟显示器: {}", removed.join(", ")),
                    }
                }
            }
        }
        return Ok(());
    }

    let face_mode = match args.face_mode {
        1 => FaceTrackingMode::FaceOnly,
        2 => FaceTrackingMode::HybridFaceAndLips,
        4 => FaceTrackingMode::FaceAndLips,
        8 => FaceTrackingMode::LipsOnly,
        _ => FaceTrackingMode::HybridFaceAndLips,
    };

    let cfg = ServerConfig {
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
        desktop_budget: Default::default(),
        desktop_bitrate_kbps: args.desktop_bitrate.clamp(5_000, pico_connect_linux::session::MAX_DESKTOP_BITRATE_KBPS),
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
        network_priority: if args.no_usb && !matches!(args.network_priority, NetworkPriorityArg::WiredFirst) {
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
    };

    let ipc_path = args.vr_ipc_socket.unwrap_or_else(|| {
        std::env::var("XDG_RUNTIME_DIR")
            .map(|d| PathBuf::from(d).join("pico-connect-vr.sock"))
            .unwrap_or_else(|_| PathBuf::from("/tmp/pico-connect-vr.sock"))
    });

    let vr_hub = VrTrackingHub::new();
    let status = Arc::new(RwLock::new(RuntimeState::default()));

    let handle = start_server_runtime(
        cfg,
        args.port,
        !args.no_usb,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_vr_auto_bitrate_defaults_on_and_accepts_legacy_flag_and_opt_out() {
        assert!(Args::try_parse_from(["pico-connect-linux"]).unwrap().auto_bitrate);
        assert!(Args::try_parse_from(["pico-connect-linux", "--auto-bitrate"]).unwrap().auto_bitrate);
        assert!(!Args::try_parse_from(["pico-connect-linux", "--auto-bitrate=false"]).unwrap().auto_bitrate);
    }

    #[test]
    fn cli_virtual_display_args_and_default_limit() {
        let def = Args::try_parse_from(["pico-connect-linux"]).unwrap();
        assert_eq!(def.max_virtual_displays, 3);
        assert!(def.command.is_none());

        let list = Args::try_parse_from(["pico-connect-linux", "vd", "ls"]).unwrap();
        assert!(matches!(
            list.command,
            Some(Commands::VirtualDisplay {
                action: VirtualDisplayCmd::List
            })
        ));

        let dis_all =
            Args::try_parse_from(["pico-connect-linux", "vd", "disable"]).unwrap();
        assert!(matches!(
            dis_all.command,
            Some(Commands::VirtualDisplay {
                action: VirtualDisplayCmd::Disable { output: None }
            })
        ));

        let dis_one =
            Args::try_parse_from(["pico-connect-linux", "vd", "off", "Virtual-1"]).unwrap();
        match dis_one.command {
            Some(Commands::VirtualDisplay {
                action: VirtualDisplayCmd::Disable { output },
            }) => assert_eq!(output.as_deref(), Some("Virtual-1")),
            other => panic!("unexpected command: {other:?}"),
        }

        let del_all =
            Args::try_parse_from(["pico-connect-linux", "virtual-display", "delete"]).unwrap();
        assert!(matches!(
            del_all.command,
            Some(Commands::VirtualDisplay {
                action: VirtualDisplayCmd::Delete { output: None }
            })
        ));

        let del_one =
            Args::try_parse_from(["pico-connect-linux", "vd", "rm", "Virtual-2"]).unwrap();
        match del_one.command {
            Some(Commands::VirtualDisplay {
                action: VirtualDisplayCmd::Delete { output },
            }) => assert_eq!(output.as_deref(), Some("Virtual-2")),
            other => panic!("unexpected command: {other:?}"),
        }

        let create_def = Args::try_parse_from([
            "pico-connect-linux",
            "vd",
            "create",
            "--max-virtual-displays",
            "6",
        ])
        .unwrap();
        assert_eq!(create_def.max_virtual_displays, 6);
        match create_def.command {
            Some(Commands::VirtualDisplay {
                action: VirtualDisplayCmd::Create { resolution },
            }) => assert_eq!(resolution, "1920x1080"),
            other => panic!("unexpected command: {other:?}"),
        }

        let create_custom =
            Args::try_parse_from(["pico-connect-linux", "virtual-display", "create", "2560x1440"])
                .unwrap();
        match create_custom.command {
            Some(Commands::VirtualDisplay {
                action: VirtualDisplayCmd::Create { resolution },
            }) => assert_eq!(resolution, "2560x1440"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn clipboard_is_opt_in() {
        assert!(
            !Args::try_parse_from(["pico-connect-linux"])
                .unwrap()
                .desktop_clipboard
        );
        assert!(
            Args::try_parse_from(["pico-connect-linux", "--desktop-clipboard"])
                .unwrap()
                .desktop_clipboard
        );
    }

    #[test]
    fn completions_generate_for_every_shell() {
        let nu = Args::try_parse_from(["pico-connect-linux", "--completions", "nu"]).unwrap();
        assert_eq!(nu.completions, Some(CompletionShellArg::Nushell));
        for shell in CompletionShellArg::value_variants() {
            let mut cmd = build_command(Locale::En);
            let mut buf = Vec::new();
            generate_completions(*shell, &mut cmd, &mut buf);
            let script = String::from_utf8(buf).unwrap();
            assert!(script.contains("pico-connect-linux"), "{shell:?}");
        }
    }

    #[test]
    fn parse_resolution_arg_validates_and_aligns() {
        assert_eq!(parse_resolution_arg("1920x1080", Locale::En).unwrap(), (1920, 1080));
        assert_eq!(parse_resolution_arg("2561X1441", Locale::ZhCn).unwrap(), (2560, 1440));
        assert!(parse_resolution_arg("100x100", Locale::En).is_err());
        let zh_err = parse_resolution_arg("invalid", Locale::ZhCn)
            .unwrap_err()
            .to_string();
        assert!(zh_err.contains("无效分辨率"));
    }

    #[test]
    fn cli_help_is_localized_for_zh_cn() {
        let mut zh_cmd = build_command(Locale::ZhCn);
        let zh_help = zh_cmd.render_help().to_string();
        assert!(zh_help.contains("Linux 端 PICO 互联"));
        assert!(zh_help.contains("用法:"));
        assert!(zh_help.contains("选项:"));
        assert!(zh_help.contains("打印帮助信息"));
        assert!(zh_help.contains("绑定的 TCP 服务端口"));

        let mut en_cmd = build_command(Locale::En);
        let en_help = en_cmd.render_help().to_string();
        assert!(en_help.contains("Linux PICO Connect"));
        assert!(en_help.contains("Usage:"));
        assert!(en_help.contains("Options:"));
    }

    #[test]
    fn cli_zh_cn_help_covers_all_args_and_subcommands() {
        let has_cjk = |s: &str| s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
        let cmd = build_command(Locale::ZhCn);
        for arg in cmd.get_arguments() {
            let id = arg.get_id().as_str();
            if arg.is_hide_set() {
                continue;
            }
            let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
            assert!(
                has_cjk(&help),
                "CLI arg '{id}' missing Chinese help text: {help:?}"
            );
        }
        let vd = cmd
            .find_subcommand("virtual-display")
            .expect("virtual-display subcommand missing");
        let vd_about = vd.get_about().map(ToString::to_string).unwrap_or_default();
        assert!(has_cjk(&vd_about), "virtual-display about missing CJK: {vd_about:?}");
        for (sub_name, expected_arg) in [
            ("list", None),
            ("create", Some("resolution")),
            ("disable", Some("output")),
            ("delete", Some("output")),
        ] {
            let sub = vd
                .find_subcommand(sub_name)
                .unwrap_or_else(|| panic!("missing virtual-display subcommand {sub_name}"));
            let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
            assert!(has_cjk(&about), "{sub_name} about missing CJK: {about:?}");
            if let Some(arg_id) = expected_arg {
                let help = sub
                    .get_arguments()
                    .find(|a| a.get_id().as_str() == arg_id)
                    .and_then(|a| a.get_help())
                    .map(ToString::to_string)
                    .unwrap_or_default();
                assert!(has_cjk(&help), "{sub_name} arg '{arg_id}' help missing CJK: {help:?}");
            }
        }
    }

    #[test]
    fn cli_touch_flags_and_conflicts() {
        let def = Args::try_parse_from(["pico-connect-linux"]).unwrap();
        assert!(!def.touch);
        assert!(!def.no_touch);
        assert!(def.touch_output.is_none());

        let on = Args::try_parse_from(["pico-connect-linux", "--touch"]).unwrap();
        assert!(on.touch);
        assert!(!on.no_touch);

        let out = Args::try_parse_from(["pico-connect-linux", "--touch-output", "DP-1"]).unwrap();
        assert_eq!(out.touch_output.as_deref(), Some("DP-1"));

        let off = Args::try_parse_from(["pico-connect-linux", "--no-touch"]).unwrap();
        assert!(off.no_touch);
        assert!(!off.touch);

        assert!(Args::try_parse_from(["pico-connect-linux", "--touch", "--no-touch"]).is_err());
        assert!(
            Args::try_parse_from([
                "pico-connect-linux",
                "--no-touch",
                "--touch-output",
                "DP-1"
            ])
            .is_err()
        );
    }

    #[test]
    fn cli_cursor_policy_accepts_both_modes_and_preserves_implicit_defaults() {
        assert_eq!(Args::try_parse_from(["pico-connect-linux"]).unwrap().cursor_policy, None);
        for (id, policy) in [("always", CursorPolicy::Always), ("on-input", CursorPolicy::OnInput)] {
            let args = Args::try_parse_from(["pico-connect-linux", "--cursor-policy", id]).unwrap();
            assert_eq!(args.cursor_policy, Some(policy));
        }
        assert!(Args::try_parse_from(["pico-connect-linux", "--cursor-policy", "bogus"]).is_err());
    }

    #[test]
    fn cli_back_button_key_defaults_to_esc_and_accepts_overrides() {
        let def = Args::try_parse_from(["pico-connect-linux"]).unwrap();
        assert_eq!(def.back_button_key.0, Some(1));

        let off = Args::try_parse_from(["pico-connect-linux", "--back-button-key", "none"]).unwrap();
        assert_eq!(off.back_button_key.0, None);

        let back = Args::try_parse_from(["pico-connect-linux", "--back-button-key", "KEY_BACK"])
            .unwrap();
        assert_eq!(back.back_button_key.0, Some(158));

        assert!(
            Args::try_parse_from(["pico-connect-linux", "--back-button-key", "not_a_key"]).is_err()
        );
    }

    #[test]
    fn shell_completions_generate_for_all_supported_shells() {
        let nsh = Args::try_parse_from(["pico-connect-linux", "--completions", "nsh"]).unwrap();
        assert_eq!(nsh.completions, Some(CompletionShellArg::Nushell));

        let nu = Args::try_parse_from(["pico-connect-linux", "--completions", "nu"]).unwrap();
        assert_eq!(nu.completions, Some(CompletionShellArg::Nushell));

        for shell in [
            CompletionShellArg::Bash,
            CompletionShellArg::Zsh,
            CompletionShellArg::Fish,
            CompletionShellArg::Nushell,
            CompletionShellArg::Powershell,
            CompletionShellArg::Elvish,
        ] {
            let mut cmd = build_command(Locale::ZhCn);
            let mut buf = Vec::new();
            generate_completions(shell, &mut cmd, &mut buf);
            let script = String::from_utf8(buf).expect("completions should be valid UTF-8");
            assert!(
                script.contains("pico-connect-linux"),
                "completion script for {shell:?} missing binary name"
            );
        }
    }

    #[test]
    fn cli_encoder_routing_and_overrides_parse_correctly() {
        let args = Args::try_parse_from([
            "pico-connect-linux",
            "--encoder-routing",
            "nearest",
            "--display-encoder",
            "HDMI-A-1=nvenc",
            "--display-encoder",
            "eDP-1=qsv:0000:00:02.0",
            "--vr-encoder",
            "nvenc:/dev/dri/renderD129",
        ])
        .unwrap();
        assert!(matches!(args.encoder_routing, EncoderRoutingArg::Nearest));
        assert_eq!(args.display_encoder.len(), 2);
        assert_eq!(args.display_encoder[0].0, "HDMI-A-1");
        assert_eq!(
            args.display_encoder[0].1,
            EncoderSelection::new(EncoderBackend::Nvenc, None)
        );
        assert_eq!(args.display_encoder[1].0, "eDP-1");
        assert_eq!(
            args.display_encoder[1].1,
            EncoderSelection::new(EncoderBackend::Qsv, Some("0000:00:02.0".into()))
        );
        assert_eq!(
            args.vr_encoder,
            Some(EncoderSelection::new(
                EncoderBackend::Nvenc,
                Some("/dev/dri/renderD129".into())
            ))
        );

        assert!(Args::try_parse_from(["pico-connect-linux", "--display-encoder", "HDMI-A-1"]).is_err());
        assert!(Args::try_parse_from(["pico-connect-linux", "--display-encoder", "=nvenc"]).is_err());
        assert!(Args::try_parse_from(["pico-connect-linux", "--vr-encoder", "qsv:"]).is_err());
        assert!(Args::try_parse_from(["pico-connect-linux", "--vr-encoder", "bogus"]).is_err());
    }
}
