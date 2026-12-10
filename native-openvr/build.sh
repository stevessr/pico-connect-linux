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
"${CXX:-c++}" -std=c++20 -O2 -fPIC -shared -fvisibility=hidden -Wl,-z,defs \
  -I"$OPENVR_SDK/headers" -I"$OPENVR_SDK/src" -I"$out" -I"${JSON_INCLUDE:-/usr/include}" -I"${VULKAN_INCLUDE:-/usr/include}" \
  "$here/runtime.cpp" -pthread -l:libvulkan.so.1 -o "$out/bin/linux64/vrclient.so"
