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

## Performance panel renderer contract

10.6.6 APK libstreaming_server.so: VideoRenderOpenXR::UpdatePerformanceData at 0x4ba54c, count check at 0x4ba59c against 0x17. Exactly 23 items required: first 20 names/values are positional; final 3 values are footer text (TranslateOtherLanguage at 0x57af40). The headset replaces value slot 4 with no-repeat FPS at 0x4ba910. Linux provides its own labels with actual peer data or "--" for unknown/stale metrics; original Windows ordering/labels and 10.6.7 renderer compatibility require real headset testing. No GPU counter or bitrate is fabricated.

Raw Motion Tracker poses are routed into the existing SteamVR body-role bridge only when explicitly assigned in GUI and VR/body tracking is enabled. No assumed role ordering. The OpenXR-style flag and coordinate convention are experimental pending real-device comparison. Battery response association and start/stop/request commands are not verified for the 10.6.7 headset.

### Network versus local panel interface

Disassembly of APK SwitchPicoConnectDevice::ProcessClientUpdatePerformancePanelDataEvent (0x44fd64) parses and directly updates the local StreamingSessionDevice only for content type 2. This is not a confirmed network handler. ProcessPeerUpdateStreamingStatisticsEvent (0x46b944) is the verified incoming network event. Linux now publishes the latter on the allocated remote switch channel, using per-channel accepted encoded-packet and byte deltas; no configuration targets or fake end-to-end latency. The 23-slot local renderer formatter remains reference/test code, not sent directly on the network. Queue acceptance is not delivery or display FPS.

### 10.6.7 tracker request completion and display changes
Both uploaded SDK descriptor sets define RequestMotionTrackerDevice (tracker_count=1), RequestMotionTrackerCompleteEvent (tracker_count=1, repeated uint64 tracker_ids=2, result=3), GetMotionTrackerConnectState, StartMotionTracker, StopMotionTracker (timestamp_ms=1). The SteamVR SDK contains ProcessLocateMotionTrackerData and ProcessMotionTrackerConnectionStateChangedEvent, establishing driver-side reception but not the headset network routing of request/start/stop. The Linux GUI now accepts completion events if received and displays raw result and granted IDs separately from online state. No speculative start/stop messages are sent. niri hotplug polling uses stable numeric output identities, successful native snapshots and two-snapshot debounce; it does not apply observed geometry back to the compositor.

### Passive tracker inventory and power diagnostics

The descriptor defines `MotionConnectState` (int32 count, repeated string serials) and the 20.6.7 main-service descriptor adds `MotionTrackerPowerKeyEvent` (uint64 ID, bool long click). Accept either message if received as a named event on existing control or VR event streams; their network routing is not established by the descriptor. Display aggregate inventory separately from numeric IDs; a reported count or serial is not evidence of a live pose or role. Power-key reports are transient diagnostic information only and never trigger host actions. Both are cleared on session replacement. No battery request is sent and no battery value is attributed to a tracker without verified correlation.
