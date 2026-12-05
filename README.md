# pico-connect-linux

**English** | [简体中文](README_ZH.md)

Use your PICO headset with a Linux PC — an open-source, unofficial alternative to the PICO Connect PC app.
Mainly built and tested for **PICO Space Pro**; other headsets that use PICO Connect should also work.

- Stream your Linux desktop to the headset, with extra virtual screens and keyboard & mouse sharing
- Play SteamVR games, with controllers or hand tracking
- Face and eye tracking for VRChat (built-in, no extra software needed)
- **DP-VR**: uncompressed, low-latency video over a DisplayPort cable (PICO Space Pro)
- Control panel in English and Chinese, plus a command-line server

No PICO account login is needed: everything stays on your local network.

## Feature Support

| Connection Mode | Feature | Status |
| :--- | :--- | :---: |
| **WiFi** | Desktop Streaming | ✅ Working |
| **WiFi** | Virtual Displays | ✅ Working |
| **WiFi** | Keyboard & Mouse Sharing (PCH) | ✅ Working |
| **WiFi** | VR Streaming & Hand Tracking | ✅ Working |
| **WiFi** | Built-in VRCFT Protocol (Face & Eye Tracking) | ✅ Working |
| **WiFi** | Audio: headset speaker & microphone (PC audio routed to the headset only, headset mic as default input) | 🧪 To be verified |
| **USB** | USB Mode Features | ⚠️ Unstable (not recommended) |
| **DP-VR** | DisplayPort Video with WiFi Controller (`5176×2804@90Hz`) | ✅ Working |

More details: [desktop streaming, input & audio](docs/DESKTOP.md) · [DP-VR setup, quality modes and tips](docs/DPVR.md).

## System Support

| | Supported |
| :--- | :--- |
| **Desktop** | KDE Plasma 6 (Wayland) — main target, all features · niri · X11 (basic) |
| **GPU / video encoding** | NVIDIA (NVENC) · AMD / Intel (VA-API) · CPU fallback |
| **VR** | SteamVR on Linux |
| **DP-VR** | PICO Space Pro + a GPU with DisplayPort 1.4 (DSC) + KDE Plasma 6 with the bundled KWin patch; tested on RTX 4090 |
| **Audio** | PipeWire |
| **Distributions** | NixOS (flake + module provided); other distributions build from source |

## Installation

### NixOS (recommended)

Add the flake and enable the module:

```nix
# flake.nix
inputs.pico-connect-linux.url = "github:xkeyC/pico-connect-linux";

# configuration.nix (with `inputs` passed to your modules)
imports = [ inputs.pico-connect-linux.nixosModules.default ];
programs.pico-connect-linux = {
  enable = true;      # app, control panel, SteamVR driver, firewall ports, device permissions
  patchKWin = true;   # only needed for DP-VR on KDE Plasma
};
```

### Other distributions (build from source)

1. Install the build dependencies: Rust (stable), `protobuf` (protoc), `gcc`, `pkg-config`, OpenVR and Vulkan headers,
   FFmpeg, PipeWire, GStreamer (base/good/bad plugins), Wayland / X11 / xkbcommon development files.
2. Build the app and the SteamVR driver:

   ```bash
   git clone https://github.com/xkeyC/pico-connect-linux.git
   cd pico-connect-linux
   cargo build --release
   ./steamvr-driver/build.sh
   ```
3. Allow access to input and the headset's USB device (udev rule, then re-login):

   ```text
   KERNEL=="uinput", MODE="0660", TAG+="uaccess"
   SUBSYSTEM=="usb", ATTR{idVendor}=="2d40", MODE="0660", TAG+="uaccess"
   ```
   and load the `uinput` kernel module.
4. Open the firewall: TCP `56137`, UDP `5353`, `61375`, `61537`, `61735`.
5. For DP-VR on KDE Plasma, rebuild KWin with [patches/kwin](patches/kwin/README.md).

### First run

1. Start the control panel: `pico-connect-gui` (or `./target/release/pico-connect-gui`).
2. In **SteamVR & Logs**, click **Install & Register SteamVR Driver** (once).
3. On the headset, open PICO Connect and pick your PC for desktop or SteamVR streaming.
   Keep **"Private Access (same account only)"** turned off so the headset can find your PC without logging in.

Prefer the terminal? `pico-connect-linux --install-steamvr` registers the driver and `pico-connect-linux` starts the
server (`pico-connect-linux --help` lists all options). For DP-VR see [docs/DPVR.md](docs/DPVR.md).

## Development & Contributing

```bash
nix develop                 # or install the dependencies listed above
cargo build --release
./steamvr-driver/build.sh   # SteamVR driver (C++)
cargo test
```

- `src/` — server and control panel (Rust); `steamvr-driver/` — SteamVR driver (C++/Vulkan);
  `proto/` — protocol definitions; `docs/` — feature documentation; `patches/` — compositor patches.
- Desktop-environment specific code lives behind small interfaces (`src/desktop/backend.rs`, `src/desktop/pointer.rs`);
  support for another desktop is added by implementing them.
- Issues and pull requests are welcome. A change must not break any existing feature or supported environment;
  please add tests where possible and keep runtime log messages in English.

## License & Disclaimer

This project is licensed under the **GNU Affero General Public License v3.0 or later (`AGPL-3.0-or-later`)** — see [LICENSE](LICENSE) and [NOTICE](NOTICE) for details.

> **Disclaimer**: This project is **NOT** an official PICO application and is **NOT** affiliated with, endorsed, authorized, or supported by PICO. It is provided solely as an independent alternative for Linux desktop environments. All PICO software, hardware, trademarks, and related products belong exclusively to their respective official PICO entities. This software is provided "AS IS", without warranty of any kind.
