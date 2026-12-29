#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT_DIR="${SCRIPT_DIR}/build"
mkdir -p "${OUT_DIR}"

# Regenerate the embedded shader from its source so merge conflicts cannot leave a
# stale SPIR-V binary with a mismatched push-constant layout.
GLSLANG_VALIDATOR="${GLSLANG_VALIDATOR:-glslangValidator}"

compile_shader() {
  local target_env="$1"
  local src="$2"
  local name="$3"
  local symbol="$4"
  shift 4

  local spv="${OUT_DIR}/${name}.spv"
  local hdr="${OUT_DIR}/${name}_generated.h"
  if command -v spirv-opt >/dev/null 2>&1; then
    "${GLSLANG_VALIDATOR}" -V --target-env "${target_env}" "$@" -o "${spv}" "${SCRIPT_DIR}/shaders/${src}"
    spirv-opt -O --target-env="${target_env}" "${spv}" -o "${spv}" || \
      echo "warning: spirv-opt failed on ${name}; keeping glslangValidator output" >&2
  else
    "${GLSLANG_VALIDATOR}" -V --target-env "${target_env}" -Os "$@" -o "${spv}" "${SCRIPT_DIR}/shaders/${src}"
  fi
  spirv-val --target-env "${target_env}" "${spv}"
  {
    printf '#pragma once\n#include <cstddef>\n#include <cstdint>\n\n'
    printf 'static constexpr uint32_t %s[] = {\n' "${symbol}"
    LC_ALL=C od -An -v -t x4 --endian=little "${spv}" | \
      awk '{ printf "    "; for (i = 1; i <= NF; i++) printf "0x%su, ", $i; printf "\n" }'
    printf '};\nstatic constexpr size_t %sSize = sizeof(%s);\n' "${symbol}" "${symbol}"
  } > "${hdr}.tmp"
  mv "${hdr}.tmp" "${hdr}"
}

compile_shader vulkan1.0 dp_fullscreen.vert    dp_fullscreen_vert         kDpFullscreenVertSpv
compile_shader vulkan1.0 dp_pack.frag          dp_pack_frag               kDpPackFragSpv
compile_shader vulkan1.0 dp_metadata.frag      dp_metadata_frag           kDpMetadataFragSpv
compile_shader vulkan1.0 stream_aadt.frag      stream_aadt                kStreamAadtFragSpv
compile_shader vulkan1.0 stream_aadt_nv12.comp stream_aadt_nv12           kStreamAadtNv12Spv
compile_shader vulkan1.0 stream_aadt_nv12.comp stream_aadt_nv12_wide      kStreamAadtNv12WideSpv      -DWG_X=16 -DWG_Y=4
compile_shader vulkan1.0 stream_aadt_nv12.comp stream_aadt_nv12_lut       kStreamAadtNv12LutSpv       -DLUT_PASS=1
# Optional capabilities are compiled separately; baseline stays Vulkan 1.0.
compile_shader vulkan1.2 stream_aadt_nv12.comp stream_aadt_nv12_half      kStreamAadtNv12HalfSpv      -DHALF_ACC=1
compile_shader vulkan1.2 stream_aadt_nv12.comp stream_aadt_nv12_halfwide  kStreamAadtNv12HalfWideSpv  -DHALF_ACC=1 -DWG_X=16 -DWG_Y=4
compile_shader vulkan1.1 stream_aadt_nv12.comp stream_aadt_nv12_warp      kStreamAadtNv12WarpSpv      -DWARP_COORD=1
compile_shader vulkan1.1 stream_aadt_nv12.comp stream_aadt_nv12_warpwide  kStreamAadtNv12WarpWideSpv  -DWARP_COORD=1 -DWG_X=16 -DWG_Y=4
compile_shader vulkan1.2 stream_aadt_nv12.comp stream_aadt_nv12_halfwarp  kStreamAadtNv12HalfWarpSpv  -DHALF_ACC=1 -DWARP_COORD=1
compile_shader vulkan1.2 stream_aadt_nv12.comp stream_aadt_nv12_halfwarpwide kStreamAadtNv12HalfWarpWideSpv -DHALF_ACC=1 -DWARP_COORD=1 -DWG_X=16 -DWG_Y=4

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

read -r -a EXTRA_CXX_ARR <<< "${EXTRA_CXXFLAGS:-}"

echo "Building driver_pico_linux.so (OPENVR_INC=${OPENVR_INC}, VULKAN_INC=${VULKAN_INC})..."
g++ -O3 -fno-math-errno -fno-trapping-math -std=c++20 -fPIC -shared \
  -fvisibility=hidden -fvisibility-inlines-hidden "${EXTRA_CXX_ARR[@]}" \
  -I"${OUT_DIR}" \
  -I"${OPENVR_INC}" \
  -I"${VULKAN_INC}" \
  "${SCRIPT_DIR}/driver_pico_linux.cpp" \
  -Wl,-O1,--as-needed -lpthread -ldl \
  -o "${OUT_DIR}/driver_pico_linux.so"

echo "Building libpico_vulkan_layer.so (VULKAN_INC=${VULKAN_INC})..."
g++ -O3 -fno-math-errno -fno-trapping-math -std=c++20 -fPIC -shared \
  -fvisibility=hidden -fvisibility-inlines-hidden "${EXTRA_CXX_ARR[@]}" \
  -I"${VULKAN_INC}" \
  "${SCRIPT_DIR}/vk_capture_layer.cpp" \
  -Wl,-O1,--as-needed -lpthread \
  -o "${OUT_DIR}/libpico_vulkan_layer.so"

run_test() {
  local name="$1"
  shift
  g++ -O2 -std=c++20 -Wall -Wextra -Werror "$@" \
    "${SCRIPT_DIR}/tests/${name}.cpp" -o "${OUT_DIR}/${name}"
  "${OUT_DIR}/${name}"
}

echo "Running driver tests..."
run_test bridge_dedup_test
run_test hand_gestures_test
run_test swap_index_test
run_test descriptor_cache_test
run_test stereo_nv12_layout_test
run_test aadt_mesh_test
run_test single_flight_worker_test -pthread
run_test encoded_socket_write_test -pthread
run_test gpu_timestamp_test
run_test sampling_quality_test
run_test aadt_axis_table_test
run_test bilinear_merge_test
run_test warp_coord_test
run_test tile_tuner_test
run_test vr_perf_cache_test
run_test variant_tuner_test
run_test external_timeline_test
run_test frame_read_tracker_test
run_test writer_fence_wait_test
run_test nonblocking_encode_test -pthread
run_test deferred_capture_test -pthread
run_test vr_perf_options_test

ls -lh "${OUT_DIR}/driver_pico_linux.so" "${OUT_DIR}/libpico_vulkan_layer.so"
