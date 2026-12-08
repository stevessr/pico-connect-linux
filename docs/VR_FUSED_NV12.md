# Experimental fused VR NV12 path

Enable in the SteamVR process environment with `PICO_VR_FUSED_NV12=1` (restart SteamVR).
Only H.264/HEVC, a compute-capable Vulkan graphics queue, one to four supported 8-bit eye layers, and even output dimensions qualify.
Both eyes dispatch the AADT compute shader directly into separate pitch-aligned NV12 regions of a CUDA-imported Vulkan storage buffer.
A 32x16 output workgroup shares 48 normalized warp coordinates, rather than computing 384 axis inversions separately. BT.709 full-range conversion uses 2x2 averaged chroma; no intermediate RGBA render target or image-to-buffer copy.
Up to four resolved layers are composited in linear light using straight-alpha source-over before NV12 conversion. Unsupported formats, missing layers, or more than four layers return to the existing ABGR compositor (three-second reentry cooldown). Initialization/encode failures disable the experiment for the driver lifetime.
Plain-copy and software fallback remain available. This does not change desktop NVENC or AV1.

Look for `Zero-copy ... fused_nv12=1`, compare `aadt`, `nvenc`, `skip_age` in Worker logs with the flag off/on. Verify color bars, eye orientation, gaze, fixed-AADT, overlay transitions, and IDR recovery. Vulkan still uses a host fence before NVENC and waits for both encodes before reusing the buffer. No hardware speedup is claimed before testing.

Single-layer scenes select an optional specialization-constant pipeline to eliminate overlay branches. Both pipelines share descriptor layout and encoder state. The CPU mesh regression compares the old linear search against the new binary search across gaze positions and partial workgroup edges; it is not a GPU image comparison.

## Experimental overlapped encoder

Set both `PICO_VR_FUSED_NV12=1` and `PICO_VR_ASYNC_NVENC=1` in SteamVR's environment. A second dedicated NV12 allocation (up to 64 MiB per stereo slot) is imported into the existing CUDA context and registered in the same two NVENC sessions. One persistent single-flight worker encodes and sends the preceding frame while the capture worker records and dispatches the next frame into the other buffer. The host fence remains; no Vulkan/CUDA semaphore is assumed. Reconfiguration/teardown drains the worker before touching encoder resources. A failed optional slot allocation leaves synchronous fused encoding intact. `async_nvenc=1` in initialization logs confirms allocation; `async_wait` is the latest producer wait to retire the previous encode, and `nvenc` reports previous completed encode time in async mode. Worker frame counts are accepted submissions in async mode. Compare on hardware with the same bitrate/resolution and inspect both latency and drops.

The two encoded eye headers and payloads are sent in one scatter/gather operation without concatenating payloads. Partial writes preserve framing; an expired deadline closes the connection and forces IDR on reconnect. The async path uses an 8 ms total send budget (100 ms synchronous); slow/absent readers do not disable the encoder experiment. Socketpair tests cover partial writes, timeouts and closed readers.

## Timing and late-frame control

Add `PICO_VR_GPU_TIMING=1` to collect Vulkan timestamps around the entire capture command buffer. `gpu` measures device execution in microseconds (only when supported), `aadt` remains wall-clock submit/fence time. `sent` counts completed stereo pairs, `late_enc` counts frames discarded before encode, `socket_skip` counts failed/unavailable sends, and `enc_fail` counts encoder failures. `socket` is approximate average send time across completed samples; asynchronous window boundaries can shift a sample. The capture worker rechecks the existing 1.5-frame age budget after the SteamVR writer wait; the encoder checks again after waiting for the previous task. Unencoded dropped frames do not break reference chains. Unix socket connection is nonblocking, with existing 200 ms retry throttle. Vulkan host fence remains required to release SteamVR texture ownership safely.

Per-slot/per-eye compute descriptors retain stable output buffer bindings; image bindings are rewritten only when swapchain views change. Destroying image views or encoder buffers invalidates the cache, including recycled handles. `desc_writes` reports actual descriptor writes in the worker window. Both ABGR and NV12 exported buffers now use explicit external queue-family ownership transitions around Vulkan writes.

## Direct bitstream consumption

VR now sends the borrowed host-visible NVENC output buffers directly through scatter/gather I/O, avoiding two vector copies per stereo frame. Both locks stay valid until the bounded synchronous send returns; both input mappings and output locks are retired even on partial failure or a throwing consumer. This is not GPUDirect or kernel zero-copy: `sendmsg` still copies into the Unix socket. Set `PICO_VR_COPY_BITSTREAM=1` to compare with the owning-vector compatibility path. Desktop single-eye output remains owning-vector based. `nvenc` excludes the socket send in the direct path; compare the separate `socket` metric as well.
