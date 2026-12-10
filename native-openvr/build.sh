#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
: "${OPENVR_SDK:?Set OPENVR_SDK to the Valve OpenVR source checkout at 89a78f2224fae83a99334ee87609be92daed17f1}"
out=${PICO_NATIVE_BUILD_DIR:-"$here/build"}
mkdir -p "$out/bin/linux64"
headers=("$OPENVR_SDK/headers/openvr.h")
if [[ -n ${OPENVR_ABI_DIR:-} ]]; then
  for v in 1.16.8 2.5.1 2.12.14 2.15.6; do headers+=("$OPENVR_ABI_DIR/$v.h"); done
fi
python3 "$here/gen_interfaces.py" tags "${headers[@]}" > "$out/abi_tags.inc"
python3 "$here/gen_interfaces.py" classes "${headers[@]}" > "$out/abi_classes.inc"
gpu=()
layer=()
if [[ ${PICO_NATIVE_GPU_BUILD:-0} == 1 ]]; then
  "${GLSLANG_VALIDATOR:-glslangValidator}" -V --target-env vulkan1.0 -Os     -o "$out/native_nv12.spv" "$here/../steamvr-driver/shaders/stream_aadt_nv12.comp"
  "${SPIRV_VAL:-spirv-val}" --target-env vulkan1.0 "$out/native_nv12.spv"
  python3 "$here/gen_spv.py" "$out/native_nv12.spv" > "$out/gpu_nv12_spv.h"
  gpu=(-DPICO_NATIVE_GPU_BUILD=1)
  layer=("$here/device_lifetime.cpp")
fi
"${CXX:-c++}" "${gpu[@]}" -std=c++20 -O2 -fPIC -shared -fvisibility=hidden -Wl,-z,defs \
  -I"$OPENVR_SDK/headers" -I"$OPENVR_SDK/src" -I"$out" -I"${JSON_INCLUDE:-/usr/include}" -I"${VULKAN_INCLUDE:-/usr/include}" \
  "$here/runtime.cpp" "${layer[@]}" -pthread -ldl -l:libvulkan.so.1 -o "$out/bin/linux64/vrclient.so"
if [[ ${PICO_NATIVE_GPU_BUILD:-0} == 1 ]]; then
  cp "$here/cache-layer.json" "$out/pico-native-cache.json"
elif [[ -f "$out/pico-native-cache.json" ]]; then
  rm -f "$out/pico-native-cache.json"
fi
