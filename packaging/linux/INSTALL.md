# pico-connect-linux — Linux release bundle

Portable **x86_64 Linux** build of [pico-connect-linux](https://github.com/stevessr/pico-connect-linux):
headless streaming server, bilingual GUI, and the SteamVR Linux Direct-Mode driver.

Built on Ubuntu 22.04, so the binaries need **glibc 2.35 or newer**
(Ubuntu 22.04+, Debian 12+, Fedora 36+, Arch, NixOS). On older distributions use the
Nix flake or build from source.

## Contents

    bin/pico-connect-linux                        Headless server (CLI)
    bin/pico-connect-gui                          Bilingual control panel (eframe/egui)
    share/pico-connect-linux/driver_pico_linux.so SteamVR Linux Direct-Mode driver
    share/pico-connect-linux/libpico_vulkan_layer.so  Optional legacy Vulkan capture layer
    share/pico-connect-linux/99-pico-connect.rules    udev rules for USB / uinput
    share/applications/pico-connect-gui.desktop  Desktop entry
    install.sh                                    Installer
    README.md, README_ZH.md, LICENSE, NOTICE

## Install

    tar xzf pico-connect-linux-*-x86_64-linux.tar.gz
    cd pico-connect-linux-*-x86_64-linux
    ./install.sh

The default prefix is `~/.local`; use `./install.sh --prefix /usr/local` (with sudo) for a
system-wide install. The GUI finds the driver through the `share/pico-connect-linux`
directory next to `bin`, so keep that layout intact.

## Runtime dependencies

The Rust binaries themselves only need glibc; streaming uses these tools/libraries at runtime.
Install a CJK font (`fonts-noto-cjk`, `noto-fonts-cjk`, ...) to see the Chinese UI.

**Ubuntu / Debian**

    sudo apt install ffmpeg pipewire pipewire-bin gstreamer1.0-tools gstreamer1.0-pipewire \
      gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad \
      libvulkan1 libgl1 libxkbcommon0 libwayland-client0 libx11-6 libxcursor1 libxi6 \
      libxrandr2 fontconfig fonts-noto-cjk

NVIDIA: install the proprietary driver (NVENC). AMD/Intel: install `mesa-va-drivers`
for VA-API hardware encoding.

**Arch Linux**

    sudo pacman -S ffmpeg pipewire gstreamer gst-plugins-base gst-plugins-good \
      gst-plugins-bad vulkan-icd-loader libglvnd libxkbcommon wayland libx11 \
      libxcursor libxi libxrandr fontconfig noto-fonts-cjk

**Fedora**

    sudo dnf install ffmpeg pipewire gstreamer1-plugins-base gstreamer1-plugins-good \
      gstreamer1-plugins-bad-free vulkan-loader libglvnd libxkbcommon wayland \
      libX11 libXcursor libXi libXrandr fontconfig google-noto-sans-cjk-fonts

## SteamVR Direct-Mode driver

Install and register the driver from the GUI:

> **SteamVR & Logs → Install & Register SteamVR Driver (Direct Mode)**

or from a terminal:

    pico-connect-linux --install-steamvr

This copies the driver to `~/.local/share/pico-connect-linux/driver/` and appends it to
`~/.config/openvr/openvrpaths.vrpath` (an automatic `.pico-backup` is created; existing
external drivers are preserved). Use `--unregister-steamvr` to remove it.

## USB / DP-VR permissions

USB mode and virtual mouse/keyboard injection need udev rules:

    sudo install -Dm644 share/pico-connect-linux/99-pico-connect.rules /etc/udev/rules.d/99-pico-connect.rules
    sudo udevadm control --reload-rules && sudo udevadm trigger
    sudo modprobe uinput

Reconnect the headset afterwards. Wi-Fi streaming works without these rules.

## Quick start

    # GUI control panel
    pico-connect-gui

    # Headless server
    pico-connect-linux --name "My-PC" --codec h265 --encoder nvenc \
      --vr-width 2592 --vr-height 2592 --vr-fps 90 --vr-bitrate 150000

    # Lossless DP-VR Direct Mode (experimental)
    pico-connect-linux --dpvr --dpvr-clarity 3 --dpvr-rotation 0

## Troubleshooting

- **`ffmpeg` / `pw-cat` / `gst-launch-1.0` not found** — install the runtime dependencies
  above; the server logs the missing tool and falls back or disables that feature.
- **SteamVR does not see the headset** — install the driver from the GUI, restart SteamVR,
  and check `~/.config/openvr/openvrpaths.vrpath` contains the pico driver path.
- **USB device permission denied** — install the udev rules and reconnect the headset.
- **GUI fails to start on Wayland** — make sure `libxkbcommon`, `wayland` and your GPU
  driver are installed; X11 is supported as well.

---

# 中文说明

本压缩包是 **x86_64 Linux** 便携版，包含命令行服务端、中英文控制面板和 SteamVR 直连驱动。
构建于 Ubuntu 22.04，要求 **glibc ≥ 2.35**（Ubuntu 22.04+、Debian 12+、Fedora 36+、Arch、NixOS）。
更旧的发行版请使用 Nix flake 或从源码构建。

## 安装

    tar xzf pico-connect-linux-*-x86_64-linux.tar.gz
    cd pico-connect-linux-*-x86_64-linux
    ./install.sh

默认安装到 `~/.local`；系统级安装使用 `sudo ./install.sh --prefix /usr/local`。

## 运行时依赖

需要 `ffmpeg`、`pipewire`（含 `pw-cat`）、GStreamer（`pipewiresrc`）、Vulkan 驱动，以及
OpenGL / X11 / Wayland 相关库。各发行版安装命令见上方英文部分。

## SteamVR 驱动

打开 `pico-connect-gui`，进入 **SteamVR & Logs** 页，点击
**Install & Register SteamVR Driver (Direct Mode)**；或运行：

    pico-connect-linux --install-steamvr

## USB / DP-VR 权限

USB 模式和虚拟键鼠注入需要安装 udev 规则：

    sudo install -Dm644 share/pico-connect-linux/99-pico-connect.rules /etc/udev/rules.d/99-pico-connect.rules
    sudo udevadm control --reload-rules && sudo udevadm trigger
    sudo modprobe uinput

安装后重新插拔头显；仅 Wi-Fi 串流不需要这些规则。其余用法与故障排查见上方英文部分。
