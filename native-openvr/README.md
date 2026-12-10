# Experimental native OpenVR backend (Linux x86-64)

OpenVR application → PICO `vrclient.so` → local stereo hand-off → existing PICO Connect server → stock headset app.

No SteamVR server/compositor or OpenVR-to-OpenXR translation. The Windows game still uses Proton with its OpenVR host bridge. This experiment is opt-in, not a complete SteamVR replacement. It does not replace game binaries or change Steam's default runtime.

## Run

Install C++20, Python 3, curl and Vulkan development headers. From the repo:

```bash
native-openvr/setup-sdk.sh native-openvr/build/deps
export OPENVR_SDK="$PWD/native-openvr/build/deps/openvr"
export OPENVR_ABI_DIR="$PWD/native-openvr/build/deps/abi"
export JSON_INCLUDE="$PWD/native-openvr/build/deps/json"
native-openvr/test.sh
cargo run --locked --release --bin pico-connect-linux -- --vr-source native-openvr
```

Connect the original PICO app over Wi-Fi, request VR streaming (still labelled “SteamVR” on the headset), then start the application with the following **per-game** Steam launch option, substituting the absolute directory of the experiment:

```text
VR_OVERRIDE="/absolute/path/pico-connect-linux/native-openvr/build" %command%
```

Make sure the directory is visible from Steam's container and that the client is the 64-bit build. Steam's OpenVR loader may require an existing valid `openvrpaths.vrpath`; do not overwrite your normal runtime registration. Remove the launch option to revert. No DP-VR. `PICO_OPENVR_BINDINGS` can select a per-game binding JSON if the shipped Touch/Index bindings are insufficient.

## What is implemented

- OpenVR loader factory, version-gated system, compositor and input vtables, including selected prior ABI versions from Valve headers when built with `OPENVR_ABI_DIR`. Unsupported IDs fail explicitly. Eye geometry, HMD and controller poses, basic action manifests, Touch/Index bindings (digital, analog, pose), and stale-tracking invalidation.
- Per-eye Vulkan transfer-source RGBA8/BGRA8 texture readback during Submit, texture bounds, center-gaze AADT (legacy fixed and modern centered), preserved render-time pose and exact stereo pairing. One latest pending stereo frame and a deadline-limited local sender; Rust atomically reserves space in both encoder queues before publishing either eye. No test-scene fallback in native mode.
- The test launches a tiny native client through Valve's loader with two different real Vulkan eye images. It checks tracked pose, action bindings, paired bytes and the pose field over local IPC. The fixture is not VRChat, Proton, or headset firmware.

## Gaps and latency acceptance

VRChat under Proton and original-headset playback are **unverified**. The renderer accepts Vulkan RGBA/BGRA single-sample, default submit flags only, and waits for each submitted texture to retire. Readback and IPC copies are a correctness path, not a latency improvement. Added interfaces must follow actual game/Proton logs (exposed versions do not imply complete functionality). Unsupported features include skeletal actions, haptics, overlay/render-model APIs, array/depth/motion submits, and compositor reprojection. Active-set arbitration is basic, not SteamVR's full priority rules.

First check that both eyes show the game, tracking and input work after reconnect, and `vrserver` / `vrcompositor` are absent. Then compare SteamVR and this backend at the same codec, resolution, refresh, world and Wi-Fi settings. Time GPU/CPU waits separately from encoding and measure end-to-end latency and frame drops. The next performance step is GPU AADT/encode with explicit image ownership and bounded queues; the CPU proof must not be represented as zero-copy.
