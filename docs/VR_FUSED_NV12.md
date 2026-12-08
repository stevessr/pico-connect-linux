# Experimental fused VR NV12 path

Enable in the SteamVR process environment with `PICO_VR_FUSED_NV12=1` (restart SteamVR).
Only H.264/HEVC, a compute-capable Vulkan graphics queue, one to four supported 8-bit eye layers, and even output dimensions qualify.
Both eyes dispatch the AADT compute shader directly into separate pitch-aligned NV12 regions of a CUDA-imported Vulkan storage buffer.
A 32x16 output workgroup shares 48 normalized warp coordinates, rather than computing 384 axis inversions separately. BT.709 full-range conversion uses 2x2 averaged chroma; no intermediate RGBA render target or image-to-buffer copy.
Up to four resolved layers are composited in linear light using straight-alpha source-over before NV12 conversion. Unsupported formats, missing layers, or more than four layers return to the existing ABGR compositor (three-second reentry cooldown). Initialization/encode failures disable the experiment for the driver lifetime.
Plain-copy and software fallback remain available. This does not change desktop NVENC or AV1.

Look for `Zero-copy ... fused_nv12=1`, compare `aadt`, `nvenc`, `skip_age` in Worker logs with the flag off/on. Verify color bars, eye orientation, gaze, fixed-AADT, overlay transitions, and IDR recovery. Vulkan still uses a host fence before NVENC and waits for both encodes before reusing the buffer. No hardware speedup is claimed before testing.

Single-layer scenes select an optional specialization-constant pipeline to eliminate overlay branches. Both pipelines share descriptor layout and encoder state. The CPU mesh regression compares the old linear search against the new binary search across gaze positions and partial workgroup edges; it is not a GPU image comparison.
