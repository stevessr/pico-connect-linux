#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT_DIR="${SCRIPT_DIR}/build"
mkdir -p "${OUT_DIR}"

# Regenerate the embedded shader from its source so merge conflicts cannot leave a
# stale SPIR-V binary with a mismatched push-constant layout.
GLSLANG_VALIDATOR="${GLSLANG_VALIDATOR:-glslangValidator}"
"${GLSLANG_VALIDATOR}" -V --target-env vulkan1.0 -Os \
  -o "${OUT_DIR}/stream_aadt.spv" "${SCRIPT_DIR}/shaders/stream_aadt.frag"
spirv-val --target-env vulkan1.0 "${OUT_DIR}/stream_aadt.spv"
{
  printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
  printf 'static constexpr uint32_t kStreamAadtFragSpv[] = {\n'
  LC_ALL=C od -An -v -t x4 --endian=little "${OUT_DIR}/stream_aadt.spv" | \
    awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
  printf '};\nstatic constexpr size_t kStreamAadtFragSpvSize = sizeof(kStreamAadtFragSpv);\n'
} > "${OUT_DIR}/stream_aadt_generated.h.tmp"
mv "${OUT_DIR}/stream_aadt_generated.h.tmp" "${OUT_DIR}/stream_aadt_generated.h"
"${GLSLANG_VALIDATOR}" -V --target-env vulkan1.0 -Os \
  -o "${OUT_DIR}/stream_aadt_nv12.spv" "${SCRIPT_DIR}/shaders/stream_aadt_nv12.comp"
spirv-val --target-env vulkan1.0 "${OUT_DIR}/stream_aadt_nv12.spv"
{
  printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
  printf 'static constexpr uint32_t kStreamAadtNv12Spv[] = {\n'
  LC_ALL=C od -An -v -t x4 --endian=little "${OUT_DIR}/stream_aadt_nv12.spv" | \
    awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
  printf '};\nstatic constexpr size_t kStreamAadtNv12SpvSize = sizeof(kStreamAadtNv12Spv);\n'
} > "${OUT_DIR}/stream_aadt_nv12_generated.h.tmp"
mv "${OUT_DIR}/stream_aadt_nv12_generated.h.tmp" "${OUT_DIR}/stream_aadt_nv12_generated.h"
"${GLSLANG_VALIDATOR}" -V --target-env vulkan1.0 -Os -DWG_X=16 -DWG_Y=4 \
  -o "${OUT_DIR}/stream_aadt_nv12_wide.spv" "${SCRIPT_DIR}/shaders/stream_aadt_nv12.comp"
spirv-val --target-env vulkan1.0 "${OUT_DIR}/stream_aadt_nv12_wide.spv"
{
  printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
  printf 'static constexpr uint32_t kStreamAadtNv12WideSpv[] = {\n'
  LC_ALL=C od -An -v -t x4 --endian=little "${OUT_DIR}/stream_aadt_nv12_wide.spv" | \
    awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
  printf '};\nstatic constexpr size_t kStreamAadtNv12WideSpvSize = sizeof(kStreamAadtNv12WideSpv);\n'
} > "${OUT_DIR}/stream_aadt_nv12_wide_generated.h.tmp"
mv "${OUT_DIR}/stream_aadt_nv12_wide_generated.h.tmp" "${OUT_DIR}/stream_aadt_nv12_wide_generated.h"
"${GLSLANG_VALIDATOR}" -V --target-env vulkan1.0 -Os -DLUT_PASS=1 \
  -o "${OUT_DIR}/stream_aadt_nv12_lut.spv" "${SCRIPT_DIR}/shaders/stream_aadt_nv12.comp"
spirv-val --target-env vulkan1.0 "${OUT_DIR}/stream_aadt_nv12_lut.spv"
{
  printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
  printf 'static constexpr uint32_t kStreamAadtNv12LutSpv[] = {\n'
  LC_ALL=C od -An -v -t x4 --endian=little "${OUT_DIR}/stream_aadt_nv12_lut.spv" | \
    awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
  printf '};\nstatic constexpr size_t kStreamAadtNv12LutSpvSize = sizeof(kStreamAadtNv12LutSpv);\n'
} > "${OUT_DIR}/stream_aadt_nv12_lut_generated.h.tmp"
mv "${OUT_DIR}/stream_aadt_nv12_lut_generated.h.tmp" "${OUT_DIR}/stream_aadt_nv12_lut_generated.h"
# Optional capabilities are compiled separately; baseline stays Vulkan 1.0.
"${GLSLANG_VALIDATOR}" -V --target-env vulkan1.2 -Os -DHALF_ACC=1 \
  -o "${OUT_DIR}/stream_aadt_nv12_half.spv" "${SCRIPT_DIR}/shaders/stream_aadt_nv12.comp"
spirv-val --target-env vulkan1.2 "${OUT_DIR}/stream_aadt_nv12_half.spv"
{
  printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
  printf 'static constexpr uint32_t kStreamAadtNv12HalfSpv[] = {\n'
  LC_ALL=C od -An -v -t x4 --endian=little "${OUT_DIR}/stream_aadt_nv12_half.spv" | \
    awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
  printf '};\nstatic constexpr size_t kStreamAadtNv12HalfSpvSize = sizeof(kStreamAadtNv12HalfSpv);\n'
} > "${OUT_DIR}/stream_aadt_nv12_half_generated.h.tmp"
mv "${OUT_DIR}/stream_aadt_nv12_half_generated.h.tmp" "${OUT_DIR}/stream_aadt_nv12_half_generated.h"
"${GLSLANG_VALIDATOR}" -V --target-env vulkan1.2 -Os -DHALF_ACC=1 -DWG_X=16 -DWG_Y=4 \
  -o "${OUT_DIR}/stream_aadt_nv12_halfwide.spv" "${SCRIPT_DIR}/shaders/stream_aadt_nv12.comp"
spirv-val --target-env vulkan1.2 "${OUT_DIR}/stream_aadt_nv12_halfwide.spv"
{
  printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
  printf 'static constexpr uint32_t kStreamAadtNv12HalfWideSpv[] = {\n'
  LC_ALL=C od -An -v -t x4 --endian=little "${OUT_DIR}/stream_aadt_nv12_halfwide.spv" | \
    awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
  printf '};\nstatic constexpr size_t kStreamAadtNv12HalfWideSpvSize = sizeof(kStreamAadtNv12HalfWideSpv);\n'
} > "${OUT_DIR}/stream_aadt_nv12_halfwide_generated.h.tmp"
mv "${OUT_DIR}/stream_aadt_nv12_halfwide_generated.h.tmp" "${OUT_DIR}/stream_aadt_nv12_halfwide_generated.h"
"${GLSLANG_VALIDATOR}" -V --target-env vulkan1.1 -Os -DWARP_COORD=1 \
  -o "${OUT_DIR}/stream_aadt_nv12_warp.spv" "${SCRIPT_DIR}/shaders/stream_aadt_nv12.comp"
spirv-val --target-env vulkan1.1 "${OUT_DIR}/stream_aadt_nv12_warp.spv"
{
  printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
  printf 'static constexpr uint32_t kStreamAadtNv12WarpSpv[] = {\n'
  LC_ALL=C od -An -v -t x4 --endian=little "${OUT_DIR}/stream_aadt_nv12_warp.spv" | \
    awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
  printf '};\nstatic constexpr size_t kStreamAadtNv12WarpSpvSize = sizeof(kStreamAadtNv12WarpSpv);\n'
} > "${OUT_DIR}/stream_aadt_nv12_warp_generated.h.tmp"
mv "${OUT_DIR}/stream_aadt_nv12_warp_generated.h.tmp" "${OUT_DIR}/stream_aadt_nv12_warp_generated.h"
"${GLSLANG_VALIDATOR}" -V --target-env vulkan1.1 -Os -DWARP_COORD=1 -DWG_X=16 -DWG_Y=4 \
  -o "${OUT_DIR}/stream_aadt_nv12_warpwide.spv" "${SCRIPT_DIR}/shaders/stream_aadt_nv12.comp"
spirv-val --target-env vulkan1.1 "${OUT_DIR}/stream_aadt_nv12_warpwide.spv"
{
  printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
  printf 'static constexpr uint32_t kStreamAadtNv12WarpWideSpv[] = {\n'
  LC_ALL=C od -An -v -t x4 --endian=little "${OUT_DIR}/stream_aadt_nv12_warpwide.spv" | \
    awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
  printf '};\nstatic constexpr size_t kStreamAadtNv12WarpWideSpvSize = sizeof(kStreamAadtNv12WarpWideSpv);\n'
} > "${OUT_DIR}/stream_aadt_nv12_warpwide_generated.h.tmp"
mv "${OUT_DIR}/stream_aadt_nv12_warpwide_generated.h.tmp" "${OUT_DIR}/stream_aadt_nv12_warpwide_generated.h"
"${GLSLANG_VALIDATOR}" -V --target-env vulkan1.2 -Os -DHALF_ACC=1 -DWARP_COORD=1 \
  -o "${OUT_DIR}/stream_aadt_nv12_halfwarp.spv" "${SCRIPT_DIR}/shaders/stream_aadt_nv12.comp"
spirv-val --target-env vulkan1.2 "${OUT_DIR}/stream_aadt_nv12_halfwarp.spv"
{
  printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
  printf 'static constexpr uint32_t kStreamAadtNv12HalfWarpSpv[] = {\n'
  LC_ALL=C od -An -v -t x4 --endian=little "${OUT_DIR}/stream_aadt_nv12_halfwarp.spv" | \
    awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
  printf '};\nstatic constexpr size_t kStreamAadtNv12HalfWarpSpvSize = sizeof(kStreamAadtNv12HalfWarpSpv);\n'
} > "${OUT_DIR}/stream_aadt_nv12_halfwarp_generated.h.tmp"
mv "${OUT_DIR}/stream_aadt_nv12_halfwarp_generated.h.tmp" "${OUT_DIR}/stream_aadt_nv12_halfwarp_generated.h"
"${GLSLANG_VALIDATOR}" -V --target-env vulkan1.2 -Os -DHALF_ACC=1 -DWARP_COORD=1 -DWG_X=16 -DWG_Y=4 \
  -o "${OUT_DIR}/stream_aadt_nv12_halfwarpwide.spv" "${SCRIPT_DIR}/shaders/stream_aadt_nv12.comp"
spirv-val --target-env vulkan1.2 "${OUT_DIR}/stream_aadt_nv12_halfwarpwide.spv"
{
  printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
  printf 'static constexpr uint32_t kStreamAadtNv12HalfWarpWideSpv[] = {\n'
  LC_ALL=C od -An -v -t x4 --endian=little "${OUT_DIR}/stream_aadt_nv12_halfwarpwide.spv" | \
    awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
  printf '};\nstatic constexpr size_t kStreamAadtNv12HalfWarpWideSpvSize = sizeof(kStreamAadtNv12HalfWarpWideSpv);\n'
} > "${OUT_DIR}/stream_aadt_nv12_halfwarpwide_generated.h.tmp"
mv "${OUT_DIR}/stream_aadt_nv12_halfwarpwide_generated.h.tmp" "${OUT_DIR}/stream_aadt_nv12_halfwarpwide_generated.h"


OPENVR_INC="${OPENVR_INCLUDE:-}"
VULKAN_INC="${VULKAN_INCLUDE:-}"

# Explicit OPENVR_INCLUDE / VULKAN_INCLUDE win; otherwise look in a local SDK checkout, the usual
# distro include directories, pkg-config, and finally the Nix store.
if [ -z "${OPENVR_INC}" ]; then
  # Common distro, local SDK, and Nix layouts. Explicit overrides still win.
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
if [ ! -f "$OPENVR_INC/openvr_driver.h" ] || [ -z "$OPENVR_INC" ]; then
  echo "OpenVR headers not found. Use OPENVR_INCLUDE=/path/to/openvr/headers (recommended SDK v2.15.6 for IPC _003)." >&2
  exit 1
fi
if [ ! -f "$VULKAN_INC/vulkan/vulkan.h" ] || [ -z "$VULKAN_INC" ]; then
  echo "Vulkan headers not found. Install vulkan-headers or set VULKAN_INCLUDE=/path/to/include." >&2
  exit 1
fi
echo "OpenVR IPC interface: $(grep -m1 'IVRIPCResourceManagerClient_Version =' "$OPENVR_INC/openvr_driver.h" || true)"

echo "Building driver_pico_linux.so (OPENVR_INC=${OPENVR_INC}, VULKAN_INC=${VULKAN_INC})..."
g++ -O2 -std=c++20 -fPIC -shared -fvisibility=hidden \
  -I"${OUT_DIR}" \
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
  "${SCRIPT_DIR}/tests/bridge_dedup_test.cpp" -o "${OUT_DIR}/bridge_dedup_test"
"${OUT_DIR}/bridge_dedup_test"
g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/hand_gestures_test.cpp" -o "${OUT_DIR}/hand_gestures_test"
"${OUT_DIR}/hand_gestures_test"
g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/swap_index_test.cpp" -o "${OUT_DIR}/swap_index_test"
"${OUT_DIR}/swap_index_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/stereo_nv12_layout_test.cpp" -o "${OUT_DIR}/stereo_nv12_layout_test"
"${OUT_DIR}/stereo_nv12_layout_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/aadt_mesh_test.cpp" -o "${OUT_DIR}/aadt_mesh_test"
"${OUT_DIR}/aadt_mesh_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror -pthread \
  "${SCRIPT_DIR}/tests/single_flight_worker_test.cpp" -o "${OUT_DIR}/single_flight_worker_test"
"${OUT_DIR}/single_flight_worker_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror -pthread \
  "${SCRIPT_DIR}/tests/encoded_socket_write_test.cpp" -o "${OUT_DIR}/encoded_socket_write_test"
"${OUT_DIR}/encoded_socket_write_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/gpu_timestamp_test.cpp" -o "${OUT_DIR}/gpu_timestamp_test"
"${OUT_DIR}/gpu_timestamp_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/sampling_quality_test.cpp" -o "${OUT_DIR}/sampling_quality_test"
"${OUT_DIR}/sampling_quality_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/aadt_axis_table_test.cpp" -o "${OUT_DIR}/aadt_axis_table_test"
"${OUT_DIR}/aadt_axis_table_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/bilinear_merge_test.cpp" -o "${OUT_DIR}/bilinear_merge_test"
"${OUT_DIR}/bilinear_merge_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/warp_coord_test.cpp" -o "${OUT_DIR}/warp_coord_test"
"${OUT_DIR}/warp_coord_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/tile_tuner_test.cpp" -o "${OUT_DIR}/tile_tuner_test"
"${OUT_DIR}/tile_tuner_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/vr_perf_cache_test.cpp" -o "${OUT_DIR}/vr_perf_cache_test"
"${OUT_DIR}/vr_perf_cache_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/variant_tuner_test.cpp" -o "${OUT_DIR}/variant_tuner_test"
"${OUT_DIR}/variant_tuner_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/external_timeline_test.cpp" -o "${OUT_DIR}/external_timeline_test"
"${OUT_DIR}/external_timeline_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/frame_read_tracker_test.cpp" -o "${OUT_DIR}/frame_read_tracker_test"
"${OUT_DIR}/frame_read_tracker_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/writer_fence_wait_test.cpp" -o "${OUT_DIR}/writer_fence_wait_test"
"${OUT_DIR}/writer_fence_wait_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror -pthread \
  "${SCRIPT_DIR}/tests/nonblocking_encode_test.cpp" -o "${OUT_DIR}/nonblocking_encode_test"
"${OUT_DIR}/nonblocking_encode_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror -pthread \
  "${SCRIPT_DIR}/tests/deferred_capture_test.cpp" -o "${OUT_DIR}/deferred_capture_test"
"${OUT_DIR}/deferred_capture_test"

g++ -O2 -std=c++20 -Wall -Wextra -Werror \
  "${SCRIPT_DIR}/tests/vr_perf_options_test.cpp" -o "${OUT_DIR}/vr_perf_options_test"
"${OUT_DIR}/vr_perf_options_test"

ls -lh "${OUT_DIR}/driver_pico_linux.so" "${OUT_DIR}/libpico_vulkan_layer.so"
