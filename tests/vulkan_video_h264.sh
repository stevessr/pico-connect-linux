#!/usr/bin/env bash
# Real hardware only. The encoder doesn't use FFmpeg; the decoder below is an independent oracle.
set -euo pipefail
: "${PICO_VULKAN_VIDEO:?set PICO_VULKAN_VIDEO to the NVIDIA GPU-UUID}"
if [[ ! -e /dev/nvidiactl ]]; then
    echo "SKIP: no local NVIDIA control device" >&2
    exit 77
fi
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
export PICO_REQUIRE_NATIVE_DESKTOP=1 PICO_REQUIRE_OPT_SHADER=1
export PICO_VK_TEST_OUTPUT="$tmp/smoke.h264"
cargo nextest run --locked --features vulkan-video --lib --no-tests fail --run-ignored only desktop::vulkan_video::tests::real_encode
python3 - "$PICO_VK_TEST_OUTPUT" <<'PY'
import json
import os
import subprocess
import sys

path = sys.argv[1]
metadata = subprocess.check_output([
    "ffprobe", "-v", "error", "-show_entries",
    "stream=codec_name,width,height,color_range,color_space:frame=key_frame,pict_type",
    "-of", "json", path])
info = json.loads(metadata)
stream, = info["streams"]
if stream != dict(codec_name="h264", width=640, height=358, color_range="tv", color_space="bt709"):
    sys.exit(f"Unexpected stream metadata: {stream}")
expected = [(1, "I") if i in (0, 60, 62) else (0, "P") for i in range(64)]
actual = [(f["key_frame"], f["pict_type"]) for f in info["frames"]]
if expected != actual:
    sys.exit(f"Unexpected GOP: {actual}")
luma = subprocess.check_output(["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-i", path,
    "-vf", "extractplanes=y", "-fps_mode", "passthrough", "-f", "rawvideo", "-"])
size = 640 * 358
if len(luma) != size * 64:
    sys.exit("Wrong decoded payload size")
if "PICO_VK_TEST_SCREEN" in os.environ:
    print("64 live screencopy frames decoded; metadata and IDR positions verified")
    sys.exit(0)
for i in range(64):
    actual = sum(luma[i*size:(i+1)*size]) / size
    target = 16 + 219 * (i*3) / 255
    if abs(actual - target) > 4:
        sys.exit(f"Frame {i}: luma {actual:.2f}, expected {target:.2f}")
print("64 Vulkan Video frames decoded, including SPS crop, BT.709 range and IDR recovery")
PY
