# HDR on the Headset

[中文](HDR_ZH.md)

What the PICO Space Pro (`ro.product.device=swan`) does with an HDR desktop stream, measured on
2026-12-06 with the built-in test chart and headset screenshots.

## Short version

- The desktop stream can be HDR: **10-bit HEVC (Main 10) tagged BT.2020 / PQ in the VUI** is enough.
  No protocol extension is needed.
- The headset tone maps PQ into its panel. The source code comments give the panel peak as
  **about 150 nits**, so HDR does not make the picture much brighter. What HDR adds is highlights that
  roll off smoothly instead of clipping.
- **HDR10 static metadata is used.** MaxCLL (content light level SEI) sets the input range of the
  tone curve. Send a MaxCLL that matches the content.
- **Saturated highlights change colour.** Each RGB channel is clipped on its own after tone mapping, so
  bright saturated colours drift towards yellow / white. Avoid that by compressing highlights on the
  PC before encoding.

## How the headset handles it

1. The stream is decoded and handed to the spatial compositor (`com.pico.spatial.runtime_service`,
   `libspatial.engine.so`) as an HDR buffer.
2. When the compositor sees HDR content it sets `screen_spline_backlight_mode=1`. The system then
   switches the display to its HDR backlight curve (logcat: `setSplineToggle, isHdrState: true`). SDR
   streams never trigger this.
3. Tone mapping is "HDR10 → SDR 1D LUT, luma scaling":
   - BT.2020 luminance → LUT → output luminance.
   - Every channel is multiplied by output / input.
   - The result is clamped per channel to `[0, 1]`.
   - The LUT spans `0 … max(MaxCLL, 500)` nits. Without metadata it behaves as if MaxCLL were 1000.

The `to_bt709_sdr` shader in `libstreaming_server.so` (PQ hard-clipped at 100 nits) is **not** used for
the desktop panel. Do not draw conclusions from it.

## Measurements

Grey patches, 8-bit output values from headset screenshots:

| Signal (nits) | MaxCLL 1000 | MaxCLL 4000 |
| ---: | ---: | ---: |
| 100 | 137 | 130 |
| 203 (SDR white) | 189 | 181 |
| 400 | 234 | 217 |
| 1000 | 255 | 225 |
| 2000 | 255 | 237 |
| 4000 | 255 | 246 |
| 10000 | 255 | 246 |

- MaxCLL decides which range is squeezed into the panel; everything above it is flat.
- A larger MaxCLL leaves room for highlights but darkens ordinary content.

Muted orange of constant chromaticity (linear BT.2020 RGB 1 : 0.6 : 0.35), MaxCLL 1000:

| Signal (nits) | Output RGB | Linear R:G |
| ---: | --- | ---: |
| 80 | 161, 115, 93 | 2.08 |
| 203 | 238, 173, 138 | 2.05 |
| 250 | 254, 191, 150 | 1.90 |
| 400 | 255, 217, 172 | 1.44 |
| 1000 | 254, 241, 188 | 1.13 |

- Up to about 203 nits the hue holds.
- Above that the red channel clips and the colour turns pale yellow. MaxCLL 4000 gives the same pattern.

## Test mode

```sh
PICO_DESKTOP_HDR_TEST=1 pico-connect-gui      # desktop streams show the PQ test chart
PICO_DESKTOP_HDR_MAXCLL=4000                  # MaxCLL / mastering peak (default 1000, 0 = no metadata)
PICO_DESKTOP_HDR_MAXFALL=400                  # MaxFALL (default min(MaxCLL, 400))
```

The chart has four rows:

1. Grey patches from 0 to 10000 nits.
2. One colour stepping from 80 to 1000 nits.
3. A PQ ramp.
4. BT.2020 primaries at 203 and 1000 nits.

Patches carry their nits value. It is sent as 10-bit HEVC with:
- the mastering display SEI, written by NVENC from GStreamer caps;
- the content light level SEI, inserted by the server.

Encode it offline without a headset:

```sh
nix develop .#cuda -c cargo run --release --example capture_probe -- hdr=chart.h265
ffprobe -show_frames -read_intervals '%+#1' chart.h265 | grep -A3 side_data_type
```

To see the result, take a screenshot in the headset (system screenshot; `adb screencap` fails while
streaming). It is in `/sdcard/DCIM/Screenshots/`. Screenshots show the tone-mapped SDR output, without
the HDR backlight boost.
