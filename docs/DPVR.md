# DP-VR (DisplayPort Direct Mode)

[中文](DPVR_ZH.md)

DP-VR sends SteamVR frames to the PICO Space Pro **uncompressed over DisplayPort** (`5176×2804@90`, DP 1.4 + DSC).
Tracking, controllers, eye/face tracking and audio go over **WiFi**. No video is encoded.

Status: working on PICO Space Pro + RTX 4090 (NVIDIA proprietary driver) + KDE Plasma 6 (Wayland).
USB mode is unstable while the headset switches its DP link and is not recommended for DP-VR.

## Requirements

- A GPU with DisplayPort 1.4 + DSC, connected to the headset with a DP cable.
- KDE Plasma 6 (Wayland) **with the KWin patch applied** ([`patches/kwin/`](../patches/kwin/README.md)).
  The headset's EDID is not marked `non-desktop` (it also has a DP desktop mode), so stock KWin never
  offers it for DRM lease. NixOS: `programs.pico-connect-linux.patchKWin = true;`.
- SteamVR, and the driver installed with `pico-connect-linux --install-steamvr`.
- Headset and PC on the same network.

## Enabling DP-VR

1. Start the server in DP-VR mode, control over WiFi:

   ```bash
   pico-connect-linux --dpvr --dpvr-clarity 3 --no-usb
   ```

   (or enable *DP-VR Lossless Direct Mode* in `pico-connect-gui`).
2. On the headset, enter the **DP desktop** (DP cable connected), then connect to the PC over WiFi in PICO Connect.
3. Start SteamVR from the headset.

What happens: the server tells the headset the DP mode (`dpMode`), takes the PICO output (`DP-1`) away from
the KDE desktop, the SteamVR driver leases it through `wp_drm_lease_v1` and scans frames out with atomic KMS.
When VR stops, the output is given back to the desktop so the DP desktop keeps working.

Check `~/.local/share/Steam/logs/vrserver.txt` for `[pico_dp] KMS: async present enabled` and
`[pico_dp] Stats 2s: ... fps=90.0`.

## Clarity modes (`--dpvr-clarity`)

The DP signal is always `5176×2804@90` (each eye gets a `2588×2800` area plus 2 metadata rows at the top and
bottom). The clarity mode decides how large SteamVR renders each eye and how it is packed into that area:

| Mode | Per-eye render | Packing | GPU load (pixels / frame, both eyes) |
| :---: | :--- | :--- | :--- |
| 1 | `2800×2588` | 1:1 linear, rotated 90° | ~14.5 MP |
| 2 | `4200×3882` | Fixed foveated AADT: full detail in the centre, compressed towards the edges | ~32.6 MP |
| 3 (default) | `5600×5176` | Eye-tracked ET-AADT: full detail around the gaze point | ~58 MP |

- Mode 3 follows the live eye-tracking gaze (the gaze point can move within `0.375–0.625` of the eye image,
  as in the official client). Without eye data it uses the centre.
- Heavy apps (e.g. VRChat) at mode 3 are GPU-bound (~40 fps on an RTX 4090). Use mode 2 or lower the per-app
  resolution in SteamVR for 90 fps.

Other options: `--dpvr-rotation` (eye panel rotation, default `0` = 90° CW).

## Headset-side switches (adb)

These are temporary system properties on the headset (reset on reboot). Set them with adb (USB or WiFi adb):

| Property | Effect |
| :--- | :--- |
| `debug.pxr.dp.enable_partial_frame` | **Recommended: `0`.** Disables **partial-frame stitching**. With it on (default), the headset shows the already-received part of a frame that is still arriving over DP and the previous frame for the rest; when frame timing is unstable (or right after entering VR) this shows up as a **vertical cut line** through the image. `0` = only complete frames are shown. |
| `debug.pxr.dp.loglevel` | `5` = verbose DP-in logs (`DPPartialManager`, `parseEyeFrameMeta ... tailValid=`). |
| `debug.pxr.dp.dump_once` | `1` = dump the next DP-in frame to `/sdcard/dp_dump_left.bmp` / `dp_dump_right.bmp` (needs loglevel 5). |

```bash
adb shell setprop debug.pxr.dp.enable_partial_frame 0
```

The property is lost when the headset reboots: set it again after every headset reboot, before entering VR.
It takes effect immediately (no need to restart SteamVR). The server does not set it (no adb dependency).

## PC-side switches

Flag files in `~/.local/share/pico-connect-linux/` (read when SteamVR starts):

| File | Effect |
| :--- | :--- |
| `dp-lead-us` | Running-start lead. Absent = adaptive; `0` = off; `1000`–`10000` = fixed µs. |
| `dp-live-gaze` | `0` = lock the mode-3 foveation centre instead of following the gaze. |
| `dp-vk-display` | Use the old `VK_KHR_display` output (duplicates the left half to both eyes on NVIDIA; debug only). |
| `dp-kms-buffers` | Number of scanout buffers (1–4, default 3). |
| `dp-debug-markers` | Draw a green block in the left half and a red block in the right half. |

Environment variables (vrserver): `PICO_DP_VK_DISPLAY=1`, `PICO_DP_KMS_TILED=1` (render into Vulkan-exported
tiled buffers, broken on NVIDIA), `PICO_DP_LIVE_GAZE=0`, `PICO_DP_KMS_EDID_RATE=1` (don't try a 90.000 Hz re-timed mode).

## How the output works (short)

- SteamVR → driver: the eye images are packed by a shader into the `5176×2804` frame with per-eye metadata
  (frame index, FOV, pose, gaze) in rows `0` and `2803`.
- Scanout buffers are **DRM dumb buffers allocated by nvidia-drm** and imported into Vulkan; Vulkan-exported
  dma-bufs scan out unrelated VRAM on NVIDIA.
- Fully asynchronous: the GPU waits for SteamVR's timeline semaphores, the display waits for the render via an
  `IN_FENCE_FD` sync_file, and `Present()` returns in microseconds.
- Running start: SteamVR is told vsync happens `lead` before the real vblank so the frame lands on that vblank;
  the lead adapts to the measured GPU-done → vblank margin.
- Pacing: the next frame starts once the *previous* one is on screen, so one frame can still render meanwhile and the
  rate follows the GPU (e.g. 70 fps) instead of locking to 45; a finished frame left waiting in the queue is drained.
- nvidia-drm has no CRTC vblank events; vblanks are predicted from page flips with the exact mode period.

## Known issues

- The EDID only has `89.939 Hz`; NVIDIA rejects a 90.000 Hz re-timed mode, so DP timing drifts slowly against
  the headset's 90 Hz panel.
- Eye-tracking gaze sometimes stays at a fixed value; the gaze clamp is centred on the image, not on each
  eye's straight-ahead point.
- `vrcompositor` logs `WaitForAcquire timed out` when the driver's `Present()` does not return in time. With the
  asynchronous present this only happens while the GPU is far behind (e.g. while a heavy world loads).
- USB mode: the headset's USB link often stalls when the DP link changes; use `--no-usb`.
- The USB-C plug's orientation at the headset matters (seen on a PICO Space Pro). Plugged in one way round,
  the headset still enters DP Alt Mode and raises HPD, but the PC never detects the display:
  `/sys/class/drm/card*-DP-*/status` stays `disconnected` and the driver keeps logging `0 leasable connector(s)`.
  Turn the plug over. It is not yet known whether the cable or the headset is at fault.
- Other monitors can keep the DP link from coming up. With several 4K monitors on the same RTX 4090, the headset's
  link training at 8.1 Gbps × 4 lanes kept failing (headset `adb logcat`: `lt_log_summary ... trained=N
  lane_err=262140`); the PC showed the same symptoms as above. Unplugging one monitor fixed it at once, so the
  GPU's display outputs, not the cable, were the limit. Check `trained=` in the headset log before blaming the
  cable.
