//! Dedicated power-saving vs performance tuning page with measured trade-off annotations.

use pico_connect_linux::media::encoder::{
    CrossGpuDmabufMode, CudaSchedMode, NvencQualityMode, PerformanceTuning, TcpBusyPollMode,
    TuningPreset, VplAsyncDepth, VrPerfProfile,
};
use rune::{El, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit};

use crate::state::Gui;
use crate::ui::{EYEBROW, Tone, group, muted, page, pill, row_pad, seg, switch};

const PRESETS: [(TuningPreset, &str, &str, &str, &str); 3] = [
    (
        TuningPreset::PowerSaving,
        "省电",
        "Power saving",
        "跨 GPU 优先 Ada PTX + NVENC P1 极速，关闭 P-Core 绑核 / 实时优先级 / timerfd / TCP 忙轮询，保留全部自适应节能限帧。",
        "Ada PTX cross-GPU + NVENC P1 speed, disables P-core pinning, RT priority, timerfd & TCP busy-poll, keeps adaptive power caps.",
    ),
    (
        TuningPreset::Balanced,
        "均衡（默认）",
        "Balanced (default)",
        "自动选择转换与 NVENC 档位，启用 timerfd、P-Core 绑核、实时优先级、TCP 50µs 自适应忙轮询与 VR Balanced 预设。",
        "Auto routing & NVENC quality with timerfd, P-core pinning, RT priority, adaptive 50us TCP busy-poll & VR Balanced profile.",
    ),
    (
        TuningPreset::Performance,
        "性能",
        "Performance",
        "跨 GPU 强制 Vulkan 直采 + NVENC P1，关闭自适应降频，启用 Raw Vulkan 异步、VR Latency 低延迟与 TCP 100µs 忙轮询。",
        "Vulkan DMA-BUF import + NVENC P1, disables adaptive throttling, enables raw Vulkan async, VR Latency & 100us TCP busy-poll.",
    ),
];

fn apply_tuning(s: &mut Gui, next: PerformanceTuning) {
    let vr_changed = s.cfg.tuning.vr_perf_profile != next.vr_perf_profile;
    s.cfg.tuning = next;
    if !s.demo {
        pico_connect_linux::apply_runtime_tuning(next);
        if let Some(h) = &s.core.handle {
            h.set_live_config(&s.cfg);
        }
        if vr_changed
            && let Err(e) = pico_connect_linux::vr::steamvr_install::write_vr_perf_profile(
                next.vr_perf_profile,
                true,
            )
        {
            let m = format!(
                "{}: {e}",
                s.t("VR 性能预设写入失败", "Could not save VR performance profile")
            );
            s.toast(m, false);
        }
    }
    s.push_config();
}

fn annotated_row(k: &Kit, label: &str, badge: (&str, Tone), note: &str, control: El) -> El {
    row()
        .w_full()
        .flex_wrap()
        .min_h(56.0)
        .px(16.0)
        .py(10.0)
        .gap(12.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .min_w(240.0)
                .gap(4.0)
                .child(
                    row()
                        .gap(8.0)
                        .center_y()
                        .flex_wrap()
                        .child(text(label.to_owned()).font(k.ty.ui_medium).color(k.c.text_strong))
                        .child(pill(k, badge.0, badge.1)),
                )
                .child(
                    text(note.to_owned())
                        .wrap()
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                ),
        )
        .child(control.label(label))
}

fn annotated_block(k: &Kit, label: &str, badge: (&str, Tone), note: &str, control: El) -> El {
    col()
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(8.0)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .flex_wrap()
                .child(text(label.to_owned()).font(k.ty.ui_medium).color(k.c.text_strong))
                .child(pill(k, badge.0, badge.1)),
        )
        .child(
            text(note.to_owned())
                .wrap()
                .font(k.ty.small)
                .color(k.c.text_muted),
        )
        .child(control.label(label))
}

pub fn view(s: &Gui, k: &Kit) -> crate::ui::PageContent {
    let t = s.cfg.tuning;
    let active_preset = t.matched_preset();
    let dirty_running = s
        .service_settings
        .as_ref()
        .is_some_and(|svc| svc.tuning != t);

    let reset = Button::new(s.t("恢复默认", "Reset defaults"))
        .variant(ButtonVariant::Outline)
        .on_press(|s: &mut Gui| apply_tuning(s, PerformanceTuning::balanced()))
        .build(k)
        .key("tuning-reset");

    let tiles = row()
        .w_full()
        .flex_wrap()
        .gap(10.0)
        .children(PRESETS.iter().map(|&(preset, zh, en, desc_zh, desc_en)| {
            let sel = active_preset == Some(preset);
            let title = s.t(zh, en);
            let key = match preset {
                TuningPreset::PowerSaving => "tuning-preset-power",
                TuningPreset::Balanced => "tuning-preset-balanced",
                TuningPreset::Performance => "tuning-preset-perf",
            };
            col()
                .grow(1.0)
                .min_w(190.0)
                .clip_rounded(10.0)
                .gap(6.0)
                .padding(14.0)
                .radius(10.0)
                .border(1.0, if sel { k.c.bg_accent } else { k.c.border_weak })
                .fill(if sel {
                    k.c.bg_accent.alpha(0.12)
                } else {
                    k.c.layer_02
                })
                .hover_fill(if sel {
                    k.c.bg_accent.alpha(0.16)
                } else {
                    k.c.hover
                })
                .label(title)
                .on_press(move |s: &mut Gui| {
                    let next = match preset {
                        TuningPreset::PowerSaving => PerformanceTuning::power_saving(),
                        TuningPreset::Balanced => PerformanceTuning::balanced(),
                        TuningPreset::Performance => PerformanceTuning::performance(),
                    };
                    apply_tuning(s, next);
                })
                .key(key)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(6.0)
                        .child(text(title.to_owned()).font(k.ty.body_medium).color(k.c.text_strong))
                        .child(spacer())
                        .child(if sel {
                            pill(k, s.t("当前", "Active"), Tone::Good)
                        } else {
                            pill(k, s.t("切换", "Apply"), Tone::Idle)
                        }),
                )
                .child(
                    text(s.t(desc_zh, desc_en).to_owned())
                        .wrap()
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                )
        }));

    let preset_note = if dirty_running {
        s.t(
            "检测到与当前运行服务不同的调优项：重新连接桌面流或重启服务后生效。若外部设置了同名 PICO_* 环境变量，将优先于此处开关。",
            "Differs from the running service: takes effect on the next desktop stream or service restart. Matching PICO_* environment variables always take precedence.",
        )
    } else if active_preset.is_none() {
        s.t(
            "当前为自定义组合。修改会在下次启动桌面流或重启服务时生效；同名 PICO_* 环境变量优先级更高。",
            "Using a custom combination. Changes apply on the next desktop stream or service restart; matching PICO_* environment variables override these toggles.",
        )
    } else {
        s.t(
            "可在省电与性能之间自由切换；下方每项开关均附实机参考数据与对应环境变量。修改将在下次开启桌面流或重启服务时生效。",
            "Choose between power saving and performance; each control below lists measured trade-offs and its env override. Changes apply on the next desktop stream or restart.",
        )
    };

    let preset_panel = col()
        .w_full()
        .gap(8.0)
        .child(
            text(s.t("调优预设", "Preset").to_uppercase())
                .font(EYEBROW)
                .color(k.c.text_faint)
                .px(4.0),
        )
        .child(tiles)
        .child(row_pad(muted(k, preset_note)));

    let sched_opts = [
        s.t("阻塞", "Blocking"),
        s.t("自动", "Auto"),
        s.t("自旋", "Spin"),
        s.t("让出", "Yield"),
    ];
    let sched_idx = match t.cuda_sched {
        CudaSchedMode::Blocking => 0,
        CudaSchedMode::Auto => 1,
        CudaSchedMode::Spin => 2,
        CudaSchedMode::Yield => 3,
    };
    let sched_ctrl = seg(k, &sched_opts, Some(sched_idx), |s, i| {
        let mut next = s.cfg.tuning;
        next.cuda_sched = match i {
            0 => CudaSchedMode::Blocking,
            1 => CudaSchedMode::Auto,
            2 => CudaSchedMode::Spin,
            _ => CudaSchedMode::Yield,
        };
        apply_tuning(s, next);
    })
    .key("tuning-cuda-sched");

    let dmabuf_opts = [
        s.t("自动", "Auto"),
        "Ada PTX",
        "Vulkan",
    ];
    let dmabuf_idx = match t.cross_gpu_dmabuf {
        CrossGpuDmabufMode::Auto => 0,
        CrossGpuDmabufMode::AdaPtx => 1,
        CrossGpuDmabufMode::Vulkan => 2,
    };
    let dmabuf_ctrl = seg(k, &dmabuf_opts, Some(dmabuf_idx), |s, i| {
        let mut next = s.cfg.tuning;
        next.cross_gpu_dmabuf = match i {
            0 => CrossGpuDmabufMode::Auto,
            1 => CrossGpuDmabufMode::AdaPtx,
            _ => CrossGpuDmabufMode::Vulkan,
        };
        apply_tuning(s, next);
    })
    .key("tuning-cross-gpu-dmabuf");

    let quality_opts = [
        s.t("自动", "Auto"),
        s.t("速度 P1", "Speed P1"),
        s.t("画质 P2+AQ", "Quality P2+AQ"),
    ];
    let quality_idx = match t.nvenc_quality {
        NvencQualityMode::Auto => 0,
        NvencQualityMode::Speed => 1,
        NvencQualityMode::Quality => 2,
    };
    let quality_ctrl = seg(k, &quality_opts, Some(quality_idx), |s, i| {
        let mut next = s.cfg.tuning;
        next.nvenc_quality = match i {
            0 => NvencQualityMode::Auto,
            1 => NvencQualityMode::Speed,
            _ => NvencQualityMode::Quality,
        };
        apply_tuning(s, next);
    })
    .key("tuning-nvenc-quality");

    let nvenc_group = group(
        k,
        s.t("NVIDIA 桌面编码", "NVIDIA desktop"),
        None,
        vec![
            annotated_block(
                k,
                s.t("NVENC 编码档位与 AQ", "NVENC preset & AQ"),
                (s.t("省电 ↔ 画质", "Power ↔ Quality"), Tone::Idle),
                s.t(
                    "自动模式在单屏 ≤60 Hz 且 ≤2560×1600 时启用 P2 + 四分之一分辨率二遍编码 + Spatial/Temporal AQ，高帧率/多屏/4K 切回 P1。强制速度可降低单帧耗时与功耗，强制画质提升静态文字锐度但编码耗时更高。（PICO_DESKTOP_NVENC_PRESET / AQ / MULTIPASS）",
                    "Auto uses P2 + quarter-res 2-pass + Spatial/Temporal AQ for single <=60 Hz <=2560x1600 displays and P1 otherwise. Speed minimizes latency & watts; Quality sharpens text at higher encode time. (PICO_DESKTOP_NVENC_PRESET / AQ / MULTIPASS)",
                ),
                quality_ctrl,
            ),
            annotated_row(
                k,
                s.t("渐进解码刷新 (GDR)", "Gradual decoder refresh (GDR)"),
                (s.t("低延迟 / 平滑", "Low jitter"), Tone::Good),
                s.t(
                    "用滚动帧内刷新替代周期性大体积完整 IDR 帧，显著平滑 Wi-Fi/USB 尾延迟尖峰。适用 NVENC、Raw Vulkan Video 与 Intel oneVPL；关闭后恢复周期性 IDR 便于排障。（PICO_INTRA_REFRESH）",
                    "Replaces periodic large IDR spikes with rolling intra-refresh cycles for smoother Wi-Fi/USB tail latency. Applies to NVENC, Raw Vulkan Video, and Intel oneVPL. (PICO_INTRA_REFRESH)",
                ),
                switch(k, t.intra_refresh, |s| {
                    let mut next = s.cfg.tuning;
                    next.intra_refresh = !next.intra_refresh;
                    apply_tuning(s, next);
                })
                .key("tuning-intra-refresh"),
            ),
            annotated_block(
                k,
                s.t("CUDA 上下文调度策略", "CUDA context scheduling"),
                (s.t("省电 / 低 CPU", "Power / low CPU"), Tone::Good),
                s.t(
                    "阻塞（推荐）通过休眠替代空转轮询。RTX 4070m 三屏实测用户态 CPU 从 3.91s 降至 0.74s（-81%），多屏延迟更稳；自动/自旋仅在单屏极限 800–1000 FPS 合成负载快约 4–8%；让出模式系统开销更高。不影响 SteamVR。（PICO_DESKTOP_CUDA_SCHED）",
                    "Blocking (recommended) sleeps instead of spinning. On RTX 4070m 3-display streaming it cut user CPU 3.91s → 0.74s (-81%) and lowered tail latency; Auto/Spin are ~4–8% faster only in 800–1000 FPS synthetic single-stream loops; Yield adds kernel overhead. VR is unaffected. (PICO_DESKTOP_CUDA_SCHED)",
                ),
                sched_ctrl,
            ),
            annotated_row(
                k,
                s.t("NVENC IO CUDA Stream 并行绑定", "NVENC IO CUDA streams"),
                (s.t("性能", "Performance"), Tone::Busy),
                s.t(
                    "调用 nvEncSetIOCudaStreams 将桌面时间线流绑定到非阻塞 CUDA 流。RTX 4070m 实测时间线基准 +7%–13%、三屏基准约 +12%（271.9 → 304.1 FPS）。VR 立体仍需环境变量显式开启。（PICO_NVENC_IO_STREAMS）",
                    "Binds nvEncSetIOCudaStreams to the non-blocking timeline stream. Measured +7–13% on timeline zero-wait and ~+12% on 3-display streaming (271.9 → 304.1 FPS). Stereo VR stays opt-in. (PICO_NVENC_IO_STREAMS)",
                ),
                switch(k, t.nvenc_io_streams, |s| {
                    let mut next = s.cfg.tuning;
                    next.nvenc_io_streams = !next.nvenc_io_streams;
                    apply_tuning(s, next);
                })
                .key("tuning-io-streams"),
            ),
            annotated_block(
                k,
                s.t("跨 GPU 线性 DMA-BUF 转换路径", "Cross-GPU linear DMA-BUF path"),
                (s.t("省电 ↔ 性能", "Power ↔ Perf"), Tone::Idle),
                s.t(
                    "双显卡（如 Intel 合成 + NVIDIA 编码）权衡：Ada PTX GPU 功耗更低（~21–26W）且 PCIe 流量更小（RX ~4.3 / TX ~0.5 GB/s），但 CPU 需 memcpy（~45–56% 单核）；Vulkan CPU 最低（~26–29%）、多屏吞吐略高，但 GPU 功耗升至 ~28–32W 且 PCIe 流量放大（RX ~4.8–7.0 / TX ~1.2–1.9 GB/s）。自动模式在跨 GPU 时选 Ada PTX，同 GPU 直走 Vulkan。（PICO_NVENC_ADA_DMABUF）",
                    "Hybrid GPU trade-off (e.g. Intel display + NVIDIA encode): Ada PTX uses less GPU power (~21–26W) & PCIe (RX ~4.3 / TX ~0.5 GB/s) but needs CPU memcpy (~45–56% of 1 core); Vulkan cuts CPU to ~26–29% with slightly higher FPS, at ~28–32W GPU & higher PCIe (RX ~4.8–7.0 / TX ~1.2–1.9 GB/s). Auto picks Ada PTX cross-GPU and Vulkan same-GPU. (PICO_NVENC_ADA_DMABUF)",
                ),
                dmabuf_ctrl,
            ),
            annotated_row(
                k,
                s.t("Vulkan ↔ CUDA 时间线信号量同步", "Vulkan ↔ CUDA timeline sync"),
                (s.t("性能", "Performance"), Tone::Busy),
                s.t(
                    "在 GPU 侧完成转换与 NVENC 交接，消除每帧 CPU fence 等待；关闭后退回 fence 同步用于排障。（PICO_DESKTOP_NVENC_TIMELINE）",
                    "Hands off converted frames on the GPU without per-frame CPU fence stalls; disable only for troubleshooting. (PICO_DESKTOP_NVENC_TIMELINE)",
                ),
                switch(k, t.nvenc_timeline_sync, |s| {
                    let mut next = s.cfg.tuning;
                    next.nvenc_timeline_sync = !next.nvenc_timeline_sync;
                    apply_tuning(s, next);
                })
                .key("tuning-timeline-sync"),
            ),
            annotated_row(
                k,
                s.t("FP16 桌面色彩转换着色器", "FP16 desktop color shader"),
                (s.t("性能 + 省电", "Perf + power"), Tone::Good),
                s.t(
                    "使用半精度浮点执行 RGB→NV12/P010 计算着色器。RTX 4070m 实测 NV12 快 1.96×（1.92ms → 0.98ms）、P010 快 1.20×（1.02ms → 0.85ms），关闭后退回 FP32。（PICO_DESKTOP_FP16_SHADER）",
                    "Runs RGB→NV12/P010 compute conversion in FP16 when supported. Measured 1.96× faster on NV12 (1.92 → 0.98 ms) and 1.20× on P010 (1.02 → 0.85 ms). Disable for FP32 fallback. (PICO_DESKTOP_FP16_SHADER)",
                ),
                switch(k, t.desktop_fp16_shader, |s| {
                    let mut next = s.cfg.tuning;
                    next.desktop_fp16_shader = !next.desktop_fp16_shader;
                    apply_tuning(s, next);
                })
                .key("tuning-fp16-shader"),
            ),
        ],
    );

    let adaptive_group = group(
        k,
        s.t("自适应节能与帧率调度", "Adaptive power & pacing"),
        None,
        vec![
            annotated_row(
                k,
                s.t("GPU 负载自适应限帧", "GPU load adaptive FPS cap"),
                (s.t("省电", "Power saving"), Tone::Good),
                s.t(
                    "通过 NVML 以 1 Hz 采样利用率与功耗，持续高压时自动下调桌面帧率上限（最低 30 FPS）并在 VR 会话中预留算力；关闭后保持目标帧率不降频。（PICO_DESKTOP_GPU_ADAPTIVE）",
                    "Samples NVML utilization at 1 Hz and lowers the desktop FPS cap under sustained pressure (floor 30 FPS), reserving headroom during VR sessions. Disable to keep target FPS fixed. (PICO_DESKTOP_GPU_ADAPTIVE)",
                ),
                switch(k, t.desktop_gpu_adaptive, |s| {
                    let mut next = s.cfg.tuning;
                    next.desktop_gpu_adaptive = !next.desktop_gpu_adaptive;
                    apply_tuning(s, next);
                })
                .key("tuning-gpu-adaptive"),
            ),
            annotated_row(
                k,
                s.t("动态刷新率调节", "Dynamic refresh governor"),
                (s.t("省电", "Power saving"), Tone::Good),
                s.t(
                    "根据网络拥塞与 GPU 压力动态调整采集和编码刷新率以降低无效功耗与排队延迟；关闭后锁定当前显示器目标帧率。（PICO_DESKTOP_DYNAMIC_REFRESH）",
                    "Adjusts capture/encode refresh rate dynamically with network feedback and GPU pressure to save power and avoid queue buildup. Disable to lock the target rate. (PICO_DESKTOP_DYNAMIC_REFRESH)",
                ),
                switch(k, t.desktop_dynamic_refresh, |s| {
                    let mut next = s.cfg.tuning;
                    next.desktop_dynamic_refresh = !next.desktop_dynamic_refresh;
                    apply_tuning(s, next);
                })
                .key("tuning-dynamic-refresh"),
            ),
            annotated_row(
                k,
                s.t("优先使用新一代 Wayland 采集", "Prefer Wayland ext capture"),
                (s.t("重连生效", "Reconnect"), Tone::Idle),
                s.t(
                    "开启：优先 ext-image-copy-capture，失败自动回退 wlr-screencopy v3。关闭：仅使用旧协议。仅影响原生屏幕采集，测速时请关闭脏区域增量采集。PICO_EXT_CAPTURE=0 强制旧协议。",
                    "Prefer ext-image-copy-capture with automatic wlr-screencopy v3 fallback. Off selects legacy only. Native screencopy only. Disable damage tracking for continuous tests. PICO_EXT_CAPTURE=0 forces legacy.",
                ),
                switch(k, t.desktop_ext_capture, |s| {
                    let mut next = s.cfg.tuning;
                    next.desktop_ext_capture = !next.desktop_ext_capture;
                    apply_tuning(s, next);
                })
                .key("tuning-ext-capture"),
            ),
            annotated_row(
                k,
                s.t("脏区域增量采集", "Damage-based capture"),
                (s.t("省电", "Power saving"), Tone::Good),
                s.t(
                    "静止桌面等待合成器 damage 事件而非满帧率轮询拷贝，大幅降低待机功耗与 GPU/带宽占用；关闭后按目标帧率连续采集（适合测速或异常排查）。（PICO_DESKTOP_DAMAGE）",
                    "Waits for compositor damage events on static screens instead of polling copies at full FPS, cutting idle power & GPU bandwidth. Disable for continuous capture. (PICO_DESKTOP_DAMAGE)",
                ),
                switch(k, t.desktop_damage_tracking, |s| {
                    let mut next = s.cfg.tuning;
                    next.desktop_damage_tracking = !next.desktop_damage_tracking;
                    apply_tuning(s, next);
                })
                .key("tuning-damage-tracking"),
            ),
            annotated_row(
                k,
                s.t("局部刷新缓冲区", "Partial buffer updates"),
                (s.t("重连生效", "Reconnect"), Tone::Idle),
                s.t(
                    "启用增量采集后，按变化区域修补 ext 缓冲区，并在支持的 GPU 路径局部转换。若出现残影，关闭以逐帧完整刷新。PICO_DESKTOP_PARTIAL_DAMAGE",
                    "With damage tracking, repair changed regions on ext and convert only dirty regions on supported GPUs. Disable if you see stale pixels. PICO_DESKTOP_PARTIAL_DAMAGE",
                ),
                switch(k, t.desktop_partial_damage, |s| {
                    let mut next = s.cfg.tuning;
                    next.desktop_partial_damage = !next.desktop_partial_damage;
                    apply_tuning(s, next);
                })
                .key("tuning-partial-damage"),
            ),
            annotated_row(
                k,
                s.t("timerfd 精准帧定时", "Precise timerfd pacing"),
                (s.t("低抖动", "Low jitter"), Tone::Good),
                s.t(
                    "使用单次阻塞 timerfd 替代 thread::sleep。实机测量唤醒误差中位数：250µs 档 53→4.5µs、1ms 档 58→8.0µs、165Hz (6.06ms) 档 64→15µs（CPU 增幅约 +0.02%–0.55%）。省电预设关闭以减少系统调用。（PICO_DESKTOP_PRECISE_WAIT）",
                    "Uses one-shot blocking timerfd instead of thread::sleep. Measured p50 wake error: 53→4.5us @ 250us, 58→8.0us @ 1ms, 64→15us @ 165Hz (6.06ms) for ~+0.02–0.55% CPU. Off in Power saving. (PICO_DESKTOP_PRECISE_WAIT)",
                ),
                switch(k, t.precise_frame_wait, |s| {
                    let mut next = s.cfg.tuning;
                    next.precise_frame_wait = !next.precise_frame_wait;
                    apply_tuning(s, next);
                })
                .key("tuning-precise-wait"),
            ),
        ],
    );

    let vpl_depth_opts = [
        s.t("1 帧低延迟", "Depth 1 (low lat)"),
        s.t("2 帧重叠", "Depth 2 (overlap)"),
    ];
    let vpl_depth_idx = match t.vpl_async_depth {
        VplAsyncDepth::One => 0,
        VplAsyncDepth::Two => 1,
    };
    let vpl_depth_ctrl = seg(k, &vpl_depth_opts, Some(vpl_depth_idx), |s, i| {
        let mut next = s.cfg.tuning;
        next.vpl_async_depth = if i == 0 {
            VplAsyncDepth::One
        } else {
            VplAsyncDepth::Two
        };
        apply_tuning(s, next);
    })
    .key("tuning-vpl-depth");

    let other_group = group(
        k,
        s.t("Intel QSV / VPL / VA-API 与 Vulkan", "Intel QSV / VPL / VA-API & Vulkan"),
        None,
        vec![
            annotated_row(
                k,
                s.t("Intel QSV 双线程并行流水线", "Intel QSV overlapped pipeline"),
                (s.t("均衡 / 性能", "Balanced / perf"), Tone::Busy),
                s.t(
                    "将 VA VPP 与 QSV 编码拆到双线程重叠执行，1080p/1440p/4K 吞吐提升 +15%–31%。但极小/竖屏旋转画面（如 rot90 900×1440）线程交接反而略慢（726 vs 824 FPS），需要时可关闭退回串行。（PICO_QSV_PIPELINE）",
                    "Overlaps VA VPP and QSV encode on two threads (+15–31% at 1080p/1440p/4K). On tiny rotated streams (e.g. rot90 900×1440), sync can be faster (824 vs 726 FPS) without handoff overhead. (PICO_QSV_PIPELINE)",
                ),
                switch(k, t.qsv_pipeline, |s| {
                    let mut next = s.cfg.tuning;
                    next.qsv_pipeline = !next.qsv_pipeline;
                    apply_tuning(s, next);
                })
                .key("tuning-qsv-pipeline"),
            ),
            annotated_row(
                k,
                s.t("Intel 平铺 DMA-BUF 采集", "Intel tiled DMA-BUF capture"),
                (s.t("省电 / 带宽", "Power / bandwidth"), Tone::Good),
                s.t(
                    "同 GPU 采集时优先使用 Y-tiled / Tile4 压缩布局降低显存带宽与功耗；跨 GPU 场景自动退回线性 PRIME。若遇到合成器拒绝平铺修饰符可关闭。（PICO_QSV_TILED）",
                    "Prefers Y-tiled / Tile4 modifiers for same-GPU Intel capture to save memory bandwidth & power; cross-GPU automatically falls back to linear PRIME. (PICO_QSV_TILED)",
                ),
                switch(k, t.intel_tiled_dmabuf, |s| {
                    let mut next = s.cfg.tuning;
                    next.intel_tiled_dmabuf = !next.intel_tiled_dmabuf;
                    apply_tuning(s, next);
                })
                .key("tuning-intel-tiled"),
            ),
            annotated_block(
                k,
                s.t("Intel oneVPL 异步队列深度", "Intel oneVPL async depth"),
                (s.t("延迟 ↔ 吞吐", "Latency ↔ FPS"), Tone::Idle),
                s.t(
                    "深度 1 可最小化单帧排队延迟，深度 2 允许两帧在 GPU 流水线上并行提交以提高多屏吞吐。（PICO_VPL_ASYNC_DEPTH）",
                    "Depth 1 minimizes single-frame queueing latency; depth 2 overlaps two frames in flight for higher sustained throughput. (PICO_VPL_ASYNC_DEPTH)",
                ),
                vpl_depth_ctrl,
            ),
            annotated_row(
                k,
                s.t("Intel VA-API 低功耗编码 (VDENC)", "Intel VA-API low-power (VDENC)"),
                (s.t("省电 ↔ 兼容性", "Power ↔ Compat"), Tone::Idle),
                s.t(
                    "启用 Intel 固定功能 VDENC 低功耗编码入口（默认开启，不可用时自动回退标准入口）。本机实测部分格式标准入口吞吐更高（如 H.264 223 vs 198、HEVC 8-bit 295 vs 254 FPS），可按需切换。（PICO_VAAPI_LOW_POWER）",
                    "Uses Intel fixed-function VDENC low-power VA entrypoint (auto-falls back when unsupported). Standard entrypoint tested faster on some formats here (H.264 223 vs 198, HEVC 8-bit 295 vs 254 FPS). (PICO_VAAPI_LOW_POWER)",
                ),
                switch(k, t.vaapi_low_power, |s| {
                    let mut next = s.cfg.tuning;
                    next.vaapi_low_power = !next.vaapi_low_power;
                    apply_tuning(s, next);
                })
                .key("tuning-vaapi-low-power"),
            ),
            annotated_row(
                k,
                s.t("Raw Vulkan Video 异步双缓冲", "Raw Vulkan Video async overlap"),
                (s.t("性能", "Performance"), Tone::Busy),
                s.t(
                    "在直连 VK_KHR_video_encode 后端上启用 1 帧 Compute∥Encode 重叠。RTX 4070m 实测 H.264 427→497 FPS（+16.3%）、HEVC 8-bit 477→540（+13.2%）、10-bit 464→537（+15.8%）；默认关闭以保持最低单帧延迟。（PICO_VKRAW_ASYNC）",
                    "Enables 1-frame Compute∥Encode double-buffering on raw VK_KHR_video_encode. Measured on RTX 4070m: H.264 427→497 (+16.3%), HEVC 8-bit 477→540 (+13.2%), 10-bit 464→537 (+15.8%). Off by default for lowest single-frame latency. (PICO_VKRAW_ASYNC)",
                ),
                switch(k, t.vkraw_async, |s| {
                    let mut next = s.cfg.tuning;
                    next.vkraw_async = !next.vkraw_async;
                    apply_tuning(s, next);
                })
                .key("tuning-vkraw-async"),
            ),
        ],
    );

    let vr_opts = [
        s.t("兼容 Legacy", "Legacy"),
        s.t("均衡 Balanced", "Balanced"),
        s.t("低延迟 Latency", "Latency"),
    ];
    let vr_idx = match t.vr_perf_profile {
        VrPerfProfile::Legacy => 0,
        VrPerfProfile::Balanced => 1,
        VrPerfProfile::Latency => 2,
    };
    let vr_ctrl = seg(k, &vr_opts, Some(vr_idx), |s, i| {
        let mut next = s.cfg.tuning;
        next.vr_perf_profile = match i {
            0 => VrPerfProfile::Legacy,
            1 => VrPerfProfile::Balanced,
            _ => VrPerfProfile::Latency,
        };
        apply_tuning(s, next);
    })
    .key("tuning-vr-profile");

    let vr_group = group(
        k,
        s.t("SteamVR 驱动性能预设", "SteamVR driver profile"),
        None,
        vec![annotated_block(
            k,
            s.t("VR 编码与采样管线预设", "VR encode & capture profile"),
            (s.t("需重启 SteamVR", "Restart SteamVR"), Tone::Idle),
            s.t(
                "写入 ~/.local/share/pico-connect-linux/vr-perf-profile（手动添加自定义项时不会被自动启动覆盖，仅在页面切换时重写）。Balanced 开启 fused/async/LUT/特化自动调优；Latency 额外开启 nonblocking 编码与 deferred 采集以降低运动到光子延迟。（PICO_VR_PERF_PROFILE）",
                "Writes vr-perf-profile for driver_pico_linux.so (auto-start preserves custom edits; switching here overwrites). Balanced enables fused/async/LUT/autotune; Latency adds nonblocking encode & deferred capture. Restart SteamVR to apply. (PICO_VR_PERF_PROFILE)",
            ),
            vr_ctrl,
        )],
    );

    let busy_opts = [
        s.t("关闭 0µs", "Off 0us"),
        s.t("均衡 50µs", "Balanced 50us"),
        s.t("激进 100µs", "Aggressive 100us"),
    ];
    let busy_idx = match t.tcp_busy_poll {
        TcpBusyPollMode::Off => 0,
        TcpBusyPollMode::Balanced => 1,
        TcpBusyPollMode::Aggressive => 2,
    };
    let busy_ctrl = seg(k, &busy_opts, Some(busy_idx), |s, i| {
        let mut next = s.cfg.tuning;
        next.tcp_busy_poll = match i {
            0 => TcpBusyPollMode::Off,
            1 => TcpBusyPollMode::Balanced,
            _ => TcpBusyPollMode::Aggressive,
        };
        apply_tuning(s, next);
    })
    .key("tuning-tcp-busy-poll");

    let system_group = group(
        k,
        s.t("CPU 调度与网络传输", "CPU scheduling & transport"),
        None,
        vec![
            annotated_row(
                k,
                s.t("混合架构 P-Core 绑核", "Hybrid P-core pinning"),
                (s.t("低尾延迟", "Low tail lat"), Tone::Good),
                s.t(
                    "在大小核 CPU（如 Alder Lake-HX）上将采集、编码与 reader 线程绑定至性能核，避免调度到能效核引发尾延迟尖峰。省电预设关闭。（PICO_PIN_PCORES）",
                    "Pins capture, encode & reader threads to P-cores on hybrid CPUs (e.g. Alder Lake-HX) to prevent E-core tail-latency spikes. Off in Power saving. (PICO_PIN_PCORES)",
                ),
                switch(k, t.pin_pcores, |s| {
                    let mut next = s.cfg.tuning;
                    next.pin_pcores = !next.pin_pcores;
                    apply_tuning(s, next);
                })
                .key("tuning-pin-pcores"),
            ),
            annotated_row(
                k,
                s.t("媒体线程实时优先级", "Media thread RT priority"),
                (s.t("低抖动", "Low jitter"), Tone::Good),
                s.t(
                    "为媒体工作线程尽最大努力尝试 SCHED_RR 10（无权限时回退 nice -5）。省电预设关闭以让后台任务更平滑抢占。（PICO_RT_PRIORITY）",
                    "Best-effort SCHED_RR 10 (falling back to nice -5 without CAP_SYS_NICE) for media worker threads. Off in Power saving. (PICO_RT_PRIORITY)",
                ),
                switch(k, t.rt_priority, |s| {
                    let mut next = s.cfg.tuning;
                    next.rt_priority = !next.rt_priority;
                    apply_tuning(s, next);
                })
                .key("tuning-rt-priority"),
            ),
            annotated_block(
                k,
                s.t("TCP SO_BUSY_POLL 接收轮询", "TCP SO_BUSY_POLL"),
                (s.t("延迟 ↔ CPU", "Latency ↔ CPU"), Tone::Idle),
                s.t(
                    "在活跃媒体传输期间短暂忙轮询以降低头显位姿与控制包接收抖动（空闲 2 秒后自动降为 0µs）；新连接生效。（PICO_TCP_BUSY_POLL_US）",
                    "Briefly busy-polls active TCP media sockets to trim pose/input receive jitter (drops to 0us after 2s idle). Applies to new/active transitions. (PICO_TCP_BUSY_POLL_US)",
                ),
                busy_ctrl,
            ),
            annotated_row(
                k,
                s.t("桌面单帧低缓冲队列", "Desktop low-buffer queue"),
                (s.t("低延迟", "Low latency"), Tone::Good),
                s.t(
                    "启用后桌面发送队列严格限制单帧缓冲以压低端到端延迟；在极度拥塞的高抖动无线网络下可尝试关闭以换取更少丢帧。（PICO_DESKTOP_LOW_BUFFER）",
                    "Keeps desktop transmit queueing to a single frame for minimal latency. Disable only on heavily congested Wi-Fi links to trade latency for smoothness. (PICO_DESKTOP_LOW_BUFFER)",
                ),
                switch(k, t.desktop_low_buffer, |s| {
                    let mut next = s.cfg.tuning;
                    next.desktop_low_buffer = !next.desktop_low_buffer;
                    apply_tuning(s, next);
                })
                .key("tuning-low-buffer"),
            ),
        ],
    );

    page(
        k,
        s.t("性能与省电调优", "Power & performance tuning"),
        Some(reset),
        vec![
            ("tuning-preset", s.t("调优预设", "Preset"), preset_panel),
            ("tuning-nvenc", s.t("NVIDIA 桌面", "NVIDIA desktop"), nvenc_group),
            ("tuning-adaptive", s.t("自适应节能", "Adaptive power"), adaptive_group),
            ("tuning-other", s.t("QSV 与 Vulkan", "QSV & Vulkan"), other_group),
            ("tuning-vr", s.t("SteamVR", "SteamVR"), vr_group),
            ("tuning-system", s.t("系统与网络", "System & network"), system_group),
        ],
    )
}
