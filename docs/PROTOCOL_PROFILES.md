# Protocol evidence and compatibility profiles

The 20.6.7 main service and the 10.6.7 SDKs are from **different releases**, not inconsistent modules of a single release.

| Evidence | Release | Business proto files | Top-level messages | Enums (including nested) |
|---|---|---:|---:|---:|
| Android APK / libstreaming_server.so | 10.6.6 | 18 | 178 | 20 |
| ps_pico_connect_external_sdk.dll | 10.6.7 (supplied package attribution) | 24 | 276 | 30 |
| ps_steamvr_driver_sdk.dll (archive) | 10.6.7 (supplied package attribution) | 15 | 175 | 20 |
| PICO Streaming Service.exe | 20.6.7 (embedded build metadata) | 25 | 319 | 36 |

SHA-256 of the input files:
- APK: 0f90890b1005fda07c1ac8bfde48ce977d29b3dd173b90c4f42e1f368b1b6dcb
- External SDK: 8429111fffe4e445b96ae59061775cc175a18945261aed8135a6b1ca4b5de9c6
- Driver SDK: 00b2c7349b3377e21fb4699b2dfa3e3cf284184e4d113a8e43b2b4177fc6480c
- Main service: 25cefcd83c69cfc555aed33c575a3e2b82e3f8d13e28e7ac596a958dd9479cc9

20.6.7 main service embedded branch/build: dev_release_20.6.7-73a020a1-20261124-180559. The 10.6.7 SDKs lack independent exact release strings, so their attribution is supplied by the package owner. PE descriptor tables were re-extracted from the originals without execution.

## Wire compatibility

10.6.7 SDK includes DynamicExtension (enum 4), motion tracker connection state and extended video frame definitions, but does not establish the headset decoder's packet header or event routing. Do not enable it solely from SDK presence. Preserve legacy Dynamic compatibility until the 10.6.7 headset or main service and packet format are verified. PCH, MultiMotion, Android keyboard type, 10-bit codec fields, extended desktop statistics, and tracker battery queries appear in the 20.6.7 main service, not in the uploaded 10.6.7 SDK descriptors. Descriptor absence is not proof that another module of 10.6.7 lacks a feature.

The original 10.6.6 DEX PssConnectHandler.toggleVirtualKeyboard sends state=1 and the native service forwards it to PC. The 10.6.7 capture server contains ProcessToggleVirtualKeyboard. The Linux implementation maps this to KWin or a session-owned wvkbd process, not to the headset IME. Unknown state values are ignored.

Android native symbols also identify UpdateMainDisplayEvent and UpdateDisplayConnectedStateEvent as external-PC-to-device notifications. The Linux server sends changes with the managed display ID.

UpdateStreamingStatisticsEvent is shared across all three samples; individual per-stream metrics are exposed only on receipt. Extended desktop/link metrics and tracker connection notifications are accepted if received. No tracker battery query is initiated: its response carries no tracker ID, so correlation and battery units require further validation. Privacy mode currently returns unsupported rather than false success.

Real hardware validation remains necessary, including 10.6.7 network framing, compositor OSK behavior, telemetry cadence/units and Motion Tracker event routing.

### Headset Bluetooth keyboards (10.6.x)

For the stock 10.6.6 APK identified above, the desktop has a keyboard **sender**, but no path
from ordinary physical keyboard events to that sender was found:

- `DesktopActivity.onKeyDown/onKeyUp` consumes a special controller device ID and otherwise
  calls the superclass. `DesktopGLSurfaceView` requests focus and supplies an input connection;
  it does not translate Android key events into remote keys.
- The input connection's `performPrivateCommand` → `dispatchPrivateCommand` accepts
  `keyCodeCommand` with `keyCode` and `keyEvent` (0 = down). `sendKeyboardEvent` chooses
  Windows VK (type 3) or Apple Carbon (type 2) based on the advertised peer OS. Other calls
  reset input (type 0). `PssConnectHandler.sendInputDeviceEvent` submits the JSON to the SDK;
  `libstreaming_server.so` forwards an existing `InputDeviceEvent` to the peer
  (`ForwardClientMessageToPeer<InputDeviceEvent>` at `0x441634`), not a raw Android key.
- On the inspected PICO 4 Ultra, Android identified the Bluetooth keyboard as external and
  alphabetic, with `DesktopActivity` focused. The Windows-style editor had `inputType=26`
  and `imeOptions=0`. PicoIME 1.2.0's `onKeyDown` delegates to the framework for these options;
  its on-screen keyboard issues the private command above. This is code and focus-state
  evidence, not a packet capture of a confirmed physical keystroke.

The [PICO Store headset listing](https://store-global.picoxr.com/cn/detail/1/7257472870996230207)
shows 10.6.6; the [PICO 4 / Neo 3 desktop download](https://www.picoxr.com/cn/software/pico-connect)
shows 10.6.7. The latter's **PC SDK** has an input receiver, not evidence of a 10.6.7 headset sender.

The Linux host accepts type 4 (Linux evdev scan codes). Synthetic switch-channel tests
verify host handling, not live delivery from a headset.

## Coexisting 10.6.6 services

The Android `NetworkDiscoveryUtil.start` path advertises `_picoxrss._tcp.local.`.
The host also browses `_picoxrss2._tcp.local.`. Stock and separately packaged clients on
one headset were observed advertising distinct service IDs and TCP ports at the same IP.
Both UDP and DNS-SD observations of the same endpoint map to one connection.

In the inspected 10.6.6 login dialog, Cancel dismisses the dialog. The Wi-Fi auto-connect
path checks account state, while manual LAN selection is separate. The Linux host maintains
independent discovery links for `ApplyConnectPermissionRequest`; neither discovery nor
`ConnectToExternalDeviceRequest` reserves a stream. Conflicting desktop and SteamVR requests
get their own typed response with the original request ID and a nonzero result. An abandoned
SteamVR setup reservation expires after 45 seconds without a stream. Loopback tests cover
discovery, control contention and release, not simultaneous headset playback.

## Performance panel renderer contract

10.6.6 APK libstreaming_server.so: VideoRenderOpenXR::UpdatePerformanceData at 0x4ba54c, count check at 0x4ba59c against 0x17. Exactly 23 items required: first 20 names/values are positional; final 3 values are footer text (TranslateOtherLanguage at 0x57af40). The headset replaces value slot 4 with no-repeat FPS at 0x4ba910. Linux provides its own labels with actual peer data or "--" for unknown/stale metrics; original Windows ordering/labels and 10.6.7 renderer compatibility require real headset testing. No GPU counter or bitrate is fabricated.

Raw Motion Tracker poses are routed into the existing SteamVR body-role bridge only when explicitly assigned in GUI and VR/body tracking is enabled. No assumed role ordering. The OpenXR-style flag and coordinate convention are experimental pending real-device comparison. Battery response association and start/stop/request commands are not verified for the 10.6.7 headset.

### Network versus local panel interface

Disassembly of APK SwitchPicoConnectDevice::ProcessClientUpdatePerformancePanelDataEvent (0x44fd64) parses and directly updates the local StreamingSessionDevice only for content type 2. This is not a confirmed network handler. ProcessPeerUpdateStreamingStatisticsEvent (0x46b944) is the verified incoming network event. Linux now publishes the latter on the allocated remote switch channel, using per-channel accepted encoded-packet and byte deltas; no configuration targets or fake end-to-end latency. The 23-slot local renderer formatter remains reference/test code, not sent directly on the network. Queue acceptance is not delivery or display FPS.

### 10.6.7 tracker request completion and display changes
Both uploaded SDK descriptor sets define RequestMotionTrackerDevice (tracker_count=1), RequestMotionTrackerCompleteEvent (tracker_count=1, repeated uint64 tracker_ids=2, result=3), GetMotionTrackerConnectState, StartMotionTracker, StopMotionTracker (timestamp_ms=1). The SteamVR SDK contains ProcessLocateMotionTrackerData and ProcessMotionTrackerConnectionStateChangedEvent, establishing driver-side reception but not the headset network routing of request/start/stop. The Linux GUI now accepts completion events if received and displays raw result and granted IDs separately from online state. No speculative start/stop messages are sent. niri hotplug polling uses stable numeric output identities, successful native snapshots and two-snapshot debounce; it does not apply observed geometry back to the compositor.

### Passive tracker inventory and power diagnostics

The descriptor defines `MotionConnectState` (int32 count, repeated string serials) and the 20.6.7 main-service descriptor adds `MotionTrackerPowerKeyEvent` (uint64 ID, bool long click). Accept either message if received as a named event on existing control or VR event streams; their network routing is not established by the descriptor. Display aggregate inventory separately from numeric IDs; a reported count or serial is not evidence of a live pose or role. Power-key reports are transient diagnostic information only and never trigger host actions. Both are cleared on session replacement. No battery request is sent and no battery value is attributed to a tracker without verified correlation.


## Binary cross-check: DynamicExtension and Motion Tracker (2026-12-08)

Re-inspected original uploaded APK, external SDK, Windows service and SteamVR driver archive without executing them. SHA-256: APK `0f90890b1005fda07c1ac8bfde48ce977d29b3dd173b90c4f42e1f368b1b6dcb`; External SDK `8429111fffe4e445b96ae59061775cc175a18945261aed8135a6b1ca4b5de9c6`; 20.6.7 service `25cefcd83c69cfc555aed33c575a3e2b82e3f8d13e28e7ac596a958dd9479cc9`. Addresses below are static virtual addresses for these exact binaries, not runtime addresses.

### DynamicExtension framing (Windows 20.6.7)

Log-string cross-references identify Parse at VA 0x140370320 and Serialize at 0x140372600. Parse at 0x1403705dd requires at least five bytes; 0x140370865–0x140370899 reads BE32 frame_index (confirmed by imported VideoFrame::mutable_frame_index) and u8 extension count. At 0x1403708b0–0x1403708e9 it loops over count entries, each with at least six bytes. At 0x140371950–0x140371990, type is BE16, length is BE32 and consumed size is length+6. Remaining bytes become the image DataBuffer (0x140370d64–0x140370d78). Serialize writes frame_index at 0x140372ad9, reserves a byte for the count, visits the extension list and backfills count at 0x140372ba6 before appending encoded image bytes. This is an inner media-frame format, not evidence of outer network transport framing.

| Type | Handler VA | Payload layout inferred from imported setters and byte reads |
| --- | --- | --- |
| 1 | 0x140371d20 | minimum 28 bytes: LE f32 quaternion x,y,z,w then position x,y,z |
| 2 | 0x1403721b0 | minimum 24 bytes: BE64 pose_generated_tm_ns, capture_start_tm_ns, gpu_render_time_ns |
| 3 | 0x140371160 | minimum 16 bytes: BE64 start_timestamp_ms, finish_timestamp_ms |
| 4, 5 | 0x1403719e8 | rejected by this parser |
| 6 | 0x140370db0 | minimum 17 bytes: BE64 environment_blend_mode, composition_layer_flags, u8 boolean use_alpha_blend_fb_extension |
| 7 | 0x1403720c0 | BE32 count then count BE64 passthrough-layer identifiers (Create/add_passthroughlayer imports) |
| 8 | 0x140371530 | minimum 20 bytes: LE f32 near_z, far_z, minz, maxz; BE32 rawdata length followed by that many bytes |
| 9 | 0x140371a10 | minimum 8 bytes: LE f32 gaze x,y |

All floats above are raw little-endian 32-bit values on this binary (helper 0x1403725f0). Linux should independently validate every length, count, overflow and remaining input before reading; do not reproduce unchecked length arithmetic or partial parsing of the original. These findings do not confirm negotiation or decoder support on the supplied APK 10.6.6 or the 10.6.7 headset. Keep legacy Dynamic enabled by default.

### APK legacy Dynamic and tracker path

APK `libstreaming_server.so` exposes PicoDynamicPacket::Serialize 0x5139a4 and Parse 0x513a58. The ARM64 routines read/write 48 bytes: BE32 at offset 0, seven LE f32 quaternion/position values at offsets 4–31, BE64 at 32, BE32 at 40 and 44. Semantic names of the trailing integers are not established by this pass. No DynamicExtension parser symbol was located in the supplied APK.

In the APK, VideoRenderOpenXR::NotifyUpdateBodyTrackerState at 0x4b5fe0 explicitly constructs UpdateBodyTrackerStateEvent, calls Convert(ConnectedBodyTrackerPICO, ...) at 0x4b6408 and DispatchEventToSession at 0x4b6414. BodyJointLocationsEvent has DispatchEventToSession at 0x4b5cd4. ProcessPeerStartBodyTrackingCalibAppEvent at 0x47c44c and OpenXRModuleImpl::CreateBodyTracker/DestroyBodyTracker at 0x58e55c/0x58e7d0 exist. GetBodyTrackerBattery(int,int&) at 0x58f1b0 is a local OpenXR method, not evidence of a remote battery RPC. Driver SDK extracted from 1ssda.7z contains diagnostic function names ProcessLocateMotionTrackerData, ProcessMotionTrackerConnectionStateChangedEvent, ProcessChangeBodyTrackerConfigEvent and ProcessUpdateBodyTrackerStateEvent. The Windows main service contains SendMotionTrackerPoseAdjustToDriver. These are driver-side evidence; no verified headset network dispatch for RequestMotionTrackerDevice, StartMotionTracker, StopMotionTracker or GetMotionTrackerBatteryStatePICO was located. Do not activate those requests solely based on descriptors. Native privacy remains out of scope.


### 10.6.7 SDK-first codec configuration

Re-read both SDK descriptor sets from the extracted descriptor archive: `VideoCodecConfig` has only tags 1–6 (codec, width, height, bitrate, fps, slice enabled), while 20.6.7 adds GOP (7) and bit depth (8). The 10.x profile now clears those two scalar fields before sending or updating desktop and VR stream configuration; prost omits their zero defaults. The local encoder keeps its GOP. Synthetic Main10 desktop HDR test frames are disabled for legacy peers even when the test environment variable is set. The legacy 48-byte Dynamic decoder now has an explicit versioned parser and regression coverage for long access units and truncated headers; packet size never selects a profile. The supplied APK is 10.6.6, so 48-byte framing remains the conservative 10.6.7 fallback rather than a claim of verified 10.6.7 wire support. Both SDKs also define TimeStatics tag 3 as present_time_cost_ns; the 20.6.7 descriptor adds gpu_render_time_ns at tag 4. Do not import 20.6.7 binary extension semantics into the 10.6.7 profile without verification.


### Experimental 10.6.7 native extension packetization

For an explicitly selected 10.6.7 profile, GUI Streaming > Packet format > DynamicExtension (experimental), or CLI `--app-version 10.6.7 --package dynamic-extension`, advertises package enum 4 and uses the same TLV writer for desktop, direct NVENC VR and fallback VR encoding. Auto and previous saved configurations remain on 48-byte Dynamic; 10.6.6 cannot opt in. Restart the service for packetization changes. The 10.6.7 path only writes common LayerInfo, TimeStatics and CodecInfo extensions; it does not send gaze/depth/compositing extensions or enable Main10. Missing desktop timing and unverified VR capture clock mapping use zero rather than a PC epoch; actual HMD monotonic pose timestamps are retained when available. A rejected response or explicitly returned incompatible package does not bind the new video channel. Select Dynamic and restart if the device rejects the experimental format or fails to decode. No automatic fallback is claimed; changing format needs renegotiation. The TLV layout comes from 20.6.7 disassembly and 10.6.7 enum/descriptor evidence, not a confirmed 10.6.7 headset capture. Tests cover exact bytes, payload boundaries, filtering, profile selection and settings defaults.


### 10.6.7 Windows component boundaries and integration (SDK-first)

Static export/string inspection of the supplied Windows components (not executed): `pico_connect_core.dll` exports AddVirtualDisplay, RemoveVirtualDisplay, GetCaptureObjectList, RefreshCaptureObjectList, SetOriginForDisplay, SetResolutionForDisplay, SetCaptureSourceSizeChangeCallback, SetVirtualDisplayAddedCallback, SetVirtualDisplayRemovedCallback, StartGPUMonitor, StopGPUMonitor and SetUpdateGPUUtilizationCallback. `capture_server.exe` contains CaptureServerWin::ChangeAndResetVirtualMonitorResolution, ProcessAddMonitorResult, MonitorList::MonitorStateChanged and GetNewVirtualDisplayObjectId. These establish local component boundaries, not network RPC names. `overlay_bridge.dll` exports Start, Stop, NotifyAppEvent, SubmitTexture and SubmitTextureDirty. `body_tracking.exe` contains body_tracking/calibration strings but does not establish network commands. `ps_steamvr_driver_sdk.dll` has SteamVRDriverImpl::ProcessUpdateBodyTrackerStateEvent, ProcessBodyJointLocationsEvent, ProcessLocateMotionTrackerData and ProcessMotionTrackerConnectionStateChangedEvent strings. Both SDK descriptor sets agree on UpdateBodyTrackerStateEvent tags 1–4 (calibration, mode, repeated IDs, repeated serials) and VideoStreamStatisticData tags 1008/1009/1010 (width/height/codec). Linux now exposes role selection even when only the body-tracker inventory has arrived; this inventory is not a live-pose assertion and explicit disconnected state takes priority. Invalid oversized inventory is ignored; no ID/serial pairing is inferred. Outbound statistics now include negotiated coded size and codec for desktop and VR streams, keeping measured queue-acceptance rates separate from config. The fallback VR encoder uses the negotiated codec rather than the saved request (e.g. AV1 fallback on a device without AV1). Sampling resets on stream reconfiguration. No unsupported local Windows IPC or battery/start/stop network command is introduced.


### Mobile Ada / RTX 4070 Laptop desktop pipeline

The in-process NVENC path now builds the final legacy Dynamic, experimental DynamicExtension or Raw transport packet directly from the borrowed C++ access unit. It removes one Rust allocation and encoded-payload copy per framed AU; GPU VRAM interop and NVENC's own bitstream copy remain unchanged. After warming one capture surface, unbound media channels stop consuming GPU conversion work until the headsets' channel response arrives. Initial channel binding no longer reconfigures NVENC to the already active bitrate. GPU processing pacing samples new conversions even if their encoder submission was deferred by transport; both Wayland and PipeWire paths adapt, with PipeWire draining to the newest buffer when the next capture slot is due (retaining merged damage). Healthy streams keep the configured frame ceiling. Network queue timing follows the adaptive capture rate. Debug counters distinguish GPU deferrals from network backpressure and unbound-channel deferrals. No change to coded dimensions, portrait padding, touch geometry, color conversion, SteamVR NVENC preset or 10.6.7 packet bytes. Existing `PICO_DESKTOP_NVENC_PRESET=p2` (or `p1` for a stronger quality/speed tradeoff) remains available; the default P3 is unchanged. Hardware performance measurements still require the actual laptop GPU, compositor and headset.


### NVIDIA-proprietary mobile GPU budget and telemetry

Optional runtime NVML (`libnvidia-ml.so.1`) uses the exact Vulkan UUID, never the default GPU index. One sampler thread per active native-desktop GPU queries at 1 Hz, shared across screens, and exits after the last worker drops its monitor. No NVML calls or subprocesses in the media hot path. Unsupported metrics are unknown, not zero; stale telemetry fails open to local frame processing pacing. The GUI distinguishes GPU utilization, NVENC utilization, memory-controller activity, VRAM capacity occupancy, temperature and power. Known GPU name/core/encoder values also populate the common 10.6.7 statistics fields, while the ambiguous GPU memory field is left unset. The single-device telemetry snapshot is suppressed if several native-desktop GPUs are active. Under sustained device pressure the desktop FPS ceiling is multiplied by a shared percentage, with a 30 FPS floor (or the requested FPS if lower), fast reduction and slow recovery; an active VR session reserves extra headroom, including DP-VR. Resolution, bitrate, negotiated packet format and VR encoder timing are unchanged. The thresholds are conservative software heuristics, not measured thermal limits or a promise of performance on a specific laptop. `PICO_DESKTOP_NVML=0` disables NVML entirely; `PICO_DESKTOP_GPU_ADAPTIVE=0` leaves telemetry enabled but disables local and shared FPS adaptation. The desktop-only CUDA driver context scheduling override `PICO_DESKTOP_CUDA_SCHED=blocking|auto|spin|yield` defaults to `blocking` (`CU_CTX_SCHED_BLOCKING_SYNC`) to avoid busy-polling CPU burn on mobile NVIDIA desktops; SteamVR is unaffected. Desktop NVENC timeline sessions also enable `nvEncSetIOCudaStreams` by default (`PICO_NVENC_IO_STREAMS=0` disables it; stereo VR remains opt-in with `PICO_NVENC_IO_STREAMS=1`). No CUDA toolkit dependency. API reference: https://docs.nvidia.com/deploy/nvml-api/latest/api/group__nvmlDeviceQueries.html .


### Experimental Ada SM 8.9 hand-written CUDA PTX conversion

`PICO_DESKTOP_CUDA_PTX=1` enables the new optional native desktop SHM RGBX/BGRX-to-NV12 kernel for compute capability exactly 8.9. CUDA Driver API dynamically resolves module loading, allocation, upload, launch and synchronization inside the existing NVENC CUDA context. PTX 7.8 targets sm_89 and uses 32x4 threads, vectorized 16-byte loads, packed DP4A dot products, full-range BT.709 integer coefficients and 32-bit NV12 stores (one thread processes 4x2 pixels). The first frame uses Vulkan to release the imported output buffer to external ownership. Subsequent eligible full-size, upright SHM frames upload directly to a reusable CUDA input allocation and write NVENC's existing external-memory buffer; no extra Vulkan texture upload or compute dispatch. Y-inversion and coded black padding are supported. Rotation, scaling, non-16-byte pitch, unsupported GPUs/driver symbols/JIT retain Vulkan; a runtime CUDA fault aborts the native worker rather than risking a damaged encoder surface. DMA-BUF stays on the existing zero-copy Vulkan path, since DMA-BUF is not a CUDA opaque FD. The existing synchronous context completion protects the encoder and capture buffer lifetime; this is not an asynchronous pipeline or a claimed zero-copy SHM upload. CPU-side coefficient tests check the integer approximation (within one Y and two UV code values); driver JIT, decoded pixels, throughput and latency require Ada hardware validation. The mode remains opt-in until measured on a real headset and GPU. See NVIDIA PTX ISA and CUDA Driver API documentation: https://docs.nvidia.com/cuda/parallel-thread-execution/ .


### Ada PTX exact transforms and stream-scoped synchronization

The CUDA converter now uses a dedicated CU_STREAM_NON_BLOCKING stream and waits only for that stream rather than cuCtxSynchronize. The synchronous SHM upload is retained (the compositor buffer is pageable; no unmeasured additional pinned-memory copy). A second hand-written kernel uses signed affine byte offsets for all eight exact Wayland transforms, including 90/270-degree portrait rotation, reflections and Y inversion; the contiguous path still uses 16-byte vector loads. Geometry and four corner bounds are checked before launch. Scaling remains on the Vulkan bilinear path, and DMA-BUF remains zero-copy Vulkan. Before first use, GPU self-test runs both kernels on independent small CUDA allocations with non-square patterned images, both channel orders, all eight transforms, both inversion states, alpha ignored and coded black padding. It copies actual NV12 output back and compares active coded bytes against an independent CPU coordinate/color reference. Failed self-test or JIT disables the optional PTX path before it touches NVENC output. This is an actual runtime GPU test, not evidence it has already run on physical hardware. `PICO_REQUIRE_PTXAS=1` enforces offline assembly at build time; `PTXAS` may point to a CUDA toolkit assembler. No GPU or toolkit is needed for the normal build. The CPU coefficient grid test is not an exhaustive hardware test. PTX remains opt-in.

A path-filtered `Ada PTX assembly` workflow installs only the pinned NVIDIA compiler wheel and assembles the actual embedded source for SM 8.9 on CPU runners. It reports register/spill statistics without requiring a GPU; the separate runtime self-test validates real GPU output.

### Optional CUDA Graph upload and conversion

`PICO_DESKTOP_CUDA_GRAPH=1` (with PTX enabled) captures pinned-host HtoDAsync plus the existing SM89 conversion kernel into a reusable CUDA graph on the dedicated nonblocking stream. Stable geometry/pointers reuse the executable; changes rebuild it. Pinned RAM is capped at 128 MiB per screen. Graph setup failures before submission fall back to direct CUDA; a failed submitted graph aborts the worker. The output surface is still synchronized before NVENC, so this is not multi-buffer encode overlap. SHM requires an extra host staging copy; graph mode is opt-in until end-to-end latency and CPU usage are measured. Debug statistics include graph frame counts. The previous two kernels assembled with 27/28 registers and zero stack/spill in CI run 47982224936.

### Optional Ada bilinear scale kernel

`PICO_DESKTOP_CUDA_SCALE=1` with PTX enabled extends SHM conversion to scaled frames. It computes bilinear source coordinates at pixel centers in rotated logical space, clamps edges, uses signed affine offsets for all eight transforms, interpolates RGB with FP32 FMA and rounds to RGB8 before the existing DP4A NV12 conversion. The fused kernel avoids an intermediate texture; this differs slightly from Vulkan's floating-point pipeline and is opt-in. GPU startup self-test additionally exercises nonintegral scaling, both byte orders, rotations, inversion and padding against a scalar bilinear reference (one code-value tolerance inside content, exact black padding). Scaled frames use direct stream submission, not the graph path. The software bilinear implementation is not guaranteed faster than hardware texture filtering; measure it on the laptop. The ordinary Vulkan DMA-BUF path is unchanged.


### Desktop color-range compatibility and explicit HDR-to-SDR

The native 10.x desktop defaults to BT.709 limited range when the updated shader is compiled; `PICO_DESKTOP_COLOR_RANGE=full|limited` overrides it. Modern defaults remain full range. The Vulkan converter and NVENC H.264/HEVC VUI share the same output range, including black padding. If the old baseline SPIR-V is in use, the native path retains matching full-range conversion/VUI instead of setting unsupported shader flags. Ada vector/affine/scale PTX packs legal-range Y=16..235 and UV=16..240 using the same range flag (integer remapping after full-range quantization, possible one-code difference from Vulkan). The SteamVR encoder remains unchanged. This addresses a plausible black/white clipping cause, not proof that the headset ignores VUI.

Native PipeWire checks negotiated transfer/primaries; explicit BT.2020 PQ or HLG is mapped to BT.709 SDR using Vulkan (PQ EOTF, nominal HLG OOTF, luminance shoulder, BT.2020-to-BT.709 matrix, gamut compression and BT.709 OETF). The source is still packed 8-bit RGB; this is compatibility tone mapping, not full 10-bit HDR capture. No automatic tone mapping for untagged compositor SDR, including wlr-screencopy, which does not expose color metadata. `PICO_DESKTOP_INPUT_COLOR=sdr|pq|hlg` overrides detection for diagnostic use; only force PQ/HLG when the captured pixels really use that transfer and BT.2020 primaries. Unsupported HDR primaries or baseline shader reject native HDR rather than silently relabel it; fallback backends are not guaranteed color-correct. PTX remains enabled for SDR only; HDR uses Vulkan to avoid duplicate or inconsistent tone mapping. The 10.6.7 codec profile remains 8-bit. This does not establish Main10 live HDR passthrough, nor fix headset compositor tone mapping if that is the source of overexposure.

The GPU startup self-test now checks full and limited output ranges across all three Ada kernels, using an independent CPU integer reference (scaled content tolerance one code value). PipeWire's explicitly limited packed RGB is expanded to full normalized RGB before HDR transfer/color conversion and output range compression. Untagged RGB remains unchanged. Limited input uses Vulkan, not PTX, until its input-range expansion has a dedicated CUDA implementation.

### Display settings and adaptive touch

GUI presets replace virtual display count and refresh sliders; legacy saved custom values remain selectable. Desktop auto FPS (0) survives settings reload and quick-create uses 60 Hz for new virtual outputs in auto mode. VR refresh uses the existing supported 72/90/120 Hz choices. Native touch output uses detected connector names and preserves disconnected saved connectors; `auto` (GUI adaptive) explicitly opts into touch. In Niri's current implementation `output_for_touch()` resolves a single configured output or the first output, so adaptive mode safely uses native touch only for a single output and uses target-aware pointer routing for multiple displays. It does not rewrite compositor configuration or claim native touch across all Niri outputs. Fixed outputs must match Niri's input touch mapping. KWin retains its existing per-output touch devices. The HDR build probes SPA transfer enums, allowing older PipeWire development headers to compile (manual PQ/HLG override remains available).

### Desktop controller mapping and tracking capability UI

Desktop GUI stores independent left/right physical button maps in the existing optional DesktopInputTuning. Slots use the existing SteamVR driver masks (AX/BY, rocker click, trigger click, grip click, home, menu). Native preserves default AX right-click and original trigger/pointer behavior; custom keyboard/mouse bindings or disabled selections override individual physical buttons. Buttons reserved by headset firmware are only mappable when events are actually delivered. The XR shell Back event remains a separate global mapping because its source IDs are not established as left/right. Held physical bindings share a logical key until the last owner releases, and release on disconnect/cancel. Joystick settings include per-hand scroll enable, deadzone, response exponent, speed, acceleration, inversion, axes and long press. Existing settings migrate via serde defaults. Known no-face/eye models (including P4U) show disabled hardware status and hide unsupported live preview cards; session gating prevents unsupported tracking enable. Unknown/disconnected models retain options, and Neo 3 Pro Eye retains eye-only capability. No changes to SteamVR physical input routing.

### Physical controller illustration

The desktop controller preview uses original theme-aware Rune vector outlines and fixed overlay coordinates based on the PICO front/side controller reference (https://developer-cn.picoxr.com/document/unreal/input-mappings/). The left menu and right physical capture keys are distinct; the right raw menu-event binding remains separate since its correspondence to the capture key is unverified. Side inset indicates trigger/grip; live button highlights and raw joystick displacement reset when the controller is inactive. No external image assets or changes to wire masks.

### Experimental dynamic desktop resolution

Enable `--desktop-dynamic-resolution` or the GUI streaming setting and restart. Native Niri/NVENC with separate geometry uses advertised same-aspect modes within the initial stream size. Five busy samples, twenty healthy samples, per-screen 15s cooldown, global 10s spacing, largest busy stream first. GPU budget <=70% or sustained congestion lowers resolution; measured healthy GPU/link allows recovery. No OS mode change; preserve stream ID/channel, restart encoder and update input padding. Suspend during VR; unknown telemetry never counts as healthy. No compatible modes means no change. Experimental: unsolicited decoder dimension changes need real 10.6.7 tests. Also explicitly synchronize pageable CUDA uploads before nonblocking dispatch, refresh IDR on rebind and cache scale setting.

Keyboard mappings now share ownership across physical controllers, XR Back and headset keyboard, releasing only when the final source releases. PipeWire damage scans all advertised region records conservatively; malformed data is treated as unknown. Dynamic mode ladders reject stale source aspect after monitor rotation.

### Dynamic native desktop refresh

Native capture cadence adapts by default (PICO_DESKTOP_DYNAMIC_REFRESH=0 disables the new governor). Niri current-size mode rates and VRR flags are detected and logged once per worker. Common lower stream rates and supported mode rates form a ladder, bounded by negotiated FPS and GPU budget. Four congested 250ms samples lower the rate; twelve healthy samples recover one step. No physical mode/VRR setting is modified. Fixed-refresh displays also support lower capture cadences. The existing multi-display negotiated ceiling remains in force.

### Experimental overlapping two-slot desktop pipeline

PICO_DESKTOP_PIPELINE=1 enables a second NV12 slot (up to 64 MiB extra VRAM per native screen) registered in the existing NVENC session. A synchronized GPU-to-GPU snapshot lets a dedicated reader encode and send while the capture worker converts the next frame into the original Vulkan/CUDA surface. One job in flight, one latest conversion, no duplicate encoder sessions. No reconfiguration while a job is outstanding; join reader before destroying encoder. Initialization failure uses serial encoding. No physical GPU validation yet; zero-copy external semaphore ping-pong remains future work.

Pipeline telemetry reports the number of conversions occurring while an encode job is in flight, and measured device snapshot copy time. Throughput pacing estimates the maximum of conversion/encode stage times plus the serialized copy, rather than adding both overlapped stages; this is not a measured end-to-end latency.

### GUI SteamVR diagnostics

The SteamVR page now has separate Launcher, PICO VR, VR Server, Compositor, Monitor, VR Startup and Steam Console sources. GUI-launched Steam stdout/stderr is drained into a bounded ring; VR tracing events are also copied to the PICO VR source. Existing Steam processes may not forward startup pipes, so the GUI reads recent native log files from OpenVR's registered log directories (with standard Linux/Flatpak fallback paths). File reads are bounded to 64 KiB and 160 lines per source and run in the existing background status poll every two seconds on the SteamVR page. No changes to SteamVR's own log files. CLI diagnostics remain available.

### SteamVR eye geometry and Dashboard diagnostics

Validate local stereo eye positions and derive IPD from their separation. IPD-only updates rescale the pair around its midpoint (or use symmetric offsets if no measured geometry exists), preserve eye orientation and notify the bridge. The driver updates both eye-to-head matrices and the IPD property, emits an IPD change event, and supports older IPD-only bridge data. No wire layout changes. Streaming and DP layer selection now protect reads whenever *any* retained layer belongs to vrcompositor, rather than only the base scene. Rate-limited `Layer topology` and per-layer dimension/format/bounds diagnostics in vrserver.txt distinguish submitted, imported and missing layers; verify with the real Dashboard. This does not change the alpha convention or invent a missing eye texture.

Dashboard follow-up: each distinct swap texture set advances once per stereo callback, including shared side-by-side/mono sets. Shared timeline semaphore references are retained until the last known texture association is destroyed. The driver logs `stereo-swap-overlay-diagnostics-v2` at activation, emits periodic layer topology every 10 seconds even when unchanged, and reports submitted job layer range in Worker 5s statistics. On hybrid Intel/NVIDIA systems the entire Steam client and SteamVR may need PRIME render offload for Dashboard rendering; do not force that globally from the driver. See ALVR Linux Troubleshooting. Hardware reproduction remains required.

### Desktop external-memory ping-pong (zero NV12 snapshot copies)

`PICO_DESKTOP_PIPELINE=1` or `zero-copy` now tries two independently exported Vulkan NV12 allocations, both mapped and registered in the same CUDA/NVENC session. The capture worker writes only the slot not owned by the reader; the latest completed slot is submitted directly with no DtoD snapshot. The existing synchronous Vulkan fence/CUDA kernel completion and NVENC unmap/completion bound ownership; this is not asynchronous external-semaphore handoff. `PICO_DESKTOP_PIPELINE=copy` forces the old snapshot pipeline for A/B measurements, and allocation/import failure falls back to it (or serial if unavailable). Static heartbeat reuses the latest slot, no raw CPU copy on DMA-BUF. Upright 1:1 Wayland DMA-BUF frames accumulate damage for each NV12 slot independently. A slot is refreshed in full on first use, after ambiguous or large damage, or after two seconds; other layouts keep full conversion. Ada PTX can target either initialized slot, but the cached CUDA graph is retained for slot zero only. Extra output buffer limit 64 MiB per screen; each slot has its own Vulkan descriptors, command buffer, fence and capture import cache. The reader joins before encoder teardown, which unregisters/frees both CUDA mappings before Vulkan allocations drop. Actual GPU runtime testing remains required.
