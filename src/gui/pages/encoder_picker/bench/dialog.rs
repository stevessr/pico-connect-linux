use pico_connect_linux::desktop::benchmark::{Missing, Report};

use super::matrix::{COL_FMT_MIN, COL_HW, build_columns, build_matrix, h_divider, job_label};
use super::super::{
    Button, ButtonVariant, Dialog, El, Format, Gui, Kit, ScrollSpec, close, col, current,
    format_name, row, spacer, text, ui,
};
use super::{Job, is_svt_hevc, start, streaming};

fn table_header(s: &Gui, k: &Kit, columns: &[Format]) -> El {
    let hdr = |label: String| text(label).font(ui::EYEBROW).color(k.c.text_muted);
    let mut line = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .px(12.0)
        .py(8.0)
        .fill(k.c.layer_02)
        .child(hdr(s.t("编码硬件 / 管线", "Hardware / Pipeline").to_owned()).w(COL_HW));
    for &col_fmt in columns {
        line = line.child(
            row()
                .grow(1.0)
                .min_w(COL_FMT_MIN)
                .justify_center()
                .child(hdr(format_name(col_fmt).to_owned())),
        );
    }
    line.key("bench-header")
}

fn section_row(k: &Kit, title: &str) -> El {
    row()
        .w_full()
        .center_y()
        .px(12.0)
        .py(5.0)
        .fill(k.c.layer_02)
        .child(
            text(title.to_uppercase())
                .font(ui::EYEBROW)
                .color(k.c.text_muted)
                .shrink()
                .min_w(0.0)
                .wrap(),
        )
}

fn matrix_cell(s: &Gui, k: &Kit, cell: Option<Job>, key: Option<String>) -> El {
    let centered = |child: El| {
        row()
            .grow(1.0)
            .min_w(COL_FMT_MIN)
            .justify_center()
            .center_y()
            .px(4.0)
            .py(2.0)
            .child(child)
    };
    let Some(job) = cell else {
        return centered(text("—").font(k.ty.ui).color(k.c.text_faint));
    };
    let key = key.unwrap_or_default();
    let b = &s.encoder_picker.bench;
    let found = b.results.iter().find(|(old, _)| *old == job);
    let running = b.current.as_ref() == Some(&job);
    let queued = b.queue.contains(&job);
    if running {
        return centered(
            text(s.t("测速中…", "Running…"))
                .font(k.ty.ui_medium)
                .color(k.c.bg_accent),
        );
    }
    if queued {
        let cancel_job = job.clone();
        return centered(
            col()
                .gap(3.0)
                .child(
                    row().w_full().justify_center().child(
                        text(s.t("等待中", "Queued"))
                            .font(ui::EYEBROW)
                            .color(k.c.text_muted),
                    ),
                )
                .child(
                    row().w_full().justify_center().child(
                        Button::new(s.t("取消", "Cancel"))
                            .variant(ButtonVariant::Outline)
                            .on_press(move |s: &mut Gui| {
                                s.encoder_picker.bench.cancel_queued(&cancel_job);
                            })
                            .build(k)
                            .key(key),
                    ),
                ),
        );
    }
    let disabled = b.busy() || s.demo || streaming(&s.st);
    let Some((_, report_opt)) = found else {
        let run_job = job.clone();
        return centered(
            Button::new(s.t("测速", "Run"))
                .variant(ButtonVariant::Outline)
                .disabled(disabled)
                .on_press(move |s: &mut Gui| {
                    if is_svt_hevc(&run_job) {
                        s.encoder_picker.bench.pending_svt_confirm = Some(run_job.clone());
                    } else {
                        start(s, vec![run_job.clone()]);
                    }
                })
                .build(k)
                .key(key),
        );
    };
    let (metric, metric_color, has_samples) = match report_opt {
        Some(report) => {
            let (n, fps) = report.rates();
            let has_samples = !report.samples.is_empty();
            if n == 0 {
                (
                    s.t("无样本", "No data").to_owned(),
                    k.c.text_muted,
                    has_samples,
                )
            } else if report.samples.len() > 1 {
                (
                    format!("{fps:.1} FPS · {n}/{}", report.samples.len()),
                    k.c.text_accent,
                    has_samples,
                )
            } else {
                (format!("{fps:.1} FPS"), k.c.text_accent, has_samples)
            }
        }
        None => (s.t("失败/超时", "Failed").to_owned(), k.c.danger.icon, false),
    };
    let rerun_job = job.clone();
    let metric_text = text(metric)
        .font(k.ty.ui_medium.features("'tnum' 1"))
        .color(metric_color);
    let metric_line = if has_samples && let Some(report) = report_opt {
        let badge = row()
            .size(14.0, 14.0)
            .radius(7.0)
            .center()
            .border(1.0, k.c.border_strong)
            .hover_fill(k.c.hover)
            .child(text("?").font(k.ty.text_xsmall_medium).color(k.c.text_muted));
        apply_tooltip(
            row()
                .center_y()
                .gap(4.0)
                .child(metric_text)
                .child(badge),
            detail_tooltip_rows(s, &job, report),
        )
        .key(format!("{key}-info"))
    } else {
        metric_text
    };
    let rerun_btn = Button::new(s.t("重测", "Run"))
        .variant(ButtonVariant::Outline)
        .disabled(disabled)
        .on_press(move |s: &mut Gui| {
            if is_svt_hevc(&rerun_job) {
                s.encoder_picker.bench.pending_svt_confirm = Some(rerun_job.clone());
            } else {
                start(s, vec![rerun_job.clone()]);
            }
        })
        .build(k)
        .key(key);
    centered(
        col()
            .gap(4.0)
            .child(row().w_full().justify_center().child(metric_line))
            .child(row().w_full().justify_center().child(rerun_btn)),
    )
}

pub(super) fn detail_tooltip_rows(s: &Gui, job: &Job, report: &Report) -> Vec<String> {
    let (n, fps) = report.rates();
    let header_metric = if n == 0 {
        s.t("无有效样本", "No samples").to_owned()
    } else {
        format!("Σ {fps:.1} FPS · {n}/{}", report.samples.len())
    };
    let mut rows = vec![format!(
        "{} · {} — {header_metric}",
        job_label(s, job),
        format_name(job.format)
    )];
    for sample in &report.samples {
        let rate = match sample.frames {
            Ok(frames) => format!(
                "{:.1} FPS · {} {}",
                frames as f64 / report.seconds,
                frames,
                s.t("帧", "frames")
            ),
            Err(Missing::Route) => s.t("路由或尺寸不可用", "Invalid route or size").to_owned(),
            Err(Missing::NotShared) => s.t("未共享", "Not shared").to_owned(),
            Err(Missing::Stopped) => s.t("采集或编码中断", "Capture/encoder stopped").to_owned(),
            Err(Missing::NoFrames) => s.t("未收到完整帧", "No complete frames").to_owned(),
        };
        rows.push(format!(
            "{} ({}×{} @ {}) · {} · {rate}",
            sample.output,
            sample.size.0,
            sample.size.1,
            sample.target,
            sample.route.trim()
        ));
    }
    rows
}

fn apply_tooltip(mut el: El, rows: Vec<String>) -> El {
    let mut iter = rows.into_iter();
    if let Some(first) = iter.next() {
        el = el.help(first).help_delay(0.12);
        for row in iter {
            el = el.help_row(row);
        }
    }
    el
}

pub(in crate::pages::encoder_picker) fn dialog(s: &Gui, k: &Kit, layer: &mut Vec<El>) {
    let picker = &s.encoder_picker;
    let b = &picker.bench;
    let mut wrap = col()
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .px(16.0)
        .pb(8.0)
        .gap(8.0);
    if streaming(&s.st) {
        wrap = wrap.child(ui::muted(
            k,
            s.t(
                "请先停止串流再测速。",
                "Stop streaming before benchmarking.",
            ),
        ));
    }
    let active = Job {
        routed: true,
        id: s.cfg.encoder_gpu.clone(),
        backend: s.cfg.encoder_backend,
        format: current(s),
        qsv_low_power: None,
    };
    let columns = build_columns(s, active.format);
    let devices = picker.devices.as_deref().unwrap_or_default();
    let sections = build_matrix(s, active, devices, &columns);

    let mut body = col().w_full();
    let mut all_jobs = Vec::new();
    let mut first_section = true;
    for (section_title, rows) in sections {
        if !first_section {
            body = body.child(h_divider(k));
        }
        first_section = false;
        if let Some(title) = section_title {
            body = body.child(section_row(k, &title));
        }
        for (idx, mrow) in rows.into_iter().enumerate() {
            if idx > 0 || mrow.label != s.t("当前分屏路由", "Current routes") {
                body = body.child(h_divider(k));
            }
            let mut hw_col = col().w(COL_HW).gap(2.0).child(
                text(mrow.label)
                    .font(k.ty.ui_medium)
                    .color(if mrow.accent_label {
                        k.c.text_accent
                    } else {
                        k.c.text_base
                    }),
            );
            if let Some(sub) = mrow.subtitle {
                hw_col = hw_col.child(text(sub).font(ui::EYEBROW).color(if mrow.warn_subtitle {
                    k.c.danger.icon
                } else {
                    k.c.text_muted
                }));
            }
            let mut line = row()
                .w_full()
                .center_y()
                .gap(8.0)
                .px(12.0)
                .py(7.0)
                .child(hw_col);
            for cell in mrow.cells {
                let key = cell.as_ref().map(|job| {
                    if job.routed {
                        "bench-routed".to_owned()
                    } else {
                        all_jobs.push(job.clone());
                        format!("bench-run-{}", all_jobs.len())
                    }
                });
                line = line.child(matrix_cell(s, k, cell, key));
            }
            body = body.child(line);
        }
    }
    let table = col()
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .border(1.0, k.c.border_weak)
        .radius(10.0)
        .clip_rounded(10.0)
        .fill(k.c.layer_01)
        .child(table_header(s, k, &columns))
        .child(h_divider(k))
        .child(
            col()
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(body)
                .key("bench-list"),
        )
        .key("bench-table");
    wrap = wrap.child(table);
    if let Some(confirm_job) = b.pending_svt_confirm.clone() {
        let go_job = confirm_job.clone();
        wrap = wrap.child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .px(12.0)
                .py(8.0)
                .fill(k.c.layer_02)
                .border(1.0, k.c.danger.icon)
                .radius(8.0)
                .child(
                    text(s.t(
                        "⚠ SVT-HEVC 每路屏幕约占 2.3–3.3 GB 物理内存与 96 线程，双屏并发测速可能占用 4.6–6.6 GB 内存，确认继续？",
                        "⚠ SVT-HEVC uses ~2.3–3.3 GB RAM and 96 threads per screen (~4.6–6.6 GB for dual displays). Continue?",
                    ))
                    .font(k.ty.ui)
                    .color(k.c.danger.icon)
                    .grow(1.0)
                    .min_w(0.0)
                    .wrap(),
                )
                .child(
                    Button::new(s.t("取消", "Cancel"))
                        .variant(ButtonVariant::Outline)
                        .on_press(|s: &mut Gui| s.encoder_picker.bench.pending_svt_confirm = None)
                        .build(k)
                        .key("bench-svt-cancel"),
                )
                .child(
                    Button::new(s.t("确认测速", "Continue"))
                        .variant(ButtonVariant::Submit)
                        .disabled(b.busy() || s.demo || streaming(&s.st))
                        .on_press(move |s: &mut Gui| {
                            s.encoder_picker.bench.pending_svt_confirm = None;
                            start(s, vec![go_job.clone()]);
                        })
                        .build(k)
                        .key("bench-svt-confirm"),
                )
                .key("bench-svt-warn"),
        );
    }
    let compare_all_jobs: Vec<_> = all_jobs
        .into_iter()
        .filter(|job| !is_svt_hevc(job))
        .collect();
    let mut footer = row().w_full().center_y().gap(12.);
    if b.busy() {
        footer = footer
            .child(ui::muted(
                k,
                if b.cancel.is_some() {
                    format!("{} / {}", b.total - b.queue.len(), b.total)
                } else {
                    s.t("正在停止…", "Stopping…").to_owned()
                },
            ))
            .child(spacer())
            .child(
                Button::new(s.t("停止测速", "Stop"))
                    .disabled(b.cancel.is_none())
                    .on_press(|s: &mut Gui| s.encoder_picker.bench.stop())
                    .build(k)
                    .key("bench-stop"),
            );
    } else {
        footer = footer
            .child(
                Button::new(s.t("返回选择", "Back"))
                    .variant(ButtonVariant::Outline)
                    .on_press(|s: &mut Gui| s.open = Some("encoder-picker"))
                    .build(k)
                    .key("bench-back"),
            )
            .child(spacer())
            .child(
                Button::new(s.t("逐项对比全部", "Compare all"))
                    .disabled(compare_all_jobs.is_empty() || s.demo || streaming(&s.st))
                    .on_press(move |s: &mut Gui| start(s, compare_all_jobs.clone()))
                    .build(k)
                    .key("bench-all"),
            );
    }
    Dialog::new("encoder-benchmark-dialog",s.t("编码测速","Encoder benchmark"))
        .description(s.t("点击测速将按各屏幕原生刷新率并发采集所有活动屏幕（忽略帧率上限设置），仅本机编码，不保存、不发送。预热 2 秒，统计 4 秒。选择下方编码器会让所有屏幕使用该项。",
        "Run captures all active screens at their native refresh rate (ignoring the FPS cap), locally only. No recording or sending. 2 s warmup + 4 s sample. Each candidate runs on all outputs."))
        .open(true).width(840.).height(540.).on_close(close).close_label(s.t("关闭","Close"))
        .child(wrap)
        .footer(footer).build(k,layer);
}
