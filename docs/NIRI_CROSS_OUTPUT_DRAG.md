# Dragging windows across niri outputs

PICO sends per-screen pointer coordinates into one niri virtual pointer.
Use the default mouse-pointer mode (not the single-output native touchscreen).
Stream both outputs and arrange them with touching edges in niri's logical
layout. Drag a floating window by its titlebar, or use niri's Mod + left-drag
with the modifier passed through to the host.

Stock niri can move a window to another monitor but paints the active drag
on only one output. For a drag preview simultaneously visible on both
screens, use
[stevessr/niri's cross-output branch](https://github.com/stevessr/niri/tree/5e21930a909f5bb676b468d8784aa1651743cfaf).
It is a compositor feature, not an effect applied to the captured streams.
It does not keep a dropped window spanning outputs. Two existing outputs
are sufficient; the native virtual-output creation experiment is separate.

Hardware smoke check on **stock niri**, with both streams open:

1. Drag from the first output to the second and back without releasing, then
   drop on the second output. The window should follow the pointer and stay on
   the destination; the button should be up. No simultaneous preview of both
   halves is required on stock niri.
2. Repeat with different output scales and a rotated screen. Try a stationary
   long press (right click), and then cancel or disconnect mid-drag (no button
   remains held).
3. With the optional cross-output compositor branch only, check that each
   panel shows its part of the same moving window when it overlaps both.
   Check presentation timing separately: independent capture streams need not
   show the same frame at the same instant.

## A gap between headset panels

Some XRShell versions convert a leaving controller ray to a synthetic Android
UP and report a fresh DOWN on re-entry, even if the trigger remains held.
PICO Connect can reuse valid coordinates for that synthetic UP. This is
different from niri's move grab: stock niri keeps the grab over a logical
gap but ends it when the initiating button is released.

This is enabled by default for stock niri's native mouse-pointer path. Launch
the CLI or GUI as usual, keep mouse-pointer mode, and reconnect. Start with a
normal controller trigger press on a floating window titlebar or niri's Mod +
left-drag. Set `PICO_NIRI_CONTROLLER_SEAM_HOLD=0` before starting the host to
disable gap retention; `=1` still enables it explicitly. This does not affect
the uinput fallback or other compositors. A source checkout must be rebuilt
after updating, and the old host process must be stopped before launching the
new binary. Pulling the branch alone does not replace `target/release`.

The host pairs a view DOWN with a nearby physical trigger-down edge from
that controller. PICO's desktop sender may omit unchanged controller state;
a long hold needs no heartbeat after it is paired. Only a matched physical
hold can defer an ambiguous view UP. Real trigger release, explicit cancel,
and disconnect end the drag. A new contact ends the gap; if release is lost
or the headset suspends controller reports, an off-panel hold ends after
two seconds without contact. Passive hover does not extend that limit.
Bare-hand gestures, firmware without controller reports and stationary
long-press right-clicks are unchanged.

Hold still for a second, start dragging, cross the gap from A to B and back
while holding, then release. Repeat and release outside both panels. The
next click and niri's drag state should both be normal after release.

If it still drops, add `PICO_NIRI_SEAM_TRACE=1` and run with
`RUST_LOG=off,pico_connect_linux::input_seam=info`. Capture only the test:
```sh
PICO_NIRI_SEAM_TRACE=1 \
  RUST_LOG=off,pico_connect_linux::input_seam=info \
  ./target/release/pico-connect-linux 2>&1 | grep --line-buffered input_seam
```
Keep any CLI flags you normally use. Save `layout`, `controller_ingress`,
`trigger_state`, `contact_started`, `motion`, `boundary` and `left_button`
lines from one short reproduction. They distinguish a missing controller
report, unmatched contact, and host release. This trace is off by default.
It logs no coordinates, IDs, keycodes or screen contents. Hardware results
still need a headset test.
