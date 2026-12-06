# Desktop Streaming & Input

[中文](DESKTOP_ZH.md)

## Using the headset pointer

| Headset action | On the PC |
| :--- | :--- |
| Point at the screen | The mouse cursor follows (on niri only with `PICO_POINTER_HOVER=1`, see below) |
| Quick tap / pinch | Left click |
| Press and move | Left-button drag |
| Press and hold still, then release | Right click (default hold time 450 ms) |
| Controller thumbstick | Scrolls the window under the pointer |
| Headset keyboard | Typed on the PC (full key mapping) |

When keyboard & mouse sharing (PCH) ends, any keys or buttons still held on the headset are released.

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
| `PICO_JOYSTICK_SCROLL_INVERT=…` / `PICO_JOYSTICK_SWAP_AXES=…` | Invert / swap thumbstick axes |
| `PICO_POINTER_HOVER=1` | niri: also move the host pointer while the headset ray only hovers |
| `PICO_VAAPI_LOW_POWER=0` | niri screencopy: disable Intel `low_power` VA-API encoding |
| `PICO_PW_NODE=<id>` | Capture a specific PipeWire node instead of the detected monitor |

## niri

- Monitors, positions and scales are read from niri directly; layout changes made from the headset are applied
  back to niri.
- The pointer uses niri's virtual pointer, so clicks land exactly on the selected output, even with mixed scales
  and rotated screens.
- Use `--touch` (or `--touch-output <OUTPUT>` / `PICO_TOUCH_OUTPUT=<OUTPUT>`) to pass single-contact native touch
  instead of mouse clicks/drags on niri (defaults to the primary display if no output is specified; use `--no-touch`
  to force mouse mode). Map `PICO Connect Touchscreen` to the same output in niri's `input.touch.map-to-output`.
- Use `--back-button-key <KEY>` to map the controller Back button (`XRShellInputButtonEvent` `button_id = 10001`)
  in desktop mode (defaults to `esc`; accepts key names like `esc`, `backspace`, `back`, `enter`, `f1`-`f12`,
  numeric Linux evdev keycodes `1..=248`, or `none` to disable).
- In `Auto` capture mode niri outputs are captured with `wf-recorder` (GPU encoding where possible), falling back
  to PipeWire. If `/tmp` is not a tmpfs, install `bubblewrap` so the recorder's buffers don't stall the compositor.
