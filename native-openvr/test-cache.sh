#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
mkdir -p "$dir/bin/linux64"
cp "$here/cache-layer.json" "$dir/cache-layer.json"
so="$dir/bin/linux64/vrclient.so"
inc=${VULKAN_INCLUDE:-/usr/include}
"${CXX:-c++}" -std=c++20 -O2 -fPIC -shared -fvisibility=hidden -I"$inc" \
  "$here/device_lifetime.cpp" "$here/tests/cache_layer_lib.cpp" -pthread -l:libvulkan.so.1 -o "$so"
"${CXX:-c++}" -std=c++20 -O2 -I"$inc" "$here/tests/cache_layer.cpp" -ldl -l:libvulkan.so.1 -o "$dir/check"
VK_LAYER_PATH="$dir" "$dir/check" "$so"
if [[ -n ${PICO_TEST_VALIDATION_LAYER_PATH:-} ]]; then
  VK_LAYER_PATH="$dir:$PICO_TEST_VALIDATION_LAYER_PATH" VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation     PICO_TEST_TRANSIENT_CACHE=1 "$dir/check" "$so" > "$dir/validation.log" 2>&1
  cat "$dir/validation.log"
  if grep -Eq 'Validation Error|VUID-' "$dir/validation.log"; then exit 1; fi
fi
