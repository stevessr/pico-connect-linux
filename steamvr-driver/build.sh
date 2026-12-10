#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT_DIR="${SCRIPT_DIR}/build"
mkdir -p "${OUT_DIR}"

OPENVR_INC="${OPENVR_INCLUDE:-}"
VULKAN_INC="${VULKAN_INCLUDE:-}"

if [ -z "${OPENVR_INC}" ]; then
  OPENVR_INC="$(dirname "$(find /nix/store -maxdepth 4 -name 'openvr_driver.h' 2>/dev/null | head -n 1)")"
fi
if [ -z "${VULKAN_INC}" ]; then
  VULKAN_INC="$(dirname "$(dirname "$(find /nix/store -maxdepth 4 -path '*/vulkan/vulkan.h' 2>/dev/null | head -n 1)")")"
fi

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
