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
