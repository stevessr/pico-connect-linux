use clap::CommandFactory;
use clap_complete::{Shell as ClapShell, generate};
use clap_complete_nushell::Nushell;

use pico_connect_linux::i18n::Locale;

use super::args::{Args, CompletionShellArg};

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
    ("virtual_display_fps", "新建虚拟显示器的默认刷新率 Hz（默认 90，范围 60–165）"),
    ("completions", "生成指定 Shell 的自动补全脚本（bash、zsh、fish、nushell/nsh、powershell、elvish）后退出"),
];

pub(super) fn generate_completions<W: std::io::Write>(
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

pub(super) fn build_command(locale: Locale) -> clap::Command {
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
                s.about("删除指定虚拟显示器（例如 Virtual-3）；省略则断开全部连接器")
                    .help_template("{about-with-newline}\n用法: {usage}\n\n{all-args}{after-help}")
                    .mut_arg("output", |a| {
                        a.help("可选输出名称（例如 Virtual-3 或 3）；省略则断开全部")
                            .help_heading("参数")
                    })
                    .mut_arg("unload", |a| {
                        a.help("同时销毁 /sys/kernel/config/vkms 并卸载 vkms 模块（可能触发部分合成器的 DRM 热移除崩溃）")
                            .help_heading("选项")
                    })
            })
    });

    cmd
}
