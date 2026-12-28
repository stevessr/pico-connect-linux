# Runtime hot-path audit / 运行时热路径排查与优化 (2026-12-27)

Baseline: local 86913b6 (19 downstream commits ahead of origin/main when inspected). All changes in **perf/runtime-audit-20261227**, separate worktree /home/steve/文档/github/pico-runtime-audit. Original main and its pre-existing uncommitted src/desktop/native_qsv.rs edits were left intact. No push/merge or daemon restart. CPU-side allocations, wakeups and latency are targeted; prior native QSV/timerfd/DMA-BUF fences/backpressure/ABR commits preserved.

基线为本地 86913b6（排查时领先 origin/main 19 个提交）。优化独立工作树与分支进行，原 main 及原有未提交 QSV 文件不动，未推送、合并或重启服务。此前 QSV/oneVPL 栅栏复用、timerfd 定时、Wayland damage 等待、TCP idle busy-poll、ABR/背压均保留。

## Implemented / 已实现

| Area | Baseline trigger (line numbers at 86913b6) | Change and concrete effect |
|---|---|---|
| Peer loop | src/session.rs:2114, 1463–1473: each packet/select turns the same device name into a newly allocated lowercase String | Borrowed case-insensitive comparison, allocate only on normalized change (f64b416). Eliminates one allocation per stationary packet/event and preserves name normalization semantics. |
| PCH idle | src/desktop/niri_pch.rs:773–774,1121–1145: 50ms interval unconditional, even idle or already-locked | Pending future when not awaiting lock; only sleep_until existing 600ms deadline (f64b416). Removes theoretical 20 timer expirations/s per running experimental native niri PCH actor in idle/locked state; timeout no longer quantized at 50ms. Actual OS wake count depends on other events. |
| VR CPU SHM | src/vr/session.rs:3509–3560 copies both eyes before raw queue check; src/vr/steamvr_bridge.rs:626–627,667–678 allocates/zeroes two Vecs/read | Reserve both queues before copying. When full, read latest SHM seq next opportunity. Uniquely owned ShmEyeBuffer returns on Drop; at most two free buffers, nonblocking try_lock, no added queue. Fully overwrite reused buffers (69670c3). 2160² RGBA×2=37,324,800 bytes/pair (35.6MiB), 3.36GB/s payload at 90Hz. No discarded-pair copy on full queue; steady-state avoids new alloc/zero-fill. GPU DMA-BUF and driver-direct path unchanged. |
| VR FFmpeg | Consumer originally receives owned Vec; premature recycle would corrupt a partial pipe write | AsRef<[u8]> worker retains pool owner until complete stdin write, failure, stop or restart. Native owner held through existing encode call; synthetic frame overwrites all RGBA incl. alpha. Existing stereo reference/generation gates retained (69670c3; test 594e13f). |
| GUI idle | src/gui/main.rs:407–414 100ms unconditional outside preview; actions.rs:951,1007–1014 clones runtime snapshot | Rune AppSpec.setup Waker is attached to EventSender; completion immediately wakes poll, including results queued before setup. Quiet disconnected fallback 500ms, connected/work-in-progress/UI-timers 100ms, preview 33ms unchanged (991e899). Static disconnected timer rate 10→2Hz, 80% fewer scheduled ticks; discovery/status still polled within 500ms. |
| GUI logs | src/runtime.rs:298,405–417: deep-clone VecDeque<String> of up to 250 logs every status snapshot | Arc<VecDeque<String>> copy-on-write only on actual write; freeze shares old snapshot (991e899). No per-frame deep clone of log strings while unchanged. On a write while GUI retains old Arc, a COW clone still occurs once; this is not full RuntimeState zero-copy. |

中文要点：每包设备名去分配；niri 等锁唯一绝对定时器（无等待时不唤醒）；双眼先取得配对队列 permit 再搬运；SHM RGBA 所有权贯穿编码与 FFmpeg stdin，使用完成才归还，空闲池最多两眼且 try_lock 不阻塞；GUI 后台结果直接唤醒，未连接且无操作时500ms保底，连接与实时预览保持原采样频率；日志共享快照而非每次全拷贝。未修改编码预设、码率、帧率或原 GPU fence/零拷贝。

## Reproducible CPU microbenchmark / 可复现实机微基准

    ./tools/runtime-audit/run-bench.sh

Standalone optimized Rust model of the name normalization, 250-log snapshot, same-size RGBA row split and two-free-buffer ownership pool. Allocation/reallocation counter wraps System allocator; black_box protects input/output. No daemon, HMD or GPU. Run idle for stable timings. Counts are deterministic for these samples; wall time depends on allocator reuse, memory state, clock and other workloads.

Initial A/B/A/B on steve2go, 12 2160² stereo pairs/batch:
- name old 1,000,000 allocations/1,000,000 calls, 17.39 ns/call; new 0, 12.26 ns/call.
- synthetic 250 log strings ≈115–120B each: 251 allocations/clone, 5.8µs/clone.
- fresh pair 16.994 / 17.496 ms vs preallocated direct reuse 3.430 / 3.683 ms, 24 vs 0 allocation/reallocation calls across 12 pairs.

Extended reproducible benchmark incl. bounded owner model (warm pool, 12 pairs/batch):
- name 17.81→14.09ns/call, 1,000,000→0 allocations per million calls.
- deep vs Arc snapshot 6.5→0.013µs/clone, 251,000→0 allocations per 1,000 clones.
- fresh 15.188 / 8.639ms; direct reuse 4.001 / 3.842ms; owned pool 4.050 / 3.673ms. Fresh 24 allocations/12 pairs, reuse and pooled 0 after warmup.

90Hz frame budget 11.11ms. Fresh SHM CPU split can exceed it on this machine; modeled owned pool steady split ~3.7–4.1ms in this measurement. This fixes CPU fallback allocation/backpressure, not the QSV DMA-BUF, Vulkan/NVENC direct GPU path. Pool warmup/lock contention may allocate, by design, but never blocks.

中文：初轮新建双眼内存17.0–17.5ms，复用3.4–3.7ms；扩展基准 fresh 8.6–15.2ms、所有权模型3.7–4.1ms。这是实机微基准，非整机串流 FPS、GPU 编码 P99 或运动到光子延迟，不能直接外推。

## Validation / 验证

Tests ran in isolated git archive baseline plus patches, never dirty checkout. Existing dependencies cached. First sccache could not start in sandbox (EPERM); used empty RUSTC_WRAPPER, no source/test weakening.

    LC_ALL=zh_CN.UTF-8 PICO_REQUIRE_NATIVE_DESKTOP=1 PICO_REQUIRE_OPT_SHADER=1 \
      RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER='' \
      cargo nextest run --locked --offline --lib --bin pico-connect-gui --no-fail-fast

- Initial targeted name/watchdog tests 2/2. New/nearby SHM 6/6 and broader 36: 34 passed, two Unix seqpacket/FD tests denied by sandbox. Re-run those two permitted local sockets: 2/2.
- GUI focused three 3/3 incl. worker wake, idle/active cadence and existing GUI log filter/freeze/copy. First full GUI without Chinese locale triggered existing localized string assertions; fixed test environment, not assertions.
- Full native/optimized flags library+GUI suite: **563 scheduled, 531 initial passes, 32 sandbox EPERM/socket-driven timeout failures, 56 default skips**. Re-ran exactly failed 32 under permitted local test execution with isolated XDG_CONFIG_HOME, XDG_DATA_HOME, XDG_RUNTIME_DIR and no DISPLAY/WAYLAND_DISPLAY. **32/32 passed**. Individually verified 563/563, not claiming initial sandbox attempt green. New regressions all pass.
- Actual FFmpeg CPU tests (libx264/libx265 available) **5/5** including invalid-native-QSV→real FFmpeg stereo fallback with pooled eyes, matching metadata, fresh IDR, rate restart, HEVC startup/EOF/multislice:

    LC_ALL=zh_CN.UTF-8 PICO_REQUIRE_NATIVE_DESKTOP=1 PICO_REQUIRE_OPT_SHADER=1 \
      cargo nextest run --locked --offline --lib --run-ignored only --no-fail-fast \
      -E 'test(invalid_qsv_node_falls_back_to_ffmpeg_with_a_fresh_idr) | test(ffmpeg_rate_changes_restart_with_fresh_idr_and_matching_metadata) | test(ffmpeg_hevc_startup_feedback_preserves_first_pose_and_idr)'

No doctests, separate integration-test binaries, native SteamVR C++ driver, actual NVENC/QSV hardware encode, actual niri compositor pointer-lock, or HMD stereo frame-order/latency tests claimed here. Required native desktop/optimized shader build flags retained. See final bins check note below.

## Remaining prioritized hot paths / 下一轮热点

1. **High: TCP head-of-line latency when socket is backed up.** src/transport/tcp.rs:1937–1956 guards video admission at 32KiB unsent while PCM active; healthy path already event-driven. But 2112–2174 writes whole AU or both stereo AUs as one Buf chain/write-all, so PCM/RPC cannot preempt until bytes queued. A 4MiB IDR at 200Mbps would serialize ~168ms on wire *if such IDR occurs*, theoretical bound not measured write latency. Measure tcp_queue/tcp_write/PCM gaps at constrained receiver. Potential split at complete wire packet boundaries (left eye, pending right eye; priority RPC/PCM between); never interleave a packet. HMD order/reconnect and reference gate require validation. Do not blindly lower queue caps.
2. **High: CPU SHM queue age.** src/vr/session.rs:3263–3264 upstream depth3, shm_encoder.rs:138–139,650–676 worker input depth1 plus FFmpeg pending pipe. Add monotonic capture→admission timestamps and stage percentiles, newest pair admission if required, drop only *unencoded* pairs and retain metadata/IDR. Do not treat queue age as display latency.
3. **Medium: X11/XWayland cursor observer still 66ms polling.** session.rs:2379–2387, desktop/cursor.rs:123–169,174–193: active desktop/no VR/no PC→HMD PCH and DISPLAY/XFixes present; synchronously fetch full cursor image+serial then free, even unchanged. ~15.15 polls/s theoretical only in active desktop. Local x11rb 0.13.2 exposes xfixes_select_cursor_input / XfixesCursorNotify. Nonblocking separate connection/event readiness, initial snapshot and query name only on changes; preserve legacy fallback. Requires isolated Xvfb and actual niri/XWayland. Not implemented yet.
4. **Medium: niri output probe forks every 2s.** runtime.rs:920–950, desktop/backend.rs:68–74, desktop/niri.rs:158–170 run niri msg --json outputs, 30 subprocesses/min when niri primary. Installed niri msg --help supports event-stream; consider persistent output-event stream plus initial snapshot/slow resync. Keep two-snapshot debounce and revision race/empty guards.
5. **Medium: unchanged GUI render.** main.rs:407–415, actions.rs:1007–1010,1055: disconnected now 2Hz but non-log state/Settings still cloned and poll=true; next versioned status updates and visible-page-specific tracking plus poll=false when no UI change; preserve status timer until all producers notify. Validate tray/headless/visible and settings debounce.
6. **Medium: niri relative pointer action allocations** desktop/niri_pch.rs:448,781: Vec push, mem::take consumes capacity each dispatch batch. Reuse second Vec via swap+drain, preserve actions enqueued during nested Wayland roundtrip and button/order semantics. Measure 500–1000Hz pointer.
7. **Low/medium: encoded packet second copy.** vr/shm_encoder.rs:260,394,520 copies borrowed native AU into Bytes then vr/session.rs:3645–3701 builds Dynamic/DynamicExtension packet with further payload copy; KRaw already ownership transfer. Desktop capture.rs:98–108 already directly packages borrowed NVENC AUs. Consider header + owned payload scatter/gather transport representation with same wire bytes, byte budget, USB URB pool, stereo/IDR gate. Encoded copy much smaller than raw RGBA (fixed here).
8. **Low: TCP_INFO 250ms tick per connection** tcp.rs:1978,2017–2079 gives 4 ticks/s. ABR sample freshness and stale/resync logic use it. Consider idle-only slowdown with immediate media/resync sample if measurements show value, do not disable blindly.
9. **Latency telemetry distinction:** session.rs:1813–1831 host total_delay = encode + transport (RTT/2 or USB last write). Not glass-to-glass or motion-to-photon. Capture, queue, decode/display not represented; expand stage metrics, label honestly.

中文优先级：TCP 大包写入期间音频/控制队头阻塞、原始双眼帧队列年龄（不丢编码参考帧）、XFixes 游标事件化、niri 输出 IPC 常驻订阅、GUI 状态 revision/仅变化重绘、Wayland action Vec 复用、动态包少一次复制。以上待实测验证，不声称已经修复。

## Real host measurements / 真实串流测量

Original running process invisible within execution sandbox (only codex and our commands visible), so no actual PICO process CPU wake distribution or motion-to-photon data. Software perf stat for our own child worked. Use actual process from real terminal without launching a second service:

    pgrep -af 'pico-connect-(linux|gui)'
    python3 tools/runtime-audit/sample-proc.py "$PID" --seconds 20
    perf stat -p "$PID" -e task-clock,context-switches,cpu-migrations,page-faults,cycles:u,instructions:u -- sleep 20
    # Optional separate short capture if perf permissions and symbols permit:
    perf record -F 99 -g -p "$PID" -- sleep 20
    perf report --stdio

Read-only sample-proc.py needs no ptrace; reports per-thread CPU, voluntary/involuntary context switches/s, scheduler wait/slices when available, RSS; smoke tested against our sleep child. Compare identical scene/backend/bitrate/resolution and thermal conditions A/B/A, static desktop/scroll/multi-screen/VR90Hz/USB/Wi-Fi each, 1–2min per condition, dropped frames/IDR/audio gaps. Host diagnostics at next intentional launch (do not restart ongoing work):

    RUST_LOG='pico_connect_linux=info,pico_connect_linux::frame_timing=debug' ./target/release/pico-connect-gui

Use existing 256-frame P50/P95/P99 stage stats, tcp_queue/tcp_write/tcp_total, briefly wire_audio/wire_video TRACE in separate runs, and GPU diagnostics per docs/VR_FUSED_NV12.md (PICO_VR_GPU_TIMING=1 where applicable). Tracing itself adds overhead; do not conflate these with motion-to-photon, which needs external high-speed camera/headset instrumentation. No system perf_event_paranoid change or process termination.


## Final build and repeat check / 最终编译及复测

- Native/optimized flags cargo check --locked --offline --bins completed successfully in 1m47s (warnings from existing implementation; no new error). Same eleven changed source files in the tested archive and independent branch were compared byte-for-byte.
- Repeat after bins compile: name 17.74→11.96ns, 1,000,000→0 allocations per million; logs 6.1→0.014µs, 251,000→0 allocations per thousand; fresh rows 14.800/9.802ms, owned pool 3.349/3.473ms, 24→0 allocations over 12 pairs. Absolute timing varies, allocation counts/ownership effect reproduced.
- The current local main checkout remained at 86913b6 with only the pre-existing uncommitted src/desktop/native_qsv.rs change. All delivered implementation and audit tools are on the independent branch.
