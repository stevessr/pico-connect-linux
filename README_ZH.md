# pico-connect-linux

[English](README.md) | **简体中文**

pico-connect-linux 是 PICO 互联（PICO Connect）PC 端的开源 Linux 实现，非官方项目。
主要基于 **PICO Space Pro** 开发与测试，兼容其他支持 PICO 互联的头显。

- 桌面串流，支持虚拟显示器与键鼠共享（PCH）（[niri 原生免提权虚拟屏（实验性）](docs/NIRI_VIRTUAL_OUTPUT.md)）
- SteamVR 串流，支持手柄与手势追踪；裸手手势（左手掌心朝上捏合打开菜单、捏合点击防偏移、握拳当握把）与 One Euro 手部防抖
- 面部与眼动追踪，内置 VRCFaceTracking 输出（适用于 VRChat）
- **DP-VR**：经 DisplayPort 传输无压缩画面，低延迟（PICO Space Pro）
- 中英双语图形界面与命令行服务端

无需登录 PICO 账号，所有通信仅在局域网内进行。

> 如果你在 Linux 上玩 VR，还可以看看我的其他项目：
> [ImmersiveVR](https://github.com/xkeyC/ImmersiveVR)（实时桌面 2D 转 3D）、
> [utk-steamvr](https://github.com/xkeyC/utk-steamvr)（在 Linux 上使用 VIVE UTK 追踪器）。

## 功能状态

| 连接模式 | 功能 | 状态 |
| :--- | :--- | :---: |
| **WiFi** | 桌面串流 | ✅ 正常 |
| **WiFi** | 虚拟显示器 | ✅ 正常 |
| **WiFi** | 键鼠共享（PCH） | ✅ 正常 |
| **WiFi** | VR 串流 & 手势追踪 | ✅ 正常 |
| **WiFi** | VR 注视点串流（眼动追踪） + VR 注视点渲染（支持眼动的头显，SteamVR OpenXR + OpenVR） | ✅ 上游已验证 |
| **WiFi** | SteamVR 手追优化（手势、捏合点击防偏移、防抖；来自 [PICO 手势与串流增强](https://github.com/doxtor6/pico-connect-enhancements)） | ✅ 正常 |
| **WiFi** | 手柄（桌面输入与 SteamVR） | ✅ 正常 |
| **WiFi** | VRCFT 集成协议（面捕 & 眼追） | ✅ 正常 |
| **WiFi** | 音频：头显扬声器与麦克风（串流时电脑音频仅输出到头显，头显麦克风设为默认输入） | ✅ 正常 |
| **USB** | USB 模式相关功能 | ⚠️ 不稳定（不推荐使用） |
| **DP-VR** | DP 传输画面 + WiFi 控制（`5176×2804@90Hz`） | ✅ 正常 |

详细说明：

- [桌面串流、输入与音频](docs/DESKTOP_ZH.md)
- [DP-VR 配置、清晰度档位与调试](docs/DPVR_ZH.md)
- [头显 HDR：HDR 桌面串流、行为与实测](docs/HDR_ZH.md)

## 系统支持

| | 支持情况 |
| :--- | :--- |
| **桌面环境** | KDE Plasma 6（Wayland，完整支持）、niri、X11（基础支持） |
| **视频编码** | NVIDIA NVENC、Intel Quick Sync (QSV)、VA-API（AMD / Intel）、软件编码 |
| **桌面环境** | 见[窗口管理器支持](#窗口管理器支持) |
| **视频编码** | NVIDIA NVENC、VA-API（AMD / Intel）、软件编码 |
| **VR 运行时** | SteamVR（Linux） |
| **DP-VR** | PICO Space Pro；显卡需支持 DisplayPort 1.4 与 DSC；KDE Plasma 6 需应用 KWin 补丁（[`patches/kwin`](patches/kwin/README.md)）；已在 RTX 4090 上验证 |
| **音频** | PipeWire |
| **发行版** | NixOS（提供 flake 与 NixOS 模块）；Debian / Ubuntu、Fedora / openSUSE、Arch 有[预编译包](#预编译包)，另有通用 tarball |

## 窗口管理器支持

| 窗口管理器 | 桌面串流 | 虚拟显示器 | 键鼠共享（PCH） | DP-VR | 贡献者 |
| :--- | :---: | :---: | :---: | :---: | :--- |
| **KDE Plasma 6**（Wayland） | ✅ | ✅ | ✅ | ✅（[KWin 补丁](patches/kwin/README.md)） | [@xkeyC](https://github.com/xkeyC) |
| **niri** | ✅ | — | — | — | [@stevessr](https://github.com/stevessr) |
| **Hyprland** | ✅ | ✅（headless 输出） | — | — | [@shilai-li](https://github.com/shilai-li) |
| **Wayfire** | ✅ | ✅（headless 输出） | ⚠️ 需要 [Wayfire 插件](https://github.com/xiaohuirong/wayfire-plugins-pico-inputcapture)和[定制 InputCapture Portal](docs/DESKTOP_ZH.md#wayfire-键鼠共享) | — | [@xiaohuirong](https://github.com/xiaohuirong) |
| **GNOME**（Wayland） | ✅ | — | ⚠️ | — | [@domexie](https://github.com/domexie) |
| **GNOME**（X11） | ✅（基础） | — | — | — | [@Cdbbb](https://github.com/Cdbbb) |

✅ 可用 · ⚠️ 部分可用或未验证 · — 暂不支持。

## 安装

### NixOS（推荐）

添加 flake 输入并启用模块：

```nix
# flake.nix
inputs.pico-connect-linux.url = "github:xkeyC/pico-connect-linux";

# configuration.nix（需要把 `inputs` 传给模块）
imports = [ inputs.pico-connect-linux.nixosModules.default ];
programs.pico-connect-linux = {
  enable = true;      # 服务端、图形界面、SteamVR 驱动、防火墙端口与设备权限
  patchKWin = true;   # 仅 KDE Plasma 上使用 DP-VR 时需要
  # cudaSupport：附带 NVIDIA NVRTC，让 NVENC 桌面串流在 GPU 上缩放（非自由软件）。
  # services.xserver.videoDrivers 含 "nvidia" 时默认开启；AMD/Intel 不需要。
};
```

### 其他发行版（源码构建）
### 预编译包

每个 [release](https://github.com/xkeyC/pico-connect-linux/releases) 都提供 `.deb`（Ubuntu 22.04+、Debian 12+）、`.rpm`（Fedora、openSUSE）、
Arch 的 `.pkg.tar.zst` 和通用 `.tar.gz`（`./install.sh`）；Nix 用户可以用 `.#pico-connect-linux-bin`。详见 [docs/PACKAGING_ZH.md](docs/PACKAGING_ZH.md)。

### 源码构建

1. 安装构建依赖：Rust（stable）、`protobuf`（protoc）、`gcc`、`pkg-config`、OpenVR 与 Vulkan 头文件、
   FFmpeg、PipeWire、GStreamer（base/good/bad 插件及开发头文件，Debian/Ubuntu 下为 libgstreamer1.0-dev、libgstreamer-plugins-base1.0-dev），以及 Wayland、X11、xkbcommon 开发包。
   原生能力检测需在编译前安装 C++17 编译器；VA-API 需要 libva 头文件，Intel QSV 还需 oneVPL 或旧版 Media SDK 头文件。
   NVENC 使用仓库内的 SDK 头文件。驱动库在运行时加载，缺少检测支持时仍可手动指定编码器。
2. 构建服务端与 SteamVR 驱动：

   ```bash
   git clone https://github.com/xkeyC/pico-connect-linux.git
   cd pico-connect-linux
   cargo build --release
   ./steamvr-driver/build.sh
   ```
3. 添加以下 udev 规则以授予输入设备与头显 USB 设备的访问权限，重新登录后生效：

   ```text
   KERNEL=="uinput", MODE="0660", TAG+="uaccess"
   SUBSYSTEM=="usb", ATTR{idVendor}=="2d40", MODE="0660", TAG+="uaccess"
   ```
   并加载 `uinput` 内核模块。
4. 防火墙放行 TCP `56137`，UDP `5353`、`61375`、`61537`、`61735`。
5. KDE Plasma 上使用 DP-VR 时，需应用 [patches/kwin](patches/kwin/README.md) 中的补丁并重新构建 KWin。

### 首次使用

1. 启动图形界面：`pico-connect-gui`（源码构建时为 `./target/release/pico-connect-gui`）。
2. 在 **SteamVR** 页「安装并注册驱动」一项点击 **安装**（仅需一次）。
3. 在头显中打开 PICO 互联，选择本机，开始桌面或 SteamVR 串流。
   头显 PICO 互联设置中的「**仅允许同一账号连接 / Private Access**」需保持关闭，否则未登录时无法发现主机。

默认关窗会同时停止服务。使用 `pico-connect-gui --tray` 可在关窗后保留后台服务，
使用 `pico-connect-gui --background`（或 `PICO_TRAY=1 pico-connect-gui`）可直接启动到托盘。
再次启动图形界面可唤回窗口。在窗口或托盘菜单选择「退出 PICO Connect」即可停止服务并退出。
若桌面没有 StatusNotifier 托盘宿主或宿主消失，程序会显示窗口，此时关窗即退出。

命令行方式：`pico-connect-linux --install-steamvr` 注册驱动，`pico-connect-linux` 启动服务端，
`pico-connect-linux --help` 查看全部选项。DP-VR 配置见 [docs/DPVR_ZH.md](docs/DPVR_ZH.md)。

驱动安装过一次之后，服务端（图形界面或命令行）每次启动、以及每次启动 SteamVR 前，都会自动把它更新到当前版本。
这是因为驱动和服务端版本不一致时，驱动会丢掉所有追踪数据，头显里只能看到一张卡住的首帧画面。
日志提示时请重启 SteamVR。设置 `PICO_NO_DRIVER_AUTO_UPDATE=1` 可以保留已安装的驱动、不自动更新。

### 图形界面操作

- 「串流 → 配置 → 编码 GPU 与格式」会在后台查询原生驱动能力，不启动 FFmpeg。点击显卡和编码器所在行的格式即可选择，或在「自动」行选择格式。重启服务后生效。更换驱动或设备后可点「重新检测」。NVENC 按 PCI 地址查询；VA-API 和 Intel QSV 共用选定的 DRM 渲染节点。QSV 优先使用 oneVPL 2.x；只有系统中恰好一个 Intel 渲染节点可见时才尝试旧接口。软件格式来自本机 libavcodec 注册表。检测结果不保证外部编码器版本、实际吞吐量或头显兼容性。命令行示例：`--encoder qsv --encoder-gpu 0000:00:02.0`，也可指定 `/dev/dri/renderD128`。自动模式在启动时按 NVENC、QSV、VA-API、CPU 的顺序查询所选格式；指定显卡后不会改选其他显卡。探测超时或全部失败时保留原有回退策略。选择编码 GPU 不会更改桌面采集设备。QSV 需要支持相应编码格式的 Intel 显卡、驱动及 FFmpeg；若 HEVC 播放卡顿，请尝试 H.264（头显显示为 AVC）。
- 多显卡笔记本（例如 Intel 核显 + NVIDIA 独显）可将「多显卡调度策略」切换为「按屏就近（智能）」（命令行 `--encoder-routing nearest`），按各显示器物理连接的 DRM 显卡自动分配（如外接独显口走 NVIDIA NVENC，笔记本内屏走 Intel QSV），同时 VR 独立走渲染卡；也可在界面或命令行分别为单块屏幕（`--display-encoder HDMI-A-1=nvenc --display-encoder eDP-1=qsv:0000:00:02.0`）和 VR（`--vr-encoder nvenc`）单独指定编码显卡。
- 桌面帧率默认按每块显示器独立跟随（`--desktop-fps 0`），最高 240 Hz。已有配置保留原上限，请在「刷新率上限」选择「自动（跟随屏幕）」解除限帧。该值是发送目标，不代表实测吞吐量，也不改变头显面板档位。
- NVIDIA 显卡的「桌面 · Vulkan NV12 转换」状态来自该 PCI 设备的 CUDA UUID 与 Vulkan 设备 UUID 匹配及计算管线创建测试，不是独立的 Vulkan Video 编码器。仍选择 NVENC 行的 AVC 或 HEVC 8 位。niri 默认尝试原生采集；PipeWire 需显式开启 `PICO_NATIVE_DESKTOP=1` 并满足输出条件。实际 DMA-BUF 导入取决于采集端格式和修饰符；失败可回退到共享内存或指定显卡的外部编码路径。此状态不代表 SteamVR、零拷贝或性能实测。
- **NVENC 桌面输入**：默认优先保留 DMA-BUF。niri 或显式启用原生 PipeWire 时，若采集实际协商为共享内存 RGB、原尺寸、无旋转/补边、8 位 AVC/HEVC、SDR 且目标为有限范围，则尝试按所选显卡的实际编码会话能力注册 ARGB/ABGR。每帧变化仍需向 CUDA 显存上传一次，非零拷贝；NVENC 内部仍需转换为 4:2:0。首个有效码流后日志出现 `NVENC packed RGB active`。默认开启「NVENC 桌面 · 允许 Vulkan 转换」；关闭（命令行 `--no-nvenc-vulkan-fallback`）将请求共享内存而非 DMA-BUF，禁用原生 Vulkan 转换，失败仍可能改用外部编码器。重启生效，不影响选卡能力探测或 VR。
- 对比测试：保留 Vulkan 开关，设 `PICO_NATIVE_DMABUF=0 PICO_DESKTOP_COLOR_RANGE=limited`，然后保持同样条件再加 `PICO_DESKTOP_RGB=0` 走旧转换路径。比较色条、丢帧和实际接收帧率；不保证色彩完全相同或时延一定更低。
- 原生 NVIDIA NVENC 桌面使用 Vulkan 转换时默认开启双缓冲零拷贝 Vulkan → CUDA → NVENC 并行流水线、零拷贝码流回传、最高 240 Hz 的 vblank 锁定屏幕采集节奏与多屏错峰 IDR，并在高帧率/多屏场景下自动选用 P1/P2 低延迟高吞吐预设、默认关闭 CUDA Spatial AQ（`PICO_DESKTOP_PIPELINE=0` 可退回串行，`PICO_DESKTOP_NVENC_PRESET=p3` 与 `PICO_DESKTOP_NVENC_AQ=1` 可调回 P3+AQ，`PICO_DESKTOP_NVENC_SPLIT=0` 可禁用分片编码）。
- 在 niri 下，H.264 / HEVC 的 QSV 桌面默认尝试 DMA-BUF → VA VPP → QSV。需安装 PipeWire、libva、libavcodec、libavutil 开发包后构建，且合成器与 QSV 使用同一 Intel 渲染节点。日志出现 `direct QSV surface active` 才表示已启用；不支持时回退到外部编码器。`PICO_QSV_DMABUF=0` 可禁用。
- 原生 QSV 在支持时优先使用 tiled DMA-BUF（`PICO_QSV_TILED=0` 禁用）、采集/VPP/QSV 双线程流水线（`PICO_QSV_PIPELINE=0` 禁用）、VA-API 支持时的 VDEnc 低功耗编码（`PICO_QSV_LOW_POWER=0` 跳过；H.264 启用 `low_delay_brc=1`）、单屏或 4K 流在双 VDBOX Intel GPU 上自动开启双列 HEVC 分片并在多屏并发时切换为独立 VDBOX 调度（`PICO_QSV_TILE_COLS=1` 可强制单列）、错峰 2 秒 GOP，以及最高 240 Hz 的 vblank 锁定屏幕采集节奏（`PICO_DESKTOP_MULTI_FPS_CAP=60` 可恢复多屏限帧）。出错时先以新 IDR 重启标准线性原生路径，再回退到外部编码器。
- 在「串流 → 配置 → 编码 GPU 与格式」下方，选择 Intel QSV 或自动后，可为原生 QSV 桌面选择 BT.709 / BT.601 矩阵、有限 / 全范围和 NV12 / P010，重启服务后生效。默认 BT.709、有限范围、NV12。命令行开关：`--qsv-bt601`、`--qsv-full-range`、`--qsv-p010`。P010 是 HEVC Main10 SDR，不是 HDR；10.x 协议或 H.264 保留 8 位。色彩矩阵与范围设置仅用于原生路径，不改变 VR。
- 停止串流后，在「编码 GPU 与格式 → 编码测速」中并发采集全部活动屏幕，仅在本机编码。预热 2 秒，统一统计 4 秒。「当前分屏路由」遵循逐屏覆盖和就近 GPU 设置；单项对比则让所有屏幕使用同一候选编码器。系统可能会提示选择共享屏幕。不录像、不发送，不以合成画面或软件回退代替失败的硬件测速。总吞吐量仅含有效屏幕，静止桌面可能降帧，结果不是头显帧率。
- 按 **Ctrl+K** 跨页搜索设置，支持中英文关键词。用 **↑ / ↓** 选择、**Enter** 跳转、**Esc** 关闭。**Ctrl+1 至 7** 切换页面。
- 选择或自动识别到 10.6.x 协议时，左栏和搜索结果会隐藏 **DP-VR**，**Ctrl+3** 暂停使用，其他快捷键不变。
- 在「桌面与键鼠 → 手柄与鼠标」中，拖动旋转手柄，点击按键后可在全键盘和鼠标图上多选。点「确认」保存组合，取消或按 Esc 放弃。光标策略与改键实时生效。
- 在手柄卡片上分别开启「摇杆快速拨动」。从中位 **220 ms** 内拨到单轴至少 90%，从首次达到 90% 起 **280 ms** 内回中，才敲一次方向键。任一段超时，该手按当前摇杆位置恢复原来的滚动控制，直到回中，不补发之前的动作。默认 +X 向右、+Y 向上；仅 −Y 向右、−X 向上的设备需开旧轴兼容。
- 「摇杆与滚动」中可独立调整两段时限（各 40–1500 ms）。也可在串流时点「拨一下测时间」，10 秒内拨一次。测量手不发送方向键或滚动；两段实测值各加 25 ms 并限于可调范围，双手共用。旧版总时限按 44% / 56% 分配。四向与「摇杆按压」独立支持单键、组合键、鼠标操作或禁用，实时生效，不改变 VR 游戏输入。
- 「摇杆与滚动」的响应曲线支持单击加点、拖动调整、双击删点。自定义曲线平滑穿过控制点；恢复指数曲线可清除所有中间点。
- 侧栏「应用」后的数字表示等待重启的设置组数。点击可查看明细，改回原值可撤销待应用的变更。已连接头显时，停止或重启服务前需确认断开。
- 在「日志」页按 **Ctrl+F** 筛选。暂停只冻结当前显示，不会停止记录；「复制结果」仅复制匹配的行。

### 实验性 Intel SteamVR 编码

按上文安装原生 QSV 构建依赖，VR 编码选择 Intel QSV 和对应的渲染节点，使用 8 位 H.264 或 HEVC。
启动服务时设置 `PICO_VR_NATIVE_QSV=1`（默认关闭）。每眼将共享内存中的 RGB0 上传到 VA VPP，
在进程内通过 libavcodec/QSV 获取完整压缩帧。省去了 FFmpeg 子进程、管道和 HEVC 分帧等待，
**仍有 CPU 上传和硬件缓冲**。关键帧请求无需重启，码率变化仍会重建编码器。
仅用于 TCP 串流，USB 保持原路径。日志 `First SHM stereo IDR pair admitted` 和 `backend=Native` 表示原生双眼关键帧已入队，
不代表头显已解码。任一眼失败，双眼一起回退到 FFmpeg QSV，仍失败则一起切换到软件编码。
每次切换都会丢弃旧编码队列，等两眼同帧号的新关键帧到齐后再发。
若持续采集且已有双眼画面送入编码器，1.5 秒仍无成对输出，就跳过卡住的 QSV，直接切到软件编码；空闲时不计时。
驱动调用无法安全强制中断，退出等待最多 250 毫秒，每进程最多保留两个原生工作线程。若驱动长期卡住，需重启服务进程。
取消环境变量并重启即可对照。硬件自测：`cargo nextest run --locked --lib --run-ignored only live_native_vr_qsv_stereo`，
使用两路 1472×1472 HEVC 合成画面，不测头显端到端延迟。

### 无线串流码率

- **SteamVR**：新配置默认开启「无线 VR 动态码率」。如果旧配置已关闭，可在「画质」中直接开启。
  两眼同步降速，连续约 2 秒都有顺畅的 TCP 视频写入后再逐步升速。
  `--vr-bitrate` 是双眼合计目标上限（默认 200000 kbps）；PICO 4 Ultra 等 Fixed-AADT 设备还受起始上限约束
  （默认合计 120 Mbps），链路稳定后可超过起始值。关闭开关或使用 `--auto-bitrate=false` 会固定在起始值。
- **原生多桌面**：每屏独立调节和恢复关键帧，按活跃视频通道数限制升速幅度。可用 `PICO_DESKTOP_ABR=0`
  单独关闭桌面调速，详见[桌面说明](docs/DESKTOP_ZH.md)。

调速使用本地 TCP 反馈，不需要额外的 UDP 探测，不调整 USB 或 DP-VR。NVENC 直通支持在线调速；
SteamVR 的 FFmpeg 备用路径会合并变更后重启编码进程，可能短暂停顿。码率是编码目标，不是带宽保证或硬限流。
### PICO 4 / PICO 4 Ultra

运行 PICO 互联 10.6 的头显（PICO 4、PICO 4 Ultra）通过 Wi-Fi 连接时会自动识别。需要手动指定时，用 GUI 的 **头显协议** 或 `--protocol`。参阅 [协议说明](docs/PICO4_WIFI_ZH.md) 和 [桌面测试说明](docs/DESKTOP_TESTS_ZH.md)。

## 开发与贡献

若未使用 `nix develop`，请在构建依赖之外安装 [cargo-nextest](https://nexte.st/docs/installation/pre-built-binaries/)。

```bash
nix develop                 # 或手动安装上文列出的构建依赖
cargo build --release
./steamvr-driver/build.sh   # SteamVR 驱动（C++）
cargo nextest run --locked
cargo test --locked --doc   # nextest 暂不支持文档测试
# 可选：Linux TCP 实时回环与 FFmpeg/libx264 调速重启测试（无需头显）
cargo nextest run --locked --lib --run-ignored only 'stereo_loopback_' 'ffmpeg_rate_changes_'
```

- `src/`：服务端与图形界面（Rust）；`steamvr-driver/`：SteamVR 驱动（C++/Vulkan）；
  `proto/`：协议定义；`docs/`：功能文档；`patches/`：合成器补丁。
- 桌面环境相关逻辑通过抽象接口实现（`src/desktop/backend.rs`、`src/desktop/pointer.rs`），
  新增桌面环境支持时实现对应接口即可。
- 欢迎提交 Issue 与 Pull Request。任何改动不得破坏已有功能与已支持的环境；请尽量补充测试，运行日志使用英文。

## 致谢

- **PICO**：感谢 PICO 的头显与 PICO 互联平台，本项目与之互通。
- **[PICO 手势与串流增强](https://github.com/doxtor6/pico-connect-enhancements)**（MIT）：SteamVR 驱动中的裸手手势、
  捏合点击防偏移与 One Euro 手部防抖移植自它的 `hand/` 代码（[`steamvr-driver/hand_gestures.h`](steamvr-driver/hand_gestures.h)）。
- **[ALVR](https://github.com/alvr-org/ALVR)**：它的 SteamVR 驱动与 Vulkan 采集层为在 Linux 上串流 SteamVR 指明了路，
  本项目的画面采集与提交时序沿用了它的做法。
- **[Monado](https://monado.freedesktop.org/)**：感谢它为 Linux 构建开源 XR 生态。
- **[Wayland](https://wayland.freedesktop.org/)** 以及各协议、门户与合成器的开发者（DRM 租用、ScreenCast 与
  InputCapture 门户、KDE KWin、wlroots、niri），DP-VR、桌面采集与边缘穿越都建立在它们之上。
- **Valve** 的 OpenVR 与 SteamVR，以及 **[VRCFaceTracking](https://github.com/benaclejames/VRCFaceTracking)**
  提供的 VRChat 面捕协议。

## 开源协议与免责声明

本项目采用 **GNU Affero General Public License v3.0 or later (`AGPL-3.0-or-later`)** 开源协议，详见 [LICENSE](LICENSE) 及补充声明 [NOTICE](NOTICE)。

> **免责声明**：本项目**不是** PICO 官方程序，也未获得 PICO 官方的认可、授权或支持，仅作为 Linux 桌面环境下的独立替代方案提供。PICO 相关的软件、硬件、商标及相关产品的全部权利均归 PICO 官方主体所有。本软件按“现状”（AS IS）提供，不附带任何形式的担保。
