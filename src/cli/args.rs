use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use pico_connect_linux::desktop::input::{CursorPolicy, parse_back_button_key};
use pico_connect_linux::desktop::virtual_display::{
    DEFAULT_MAX_VIRTUAL_DISPLAYS, DEFAULT_VIRTUAL_DISPLAY_FPS,
};
use pico_connect_linux::media::encoder::EncoderBackend;
use pico_connect_linux::media::gpu::EncoderSelection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BackButtonKeyArg(pub(super) Option<u16>);

fn parse_back_button_key_arg(raw: &str) -> Result<BackButtonKeyArg, String> {
    parse_back_button_key(raw).map(BackButtonKeyArg)
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum ProtocolArg {
    /// Per headset: PICO 4 / 4 Ultra use 10.6, PICO Space Pro uses 20
    Auto,
    /// PICO Connect 20.x
    Modern,
    /// PICO Connect 10.6.x (PICO 4, PICO 4 Ultra)
    Connect10,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum CodecArg {
    H264,
    H265,
    Av1,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum EncoderArg {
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
pub(super) enum EncoderRoutingArg {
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
        )
        .into());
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
    let (output, spec) = raw.split_once('=').ok_or_else(|| {
        pico_connect_linux::tr_fmt!(
            "expected OUTPUT=BACKEND[:GPU], got '{raw}'",
            "应为 OUTPUT=BACKEND[:GPU] 格式，实际收到 '{raw}'"
        )
    })?;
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
pub(super) enum CaptureArg {
    Auto,
    X11,
    Pipewire,
    Screencopy,
    Test,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum PackageArg {
    Auto,
    DynamicExtension,
    Dynamic,
    Raw,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum VrSourceArg {
    Auto,
    Steamvr,
    Test,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum NetworkPriorityArg {
    WiredFirst,
    WirelessFirst,
    WiredOnly,
    WirelessOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(super) enum CompletionShellArg {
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
pub(super) struct Args {
    /// Device name shown inside PICO Connect on the headset (defaults to `<hostname> (Linux)`)
    #[arg(long)]
    pub(super) name: Option<String>,

    /// Advertised PICO Connect desktop application version (e.g. 10.6.6 for a 10.6.6 headset)
    #[arg(long)]
    pub(super) app_version: Option<String>,

    /// Advertised OS type ("Windows" unlocks BOTH Desktop & VR modes on PICO headsets)
    #[arg(long, default_value = "Windows")]
    pub(super) os_type: String,

    /// TCP service port to bind (default 56137 for firewall rules; 0 = OS ephemeral port)
    #[arg(long, default_value_t = 56137)]
    pub(super) port: u16,

    /// Video codec (default H.265 / HEVC for sharp high-resolution VR & Desktop)
    #[arg(long, value_enum, default_value_t = CodecArg::H265)]
    pub(super) codec: CodecArg,

    /// Hardware/software encoder backend
    #[arg(long, value_enum, default_value_t = EncoderArg::Auto)]
    pub(super) encoder: EncoderArg,

    /// Encoding GPU PCI address (0000:00:02.0) or DRM node (/dev/dri/renderD128)
    #[arg(long)]
    pub(super) encoder_gpu: Option<String>,

    /// GPU routing policy across physical displays and VR (global = one GPU for all; nearest = per-display DRM GPU + independent VR GPU)
    #[arg(long, value_enum, default_value_t = EncoderRoutingArg::Global)]
    pub(super) encoder_routing: EncoderRoutingArg,

    /// Per-display encoder/GPU override as OUTPUT=BACKEND[:GPU] (repeatable, e.g. HDMI-A-1=nvenc, eDP-1=qsv:0000:00:02.0)
    #[arg(long = "display-encoder", value_name = "OUTPUT=BACKEND[:GPU]", value_parser = parse_display_encoder)]
    pub(super) display_encoder: Vec<(String, EncoderSelection)>,

    /// Independent VR encoder/GPU override as BACKEND[:GPU] (e.g. nvenc, qsv:0000:00:02.0, auto)
    #[arg(long, value_name = "BACKEND[:GPU]", value_parser = parse_encoder_selection)]
    pub(super) vr_encoder: Option<EncoderSelection>,

    /// Desktop capture backend
    #[arg(long, value_enum, default_value_t = CaptureArg::Auto)]
    pub(super) capture: CaptureArg,

    /// Primary display output name (e.g. eDP-1, DP-1, HDMI-A-1; defaults to built-in eDP-* display on niri/DRM)
    #[arg(long)]
    pub(super) primary_display: Option<String>,

    /// Video packetization mode (explicit dynamic-extension opts into experimental TLV for --app-version 10.6.7)
    #[arg(long, value_enum, default_value_t = PackageArg::Auto)]
    pub(super) package: PackageArg,

    /// Desktop FPS ceiling (default 0 = follow each display, up to 240)
    #[arg(long, default_value_t = pico_connect_linux::refresh_rate::DEFAULT_DESKTOP_FPS)]
    pub(super) desktop_fps: u32,

    /// Share new text, HTML, RTF and image clipboard offers in both directions (PICO Connect 20).
    #[arg(long)]
    pub(super) desktop_clipboard: bool,

    /// Stream HDR physical monitors as SDR (no scanout capture through pico-kms-fd)
    #[arg(long)]
    pub(super) no_desktop_hdr: bool,

    /// Desktop HDR: signal level shown as black on the headset, nits
    #[arg(long, default_value_t = 0.0)]
    pub(super) desktop_hdr_min_nits: f32,

    /// Desktop HDR: brightness limit, the signal level shown as full panel white, nits
    #[arg(long, default_value_t = 320.0)]
    pub(super) desktop_hdr_max_nits: f32,

    /// Desktop HDR: send the mapped picture as SDR instead of HDR10 (headset HDR mode off)
    #[arg(long)]
    pub(super) desktop_hdr_sdr: bool,

    /// Most desktop bitrate (kbps) given to the headset's request (Wi-Fi allows up to 60000,
    /// USB 20000)
    #[arg(long, default_value_t = 60_000)]
    pub(super) desktop_bitrate: u32,

    /// Wi-Fi desktop streams use --desktop-bitrate up to 300000 instead of at most the
    /// headset's request and 60000 (not on USB, not while VR is streaming)
    #[arg(long)]
    pub(super) desktop_bitrate_unlock: bool,

    /// Experimental adaptive encoded desktop resolution
    #[arg(long)]
    pub(super) desktop_dynamic_resolution: bool,

    /// Disable desktop NVENC Vulkan conversion; try SHM RGB, then external encoding
    #[arg(long)]
    pub(super) no_nvenc_vulkan_fallback: bool,

    /// Disable QSV high-efficiency bypass (VDENC); use standard QSV pipeline
    #[arg(long)]
    pub(super) no_qsv_low_power: bool,

    /// Use the BT.601 matrix instead of BT.709 on native QSV desktops
    #[arg(long)]
    pub(super) qsv_bt601: bool,

    /// Use full instead of limited YUV range on native QSV desktops
    #[arg(long)]
    pub(super) qsv_full_range: bool,

    /// Use 10-bit P010 SDR for QSV HEVC desktops (modern protocol only)
    #[arg(long)]
    pub(super) qsv_p010: bool,

    /// VR per-eye width (up to 8192; 3840 -> 1600 ET-AADT native 4K-class fovea sharpness)
    #[arg(long, default_value_t = 3840)]
    pub(super) vr_width: u32,

    /// VR per-eye height (up to 8192; 3840 -> 1600 ET-AADT native 4K-class fovea sharpness)
    #[arg(long, default_value_t = 3840)]
    pub(super) vr_height: u32,

    /// VR target FPS (72 / 90 / 120)
    #[arg(long, default_value_t = 90)]
    pub(super) vr_fps: u32,

    /// VR total bitrate ceiling across both eyes in kbps (experimental maximum 1,200,000)
    #[arg(long, default_value_t = 200_000)]
    pub(super) vr_bitrate: u32,

    /// Enable 10-bit HEVC encoding (effective when --codec h265)
    #[arg(long)]
    pub(super) bit_depth_10: bool,

    /// Desktop touch input: headset presses become touches (KDE)
    #[arg(long)]
    pub(super) touch_input: bool,

    /// Enable SSW / ASW half-frame-rate interpolation on headset
    #[arg(long)]
    pub(super) asw: bool,

    /// Wi-Fi VR: keep the sharp (foveated) region in the centre instead of following the gaze
    #[arg(long)]
    pub(super) no_stream_live_gaze: bool,

    /// Enable headset-side Super Resolution
    #[arg(long)]
    pub(super) super_resolution: bool,

    /// VR sharpening intensity (0..100, default 20 for clean detail without micro-shimmer)
    #[arg(long, default_value_t = 20)]
    pub(super) sharpen_rate: u32,

    /// Desktop sharpening intensity (0..100, official default 0)
    #[arg(long, default_value_t = 0)]
    pub(super) desktop_sharpen: u32,

    /// Display gamma (0.5..1.5, official default 1.0; neutralized to 1.0 on 10.6.x)
    #[arg(long, default_value_t = 1.0)]
    pub(super) gamma: f32,

    /// Color mode (default, vivid, bright, natural; forced to default on 10.6.x)
    #[arg(long, default_value = "default")]
    pub(super) color_mode: String,

    /// Adapt VR bitrate on TCP (default on; use --auto-bitrate=false for fixed bitrate)
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, require_equals = true,
        default_value_t = true, default_missing_value = "true")]
    pub(super) auto_bitrate: bool,

    /// Enable frame buffering on headset (off by default to avoid 2-frame latency/jitter)
    #[arg(long)]
    pub(super) frame_buffer: bool,

    /// Disable frame buffering (kept for compatibility; off is already default)
    #[arg(long)]
    pub(super) no_frame_buffer: bool,

    /// Show headset performance overlay panel
    #[arg(long)]
    pub(super) performance_panel: bool,

    /// Disable PC-to-HMD reverse keyboard/mouse sharing (PCH)
    #[arg(long)]
    pub(super) no_pch: bool,

    /// Do not arm Wayland edge crossing (moving the mouse past a desktop edge into the headset)
    #[arg(long)]
    pub(super) no_edge_capture: bool,

    /// [Experimental] Enable PC-to-HMD reverse keyboard/mouse sharing on niri (prefers Wayland native Plan A, falls back to evdev EVIOCGRAB Plan B)
    #[arg(long, alias = "niri-pch")]
    pub(super) experimental_niri_pch: bool,

    /// Opt in to native single-contact touch input on niri instead of the mouse pointer (off by default)
    #[arg(long, conflicts_with = "no_touch")]
    pub(super) touch: bool,

    /// Force mouse pointer mode even when PICO_TOUCH_OUTPUT is set (default is already mouse pointer)
    #[arg(long, conflicts_with = "touch")]
    pub(super) no_touch: bool,

    /// Target niri output for native touch (e.g. eDP-1, DP-1, or auto for adaptive routing; implies --touch)
    #[arg(long, value_name = "OUTPUT", conflicts_with = "no_touch")]
    pub(super) touch_output: Option<String>,

    /// Follow the headset ray on hover or only during clicks, drags and scrolling
    #[arg(long, value_enum)]
    pub(super) cursor_policy: Option<CursorPolicy>,

    /// Key mapped from the controller Back button in desktop mode (e.g. esc, backspace, back, enter, none, or evdev keycode 1..=248)
    #[arg(long, value_name = "KEY", default_value = "esc", value_parser = parse_back_button_key_arg)]
    pub(super) back_button_key: BackButtonKeyArg,

    /// VR frame source (auto = SteamVR Direct-Mode / Vulkan SHM with 6DoF test scene fallback)
    #[arg(long, value_enum, default_value_t = VrSourceArg::Auto)]
    pub(super) vr_source: VrSourceArg,

    /// Disable PICO Face Tracking
    #[arg(long)]
    pub(super) no_face_tracking: bool,

    /// PICO Face Tracking mode (1=Face52, 2=HybridFace+Lips+Eye, 4=Face+Lips, 8=LipsOnly)
    #[arg(long, default_value_t = 2)]
    pub(super) face_mode: i32,

    /// Disable PICO Eye Tracking
    #[arg(long)]
    pub(super) no_eye_tracking: bool,

    /// Disable PICO Hand Tracking passthrough (enabled by default for Space Pro / controller-less mode)
    #[arg(long)]
    pub(super) no_hand_tracking: bool,

    /// Turn off One Euro smoothing of bare hands and their ray in the SteamVR driver
    #[arg(long)]
    pub(super) no_hand_smoothing: bool,

    /// Enable PICO Body Tracking (Motion Tracker 24-joint FBT -> 8 SteamVR generic trackers)
    #[arg(long)]
    pub(super) body_tracking: bool,

    /// Tracking origin level (eye, floor, stage)
    #[arg(long, value_name = "ORIGIN", default_value = "floor")]
    pub(super) tracking_origin: String,

    /// VR play-space height offset in meters
    #[arg(long, default_value_t = 0.0)]
    pub(super) height_offset: f32,

    /// Turn off the bare-hand gestures in the SteamVR driver (left palm-up pinch for the
    /// Dashboard, steady pinch clicks, fist as grip); the headset's own pinch values are used
    #[arg(long)]
    pub(super) no_hand_gestures: bool,

    /// Enable lossless DisplayPort Direct Mode (DP-VR: 5176x2804@90Hz via Vulkan DRM Lease, no video encoding)
    #[arg(long)]
    pub(super) dpvr: bool,

    /// DP-VR clarity mode (1 = 2800x2588, 2 = 4200x3882 AADT, 3 = 5600x5176 ET-AADT)
    #[arg(long, default_value_t = 3)]
    pub(super) dpvr_clarity: u32,

    /// DP-VR eye panel rotation inside 5176x2800 frame (0 = 90 CW, 1 = 90 CCW, 2 = 0 deg, 3 = 180 deg)
    #[arg(long, default_value_t = 0)]
    pub(super) dpvr_rotation: u32,

    /// VRChat OSC UDP target for face & eye tracking
    #[arg(long, default_value = "127.0.0.1:9000")]
    pub(super) osc_target: SocketAddr,

    /// Disable VRChat OSC forwarding
    #[arg(long)]
    pub(super) no_osc: bool,

    /// While streaming, keep playing audio on the PC's own output too (default: headset only)
    #[arg(long)]
    pub(super) keep_pc_audio: bool,

    /// While streaming, keep the PC's default microphone (default: use the headset microphone)
    #[arg(long)]
    pub(super) keep_pc_mic: bool,

    /// Disable automatic USB bulk watcher
    #[arg(long)]
    pub(super) no_usb: bool,

    /// Network priority policy (default wired-first: Ethernet LAN, then USB, then Wi-Fi)
    #[arg(long, value_enum, default_value_t = NetworkPriorityArg::WiredFirst)]
    pub(super) network_priority: NetworkPriorityArg,

    /// PICO Connect protocol to speak with headsets
    #[arg(long, value_enum, default_value_t = ProtocolArg::Auto)]
    pub(super) protocol: ProtocolArg,

    /// Path for the local Unix socket streaming 6DoF + Face/Eye tracking JSON lines
    #[arg(long)]
    pub(super) vr_ipc_socket: Option<PathBuf>,

    /// Install & register SteamVR Linux OpenVR driver and exit
    #[arg(long)]
    pub(super) install_steamvr: bool,

    /// Also install optional legacy Vulkan implicit capture layer when used with --install-steamvr
    #[arg(long)]
    pub(super) with_vk_layer: bool,

    /// Unregister SteamVR Linux OpenVR driver and exit
    #[arg(long)]
    pub(super) unregister_steamvr: bool,

    /// Maximum number of virtual displays allowed (default 3; can be raised up to 31)
    #[arg(long, global = true, default_value_t = DEFAULT_MAX_VIRTUAL_DISPLAYS)]
    pub(super) max_virtual_displays: usize,

    /// Default refresh rate in Hz for newly created virtual displays (default 90; clamped 60..=165)
    #[arg(long, global = true, default_value_t = DEFAULT_VIRTUAL_DISPLAY_FPS)]
    pub(super) virtual_display_fps: u32,

    /// Generate shell completions (bash, zsh, fish, nushell/nsh, powershell, elvish) and exit
    #[arg(long, value_enum, value_name = "SHELL")]
    pub(super) completions: Option<CompletionShellArg>,

    #[command(subcommand)]
    pub(super) command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub(super) enum Commands {
    /// Manage niri virtual displays (list, create, delete)
    #[command(alias = "vd")]
    VirtualDisplay {
        #[command(subcommand)]
        action: VirtualDisplayCmd,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum VirtualDisplayCmd {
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
    /// Delete a virtual display (e.g. Virtual-3), or disconnect all virtual displays if omitted
    #[command(alias = "rm")]
    Delete {
        /// Optional output name (e.g. Virtual-3 or 3); omit to disconnect all
        #[arg(value_name = "OUTPUT")]
        output: Option<String>,
        /// Also tear down /sys/kernel/config/vkms and unload vkms (may crash compositors sensitive to DRM hot-remove)
        #[arg(long)]
        unload: bool,
    },
    /// Internal: initialize /sys/kernel/config/vkms/pico without invoking a shell
    #[command(hide = true)]
    VkmsInit {
        #[arg(long, default_value_t = 8)]
        connectors: usize,
        #[arg(long)]
        connect_first: bool,
        #[arg(long)]
        uid: Option<u32>,
        #[arg(long)]
        group: Option<String>,
        #[arg(long)]
        if_supported: bool,
    },
    /// Internal: set a single VKMS connector status ("on" or "off")
    #[command(hide = true)]
    VkmsSet {
        index: usize,
        #[arg(value_parser = ["on", "off"])]
        state: String,
        #[arg(long)]
        uid: Option<u32>,
    },
    /// Internal: disconnect all VKMS connectors without removing /sys/kernel/config/vkms/pico
    #[command(hide = true)]
    VkmsDisconnectAll,
    /// Internal: tear down /sys/kernel/config/vkms and unload vkms
    #[command(hide = true)]
    VkmsTeardown,
    /// Internal: tear down, reload, and reinitialize /sys/kernel/config/vkms/pico in one call
    #[command(hide = true)]
    VkmsRestart {
        #[arg(long, default_value_t = 8)]
        connectors: usize,
        #[arg(long)]
        uid: Option<u32>,
        #[arg(long)]
        group: Option<String>,
        #[arg(long)]
        if_supported: bool,
    },
}
