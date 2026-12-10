#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT_DIR="${SCRIPT_DIR}/build"
mkdir -p "${OUT_DIR}"

OPENVR_INC="${OPENVR_INCLUDE:-}"
VULKAN_INC="${VULKAN_INCLUDE:-}"

# Explicit OPENVR_INCLUDE / VULKAN_INCLUDE win; otherwise look in a local SDK checkout, the usual
# distro include directories, pkg-config, and finally the Nix store.
if [ -z "${OPENVR_INC}" ]; then
  for inc in "${HOME:-/nonexistent}/openvr-sdk/headers" /usr/include/openvr /usr/include /usr/local/include/openvr /usr/local/include; do
    if [ -f "$inc/openvr_driver.h" ]; then OPENVR_INC="$inc"; break; fi
  done
  if [ -z "$OPENVR_INC" ] && command -v pkg-config >/dev/null 2>&1; then
    while IFS= read -r inc; do
      if [ -f "$inc/openvr_driver.h" ]; then OPENVR_INC="$inc"; break; fi
    done < <(pkg-config --cflags-only-I openvr 2>/dev/null | tr ' ' '\n' | sed -n 's/^-I//p' || true)
  fi
  if [ -z "$OPENVR_INC" ] && [ -d /nix/store ]; then
    header="$(find /nix/store -maxdepth 4 -name openvr_driver.h -print -quit 2>/dev/null || true)"
    if [ -n "$header" ]; then OPENVR_INC="$(dirname "$header")"; fi
  fi
fi
if [ -z "${VULKAN_INC}" ]; then
  for inc in /usr/include /usr/local/include "${VULKAN_SDK:-/nonexistent}/include"; do
    if [ -f "$inc/vulkan/vulkan.h" ]; then VULKAN_INC="$inc"; break; fi
  done
  if [ -z "$VULKAN_INC" ] && [ -d /nix/store ]; then
    header="$(find /nix/store -maxdepth 4 -path '*/vulkan/vulkan.h' -print -quit 2>/dev/null || true)"
    if [ -n "$header" ]; then VULKAN_INC="$(dirname "$(dirname "$header")")"; fi
  fi
fi
if [ -z "$OPENVR_INC" ] || [ ! -f "$OPENVR_INC/openvr_driver.h" ]; then
  echo "OpenVR headers not found; set OPENVR_INCLUDE=/path/to/openvr/headers." >&2
  exit 1
fi
if [ -z "$VULKAN_INC" ] || [ ! -f "$VULKAN_INC/vulkan/vulkan.h" ]; then
  echo "Vulkan headers not found; install vulkan-headers or set VULKAN_INCLUDE=/path/to/include." >&2
  exit 1
fi
echo "OpenVR IPC interface: $(grep -m1 'IVRIPCResourceManagerClient_Version =' "$OPENVR_INC/openvr_driver.h" || true)"

echo "Building driver_pico_linux.so (OPENVR_INC=${OPENVR_INC}, VULKAN_INC=${VULKAN_INC})..."
g++ -O2 -std=c++20 -fPIC -shared -fvisibility=hidden \
  -I"${OPENVR_INC}" \
  -I"${VULKAN_INC}" \
  "${SCRIPT_DIR}/driver_pico_linux.cpp" \
  -lpthread -ldl \
  -o "${OUT_DIR}/driver_pico_linux.so"

echo "Building libpico_vulkan_layer.so (VULKAN_INC=${VULKAN_INC})..."
g++ -O2 -std=c++20 -fPIC -shared -fvisibility=hidden \
  -I"${VULKAN_INC}" \
  "${SCRIPT_DIR}/vk_capture_layer.cpp" \
  -lpthread \
  -o "${OUT_DIR}/libpico_vulkan_layer.so"

echo "Running driver tests..."
g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/hand_gestures_test.cpp" -o "${OUT_DIR}/hand_gestures_test"
"${OUT_DIR}/hand_gestures_test"
g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/swap_index_test.cpp" -o "${OUT_DIR}/swap_index_test"
"${OUT_DIR}/swap_index_test"

ls -lh "${OUT_DIR}/driver_pico_linux.so" "${OUT_DIR}/libpico_vulkan_layer.so"
