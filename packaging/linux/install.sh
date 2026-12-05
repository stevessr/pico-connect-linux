#!/usr/bin/env bash
# Install pico-connect-linux from a release tarball.
#
#   ./install.sh                  # install into ~/.local
#   ./install.sh --prefix /usr/local
#
# Set PREFIX to change the default install prefix.
set -euo pipefail

src="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
prefix="${PREFIX:-${HOME}/.local}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --prefix)
      prefix="${2:?--prefix requires a directory}"
      shift 2
      ;;
    -h|--help)
      sed -n '2,10p' "$0"
      exit 0
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

install -d "${prefix}/bin" "${prefix}/share/pico-connect-linux" "${prefix}/share/applications"
install -m755 "${src}/bin/pico-connect-linux" "${prefix}/bin/pico-connect-linux"
install -m755 "${src}/bin/pico-connect-gui" "${prefix}/bin/pico-connect-gui"
install -m755 "${src}/share/pico-connect-linux/driver_pico_linux.so" "${prefix}/share/pico-connect-linux/driver_pico_linux.so"
install -m755 "${src}/share/pico-connect-linux/libpico_vulkan_layer.so" "${prefix}/share/pico-connect-linux/libpico_vulkan_layer.so"
install -m644 "${src}/share/pico-connect-linux/99-pico-connect.rules" "${prefix}/share/pico-connect-linux/99-pico-connect.rules"
install -m644 "${src}/share/applications/pico-connect-gui.desktop" "${prefix}/share/applications/pico-connect-gui.desktop"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "${prefix}/share/applications" >/dev/null 2>&1 || true
fi

cat <<EOF
Installed pico-connect-linux into ${prefix}

Next steps:
  1. Make sure ${prefix}/bin is on your PATH, then start the GUI:
       pico-connect-gui
  2. In the GUI open "SteamVR & Logs" and click
     "Install & Register SteamVR Driver", or run:
       ${prefix}/bin/pico-connect-linux --install-steamvr
  3. For USB / DP-VR mode install the udev rules (once):
       sudo install -Dm644 ${prefix}/share/pico-connect-linux/99-pico-connect.rules /etc/udev/rules.d/99-pico-connect.rules
       sudo udevadm control --reload-rules && sudo udevadm trigger
       sudo modprobe uinput

Runtime dependencies (ffmpeg, PipeWire, GStreamer, Vulkan) are listed in INSTALL.md.
EOF
