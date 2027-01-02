# Desktop Streaming & Input

[中文](DESKTOP_ZH.md)

## Display budgets

In **Streaming → Desktop**, set the default target per display. Use **Display budgets** to override a physical connector or a virtual display ID. Disabling an override restores the default. Disconnecting a screen keeps its saved override. The independent desktop cap defaults to 1000 Mbps. Alternatively follow the VR stereo maximum, not the initial wireless rate. This does not change VR settings. Apply and restart the service after editing.

- Only streaming displays share the cap. For example, 36 and 18 Mbps targets under a 36 Mbps cap receive 24 and 12 Mbps. Starting, closing, or unplugging a display redistributes the budget. A connector change under the same numeric ID retires the old stream; request the new output again.
- Each display requires 4 Mbps. If another stream would break that floor, the new request is rejected without evicting existing streams. Otherwise the allocation is proportional with integer-kbps rounding. USB still obeys the headset request and 20 Mbps per-display ceiling. Encoder changes may pause briefly while retiring workers exit.
- The cap governs desktop video encoder targets, not instantaneous network traffic. Backend limits and adaptation can reduce actual rates. Other screens do not borrow a temporarily unused adaptive share.

## Using the headset pointer

| Headset action | On the PC |
| :--- | :--- |
| Point at the screen | The cursor policy determines whether the PC pointer follows |
| Quick tap / pinch / trigger | Left click (the pointer stays put while you press, so trigger jitter does not turn it into a drag) |
| Press and move | Left-button drag, starting where the press went down |
| Press and hold still, then release | Right click (default hold time 450 ms) |
| Controller A / X | Right button (held as long as the button) |
| Controller thumbstick | Mouse wheel: whole notches, faster the further it is pushed |
| Headset on-screen keyboard | Maps the keys sent by PicoIME to the PC |
| Bluetooth keyboard paired to the headset | The stock 10.6.6 desktop does not forward ordinary physical keys; pair the keyboard directly with the PC |

Change **Desktop & Input → Controller & mouse → Cursor policy** at any time. The GUI saves the selection
and applies it immediately, independently of the input tuning override.

- **Always follow** (`--cursor-policy always`): hovering the ray also moves the PC cursor.
- **On input** (`--cursor-policy on-input`): hovering remembers the target without moving the PC cursor.
  Clicks, drags and scrolling follow the ray, so an idle controller does not interfere with a physical mouse.

Without an explicit choice, `PICO_POINTER_HOVER` takes precedence over the platform default: **On input**
on niri or with KDE touch input, **Always follow** in other mouse modes. This affects only the headset
ray, not native touch contacts, relative mouse input or keyboard & mouse sharing (PCH) handovers.

When keyboard & mouse sharing (PCH) ends, any keys or buttons still held on the headset are released.

## Native keyboard on niri

On single-seat niri 26.12 and newer, keyboard events received from the headset and controller shortcuts use `zwp_virtual_keyboard_v1` first. The compositor keeps its current keymap, handles shortcuts and supplies key repeat to clients. The app releases held keys when closing the keyboard.

Older or unidentified compositors, missing protocol support and failed keyboard connections fall back to `/dev/uinput` (requires write access). Set `PICO_WAYLAND_KEYBOARD=0` before starting the service to force uinput. Touch and mouse fallback devices may still need uinput. This setting cannot make the headset forward missing key events.

## Headset Bluetooth keyboard → PC

The stock 10.6.6 desktop examined here turns only PicoIME private commands into keystrokes.
Enabling PCH or changing the Linux key map cannot supply missing events. The 10.6.7 PC SDK
does not establish what the headset sends. See the [protocol evidence](PROTOCOL_PROFILES.md#headset-bluetooth-keyboards-106x).

## Multiple wireless clients

**Overview → Discovered headsets** distinguishes IP **and port**.
Ports can change. Standby means a TCP link, not an active stream. Up to eight wireless
links can coexist; USB/Wi-Fi priority still applies.

Desktop and SteamVR each have one independent owner. One client can use both, or two
clients can split them. All desktop windows belong to the same client. A competing request
does not take over the stream. Stop the relevant stream (the last window for desktop)
or disconnect its owner, then retry from the other app.

## Touch input (KDE)

*Touch input* on the GUI's *Desktop* page (`--touch-input`) turns trigger / pinch presses into touches:
dragging scrolls web pages and lists with momentum, and a long press opens the application's own menu.
By default, hovering does not move the mouse, because the headset draws its own cursor. A / X (right
button) and the thumbstick (wheel) still use the mouse, moved to where the ray points first.

Each monitor gets its own virtual touchscreen, bound to it in KWin. KWin maps a touchscreen to one
output and ignores "map to workspace" for touch. Rotated monitors are handled.

Multi-touch (pinch zoom with two controllers) is not possible: the headset app only ever sends one
pointer to the PC.

## Choosing monitors (KDE)

On KDE, the system screen-sharing dialog decides which monitors the headset can stream. The headset only
lists monitors shared there. To share another monitor later, press *Choose shared monitors* on the GUI's
*Desktop* page. The dialog opens again and the headset's list updates without reconnecting.

## Virtual displays on Wayfire

Enable Wayfire's `ipc` and `ipc-rules` plugins, and install `xdg-desktop-portal-wlr` and
`wlr-randr`. Launch PICO Connect inside the Wayfire session so it can locate the compositor's
IPC socket. For a systemd user service, pass the session's `WAYFIRE_SOCKET` or its
`WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`.

When a virtual display starts streaming, select the named `HEADLESS-*` output in the portal's
monitor picker. Use an interactive chooser in the xdg-desktop-portal-wlr configuration.
With `chooser_type=none`, xdpw uses the configured `output_name` or automatically picks an
output. This can select a physical monitor. The client rejects a grant for a different output. Wayfire creates these headless outputs at 60 Hz.

The client removes its output when the virtual display is closed. On the next startup in the
same Wayfire session, it can also remove outputs it recorded under
`$XDG_RUNTIME_DIR/pico-connect-linux/` before a crash.

### Experimental Wayfire VIRTUAL source

For this mode, install [`xdg-desktop-portal-wlr-inputcapture`](https://github.com/xiaohuirong/lilac/tree/main/archoream/xdg-desktop-portal-wlr-inputcapture)
as your `xdg-desktop-portal-wlr` backend. It provides the Wayfire VIRTUAL source
and reports the output name as the ScreenCast stream ID.

Make sure Wayfire uses the `wlr` backend for ScreenCast. If you need to select
it explicitly, add this entry to the `[preferred]` section of
`~/.config/xdg-desktop-portal/wayfire-portals.conf` and log back into Wayfire.

```ini
[preferred]
org.freedesktop.impl.portal.ScreenCast=wlr
```

For the first authorization prompt, install `wofi` or configure a
dmenu-compatible chooser in `xdg-desktop-portal-wlr`. To enable this mode in the
PICO Connect GUI, run the following command.

```sh
PICO_WAYFIRE_EXPERIMENTAL_VIRTUAL=1 pico-connect-gui
```

Create a virtual display in the headset and approve it when prompted. To prompt
again, remove `pico-connect-linux/wayfire_virtual_restore_token` from
`$XDG_DATA_HOME` (defaults to `~/.local/share`).

After a backend restart, close the affected headset window and create a new
virtual display. The client can clean up outputs it recorded in the same Wayfire
session. Cleanup after an interruption during authorization requires backend
recovery support.

## Keyboard and mouse sharing on Wayfire

Pointer handover into the headset (PCH) needs two matching components:

- The [Wayfire PICO InputCapture plugin](https://github.com/xiaohuirong/wayfire-plugins-pico-inputcapture). Its Wayfire plugin name is `pico-inputcapture`.
- An [xdg-desktop-portal-wlr build with the matching Wayfire InputCapture patch](https://github.com/xiaohuirong/lilac/tree/main/archoream/xdg-desktop-portal-wlr-inputcapture)
  selected as the backend for `org.freedesktop.impl.portal.InputCapture`.

Enable `pico-inputcapture` in Wayfire and use PCH on a headset that supports it.
PICO Connect uses the standard InputCapture portal and EIS. The patched backend connects
to the Wayfire plugin over `pico_input_capture_v1`. Ordinary desktop and virtual display
streaming through the ScreenCast monitor picker work without this bridge.

## Audio

While streaming, PC audio plays only in the headset and the headset microphone becomes the default input
("PICO Headset" / "PICO Headset Microphone"). Both are restored when streaming stops.
Use `--keep-pc-audio` / `--keep-pc-mic` (or *Audio* on the GUI's *Streaming* page) to keep the PC's
speakers / microphone.

## Options (environment variables)

| Variable | Effect |
| :--- | :--- |
| `PICO_LONG_PRESS_MS=600` | Hold time for the long-press right click, in milliseconds |
| `PICO_JOYSTICK_SCROLL=0` | Disable thumbstick scrolling |
| `PICO_JOYSTICK_SCROLL_SPEED=1.5` | Thumbstick scroll speed |
| `PICO_JOYSTICK_SCROLL_ACCEL=5.0` | Max thumbstick hold-acceleration multiplier (default `5.0`, `1.0` disables) |
| `PICO_JOYSTICK_SCROLL_INVERT=…` | Invert the thumbstick's vertical scroll direction |
| `PICO_JOYSTICK_SWAP_AXES=0` | The headset reports the stick with swapped axes, so this is compensated by default; `0` turns the compensation off |
| `PICO_POINTER_HOVER=1` / `0` | Always follow / On input, unless explicitly set in the GUI or CLI |
| `PICO_POINTER_HOVER=1` | niri: also move the host pointer while the headset ray only hovers |
| `PICO_NIRI_CONTROLLER_SEAM_HOLD=0` | niri: turn off the drag handling between streamed panels (trigger-held gaps, off-panel and cross-display presses) |
| `PICO_VAAPI_LOW_POWER=0` | niri screencopy: disable Intel `low_power` VA-API encoding |
| `PICO_PW_NODE=<id>` | Capture a specific PipeWire node instead of the detected monitor |

## niri

- Monitors, positions and scales are read from niri directly; layout changes made from the headset are applied
  back to niri.
- The pointer uses niri's virtual pointer, so clicks land exactly on the selected output, even with mixed scales
  and rotated screens.
- The mouse pointer is the default input mode, also on niri. Native single-contact touch input is
  opt-in: pass `--touch` (primary display) or `--touch-output <OUTPUT>` to switch that output to native
  touch instead of mouse clicks/drags. `PICO_TOUCH_OUTPUT=<OUTPUT>` only picks the target output of an
  already enabled touch mode; it no longer turns touch on by itself, and `--no-touch` forces mouse
  pointer mode regardless of the variable. Map `PICO Connect Touchscreen` to the same output in niri's
  `input.touch.map-to-output`.
- Use `--back-button-key <KEY>` to map the controller Back button (`XRShellInputButtonEvent` `button_id = 10001`)
  in desktop mode (defaults to `esc`; accepts key names like `esc`, `backspace`, `back`, `enter`, `f1`-`f12`,
  numeric Linux evdev keycodes `1..=248`, or `none` to disable).
- In `Auto` capture mode niri outputs are captured with `wf-recorder` (GPU encoding where possible), falling back
  to PipeWire. If `/tmp` is not a tmpfs, install `bubblewrap` so the recorder's buffers don't stall the compositor.

### Multi-touch limitation (headset protocol)

Although `ps_rpc.pico_connect` defines `MultiMotionEvent` and `MultipleTouchEvent`, reverse-engineering the
PICO Connect Android APK (`DesktopGLSurfaceView`) and `XRShell` (`EventDispatcher`) shows that multi-touch
is not currently usable for two-handed desktop input:

- **Single-pointer view path**: `DesktopGLSurfaceView` only forwards single-pointer `PssMotionEvent`
  (`ps_rpc.pico_connect.MotionEvent`) messages and does not emit `MultiMotionEvent` or `MultipleTouchEvent`.
- **Per-hand `device_id` exists, but `XRShell` merges window state**: `MotionEvent.device_id` distinguishes
  input sources (`100000` HMD, `100001` left controller, `100002` right controller, `100003` left bare hand,
  `100004` right bare hand). However, `XRShell`'s `EventDispatcher` always builds Android `MotionEvent`s
  with `pointerCount = 1` and tracks a single window-level `EventWindow` state (`mLastAction`, `mDownTime`,
  `mDownX`/`mDownY`) rather than per-`deviceId` state, so simultaneous two-handed presses on the same
  desktop window overwrite each other's action state before reaching PICO Connect.

### Native Wayland output capture

Native screencopy prefers `ext-image-copy-capture-v1` with an output source and painted cursor, honors session `dmabuf_device` (reopening GBM or avoiding mismatched pinned render nodes), locks damage-wait pacing to monotonic `presentation_time`, keeps the persistent session alive across forced QSV followups, and pipelines fresh oneshot sessions (up to two concurrent sessions on a 3-slot ring in continuous mode, with automatic `buffer_constraints` fallback to wait-done plus session prefetching). If unavailable, incompatible, stopped or rejected, the stream uses `wlr-screencopy` v3 when available. Set `PICO_EXT_CAPTURE=0` to force the legacy path, `PICO_EXT_PIPELINE=0` to disable speculative session pipelining, or `PICO_EXT_CONCURRENT=0` to keep continuous mode single-flight for comparison. This does not change PipeWire or external recorder selection. A static screen can wait indefinitely for damage; continuous mode starts a fresh session for each guaranteed update.

Under **Tuning**, turn off **Prefer Wayland ext capture** to compare wlr after reconnecting. **Partial buffer updates** repairs missed damage per ext buffer and enables partial conversion where supported. Disable it to troubleshoot stale pixels without disabling idle damage waits. The desktop FPS setting is a ceiling: a 90 FPS cap does not turn a 60 Hz output into a 90 Hz source.

### Experimental native desktop pipeline

Build with PipeWire development headers, then set `PICO_NATIVE_DESKTOP=1` and select PipeWire/NVENC. The in-process worker consumes the latest negotiated single-plane DMA-BUF (or mapped RGB fallback), converts it to NV12 via Vulkan and passes the exported VRAM to a single CUDA/NVENC session. Native DMA-BUF modifiers are queried from NVIDIA Vulkan; implicit acquire fences and Vulkan external ownership transfers are used. Explicit SyncTimeline and multi-plane imports are not supported. Set `PICO_NATIVE_DMABUF=0` to force mapped RGB. Existing GStreamer and screencopy paths remain available. When PipeWire supplies reliable damage metadata, static frames skip conversion and encoding, with a periodic recovery frame. Disable with `PICO_DESKTOP_DAMAGE=0`. TCP writes the header and encoded frame without copying the entire frame into a second packet buffer.

Native desktop ABR uses 250 ms TCP RTT, retransmit and unsent-byte samples alongside each screen's slow writes, queue age and drops. A screen backs off by 5% or 20% depending on pressure. After about two seconds of sustained pressure it can go below the initial quality floor, down to 4 Mbps with multiple active channels or 8 Mbps with one, never raising a lower target. Four clean, active samples allow an increase of at most 25%, sharing a 6 Mbps step budget across active channels. Idle, stale or keyframe-gated samples cannot trigger an increase. Set `PICO_DESKTOP_ABR=0` to disable this independently of VR.

Upright, unscaled Wayland DMA-BUF capture tracks damage separately for each NV12 surface in the zero-copy pipeline. Each surface accumulates regions since its last use and refreshes in full on first use, unknown or large damage, and at least every two seconds of updates. Other transforms, scaling and mapped RGB use full conversions. Set `PICO_DESKTOP_PARTIAL_DAMAGE=0` to force full conversion.

### Portrait stream geometry

Native niri HEVC keeps the full 1200×1920 active image, encoded at 1216×1920 with 16 black pixels on the right (NV12 pitch 1280 bytes). Codec/effective dimensions describe the padded texture, while render dimensions and applied display resolution describe the active image. Input defaults to compensation for coded-texture-normalized APK coordinates, with inverse mapping for reverse-control handoff. Set `PICO_DESKTOP_CODED_INPUT=0` if the headset already normalizes against the active image, or `PICO_DESKTOP_LEGACY_PADDING=1` for the original padded render geometry. Reconnect the headset to renegotiate; firmware behavior must be verified on hardware.
### Dragging between streamed displays

Stream both displays and use the default virtual mouse (not native touchscreen mode).
On stock niri, drag a floating window's titlebar from one display to the other.
The window can move between outputs; this does not make stock niri draw a drag
preview on both outputs at once.

Some headset versions report a view release when a controller ray leaves a
panel, even if the trigger is still held. With a matching physical trigger
report, the host keeps the same drag until the ray enters the next panel or
the trigger is released. A gap without contact is capped at two seconds if
the release report is lost. No physical trigger report means no gap retention.
On niri every press also ignores off-panel coordinates instead of pinning the
pointer to the panel edge, and a press released on the other display becomes a
drag; `PICO_NIRI_CONTROLLER_SEAM_HOLD=0` restores the previous handling. Native
touch, X11 and KDE are unchanged.

### Frame timing percentiles

Set `RUST_LOG=pico_connect_linux::frame_timing=debug` for P50/P95/P99 in microseconds per 256 samples. Wayland screencopy reports request-to-consumption time by output (`capture`); `capture_damage_wait` includes idle time and is counted separately. Native desktop workers report `encode` by channel. TCP distinguishes queue time (`tcp_queue`) from local socket writes (`tcp_write`); paired writes count once on the first channel. Windows are independent, not additive end-to-end headset latency.

Linux TCP disables busy polling after two seconds without media writes and requests 50 µs when media resumes. Set `PICO_TCP_BUSY_POLL_US` to pin the value (0 disables it). Support depends on the kernel and NIC.

`tcp_total` measures enqueue to local write completion for each frame rather than adding percentiles. For short diagnostics, `RUST_LOG=pico_connect_linux::wire_video=trace` correlates async QSV admission with TCP writes by channel and frame index when dynamic headers are identifiable. Admission includes surface preparation or cached repeat work, not headset decoding or presentation.

Native Linux Wayland pacing and timer-only NVENC PipeWire throttling reuse a monotonic `timerfd` by default. Workers block without spinning; encoder completion, backpressure and damage waits remain event-driven. Set `PICO_DESKTOP_PRECISE_WAIT=0` to use ordinary sleep for comparison. Sleep is also the fallback if timer setup or use fails. Scheduler latency still applies.

At native refresh rates, repeated late Wayland damage completions can advance the next capture request. The minimum interval adjusts from 75% down to 62.5% of the refresh period, recovers gradually on stable frames and resets after prolonged idle. Set `PICO_DESKTOP_ADAPTIVE_LEAD=0` to keep the fixed 75% guard.

### Optional QSV Main10 tile tuning

Set `PICO_QSV_AUTOTUNE=1` to compare dual-column tiling against the driver default for one native Wayland async low-power HEVC 10-bit stream below 3840 coded pixels wide. Only the normal two-column policy is eligible; explicit `PICO_QSV_TILE_COLS` overrides disable trials. This is off by default because switching requires encoder recreation and an IDR and can briefly interrupt playback.

Only accepted jobs with nonzero VPP time and no requested IDR count. Two consecutive 128-frame windows must each reach 80% of the frame budget at P99 (VPP plus encode). Keep driver defaults only if the next two windows reduce mean P99 by at least 10%. Decisions last for the current single-stream phase only; multi-stream policy takes precedence. No profile is written to disk.
