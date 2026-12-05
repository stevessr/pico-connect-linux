# pico-connect-linux

[English](README.md) | **简体中文**

在 Linux 电脑上使用 PICO 头显：PICO 互联电脑端的开源、非官方替代品。
主要面向 **PICO Space Pro** 开发和测试，其他使用 PICO 互联的头显一般也能用。

- 把 Linux 桌面串流到头显，支持额外的虚拟屏幕和键鼠跨屏
- 玩 SteamVR 游戏，手柄、裸手追踪都可以
- 给 VRChat 用的面捕和眼追（内置，不用另装软件）
- **DP-VR**：通过 DP 线传输不压缩、低延迟的画面（PICO Space Pro）
- 中英双语控制面板，另有命令行服务端

不需要登录 PICO 账号，所有数据都只在本地局域网内传输。

## 功能状态

| 连接模式 | 功能 | 状态 |
| :--- | :--- | :---: |
| **WiFi** | 桌面串流 | ✅ 正常 |
| **WiFi** | 虚拟显示器 | ✅ 正常 |
| **WiFi** | 键鼠共享（PCH） | ✅ 正常 |
| **WiFi** | VR 串流 & 手势追踪 | ✅ 正常 |
| **WiFi** | VRCFT 集成协议（面捕 & 眼追） | ✅ 正常 |
| **WiFi** | 音频：头显扬声器与麦克风（电脑声音只在头显播放，头显麦克风作为默认输入） | 🧪 待验证 |
| **USB** | USB 模式相关功能 | ⚠️ 不稳定（不推荐使用） |
| **DP-VR** | DP 传输画面 + WiFi 控制（`5176×2804@90Hz`） | ✅ 正常 |

更多说明：[桌面串流、输入与音频](docs/DESKTOP_ZH.md) · [DP-VR 开启方法、画质档位与使用技巧](docs/DPVR_ZH.md)。

## 系统支持

| | 支持情况 |
| :--- | :--- |
| **桌面环境** | KDE Plasma 6（Wayland）：主要支持，功能最全 · niri · X11（基础功能） |
| **显卡 / 视频编码** | NVIDIA（NVENC）· AMD / Intel（VA-API）· 无硬件编码时用 CPU |
| **VR** | Linux 版 SteamVR |
| **DP-VR** | PICO Space Pro + 支持 DisplayPort 1.4（DSC）的显卡 + 打了项目自带 KWin 补丁的 KDE Plasma 6；已在 RTX 4090 上测试 |
| **音频** | PipeWire |
| **发行版** | NixOS（提供 flake 和模块）；其他发行版从源码编译 |

## 安装

### NixOS（推荐）

添加 flake 并启用模块：

```nix
# flake.nix
inputs.pico-connect-linux.url = "github:xkeyC/pico-connect-linux";

# configuration.nix（需要把 `inputs` 传给模块）
imports = [ inputs.pico-connect-linux.nixosModules.default ];
programs.pico-connect-linux = {
  enable = true;      # 程序、控制面板、SteamVR 驱动、防火墙端口、设备权限
  patchKWin = true;   # 仅在 KDE Plasma 上使用 DP-VR 时需要
};
```

### 其他发行版（源码编译）

1. 安装编译依赖：Rust（stable）、`protobuf`（protoc）、`gcc`、`pkg-config`、OpenVR 和 Vulkan 头文件、
   FFmpeg、PipeWire、GStreamer（base/good/bad 插件）、Wayland / X11 / xkbcommon 开发包。
2. 编译程序和 SteamVR 驱动：

   ```bash
   git clone https://github.com/xkeyC/pico-connect-linux.git
   cd pico-connect-linux
   cargo build --release
   ./steamvr-driver/build.sh
   ```
3. 允许访问输入设备和头显的 USB 设备（添加 udev 规则后重新登录）：

   ```text
   KERNEL=="uinput", MODE="0660", TAG+="uaccess"
   SUBSYSTEM=="usb", ATTR{idVendor}=="2d40", MODE="0660", TAG+="uaccess"
   ```
   并加载 `uinput` 内核模块。
4. 防火墙放行：TCP `56137`，UDP `5353`、`61375`、`61537`、`61735`。
5. 在 KDE Plasma 上使用 DP-VR，需要用 [patches/kwin](patches/kwin/README.md) 的补丁重新编译 KWin。

### 第一次使用

1. 打开控制面板：`pico-connect-gui`（或 `./target/release/pico-connect-gui`）。
2. 在 **SteamVR 与日志** 页点 **安装并注册 SteamVR 驱动**（只需一次）。
3. 在头显里打开 PICO 互联，选择你的电脑，开始桌面或 SteamVR 串流。
   请保持「**仅允许同一账号连接 / Private Access**」为关闭状态，这样头显不登录也能找到电脑。

习惯用命令行：`pico-connect-linux --install-steamvr` 注册驱动，`pico-connect-linux` 启动服务端
（`pico-connect-linux --help` 查看全部选项）。DP-VR 见 [docs/DPVR_ZH.md](docs/DPVR_ZH.md)。

## 开发与贡献

```bash
nix develop                 # 或者自行安装上面列出的依赖
cargo build --release
./steamvr-driver/build.sh   # SteamVR 驱动（C++）
cargo test
```

- `src/`：服务端和控制面板（Rust）；`steamvr-driver/`：SteamVR 驱动（C++/Vulkan）；
  `proto/`：协议定义；`docs/`：功能文档；`patches/`：合成器补丁。
- 与桌面环境相关的代码都放在几个小接口后面（`src/desktop/backend.rs`、`src/desktop/pointer.rs`），
  要支持新的桌面环境，实现这些接口即可。
- 欢迎提 Issue 和 PR。任何改动都不能破坏已有功能和已支持的环境；请尽量补充测试，运行日志保持英文。

## 开源协议与免责声明

本项目采用 **GNU Affero General Public License v3.0 or later (`AGPL-3.0-or-later`)** 开源协议，详见 [LICENSE](LICENSE) 及补充声明 [NOTICE](NOTICE)。

> **免责声明**：本项目**不是** PICO 官方程序，也未获得 PICO 官方的认可、授权或支持，仅作为 Linux 桌面环境下的独立替代方案提供。PICO 相关的软件、硬件、商标及相关产品的全部权利均归 PICO 官方主体所有。本软件按“现状”（AS IS）提供，不附带任何形式的担保。
