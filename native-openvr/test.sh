#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=${PICO_NATIVE_BUILD_DIR:-"$here/build"}
"$here/build.sh"
"${CXX:-c++}" -std=c++20 -O2 -I"$here" "$here/tests/axis.cpp" -o "$out/check-axis"
"$out/check-axis"
if [[ -n ${OPENVR_ABI_DIR:-} ]]; then
  mkdir -p "$out/proton"
  cp "$OPENVR_ABI_DIR/2.5.1.h" "$out/proton/openvr.h"
  "${CXX:-c++}" -std=c++20 -O2 -I"$out/proton" -I"$OPENVR_SDK/src" \
    "$here/tests/proton_loader.cpp" -ldl -o "$out/check-proton-loader"
  "$out/check-proton-loader" "$out/bin/linux64/vrclient.so"
fi
loader=${OPENVR_LOADER:-"$OPENVR_SDK/lib/linux64/libopenvr_api.so"}
"${CXX:-c++}" -std=c++20 -O2 -I"$OPENVR_SDK/headers" -I"${VULKAN_INCLUDE:-/usr/include}" \
  "$here/tests/client.cpp" "$loader" -Wl,-rpath,"$(dirname "$loader")" -l:libvulkan.so.1 -o "$out/check"
python3 "$here/tests/smoke.py" "$out/check" "$out"
if [[ -n ${OPENVR_ABI_DIR:-} ]]; then
  mkdir -p "$out/legacy"
  cp "$OPENVR_ABI_DIR/1.16.8.h" "$out/legacy/openvr.h"
  "${CXX:-c++}" -std=c++20 -O2 -I"$out/legacy" -I"${VULKAN_INCLUDE:-/usr/include}"     "$here/tests/client.cpp" "$loader" -Wl,-rpath,"$(dirname "$loader")" -l:libvulkan.so.1 -o "$out/check-legacy"
  python3 "$here/tests/smoke.py" "$out/check-legacy" "$out"
fi
