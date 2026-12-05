# pico-connect-linux

[English](README.md) | **简体中文**

## 功能状态

| 连接模式 | 功能 | 状态 |
| :--- | :--- | :---: |
| **WiFi** | 桌面串流 | ✅ 正常 |
| **WiFi** | 虚拟显示器 | ✅ 正常 |
| **WiFi** | 键鼠共享（PCH） | ✅ 正常 |
| **WiFi** | VR 串流 & 手势追踪 | ✅ 正常 |
| **WiFi** | VRCFT 集成协议（面捕 & 眼追） | ✅ 正常 |
| **USB** | USB 模式相关功能 | 🚧 WIP |
| **DP-VR** | DP-VR 直连模式（`5176×2804@90Hz`） | 🚧 WIP |

**主要面向 PICO Space Pro 进行 Linux（NixOS 友好）原生适配**的 **PICO Connect（PICO 互联）v20.6.7.8** 开源协议服务端（同时兼容其他支持 PICO 互联协议的 PICO 头显）。提供完整串流服务端协议、**DisplayPort 1.4 + DSC 无损 DP-VR 直连模式**（经 Wayland DRM Lease / Vulkan `VK_KHR_display` 直出 `5176×2804@90Hz`）、SteamVR Linux 原生 Direct-Mode 采集驱动（支持动态 6xxx+ 超采样）、手柄 ↔ 31 骨骼裸手追踪无缝切换、内置 **VRCFaceTracking (VRCFT)** Unified Expressions v2 引擎、Wayland/KDE 边缘跨屏键鼠联动与原生虚拟显示器，以及中英双语 `eframe`/`egui` 图形控制面板。

基于对官方 `PICOConnect-v20.6.7.8` 桌面端的协议与 Shader 逆向分析还原，完整覆盖以下能力：

- **传输层与多路复用**：TCP + 纯 Rust（`nusb`）USB Bulk（覆盖全部 30 组 PICO VID/PID）、10 字节帧头（`[0x4A, 0xA4]` + CRC16）、控制/视频优先级队列、Linux DSCP AF41 QoS（`IP_TOS`/`SO_PRIORITY`）与 TCP KeepAlive、`TCP_INFO` 拥塞感知 + 陈旧视频队列清理（`DropQueuedMediaData`）与关键帧重同步，以及 17 字节 `PRC1` 5 秒断线透明重连
- **局域网发现**：UDP 广播（`61375` / `61537` / `61735`，密钥 `PicoStreamingServiceDiscoveryBroadcast000`）+ mDNS（`_picoxrss2._tcp.local.`）
- **完整 RPC 协议栈**：全部 26 个 `.proto` 编译生成，完整处理 Channel 0（`StreamingServer`）、Switch 通道（`PICOConnect` / `EventServer`）、KeepAlive 与 NTP 风格 `ClockSync`
- **DP-VR 无损直连模式（DisplayPort 1.4 + DSC）** *（实验性：基于官方协议与 DXBC Shader 完整复刻，待实机联调验证）*：
  - 零视频编码通道（`video_streams = []`，锁定 90 Hz，自动关闭 ASW）；USB 2.0（480 Mbps）即可稳定承载 6DoF/眼追/手追/面捕与双向音频（<10 Mbps），把 Type-C 全部 4 条高速通道留给 DP 1.4 HBR3 + DSC
  - 零外部依赖的 Wayland `wp_drm_lease_v1`（支持多 GPU / KDE Plasma 6 KWin）+ `VK_EXT_acquire_drm_display`，并支持纯 Vulkan `VK_KHR_display` 回退；通过 EDID 自动识别 PICO 厂商 ID（`PIR` / `0x3241`）或 `5176×2804` 模式（支持 `PICO_DP_CONNECTOR` 指定端口）
  - 完整复刻官方 3 档 DP 清晰度：**Mode 1** `2800×2588`（1:1 线性）、**Mode 2** `4200×3882`（固定注视点 AADT）、**Mode 3** `5600×5176`（眼追动态 ET-AADT），内置 4 档单眼旋转校准与 Linear→sRGB OETF 转换
  - 逐比特复刻 **4 行 457-bit/眼 帧内元数据 Shader**（`0xAA` 同步头 + `frame_index / fov[4] / orientation[4] / position[3] / gaze[2]` + 奇校验），精准绘制于 `5176×2804` 第 `0` 行与第 `2803` 行
- **画质与串流参数对齐（v20.6.7.8）**：
  - 编码格式：**H.264 / AVC**（最高 **1000 Mbps**，自动 4096 编码上限保护）、**H.265 / HEVC**（最高 **600 Mbps**，支持 **10-bit**）、**AV1**（最高 **600 Mbps**）
  - 编码后端：NVIDIA **NVENC**、**VA-API** 及硬件失败自动回退 CPU 软编（`libx264` / `libx265` / `libsvtav1`）
  - 官方 8 档 VR 单眼分辨率预设（`Smooth 1728²` → `Legend+ 5184²`，另含 `DP Max 5600×5176` 与最高 `8192×8192` 自定义），支持热生效 **SSW / ASW 补帧**、**超分辨率**、**锐化**、**Gamma**、**色彩模式**、**动态码率**、**帧缓冲** 与 **头显性能面板**
- **桌面串流、KDE 原生虚拟屏与 Wayland 键鼠跨屏联动 (PCH)**：
  - 多屏检测与 **双向** 显示器坐标同步（niri `niri msg` / KDE Wayland `kscreen-doctor` / X11 `xrandr`）
  - KDE Plasma 6 Wayland **原生虚拟显示器**：基于 `org.freedesktop.portal.ScreenCast`（`SourceType::Virtual`），零虚拟显卡模块直通 PipeWire → NVENC/VA-API 统一编码管线
  - Wayland/KDE **边缘跨屏键鼠联动 (PCH)**：基于 `org.freedesktop.portal.InputCapture` v2 + `reis`（EIS），物理鼠标滑出所选桌面边缘即无缝切入头显并转发完整键鼠输入（滑回边缘或按 `Ctrl+Alt+Esc` 返回桌面）
  - `/dev/uinput` 虚拟输入注入 + PipeWire 48kHz 双向音频（头显麦克风独立输出至虚拟 `PICO_Headset_Mic` Null Sink，杜绝声学回环）
- **SteamVR Linux 原生 Direct-Mode 采集驱动**（`steamvr-driver/driver_pico_linux.so`）：
  - 采用 OpenVR 2.x Linux Direct-Mode API（`IVRDriverDirectModeComponent_009` + `IVRIPCResourceManagerClient_003` + `VK_KHR_external_memory_fd` + `VkMemoryDedicatedAllocateInfo`），支持动态单眼渲染分辨率、256 MiB 共享内存 + GPU `vkCmdBlitImage` 缩放（完整兼容 6xxx+ SteamVR 超采样）、HDR（`R16G16B16A16_SFLOAT`）、UV 裁剪/翻转与单图 SBS
  - 无需注入全局 Vulkan Implicit Layer，兼容 NixOS Steam `bwrap` / `uu-netns` 沙箱与 NVIDIA RTX 显卡（同时保留 `libpico_vulkan_layer.so` 作为可选兼容层）
  - 实时向 `vrserver` 推送头显 + 左右手柄 6DoF 位姿、输入、FOV/IPD/刷新率，并回传手柄震动（`ControllerVibrationEvent`）
  - **完整手部追踪透传与手柄无缝切换（PICO Space Pro 开箱即用）**：实时解码 26 个 OpenXR 手部关节（`HandJointLocationsEvent`）并转换为 SteamVR **31 骨骼手势输入**（`/input/skeleton/left` & `/input/skeleton/right`，对齐 Valve `vr_glove_*_model_slim.glb` 骨骼轴向）；支持手柄位姿超时自动失效，放下手柄自动切裸手、拿起手柄瞬间切回手柄（瞄准射线 6DoF 位姿、食指捏合 → Trigger、握拳/中指捏合 → Grip、无名指捏合 → A/X、小指捏合 → 菜单/SteamVR 仪表盘）
- **内置 VRCFaceTracking (VRCFT) + 眼动追踪**：
  - 完整控制头显面捕模式（Mode 1=52 红外 / Mode 2=20 唇动 / Mode 3=72 混合 / Mode 4=Viseme）、眼追（含 2D 注视点）与裸手追踪
  - **内置 VRCFT 直出模式（默认）**：无需额外安装 VRCFaceTracking，直接输出完整 **Unified Expressions v2**（`/avatar/parameters/FT/v2/...`）+ VRChat 原生眼追（`/tracking/eye/...`）+ **OSCQuery HTTP/mDNS**（`_oscjson._tcp.local.`）自动发现
  - 同时兼容 **外部 VRCFT PICO UDP 桥接**（`127.0.0.1:29763`）与 **双发模式**
- **双语图形控制面板（`pico-connect-gui`）**：深色卡片式 `eframe`/`egui` 控制面板，侧边栏一键切换 **中文 / English**，全项目运行日志均为英文

---

## 是否需要登录 PICO 账号？

**不需要！**

局域网与 USB 连接握手流程（`ConnectPeerService` → `ApplyConnectPermissionRequest` → `ConnectToExternalDeviceRequest`）完全在本地完成，不依赖云端鉴权 Token。

> **注意**：请确保头显端 PICO 互联设置中未开启「**仅允许同一账号连接 / Private Access**」，保持默认关闭即可免登录直连 Linux 主机。

---

## 快速开始 (NixOS / Linux)

### 1. 编译 SteamVR Linux Direct-Mode 驱动

```bash
cd ~/Projects/pico-connect-linux
nix-shell -p gcc openvr vulkan-headers --run "./steamvr-driver/build.sh"
```

编译产物位于：
- `steamvr-driver/build/driver_pico_linux.so`（主驱动，内置 OpenVR Direct-Mode 采集 API）
- `steamvr-driver/build/libpico_vulkan_layer.so`（可选旧版兼容 Vulkan Layer）

**niri 用户**：在 niri 会话里启动程序，先用 `niri msg --json outputs` 检查 IPC。物理显示器识别和布局同步使用 niri IPC，只修改当前布局，不写配置文件。安装 `wf-recorder` 后，Auto 会按接口名直接采集头显请求的物理屏，不弹共享选择框；也可以指定 `--capture screencopy`。没有该工具时 Auto 使用 PipeWire；若希望每次由 portal 管理授权，可显式指定 `--capture pipewire`，并安装 `xdg-desktop-portal-gnome`。虚拟屏和 InputCapture 边缘跨屏取决于合成器和 portal 的支持，不是物理屏串流的前提。

程序在握手时自动识别 PICO 4 Ultra，默认上报 **10.6.6** 并使用该版本的 48 字节 Dynamic 视频包头。其他头显沿用原默认值；显式传入 `--app-version` 或 `--package` 时优先使用指定值。

主动连接头显默认以通道 0 握手，兼容 PICO 互联 10.x。仅当确认头显支持首包 PRC1 重连令牌时，才设置 `PICO_TCP_PRC1=1`。

niri 下，头显点击和拖动会按所选屏幕的逻辑坐标定位。默认仅悬停手柄射线不会移动宿主鼠标；若希望光标跟随射线，可设置 `PICO_POINTER_HOVER=1`。桌面模式下默认支持使用手柄摇杆平滑滚动页面；可设置 `PICO_JOYSTICK_SCROLL=0` 关闭、`PICO_JOYSTICK_SCROLL_SPEED=1.5` 调节速度或 `PICO_JOYSTICK_SCROLL_INVERT=0` 关闭默认反转滚动（默认向上推摇杆向上滚动）。

头显虚拟键盘的按键会完整映射为 Linux 按键，无论电脑声明的是 Windows（虚拟键码）还是 macOS（Carbon 键码）。手柄射线快速点按为左键，拖动为左键拖拽；按住射线不动 450 ms 后松开即为**右键**，可用 `PICO_LONG_PRESS_MS=600` 调整长按时长。

桌面帧率按各屏刷新率协商，默认上限 60 fps，避免多屏高刷压垮编码器和头显。要测试原生高刷可用 `--desktop-fps 0`（最高 165 fps）。采集不会把物理屏放大到超过当前分辨率。

原生触摸可选：在 niri 的 `input { touch { map-to-output "DP-1" } }` 已映射对应屏幕时，用 `PICO_TOUCH_OUTPUT=DP-1 pico-connect-linux` 启动；若使用按设备配置，可将设备名 `PICO Connect Touchscreen` 映射到同一输出。应用不修改 niri 配置。仅该屏的按下、移动、抬起转为原生单指触摸；其他屏保留鼠标。

若 `/tmp` 在硬盘上，须安装 `bubblewrap`：程序会为采集进程创建私有 tmpfs，避免三屏共享帧缓冲写盘拖慢整个桌面。无法启用内存目录时，screencopy 不会回退到磁盘；可改用 `--capture pipewire`。

niri 物理屏的 Auto 模式优先尝试 DMA-BUF → VA-API（8 位 H.264 / H.265）。在合成器所在 GPU 上缩放、旋转和编码，原始帧不读回 CPU。启动日志中 `dmabuf_requested=true` 表示正在尝试；看到 `enabled DMA-BUF capture`、持续出帧且没有回退才表示成功。不支持时自动回退，显式 `--encoder nvenc` 保留原 SHM/NVENC 路径。

### 2. 启动图形控制面板 (`pico-connect-gui`)

```bash
nix develop -c cargo run --release --bin pico-connect-gui
```

在控制面板的「**SteamVR 与日志**」页面点击 **「安装并注册 SteamVR 驱动 (Direct Mode 推荐)」**：
- 自动安装至 `~/.local/share/pico-connect-linux/driver/`
- 安全更新 `~/.config/openvr/openvrpaths.vrpath`（**完整保留现有外部驱动，并自动备份为 `.pico-backup`**）
- 在头显端打开「PICO 互联」，选择 Linux 主机即可进入桌面或 SteamVR 串流

### 3. 或使用命令行服务端 (`pico-connect-linux`)

```bash
# 一键安装并注册 SteamVR Direct-Mode 驱动
./target/release/pico-connect-linux --install-steamvr

# 启动串流服务端（默认自动开启面捕 Mode 3 + 眼追 + 内置 VRCFT OSC 127.0.0.1:9000）
./target/release/pico-connect-linux \
  --name "My-NixOS-PC" \
  --codec h265 \
  --encoder nvenc \
  --vr-width 2592 --vr-height 2592 --vr-fps 90 --vr-bitrate 150000

# 或启动无损 DP-VR 直连模式（Wayland DRM Lease / Vulkan 直出 5176×2804@90Hz，需 DP 1.4+DSC + USB）
./target/release/pico-connect-linux --dpvr --dpvr-clarity 3 --dpvr-rotation 0

# 取消注册 SteamVR 驱动
./target/release/pico-connect-linux --unregister-steamvr
```

### 4. 运行测试

```bash
cargo test
```

---

## 项目结构

```text
pico-connect-linux/
├── flake.nix                         # Nix 开发环境（Rust, protoc, gcc, openvr, vulkan, Wayland/X11, CJK 字体）
├── proto/                            # 26 个协议 .proto 定义（PICO Connect v20.6.7.8）
├── steamvr-driver/
│   ├── driver_pico_linux.cpp         # OpenVR 驱动 + Linux Direct Mode (IVRDriverDirectModeComponent_009)
│   ├── dp_direct_output.h            # Wayland wp_drm_lease_v1 + Vulkan VK_KHR_display DP-VR 直出管线
│   ├── dp_shaders_spv.h              # 编译后的 SPIR-V 着色器（AADT/ET-AADT 打包 + 457-bit 帧内元数据）
│   ├── shaders/                      # GLSL 源码（dp_fullscreen.vert, dp_pack.frag, dp_metadata.frag）
│   ├── vk_capture_layer.cpp          # 可选旧版 Vulkan Implicit Layer 回退采集器
│   └── build.sh                      # 驱动一键编译脚本
├── src/
│   ├── bin/gui.rs                    # pico-connect-gui（中英双语 eframe/egui 控制面板）
│   ├── main.rs                       # pico-connect-linux CLI
│   ├── runtime.rs                    # CLI/GUI 共享运行时控制器
│   ├── session.rs                    # 完整协议状态机（桌面/VR/面捕/眼追/PCH/震动）
│   ├── transport/                    # TCP & USB Bulk 多路复用传输层
│   ├── discovery/                    # UDP 广播 & mDNS 发现
│   ├── rpc/                          # RPC 线缆编解码
│   ├── media/                        # Dynamic/DynamicExtension 封装、NVENC/VA-API/软编、PipeWire 音频
│   ├── desktop/                      # 屏幕检测同步、PipeWire/X11 采集、虚拟屏、Wayland PCH、uinput
│   └── vr/                           # SteamVR Bridge、SHM 立体帧读取、内置 VRCFT UE v2 + OSCQuery
└── tests/protocol_e2e.rs             # 全链路端到端协议测试
```

---

## 开源协议与免责声明

本项目采用 **GNU Affero General Public License v3.0 or later (`AGPL-3.0-or-later`)** 开源协议，详见 [LICENSE](LICENSE) 及补充声明 [NOTICE](NOTICE)。

> **免责声明**：本项目**不是** PICO 官方程序，也未获得 PICO 官方的认可、授权或支持，仅作为 Linux 桌面环境下的独立替代方案提供。PICO 相关的软件、硬件、商标及相关产品的全部权利均归 PICO 官方主体所有。本软件按“现状”（AS IS）提供，不附带任何形式的担保。
