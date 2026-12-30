#!/usr/bin/env bash
# Install this unpacked release into a prefix.
#   ./install.sh                 per user, into ~/.local (no root; no udev/firewall files)
#   sudo ./install.sh /usr/local system-wide, plus udev rules, uinput autoload, firewalld service
#   ./install.sh --uninstall [prefix]
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

uninstall=0
if [ "${1:-}" = "--uninstall" ]; then uninstall=1; shift; fi
if [ "$(id -u)" = 0 ]; then default_prefix=/usr/local; else default_prefix="$HOME/.local"; fi
PREFIX="${1:-$default_prefix}"

files=(
  bin/pico-connect-linux
  bin/pico-connect-gui
  lib/pico-connect-linux/driver_pico_linux.so
  lib/pico-connect-linux/libpico_vulkan_layer.so
  lib/pico-connect-linux/pico-kms-fd
  share/applications/pico-connect-gui.desktop
)
# /usr/local/lib/udev is not read by udev; system files go under /etc.
system_files=(
  "lib/udev/rules.d/70-pico-connect-linux.rules:/etc/udev/rules.d/70-pico-connect-linux.rules"
  "lib/modules-load.d/pico-connect-linux.conf:/etc/modules-load.d/pico-connect-linux.conf"
  "lib/modprobe.d/pico-connect-linux.conf:/etc/modprobe.d/pico-connect-linux.conf"
  "lib/firewalld/services/pico-connect-linux.xml:/etc/firewalld/services/pico-connect-linux.xml"
  "share/polkit-1/actions/io.github.xkeyc.pico-connect-linux.vkms.policy:/usr/share/polkit-1/actions/io.github.xkeyc.pico-connect-linux.vkms.policy"
)
systemd_unit="/etc/systemd/system/pico-vkms.service"

if [ "$uninstall" = 1 ]; then
  for f in "${files[@]}"; do rm -fv "$PREFIX/$f"; done
  rmdir "$PREFIX/lib/pico-connect-linux" 2>/dev/null || true
  if [ "$(id -u)" = 0 ]; then
    command -v systemctl >/dev/null 2>&1 && systemctl disable --now pico-vkms.service >/dev/null 2>&1 || true
    rm -fv "$systemd_unit"
    for pair in "${system_files[@]}"; do rm -fv "${pair#*:}"; done
    command -v systemctl >/dev/null 2>&1 && systemctl daemon-reload >/dev/null 2>&1 || true
  fi
  exit 0
fi

for f in "${files[@]}"; do
  mode=644; case "$f" in bin/*|*.so|*/pico-kms-fd) mode=755 ;; esac
  install -Dm"$mode" "$HERE/$f" "$PREFIX/$f"
done
echo "Installed into $PREFIX"

if [ "$(id -u)" = 0 ]; then
  for pair in "${system_files[@]}"; do install -Dm644 "$HERE/${pair%%:*}" "${pair#*:}"; done
  if [ -f "$HERE/lib/systemd/system/pico-vkms.service" ]; then
    install -d /etc/systemd/system
    sed "s|/usr/bin/pico-connect-linux|$PREFIX/bin/pico-connect-linux|g" \
      "$HERE/lib/systemd/system/pico-vkms.service" > "$systemd_unit"
    chmod 644 "$systemd_unit"
  fi
  modprobe uinput 2>/dev/null || true
  udevadm control --reload-rules 2>/dev/null && udevadm trigger 2>/dev/null || true
  command -v systemctl >/dev/null 2>&1 && systemctl daemon-reload >/dev/null 2>&1 || true
  command -v systemctl >/dev/null 2>&1 && systemctl enable --now pico-vkms.service >/dev/null 2>&1 || true
  command -v firewall-cmd >/dev/null && firewall-cmd --reload >/dev/null 2>&1 || true
  echo "udev rules, uinput autoload, VKMS service, Polkit policy and the firewalld service 'pico-connect-linux' installed."
  echo "Open the firewall with: firewall-cmd --permanent --add-service=pico-connect-linux && firewall-cmd --reload"
else
  echo "Per-user install: for USB/DP-VR and desktop input, also run as root:"
  echo "  sudo install -Dm644 $HERE/lib/udev/rules.d/70-pico-connect-linux.rules /etc/udev/rules.d/"
  echo "  sudo install -Dm644 $HERE/lib/modules-load.d/pico-connect-linux.conf /etc/modules-load.d/"
  echo "and open TCP 56137, UDP 5353/61375/61537/61735 in your firewall."
fi
case ":$PATH:" in *":$PREFIX/bin:"*) ;; *) echo "Note: $PREFIX/bin is not on PATH." ;; esac
