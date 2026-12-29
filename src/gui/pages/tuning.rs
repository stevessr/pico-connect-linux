//! Dedicated power-saving vs performance tuning page with measured trade-off annotations.

use pico_connect_linux::media::encoder::{
    CrossGpuDmabufMode, CudaSchedMode, PerformanceTuning, TuningPreset,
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
        "跨 GPU 优先 Ada PTX（低 GPU 功耗与 PCIe 流量），阻塞式 CUDA 调度，保留全部自适应节能限帧。",
        "Prefers Ada PTX on cross-GPU DMA-BUF (lower GPU watts & PCIe), blocking CUDA sync, and all adaptive power caps.",
    ),
    (
        TuningPreset::Balanced,
        "均衡（默认）",
        "Balanced (default)",
        "自动按是否同卡选择转换路径，阻塞式调度 + IO 流并行，兼顾低 CPU 占用、续航与稳定吞吐。",
        "Auto cross-GPU routing with blocking CUDA sync and IO streams: low CPU usage, balanced power, and steady throughput.",
    ),
    (
        TuningPreset::Performance,
        "性能",
        "Performance",
        "跨 GPU 强制 Vulkan 直采（最低 CPU、最高多屏吞吐），关闭自适应降频，开启 Raw Vulkan 异步重叠。",
        "Forces Vulkan DMA-BUF import (lowest CPU, highest multi-display FPS), disables adaptive throttling, enables raw Vulkan async.",
    ),
];

fn apply_tuning(s: &mut Gui, next: PerformanceTuning) {
    s.cfg.tuning = next;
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

    let nvenc_group = group(
        k,
        s.t("NVIDIA 桌面编码", "NVIDIA desktop"),
        None,
        vec![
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
        ],
    );

    let other_group = group(
        k,
        s.t("Intel QSV 与 Vulkan Video", "Intel QSV & Vulkan Video"),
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

    page(
        k,
        s.t("性能与省电调优", "Power & performance tuning"),
        Some(reset),
        vec![
            ("tuning-preset", s.t("调优预设", "Preset"), preset_panel),
            ("tuning-nvenc", s.t("NVIDIA 桌面", "NVIDIA desktop"), nvenc_group),
            ("tuning-adaptive", s.t("自适应节能", "Adaptive power"), adaptive_group),
            ("tuning-other", s.t("QSV 与 Vulkan", "QSV & Vulkan"), other_group),
        ],
    )
}
