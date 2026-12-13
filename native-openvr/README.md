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

When the native tracking listener is ready, PICO Connect reports PCVR connected
over the headset's existing SteamVR protocol. It does not wait for a game to
attach or start SteamVR. The headset must still request streaming before frames
can be delivered. Stopping or closing the game does not report SteamVR as
stopped; the ready host remains available until the native service shuts down.

Connect the original PICO app over Wi-Fi, request VR streaming (still labelled “SteamVR” on the headset), then start the application with the following **per-game** Steam launch option, substituting the absolute directory of the experiment:

```text
VR_OVERRIDE="/absolute/path/pico-connect-linux/native-openvr/build" %command%
```

Make sure the directory is visible from Steam's container and that the client is the 64-bit build. Proton 11 applies `VR_OVERRIDE` only when it can read an OpenVR registry. If the default registry is missing, point `VR_PATHREG_OVERRIDE` at a private, per-game `openvrpaths.vrpath`; do not overwrite your normal runtime registration. Connect the headset before launching so Proton's background presence probe can find the tracking socket. Remove the launch option to revert. No DP-VR. `PICO_OPENVR_BINDINGS` can select a per-game binding JSON if the shipped Touch/Index bindings are insufficient.

## Built-in VR Home

With `--vr-source native-openvr`, request PCVR from the headset even before
launching a game. The included 6DoF stereo waiting room renders a floor grid and
a lit portal once live head tracking arrives. A valid game frame takes over;
after 750 ms with no valid game frames, Home can return. Both use the same raw
frame/encoding path and frame index. The room samples the negotiated AADT
projection and caps its rendering at 30 Hz. Set `PICO_NATIVE_HOME=0` on the
server command to disable it. This is a waiting room, not a Steam library,
dashboard, or launcher. In `native-openvr-gpu` mode the PCVR ready handshake
still works, but Home is not injected into the NVENC game stream.

## VR Office (experimental)

Use `PICO_NATIVE_HOME=office` with `--vr-source native-openvr` and request PCVR.
Run `pico-connect-linux office add` on the host once per window. Each grant
opens a window-only ScreenCast portal picker and an independent PipeWire
stream. Use `office list`, `office place ID X Y DISTANCE WIDTH` (metres),
`office distance METRES`, `office grid`, `office remove ID`, and `office clear`.
Alternatively, on a compositor advertising the Wayland toplevel image-copy
protocols, explicitly run `office share-all` to page through current windows
(six at a time, including other workspaces). Only `office share-all --follow`
includes future windows. Use `office page 2` to switch, `office clear` to stop.
No monitor fallback. Planar panels
are composed in stereo in Home, not injected into games or direct GPU mode.
Use host keyboard/mouse. Sharing continues behind games until removed or
revoked. See [setup, limits and validation (中文)](OFFICE.md).

## What is implemented

- OpenVR loader factory, version-gated system, compositor and input vtables, including selected prior ABI versions from Valve headers when built with `OPENVR_ABI_DIR`. Unsupported IDs fail explicitly. Eye geometry, HMD and controller poses, basic action manifests, Touch/Index bindings (digital, analog, pose), and stale-tracking invalidation.
- Per-eye Vulkan transfer-source RGBA8/BGRA8 texture readback during Submit, texture bounds, center-gaze AADT (legacy fixed and modern centered), preserved render-time pose and exact stereo pairing. One latest pending stereo frame and a deadline-limited local sender; Rust atomically reserves space in both encoder queues before publishing either eye. No generic SteamVR test-scene fallback in native mode.
- The test launches a tiny native client through Valve's loader with two different real Vulkan eye images. It checks tracked pose, action bindings, paired bytes and the pose field over local IPC. A separate host-side check covers the two loader exports and the `IVRCompositor_028` background presence/extensions path used by Proton 11. These fixtures do not run Wine, VRChat, or headset firmware.

## NVIDIA GPU experiment

Build the opt-in GPU variant instead of the plain build:

```bash
PICO_NATIVE_GPU_BUILD=1 native-openvr/build.sh
cargo run --locked --release --bin pico-connect-linux -- --vr-source native-openvr-gpu
```

The GPU build also needs `glslangValidator` and `spirv-val`. Set the **per-game** launch options:

```text
PICO_NATIVE_GPU=1 VR_OVERRIDE="/absolute/path/pico-connect-linux/native-openvr/build" %command%
```

The GPU mode negotiates 8-bit video. Requires an NVIDIA Vulkan 1.2 device, GPU-matched CUDA/NVENC and a game Vulkan device with timeline semaphores enabled and opaque-FD memory/semaphore extensions. The regular `native-openvr` server mode and no per-game GPU flag still give the previous CPU-reference path. GPU mode does not silently switch to raw frames or a test scene on failure. Select the regular mode if the device cannot supply the GPU requirements.

- The game image makes one **GPU-to-GPU** staging copy so the source texture need not be sampleable. The existing Vulkan AADT shader writes NV12 to dedicated shared VRAM. The GPU is matched by UUID; Vulkan and CUDA use a shared timeline in addition to the game-side retirement fence. NVENC consumes the NV12 allocation without reading raw pixels back to CPU. The persistent NVENC allocations belong to a separate Vulkan device. By default app-device aliases are still transient.
- **Optional per-game cache:** append `VK_ADD_LAYER_PATH="/absolute/path/pico-connect-linux/native-openvr/build" VK_INSTANCE_LAYERS=VK_LAYER_PICO_native_cache` before `%command%`. The explicit layer reuses one compatible capture bundle for both eyes, including the sampled staging image, imported VRAM/timeline, descriptors, pipeline, command pool and fence. It clears the bundle on device teardown, source-format/size/queue-family change, or encoder reconfiguration. If the app device is not tracked, or validation/capture layers are explicitly enabled, the runtime retains the transient path. Don’t combine the cache with resource-tracking layers injected implicitly; disable cache for RenderDoc or similar debugging. The game log exposes `cache_hits` and `cache_misses`; sustained misses mean the cache is not engaged or the source keeps changing. No implicit layer or system settings are installed. Remove the two launch variables to return to the transient path.
- The compressed output is still host-visible. Both eyes are handed to the PICO server with scatter/gather Unix socket writes while the NVENC bitstream locks are valid. The server reads compressed bytes directly behind the PICO media prefix and writes the TCP prefix and packet as iovecs. The receiver drains already-rejected eye payloads with a fixed 4 KiB buffer, without packing them for TCP. It checks both channel bindings again before queuing a pair. TCP queues and expires the pair together, preserving separate left/right wire packets and control priority. Reconnect waits for a new stereo keyframe even if the old socket emptied the queue. This removes intermediate whole-payload concatenation; it **does not** bypass socket/kernel copies or put the NIC in direct contact with VRAM.
- This is a correctness-first GPU path. Without the explicit layer, per-eye Vulkan setup is still required; both modes keep serial GPU/encode waits. Observe the capture and encode/send timings printed in the game logs before comparing end-to-end latency. NVIDIA interop, actual headset playback and real VRChat timings still require hardware.

## Gaps and latency acceptance

VRChat under Proton and original-headset playback are **unverified**. The renderer accepts Vulkan RGBA/BGRA single-sample, default submit flags only, and waits for each submitted texture to retire. Readback and IPC copies are a correctness path, not a latency improvement. Added interfaces must follow actual game/Proton logs (exposed versions do not imply complete functionality). Unsupported features include skeletal actions, haptics, overlay/render-model APIs, array/depth/motion submits, and compositor reprojection. Active-set arbitration is basic, not SteamVR's full priority rules.

First check that both eyes show the game, tracking and input work after reconnect, and `vrserver` / `vrcompositor` are absent. Then compare SteamVR and this backend at the same codec, resolution, refresh, world and Wi-Fi settings. Time GPU/CPU waits separately from encoding and measure end-to-end latency and frame drops. The next performance step after real-device cache validation is overlapping encode and capture on separately owned slots. Neither path has measured headset latency yet.
