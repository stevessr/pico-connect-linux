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
