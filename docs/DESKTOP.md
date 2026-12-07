# Desktop Streaming & Input

[中文](DESKTOP_ZH.md)

## Using the headset pointer

| Headset action | On the PC |
| :--- | :--- |
| Point at the screen | The mouse cursor follows (on niri only with `PICO_POINTER_HOVER=1`, see below) |
| Quick tap / pinch / trigger | Left click (the pointer stays put while you press, so trigger jitter does not turn it into a drag) |
| Press and move | Left-button drag, starting where the press went down |
| Press and hold still, then release | Right click (default hold time 450 ms) |
| Controller A / X | Right button (held as long as the button) |
| Controller thumbstick | Mouse wheel: whole notches, faster the further it is pushed |
| Headset keyboard | Typed on the PC (full key mapping) |

When keyboard & mouse sharing (PCH) ends, any keys or buttons still held on the headset are released.

## Touch input (KDE)

*Touch input* on the GUI's *Desktop* page (`--touch-input`) turns trigger / pinch presses into touches:
dragging scrolls web pages and lists with momentum, and a long press opens the application's own menu.
The ray's hover no longer moves the mouse, because the headset draws its own cursor. A / X (right
button) and the thumbstick (wheel) still use the mouse, moved to where the ray points first.

Each monitor gets its own virtual touchscreen, bound to it in KWin. KWin maps a touchscreen to one
output and ignores "map to workspace" for touch. Rotated monitors are handled.

Multi-touch (pinch zoom with two controllers) is not possible: the headset app only ever sends one
pointer to the PC.

## Choosing monitors (KDE)

On KDE, the system screen-sharing dialog decides which monitors the headset can stream. The headset only
lists monitors shared there. To share another monitor later, press *Choose shared monitors* on the GUI's
*Desktop* page. The dialog opens again and the headset's list updates without reconnecting.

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
| `PICO_JOYSTICK_SCROLL_INVERT=…` | Invert the thumbstick's vertical scroll direction |
| `PICO_JOYSTICK_SWAP_AXES=0` | The headset reports the stick with swapped axes, so this is compensated by default; `0` turns the compensation off |
| `PICO_POINTER_HOVER=1` | niri: also move the host pointer while the headset ray only hovers |
| `PICO_VAAPI_LOW_POWER=0` | niri screencopy: disable Intel `low_power` VA-API encoding |
| `PICO_PW_NODE=<id>` | Capture a specific PipeWire node instead of the detected monitor |

## niri

- Monitors, positions and scales are read from niri directly; layout changes made from the headset are applied
  back to niri.
- The pointer uses niri's virtual pointer, so clicks land exactly on the selected output, even with mixed scales
  and rotated screens.
- In `Auto` capture mode niri outputs are captured with `wf-recorder` (GPU encoding where possible), falling back
  to PipeWire. If `/tmp` is not a tmpfs, install `bubblewrap` so the recorder's buffers don't stall the compositor.
