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

Hardware smoke check: with both streams open, drag left to right and back
without releasing; check that each panel shows its part of the same window as
it crosses. Release on the second output: the window should stay there and
the mouse button should be up. Repeat with mixed scaling and a rotated
screen; confirm disconnect cancels a held drag. Check wall-clock alignment
separately: independent capture streams need not present the same frame at
the same instant.
