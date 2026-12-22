# pico-connect-linux

**English** | [简体中文](README_ZH.md)

pico-connect-linux is an open-source, unofficial Linux implementation of the PICO Connect PC application.
It is developed and tested primarily on **PICO Space Pro** and is compatible with other headsets that support PICO Connect.

- Desktop streaming with virtual displays and keyboard & mouse sharing (PCH) ([experimental native niri outputs](docs/NIRI_VIRTUAL_OUTPUT.md))
- SteamVR streaming with controllers and hand tracking, with bare-hand gestures (left palm-up pinch opens the
  Dashboard, steady pinch clicks, fist as grip) and One Euro hand smoothing
- Face and eye tracking with built-in VRCFaceTracking output (for VRChat)
- **DP-VR**: uncompressed, low-latency video over DisplayPort (PICO Space Pro)
- Bilingual (English / Chinese) GUI and a command-line server

No PICO account sign-in is required; all communication stays on the local network.

> If you play VR on Linux, you may also like my other projects:
> [ImmersiveVR](https://github.com/xkeyC/ImmersiveVR) (real-time 2D-to-3D for the desktop) and
> [utk-steamvr](https://github.com/xkeyC/utk-steamvr) (VIVE Ultimate Trackers on Linux).

## Feature Support

| Connection Mode | Feature | Status |
| :--- | :--- | :---: |
| **WiFi** | Desktop Streaming | ✅ Working |
| **WiFi** | Virtual Displays | ✅ Working |
| **WiFi** | Keyboard & Mouse Sharing (PCH) | ✅ Working |
| **WiFi** | VR Streaming & Hand Tracking | ✅ Working |
| **WiFi** | VR Foveated Streaming (eye-tracked) + VR Foveated Rendering (SteamVR OpenXR + OpenVR, on supported headsets) | ✅ Upstream verified |
| **WiFi** | SteamVR Hand Tracking Enhancements (gestures, steady pinch clicks, smoothing; from [PICO Enhancements](https://github.com/doxtor6/pico-connect-enhancements)) | ✅ Working |
| **WiFi** | Controllers (desktop input & SteamVR) | ✅ Working |
| **WiFi** | Built-in VRCFT Protocol (Face & Eye Tracking) | ✅ Working |
| **WiFi** | Audio: headset speaker & microphone (PC audio is output only to the headset while streaming; the headset microphone becomes the default input) | ✅ Working |
| **USB** | USB Mode Features | ⚠️ Unstable (not recommended) |
| **DP-VR** | DisplayPort Video with WiFi Controller (`5176×2804@90Hz`) | ✅ Working |

Documentation:

- [Desktop streaming, input & audio](docs/DESKTOP.md)
- [DP-VR configuration, clarity modes & debugging](docs/DPVR.md)
- [HDR on the headset: HDR desktop streaming, behaviour & measurements](docs/HDR.md)

## System Support

| | Supported |
| :--- | :--- |
| **Desktop environment** | KDE Plasma 6 (Wayland, full support), niri, X11 (basic support) |
| **Video encoding** | NVIDIA NVENC, Intel Quick Sync (QSV), VA-API (AMD / Intel), software encoding |
| **Desktop environment** | See [Window Manager Support](#window-manager-support) |
| **Video encoding** | NVIDIA NVENC, VA-API (AMD / Intel), software encoding |
| **VR runtime** | SteamVR (Linux) |
| **DP-VR** | PICO Space Pro; GPU with DisplayPort 1.4 and DSC; KDE Plasma 6 requires the KWin patch ([`patches/kwin`](patches/kwin/README.md)); verified on RTX 4090 |
| **Audio** | PipeWire |
| **Distributions** | NixOS (flake and NixOS module); [prebuilt packages](#prebuilt-packages) for Debian / Ubuntu, Fedora / openSUSE and Arch, plus a generic tarball |

## Window Manager Support

| Window manager | Desktop streaming | Virtual displays | Keyboard & mouse sharing (PCH) | DP-VR | Contributors |
| :--- | :---: | :---: | :---: | :---: | :--- |
| **KDE Plasma 6** (Wayland) | ✅ | ✅ | ✅ | ✅ ([KWin patch](patches/kwin/README.md)) | [@xkeyC](https://github.com/xkeyC) |
| **niri** | ✅ | — | — | — | [@stevessr](https://github.com/stevessr) |
| **Hyprland** | ✅ | ✅ (headless outputs) | — | — | [@shilai-li](https://github.com/shilai-li) |
| **Wayfire** | ✅ | ✅ (headless outputs) | ⚠️ [Wayfire plugin](https://github.com/xiaohuirong/wayfire-plugins-pico-inputcapture) + [patched InputCapture portal](docs/DESKTOP.md#keyboard-and-mouse-sharing-on-wayfire) | — | [@xiaohuirong](https://github.com/xiaohuirong) |
| **GNOME** (Wayland) | ✅ | — | ⚠️ | — | [@domexie](https://github.com/domexie) |
| **GNOME** (X11) | ✅ (basic) | — | — | — | [@Cdbbb](https://github.com/Cdbbb) |

✅ working · ⚠️ partial or untested · — not supported yet.

## Installation

### NixOS (recommended)

Add the flake input and enable the module:

```nix
# flake.nix
inputs.pico-connect-linux.url = "github:xkeyC/pico-connect-linux";

# configuration.nix (with `inputs` passed to your modules)
imports = [ inputs.pico-connect-linux.nixosModules.default ];
programs.pico-connect-linux = {
  enable = true;      # server, GUI, SteamVR driver, firewall ports and device permissions
  patchKWin = true;   # required only for DP-VR on KDE Plasma
  # cudaSupport: NVIDIA NVRTC for GPU scaling of NVENC desktop streams (unfree).
  # On by default when services.xserver.videoDrivers includes "nvidia"; AMD/Intel do not need it.
};
```

### Other distributions (build from source)
### Prebuilt packages

Each [release](https://github.com/xkeyC/pico-connect-linux/releases) has a `.deb` (Ubuntu 22.04+, Debian 12+), an `.rpm`
(Fedora, openSUSE), an Arch `.pkg.tar.zst` and a generic `.tar.gz` (`./install.sh`); Nix users can use
`.#pico-connect-linux-bin`. See [docs/PACKAGING.md](docs/PACKAGING.md).

### Build from source

1. Install the build dependencies: Rust (stable), `protobuf` (protoc), `gcc`, `pkg-config`, OpenVR and Vulkan headers,
   FFmpeg, PipeWire, GStreamer (base/good/bad plugins and development headers: libgstreamer1.0-dev, libgstreamer-plugins-base1.0-dev on Debian/Ubuntu), and the Wayland, X11 and xkbcommon development packages.
   For native encoder detection install a C++17 compiler, libva headers for VA-API and oneVPL headers
   (or legacy Media SDK headers) for Intel QSV **before building**. NVENC uses the bundled SDK header.
   Driver libraries are loaded at runtime; missing probe support does not disable manual encoder settings.
2. Build the server and the SteamVR driver:

   ```bash
   git clone https://github.com/xkeyC/pico-connect-linux.git
   cd pico-connect-linux
   cargo build --release
   ./steamvr-driver/build.sh
   ```

   On Arch/CachyOS the driver script detects `~/openvr-sdk/headers` and standard system include directories.
   OpenVR v2.15.6 is the pinned baseline for SteamVR IPC resource manager `_003`.
   Newer SDK headers exposing `_004` are also accepted at compile time, but the running SteamVR
   must expose that exact interface version. For maximum runtime compatibility use v2.15.6.
   Explicit `OPENVR_INCLUDE` and `VULKAN_INCLUDE` override discovery.
3. Grant access to input devices and the headset's USB device with the following udev rules (effective after re-login):

   ```text
   KERNEL=="uinput", MODE="0660", TAG+="uaccess"
   SUBSYSTEM=="usb", ATTR{idVendor}=="2d40", MODE="0660", TAG+="uaccess"
   ```
   and load the `uinput` kernel module.
4. Allow TCP `56137` and UDP `5353`, `61375`, `61537`, `61735` through the firewall.
5. For DP-VR on KDE Plasma, apply the patch in [patches/kwin](patches/kwin/README.md) and rebuild KWin.

### First Use

1. Start the GUI: `pico-connect-gui` (`./target/release/pico-connect-gui` when built from source).
2. On the **SteamVR** page, click **Install** next to *Install and register driver* (required once).
3. On the headset, open PICO Connect, select this PC and start desktop or SteamVR streaming.
   **"Private Access (same account only)"** in the headset's PICO Connect settings must stay disabled; otherwise the
   PC cannot be discovered without signing in.

By default, closing the GUI also stops its service. Use `pico-connect-gui --tray` to keep it running when you close
its window, or `pico-connect-gui --background` (also `PICO_TRAY=1 pico-connect-gui`) to start in the tray.
Launch the GUI again to reopen it. **Quit PICO Connect** in the window or tray stops the service and exits.
If the desktop has no StatusNotifier tray host or loses it, the window appears and closing it exits.

Command line: `pico-connect-linux --install-steamvr` registers the driver, `pico-connect-linux` starts the server, and
`pico-connect-linux --help` lists all options. DP-VR configuration: [docs/DPVR.md](docs/DPVR.md).

Once installed, the SteamVR driver is updated automatically whenever the server (GUI or command line) starts or
launches SteamVR, because a driver from another build drops every tracking packet and the headset then shows only a
frozen first frame. Restart SteamVR when the log says so. Set `PICO_NO_DRIVER_AUTO_UPDATE=1` to keep the installed
driver.

### Using the control panel

- Open **Streaming → Configuration → GPU & encoding** to query driver capabilities in the background without launching FFmpeg. Select a format in a GPU/encoder row or the Auto row, then restart the service. Rescan after driver or device changes. NVENC is matched by PCI address; VA-API and Intel QSV share the selected DRM render node. QSV prefers the oneVPL 2.x dispatcher and only uses the legacy Media SDK fallback when exactly one Intel render node is visible. Software formats come from the local libavcodec registry. Capabilities do not guarantee the external encoder build, throughput or headset compatibility. CLI: `--encoder qsv --encoder-gpu 0000:00:02.0` (or use a render node such as `/dev/dri/renderD128`). Auto queries the selected format at startup in NVENC, QSV, VA-API, CPU order. A pinned GPU excludes other GPUs. Timeouts or inconclusive probes retain the original fallback policy. This does not change the capture GPU. QSV requires codec support in the GPU, driver and FFmpeg. If HEVC stalls, try H.264 (shown as AVC on the headset).
- For multi-GPU setups (such as hybrid Intel + NVIDIA laptops), switch **GPU routing policy** to **Nearest GPU** (`--encoder-routing nearest`) to automatically route each physical display to its physically connected DRM GPU (for example, external NVIDIA outputs via NVENC and the internal panel via Intel QSV) while VR independently uses its render GPU. You can also override individual displays (`--display-encoder HDMI-A-1=nvenc --display-encoder eDP-1=qsv:0000:00:02.0`) or VR (`--vr-encoder nvenc`) in the GUI or CLI.
- Desktop FPS defaults to Auto (`--desktop-fps 0`), following each output up to 240 Hz. Existing saved caps are retained: choose Auto under Refresh rate limit to unlock them. This does not change the headset panel modes or guarantee sustained delivery.
- The NVIDIA desktop Vulkan NV12 indicator checks the CUDA UUID at that PCI address against the Vulkan device UUID and builds the compute pipeline. Choose 8-bit AVC or HEVC under NVENC; this is not a Vulkan Video encoder. Native niri capture is attempted by default; eligible PipeWire outputs need `PICO_NATIVE_DESKTOP=1`. DMA-BUF import depends on capture formats and modifiers and can fall back to shared memory or the selected GPU's external encoder. The indicator does not verify SteamVR, zero-copy operation or throughput.
- **Native NVIDIA desktop input:** DMA-BUF remains preferred. For negotiated packed RGB shared memory (niri or opt-in PipeWire), the application attempts an ARGB/ABGR NVENC input only for unrotated, unscaled, unpadded, 8-bit H.264/HEVC SDR with limited output range. It uploads each changed frame to CUDA memory on the selected card; this is not zero-copy. NVENC still converts to 4:2:0 internally. Look for `NVENC packed RGB active` after a valid encoded frame. The GUI's **NVENC desktop · Allow Vulkan conversion** switch defaults on. Off (`--no-nvenc-vulkan-fallback`) requests shared memory instead of DMA-BUF and forbids native Vulkan conversion; an external encoder may still be used. Restart after changing it. This switch does not disable the picker's capability probe or affect VR.
- **A/B:** with Vulkan conversion allowed, compare `PICO_NATIVE_DMABUF=0 PICO_DESKTOP_COLOR_RANGE=limited` against the same settings with `PICO_DESKTOP_RGB=0` to force the existing conversion path. Check color bars, frame drops and accepted FPS; neither lower latency nor equivalent color is assumed. For a local niri H.264 smoke test, set `PICO_RGB_TEST_OUTPUT`, `PICO_RGB_TEST_WIDTH`, `PICO_RGB_TEST_HEIGHT` to the actual unrotated physical output and pixel dimensions, and `PICO_RGB_TEST_UUID` to the full GPU UUID on multi-GPU systems. Run `cargo nextest run --locked --lib --run-ignored only live_niri_rgb_without_vulkan_or_external_fallback` (captures that screen for six seconds to an in-memory counting sink).
- Native NVIDIA NVENC desktop streaming with Vulkan conversion enables a 2-slot zero-copy overlapped Vulkan → CUDA → NVENC pipeline with zero-copy bitstream readback, vblank-locked screencopy pacing up to 240 Hz, staggered IDRs across concurrent screens, and high-throughput P1/P2 presets without CUDA Spatial AQ (`PICO_DESKTOP_PIPELINE=0` restores serial encode, `PICO_DESKTOP_NVENC_PRESET=p3` and `PICO_DESKTOP_NVENC_AQ=1` restore P3 + Spatial AQ, and `PICO_DESKTOP_NVENC_SPLIT=0` disables split encoding).
- On niri, H.264 / HEVC QSV desktop capture tries DMA-BUF → VA VPP → QSV by default. Build with PipeWire, libva, libavcodec and libavutil development packages. The compositor and QSV must share an Intel render node. Look for `direct QSV surface active`; unsupported setups fall back to the external encoder. Set `PICO_QSV_DMABUF=0` to opt out.
- Native QSV uses tiled DMA-BUF when supported (`PICO_QSV_TILED=0`), overlapped capture/VPP/QSV pipelining (`PICO_QSV_PIPELINE=0`), VDEnc low-power encoding when supported by VA-API (`PICO_QSV_LOW_POWER=0`, using `low_delay_brc=1` for H.264), dual-column HEVC tiling for single-stream or 4K outputs (`PICO_QSV_TILE_COLS=1` to disable, switching automatically to independent VDBOX scheduling when 2+ sub-4K streams run concurrently), staggered 2 s GOPs, and vblank-locked screencopy cadence up to 240 Hz (`PICO_DESKTOP_MULTI_FPS_CAP=60` restores the multi-display cap). On failure it retries the standard linear native path with a fresh IDR before external fallback.
- Under **Streaming → Configuration**, select Intel QSV or Auto. Below **GPU & encoding**, choose a native QSV matrix (BT.709 or BT.601), range (limited or full) and surface (NV12 or P010). Restart the service to apply. Defaults: BT.709, limited, NV12. CLI: `--qsv-bt601`, `--qsv-full-range`, `--qsv-p010`. P010 is HEVC Main10 SDR, not HDR. Protocol 10.x and H.264 stay 8-bit. Matrix/range preferences do not affect external fallback encoders or VR.
- Open **GPU & encoding → Benchmark** and stop any active stream. Run captures all active outputs concurrently for local encoding (2 s warmup + 4 s common sample). Choose **Current routes** for per-display overrides/nearest GPU, or test each candidate on every output. The portal may ask which screens to share. No recording or transmission; no synthetic or CPU fallback. The sum covers only valid outputs. Static desktops may produce fewer frames; these are encoded frames, not headset FPS.
- Press **Ctrl+K** to search across pages in English or Chinese. Use **↑ / ↓** to select, **Enter** to jump, and **Esc** to close. **Ctrl+1** through **Ctrl+7** switch pages.
- When you select a 10.6.x protocol or the app detects one, **DP-VR** disappears from the sidebar and search results. **Ctrl+3** is disabled; other shortcuts stay the same.
- Under **Desktop & Input → Controller & mouse**, drag to rotate a controller, click a button and select one or more keys and mouse buttons. Confirm to save the combination or cancel with Esc. Cursor and binding changes apply live.
- Enable **Quick stick flicks** separately on each controller. Reach 90% in one direction within **220 ms**, then return to center within **280 ms** of first reaching 90%. Only a successful return taps an arrow. Either timeout resumes that hand’s configured scrolling at its current position until neutral, without replaying earlier motion. +X is right and +Y is up; enable legacy flick axes only for −Y right / −X up.
- Under **Stick & scrolling**, adjust each stage independently (40–1500 ms), or choose **Measure one flick** during desktop streaming and flick once within 10 seconds. The selected hand sends neither arrows nor scrolling during measurement. Each measured stage gets 25 ms of extra time within the slider range. Both hands share the resulting limits. Old single-window profiles split 44%/56% on load. Directions and **Stick click** support separate bindings, including chords, mouse actions and disabled. Changes apply live without affecting VR game input.
- Under **Stick & scrolling**, click to add points, drag to move them and double-click to delete. The smooth response curve passes through each point. Restore the power curve to clear all custom points.
- The number on **Apply** counts groups awaiting a restart. Click it to review the changes, or restore a setting's original value to remove the change. Stopping or restarting with a headset connected requires confirmation.
- On **Logs**, press **Ctrl+F** to filter. **Pause** freezes the view without stopping collection. **Copy results** copies only the matching lines.

### Experimental Intel SteamVR encoder

Build with the native QSV dependencies above. Select Intel QSV and its render node for VR,
choose 8-bit H.264 or HEVC, then launch the service with `PICO_VR_NATIVE_QSV=1` (unset by default).
Each eye uploads SHM RGB0 to VA VPP and gets complete packets from libavcodec/QSV in-process.
This avoids the FFmpeg CLI pipe and HEVC boundary lookahead, **not** the CPU upload or hardware buffering.
TCP only; USB keeps the usual path. IDR requests stay in-process; bitrate changes reopen both codecs.
Check for `First SHM stereo IDR pair admitted` with `backend=Native`. If either encoder fails, both switch
to FFmpeg QSV, then to software if needed. Each switch retires both queues and requires a fresh pair of
keyframes with matching frame indices. Admission does not confirm headset decoding. Unset the variable and restart to compare.
If live capture continues with a submitted pair but no paired output for 1.5 s, the session skips the
unresponsive QSV backend and goes directly to software. Idle capture doesn't count. A blocked VA call
can't be safely interrupted: teardown waits at most 250 ms and at most two native workers per process
may remain blocked. Restart the service process to reclaim a persistently stuck driver thread.
Hardware smoke test: `cargo nextest run --locked --lib --run-ignored only live_native_vr_qsv_stereo`.
It uses two synthetic 1472×1472 HEVC streams, not the headset or an end-to-end latency measurement.

### Wi-Fi streaming bitrate

- **SteamVR:** *Adaptive Wi-Fi VR bitrate* defaults to on for new settings. If previously disabled, turn it on
  under *Picture*. The eyes back off together and probe upward after about two seconds of smooth TCP writes
  for both eyes. `--vr-bitrate` sets the combined target ceiling (default 200000 kbps). Fixed-AADT headsets
  such as PICO 4 Ultra start under a separate cap (default 120 Mbps total) and can climb past it.
  Turning the switch off or using `--auto-bitrate=false` fixes the target at the starting rate.
- **Native desktops:** each screen adapts and recovers its own keyframes. Upward steps are shared across active
  video channels. Set `PICO_DESKTOP_ABR=0` to disable desktop adaptation separately. See [Desktop](docs/DESKTOP.md).

This uses local TCP feedback, not a UDP probe, and does not adjust USB or DP-VR. Direct NVENC reconfigures in
place; the SteamVR FFmpeg fallback batches changes and may pause briefly to restart its encoders. These are
encoder targets, not hard traffic limits or guaranteed throughput.
### PICO 4 and PICO 4 Ultra

Headsets on PICO Connect 10.6 (PICO 4, PICO 4 Ultra) are detected automatically over Wi-Fi. To force a protocol, use **Headset protocol** in the GUI or `--protocol`. See the [protocol notes (Chinese)](docs/PICO4_WIFI_ZH.md) and [desktop tests](docs/DESKTOP_TESTS_ZH.md).

## Development & Contributing

If you are not using `nix develop`, install [cargo-nextest](https://nexte.st/docs/installation/pre-built-binaries/) in addition to the build dependencies.

```bash
nix develop                 # or install the build dependencies listed above
cargo build --release
./steamvr-driver/build.sh   # SteamVR driver (C++)
cargo nextest run --locked
cargo test --locked --doc   # Doctests are not supported by nextest
# Optional: real-time Linux TCP loopback and FFmpeg/libx264 restart tests (no headset)
cargo nextest run --locked --lib --run-ignored only 'stereo_loopback_' 'ffmpeg_rate_changes_'
```

- `src/` — server and GUI (Rust); `steamvr-driver/` — SteamVR driver (C++/Vulkan);
  `proto/` — protocol definitions; `docs/` — feature documentation; `patches/` — compositor patches.
- Desktop-environment-specific logic is implemented behind abstract interfaces (`src/desktop/backend.rs`,
  `src/desktop/pointer.rs`); support for a new desktop environment is added by implementing them.
- Issues and pull requests are welcome. A change must not break any existing feature or supported environment;
  please add tests where possible and keep runtime log messages in English.

## Acknowledgements

- **PICO**: for the headsets and the PICO Connect platform this project interoperates with.
- **[PICO Enhancements](https://github.com/doxtor6/pico-connect-enhancements)** (MIT): the bare-hand
  gestures, pinch click stabilisation and One Euro hand smoothing in the SteamVR driver are adapted from its
  `hand/` code ([`steamvr-driver/hand_gestures.h`](steamvr-driver/hand_gestures.h)).
- **[ALVR](https://github.com/alvr-org/ALVR)**: its SteamVR driver and Vulkan capture layer showed how to stream
  SteamVR on Linux; the frame capture and present timing here follow its approach.
- **[Monado](https://monado.freedesktop.org/)**: for building the open-source XR stack on Linux.
- **[Wayland](https://wayland.freedesktop.org/)** and the protocol, portal and compositor developers
  (DRM leasing, ScreenCast and InputCapture portals, KDE KWin, wlroots and niri), which make DP-VR, desktop
  capture and edge crossing possible.
- **Valve** for OpenVR and SteamVR, and **[VRCFaceTracking](https://github.com/benaclejames/VRCFaceTracking)**
  for the face tracking protocol used with VRChat.

## License & Disclaimer

This project is licensed under the **GNU Affero General Public License v3.0 or later (`AGPL-3.0-or-later`)** — see [LICENSE](LICENSE) and [NOTICE](NOTICE) for details.

> **Disclaimer**: This project is **NOT** an official PICO application and is **NOT** affiliated with, endorsed, authorized, or supported by PICO. It is provided solely as an independent alternative for Linux desktop environments. All PICO software, hardware, trademarks, and related products belong exclusively to their respective official PICO entities. This software is provided "AS IS", without warranty of any kind.

### TCP audio bandwidth headroom

`PICO_AUDIO_RESERVE_KBPS` defaults to `3000` (accepted range 2000–4000 kbps). While the headset speaker route is active, the reserve is shared across negotiated video lanes, including both VR eyes. Native NVENC desktop and TCP VR bitrate controllers subtract their share from the video ceiling even with ABR disabled; pausing or stopping audio releases it. Minimum encoder rates still apply. Fixed-rate desktop fallback encoders do not support live bitrate updates. This is an application-level encoder budget, not a guaranteed Wi-Fi QoS reservation; PCM format, USB transport and playback buffering are unchanged.
