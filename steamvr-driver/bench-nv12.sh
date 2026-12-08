#!/usr/bin/env bash
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ ! -f "$here/build/stream_aadt_nv12_generated.h" ]; then
  echo "Run steamvr-driver/build.sh first to generate the production shaders." >&2
  exit 1
fi
g++ -O2 -std=c++20 -I"$here/build" -I"${VULKAN_INCLUDE:-/usr/include}" \
  "$here/tests/nv12_gpu_bench.cpp" -lvulkan -o "$here/build/nv12_gpu_bench"
exec "$here/build/nv12_gpu_bench" "$@"
