# Experimental non-root virtual monitors on niri

PICO Connect can use the native virtual-output API in [niri PR #3800](https://github.com/niri-wm/niri/pull/3800). This API is not part of stock niri as of this draft. The draft targets the [upstream implementation at `48d5da2`](https://github.com/willybarret/niri/blob/48d5da26e426fc5068bcaba15e8167cdf5407b46/docs/wiki/Virtual-Outputs.md); the niri client and running compositor must both support it. The compositor creates a separate desktop output, not a crop of an existing screen. PICO uses the compositor output's name as its screencopy target.

In an existing compatible niri session (as the desktop user, without `sudo`):

```fish
env PICO_NIRI_REQUIRE_NATIVE=1 ./target/release/pico-connect-linux vd create 1200x1920
env PICO_NIRI_REQUIRE_NATIVE=1 ./target/release/pico-connect-linux vd list
# Copy the exact PICO-Virtual-… name from the preceding command:
env PICO_NIRI_REQUIRE_NATIVE=1 ./target/release/pico-connect-linux vd disable PICO-Virtual-NAME
env PICO_NIRI_REQUIRE_NATIVE=1 ./target/release/pico-connect-linux vd delete PICO-Virtual-NAME
```

`vd create` requests 60 Hz; the GUI/session requests the selected mode. Native
`vd list/disable/delete` only manage same-session outputs registered by
`vd create`; they do not manage other niri outputs or in-app displays.
`disable` preserves the output and ownership; `delete` removes both. The
standalone CLI intentionally leaves its output running when the command
exits. The app removes its own native outputs during normal session cleanup.
If killed abruptly, an app-created output can survive until the compositor
exits; remove only the specific known PICO output with
`niri msg remove-virtual-output NAME`.

Native creation uses `niri msg --json create-virtual-output --name NAME --width W
--height H --refresh-rate HZ`. A native failure is reported instead of escalating.
Only a clearly unsupported niri CLI falls back to the existing VKMS path; that
path can request administrator authorization if it must initialize VKMS.
Start the app/GUI with `PICO_NIRI_REQUIRE_NATIVE=1` to reject that fallback
entirely. On stock niri this option reports the missing API.
