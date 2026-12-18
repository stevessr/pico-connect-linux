#!/usr/bin/env bash
# Real hardware only. The encoder doesn't use FFmpeg; the decoder below is an independent oracle.
set -euo pipefail
: "${PICO_VULKAN_VIDEO:?set PICO_VULKAN_VIDEO to the NVIDIA GPU-UUID}"
if [[ ! -e /dev/nvidiactl ]]; then
    echo "SKIP: no local NVIDIA control device" >&2
    exit 77
fi
export PICO_VK_TEST_FPS="${PICO_VK_TEST_FPS:-60}"
case "$PICO_VK_TEST_FPS" in
    60|90|120|165) ;;
    *) echo "PICO_VK_TEST_FPS must be 60, 90, 120 or 165" >&2; exit 2 ;;
esac
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
export PICO_REQUIRE_NATIVE_DESKTOP=1 PICO_REQUIRE_OPT_SHADER=1
export PICO_VK_TEST_OUTPUT="$tmp/smoke.h264"
cargo nextest run --locked --features vulkan-video --lib --no-tests fail --run-ignored only desktop::vulkan_video::tests::real_encode
python3 - "$PICO_VK_TEST_OUTPUT" <<'PY'
import json
import os
import re
import subprocess
import sys

path = sys.argv[1]
fps = int(os.environ.get("PICO_VK_TEST_FPS", 60))
frames = fps + 4
metadata = subprocess.check_output([
    "ffprobe", "-v", "error", "-show_entries",
    "stream=codec_name,width,height,color_range,color_space:frame=key_frame,pict_type",
    "-of", "json", path])
info = json.loads(metadata)
stream, = info["streams"]
if stream != dict(codec_name="h264", width=640, height=358, color_range="tv", color_space="bt709"):
    sys.exit(f"Unexpected stream metadata: {stream}")
# Raw AVC has no container timestamps. ffprobe's guessed r_frame_rate can
# report twice the nominal cadence; read the SPS itself instead.
trace = subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "info",
    "-i", path, "-map", "0:v:0", "-c:v", "copy", "-bsf:v", "trace_headers",
    "-frames:v", "1", "-f", "null", "-"], check=True, stderr=subprocess.PIPE, text=True).stderr
def field(name):
    match = re.search(r"\b" + name + r"\s+[01]+\s*=\s*(\d+)", trace)
    if not match:
        sys.exit(f"Missing SPS {name}")
    return int(match[1])
tick, scale = field("num_units_in_tick"), field("time_scale")
if tick == 0 or scale != 2 * tick * fps:
    sys.exit(f"Wrong SPS timing: scale={scale}, tick={tick}, expected {fps} fps")
expected = [(1, "I") if i in (0, fps, fps + 2) else (0, "P") for i in range(frames)]
actual = [(f["key_frame"], f["pict_type"]) for f in info["frames"]]
if expected != actual:
    sys.exit(f"Unexpected GOP: {actual}")
yuv = subprocess.check_output(["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-i", path,
    "-pix_fmt", "yuv420p", "-enc_time_base", "1:1200000", "-fps_mode", "passthrough", "-f", "rawvideo", "-"])
size = 640 * 358
frame_size = size * 3 // 2
if len(yuv) != frame_size * frames:
    sys.exit("Wrong decoded payload size")
if "PICO_VK_TEST_SCREEN" in os.environ:
    print(f"{frames} live screencopy frames decoded; metadata and IDR positions verified")
    sys.exit(0)
# Limited BT.709 reference Y, U, V. Check both edges of the visible
# rectangle as well as interior pixels, away from bar boundaries.
for i in range(frames):
    bars = [(63, 102, 240), (173, 42, 26), (32, 240, 118), (16 + 219 * (i*3 % 256) / 255, 128, 128)]
    for plane, (offset, width, height) in enumerate([(0,640,358), (size,320,179), (size*5//4,320,179)]):
        for b, values in enumerate(bars):
            for row in [0, height//2, height-1]:
                start = i*frame_size + offset + row*width + b*width//4 + 8
                sample = yuv[start:start+width//4-16]
                actual = sum(sample) / len(sample)
                if abs(actual-values[plane]) > 6:
                    sys.exit(f"Frame {i}, plane {plane}, bar {b}, row {row}: {actual:.2f}, expected {values[plane]:.2f}")
print(f"{frames} frames decoded, including SPS crop, BT.709 Y/U/V bars and IDR recovery")
PY
