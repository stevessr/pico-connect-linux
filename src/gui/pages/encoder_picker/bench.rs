//! Compare candidates sequentially, but sample every active display together.
//! The current-route row respects per-output overrides and nearest-GPU policy.
use super::*;
use pico_connect_linux::desktop::benchmark::{self, Missing, Report};
use pico_connect_linux::media::gpu::EncoderSelection;
use pico_connect_linux::runtime::RuntimeState;
use std::collections::VecDeque;
use tokio::sync::oneshot;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Job {
    routed: bool,
    id: Option<String>,
    backend: EncoderBackend,
    format: Format,
    qsv_low_power: Option<bool>,
}

fn is_svt_hevc(job: &Job) -> bool {
    job.backend == EncoderBackend::Svt && job.format.codec == VideoCodecType::KH265
}

struct MatrixRow {
    label: String,
    subtitle: Option<String>,
    accent_label: bool,
    warn_subtitle: bool,
    /// Parallel to the active format columns: `Some(job)` when supported.
    cells: Vec<Option<Job>>,
}

#[derive(Default)]
pub(super) struct Bench {
    current: Option<Job>,
    cancel: Option<oneshot::Sender<()>>,
    queue: VecDeque<Job>,
    results: Vec<(Job, Option<Report>)>,
    selected: Option<Job>,
    pending_svt_confirm: Option<Job>,
    total: usize,
}

impl Bench {
    pub(super) fn busy(&self) -> bool {
        self.current.is_some()
    }

    pub(super) fn stop(&mut self) {
        self.queue.clear();
        self.pending_svt_confirm = None;
        if let Some(tx) = self.cancel.take() {
            let _ = tx.send(());
        }
    }

    fn cancel_queued(&mut self, job: &Job) -> bool {
        let before = self.queue.len();
        self.queue.retain(|q| q != job);
        let removed = before - self.queue.len();
        self.total = self.total.saturating_sub(removed);
        removed > 0
    }
}

fn streaming(st: &RuntimeState) -> bool {
    st.connected_peers
        .values()
        .chain(st.connected_peer.iter())
        .any(|peer| peer.desktop_streaming || peer.vr_streaming)
}

// EncoderSpeed is drained before Gui::tick refreshes the displayed snapshot.
// Never admit the next capture solely on the previous frame's peer state.
pub(super) fn can_sample(s: &Gui) -> bool {
    s.open == Some("encoder-benchmark")
        && !streaming(&s.st)
        && s.core.status.read().is_ok_and(|state| !streaming(&state))
}

fn start(s: &mut Gui, jobs: Vec<Job>) {
    if !can_sample(s) {
        return;
    }
    let picker = &mut s.encoder_picker;
    if picker.scanning || picker.bench.busy() || s.demo {
        return;
    }
    picker.bench.pending_svt_confirm = None;
    picker.bench.total = jobs.len();
    picker.bench.queue = jobs.into();
    advance(s);
}

fn advance(s: &mut Gui) {
    if !can_sample(s) {
        s.encoder_picker.bench.stop();
        return;
    }
    let b = &mut s.encoder_picker.bench;
    let Some(job) = b.queue.pop_front() else {
        return;
    };
    let (cancel, rx) = oneshot::channel();
    b.cancel = Some(cancel);
    b.current = Some(job.clone());
    let tx = s.core.tx.clone();
    let mut cfg = s.cfg.clone();
    if let Some(lp) = job.qsv_low_power {
        cfg.qsv_low_power = lp;
    }
    let peer = s.peer_name().map(str::to_owned);
    let candidate = (!job.routed).then(|| {
        (
            EncoderSelection::new(job.backend, job.id.clone()),
            job.format,
        )
    });
    let status = s.core.status.clone();
    s.core.rt.spawn(async move {
        // The window may be minimized. Keep cancellation independent of GUI
        // ticks and await worker/portal cleanup before notifying the queue.
        let (stop, stopped) = oneshot::channel();
        let run = benchmark::run(cfg, peer, candidate, stopped);
        tokio::pin!(run);
        let interrupted = async {
            loop {
                if !status.read().is_ok_and(|state| !streaming(&state)) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        };
        let outcome = tokio::select! {
            biased;
            _ = rx => None,
            _ = interrupted => None,
            result = &mut run => Some(result),
        };
        let Some(result) = outcome else {
            let _ = stop.send(());
            let _ = run.await;
            let _ = tx.send(Event::EncoderSpeed(None));
            return;
        };
        if let Err(ref error) = result {
            tracing::debug!(%error, backend=?job.backend, format=?job.format, "encoder benchmark stopped or failed");
        }
        let _ = tx.send(Event::EncoderSpeed(result.ok()));
    });
}

pub(super) fn finish(s: &mut Gui, report: Option<Report>) {
    super::stop_if_inactive(s);
    let b = &mut s.encoder_picker.bench;
    let Some(job) = b.current.take() else { return };
    if b.cancel.take().is_some() {
        b.results.retain(|(old, _)| *old != job);
        // No silent loop of permission prompts after a refusal.
        if report.as_ref().is_none_or(|r| {
            r.samples
                .iter()
                .any(|v| v.frames == Err(Missing::NotShared))
        }) {
            b.queue.clear();
        }
        b.selected = Some(job.clone());
        b.results.push((job, report));
    }
    advance(s);
}

const COL_HW: f32 = 204.0;
const COL_FMT_MIN: f32 = 116.0;

fn h_divider(k: &Kit) -> El {
    rune::el().w_full().h(1.0).fill(k.c.border_weak)
}

fn build_columns(s: &Gui, active_format: Format) -> Vec<Format> {
    let mut columns: Vec<_> = Format::ALL
        .into_iter()
        .filter(|&f| allowed(s, f))
        .collect();
    if columns.is_empty() {
        columns = Format::ALL.to_vec();
    } else if !columns.contains(&active_format) {
        columns.push(active_format);
    }
    columns
}

fn build_matrix(
    s: &Gui,
    active: Job,
    devices: &[DeviceChoices],
    columns: &[Format],
) -> Vec<(Option<String>, Vec<MatrixRow>)> {
    let mut sections = Vec::new();
    let routed_cells = columns
        .iter()
        .map(|&col_fmt| (col_fmt == active.format).then(|| active.clone()))
        .collect();
    sections.push((
        None,
        vec![MatrixRow {
            label: s.t("当前分屏路由", "Current routes").to_owned(),
            subtitle: Some(s.t("当前配置", "Active").to_owned()),
            accent_label: false,
            warn_subtitle: false,
            cells: routed_cells,
        }],
    ));
    for device in devices {
        let mut device_rows = Vec::new();
        for enc in &device.encoders {
            let split_intel = matches!(enc.backend, EncoderBackend::Qsv | EncoderBackend::Vpl)
                && enc.formats.iter().any(|&f| {
                    columns.contains(&f)
                        && matches!(f.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
                });
            if split_intel {
                let vdenc_cells = columns
                    .iter()
                    .map(|&col_fmt| {
                        (enc.formats.contains(&col_fmt)
                            && matches!(col_fmt.codec, VideoCodecType::KH264 | VideoCodecType::KH265))
                        .then(|| Job {
                            routed: false,
                            id: device.id.clone(),
                            backend: enc.backend,
                            format: col_fmt,
                            qsv_low_power: Some(true),
                        })
                    })
                    .collect();
                device_rows.push(MatrixRow {
                    label: format!(
                        "{} · {}",
                        backend_name(s, enc.backend),
                        s.t("VDENC 高效能", "VDENC")
                    ),
                    subtitle: None,
                    accent_label: true,
                    warn_subtitle: false,
                    cells: vdenc_cells,
                });
                let std_cells = columns
                    .iter()
                    .map(|&col_fmt| {
                        enc.formats.contains(&col_fmt).then(|| {
                            let qsv_low_power = if matches!(
                                col_fmt.codec,
                                VideoCodecType::KH264 | VideoCodecType::KH265
                            ) {
                                Some(false)
                            } else {
                                None
                            };
                            Job {
                                routed: false,
                                id: device.id.clone(),
                                backend: enc.backend,
                                format: col_fmt,
                                qsv_low_power,
                            }
                        })
                    })
                    .collect();
                device_rows.push(MatrixRow {
                    label: format!(
                        "{} · {}",
                        backend_name(s, enc.backend),
                        s.t("标准管线", "Standard")
                    ),
                    subtitle: None,
                    accent_label: false,
                    warn_subtitle: false,
                    cells: std_cells,
                });
            } else {
                let cells: Vec<_> = columns
                    .iter()
                    .map(|&col_fmt| {
                        enc.formats.contains(&col_fmt).then(|| Job {
                            routed: false,
                            id: device.id.clone(),
                            backend: enc.backend,
                            format: col_fmt,
                            qsv_low_power: None,
                        })
                    })
                    .collect();
                if cells.iter().all(Option::is_none) {
                    continue;
                }
                let (subtitle, warn_subtitle) = match enc.backend {
                    EncoderBackend::Software => (software_subtitle(&enc.formats), false),
                    EncoderBackend::Svt => {
                        let has_hevc = enc.formats.iter().any(|f| f.codec == VideoCodecType::KH265);
                        let has_av1 = enc.formats.iter().any(|f| f.codec == VideoCodecType::KAv1);
                        if has_hevc && has_av1 {
                            (
                                Some(
                                    s.t(
                                        "SVT-HEVC ⚠ 高内存 (~2.3–3.3 GB/路) · SVT-AV1",
                                        "SVT-HEVC ⚠ High RAM (~2.3–3.3 GB/stream) · SVT-AV1",
                                    )
                                    .to_owned(),
                                ),
                                true,
                            )
                        } else if has_hevc {
                            (
                                Some(
                                    s.t(
                                        "SVT-HEVC ⚠ 高内存 (~2.3–3.3 GB/路)",
                                        "SVT-HEVC ⚠ High RAM (~2.3–3.3 GB/stream)",
                                    )
                                    .to_owned(),
                                ),
                                true,
                            )
                        } else {
                            (Some("SVT-AV1".to_owned()), false)
                        }
                    }
                    _ => (None, false),
                };
                device_rows.push(MatrixRow {
                    label: backend_name(s, enc.backend).to_owned(),
                    subtitle,
                    accent_label: false,
                    warn_subtitle,
                    cells,
                });
            }
        }
        if !device_rows.is_empty() {
            sections.push((Some(device.label.clone()), device_rows));
        }
    }
    sections
}

fn job_label(s: &Gui, job: &Job) -> String {
    if job.routed {
        return s.t("当前分屏路由", "Current routes").to_owned();
    }
    match job.qsv_low_power {
        Some(true) => format!(
            "{} · {}",
            backend_name(s, job.backend),
            s.t("VDENC 高效能", "VDENC")
        ),
        Some(false) => format!(
            "{} · {}",
            backend_name(s, job.backend),
            s.t("标准管线", "Standard")
        ),
        None => backend_name(s, job.backend).to_owned(),
    }
}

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

fn matrix_cell(s: &Gui, k: &Kit, cell: Option<Job>, key: Option<String>, selected_job: Option<&Job>) -> El {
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
    let mut actions = row().w_full().justify_center().center_y().gap(4.0);
    if has_samples {
        let sel_job = job.clone();
        let is_selected = selected_job == Some(&job);
        actions = actions.child(
            Button::new(s.t("详情", "Info"))
                .variant(if is_selected {
                    ButtonVariant::Outline
                } else {
                    ButtonVariant::GhostMuted
                })
                .on_press(move |s: &mut Gui| {
                    s.encoder_picker.bench.selected = Some(sel_job.clone());
                })
                .build(k)
                .key(format!("{key}-info")),
        );
    }
    let rerun_job = job.clone();
    actions = actions.child(
        Button::new(s.t("重测", "Run"))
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
            .key(key),
    );
    centered(
        col()
            .gap(4.0)
            .child(
                row().w_full().justify_center().child(
                    text(metric)
                        .font(k.ty.ui_medium.features("'tnum' 1"))
                        .color(metric_color),
                ),
            )
            .child(actions),
    )
}

fn detail_strip(s: &Gui, k: &Kit, job: &Job, report: &Report) -> El {
    let (n, fps) = report.rates();
    let header_metric = if n == 0 {
        s.t("无有效样本", "No samples").to_owned()
    } else {
        format!("Σ {fps:.1} FPS · {n}/{}", report.samples.len())
    };
    let mut card = col()
        .w_full()
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_weak)
        .radius(8.0)
        .px(12.0)
        .py(8.0)
        .gap(4.0)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    text(format!("{} · {}", job_label(s, job), format_name(job.format)))
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base),
                )
                .child(spacer())
                .child(
                    text(header_metric)
                        .font(k.ty.ui_medium.features("'tnum' 1"))
                        .color(if n > 0 { k.c.text_accent } else { k.c.text_muted }),
                ),
        );
    for sample in &report.samples {
        let (rate, rate_color) = match sample.frames {
            Ok(frames) => (
                format!(
                    "{:.1} FPS · {} {}",
                    frames as f64 / report.seconds,
                    frames,
                    s.t("帧", "frames")
                ),
                k.c.text_base,
            ),
            Err(Missing::Route) => (
                s.t("路由或尺寸不可用", "Invalid route or size").to_owned(),
                k.c.text_muted,
            ),
            Err(Missing::NotShared) => (s.t("未共享", "Not shared").to_owned(), k.c.text_muted),
            Err(Missing::Stopped) => (
                s.t("采集或编码中断", "Capture/encoder stopped").to_owned(),
                k.c.danger.icon,
            ),
            Err(Missing::NoFrames) => (
                s.t("未收到完整帧", "No complete frames").to_owned(),
                k.c.text_muted,
            ),
        };
        card = card.child(
            row()
                .w_full()
                .center_y()
                .gap(10.0)
                .child(
                    text(sample.output.clone())
                        .font(k.ty.mono)
                        .color(k.c.text_muted)
                        .w(88.0),
                )
                .child(
                    text(format!("{}×{} @ {}", sample.size.0, sample.size.1, sample.target))
                        .font(k.ty.ui.features("'tnum' 1"))
                        .color(k.c.text_muted)
                        .w(118.0),
                )
                .child(
                    text(sample.route.trim().to_owned())
                        .font(k.ty.ui)
                        .color(k.c.text_muted)
                        .grow(1.0)
                        .min_w(120.0),
                )
                .child(
                    text(rate)
                        .font(k.ty.ui_medium.features("'tnum' 1"))
                        .color(rate_color)
                        .w(148.0)
                        .align(rune::Align::End),
                ),
        );
    }
    card.key("bench-detail")
}

pub(super) fn dialog(s: &Gui, k: &Kit, layer: &mut Vec<El>) {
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
    let active_detail = b
        .selected
        .as_ref()
        .and_then(|sel| {
            b.results
                .iter()
                .find(|(j, r)| j == sel && r.as_ref().is_some_and(|rep| !rep.samples.is_empty()))
        })
        .or_else(|| {
            b.results
                .iter()
                .rev()
                .find(|(_, r)| r.as_ref().is_some_and(|rep| !rep.samples.is_empty()))
        });
    let selected_job = active_detail.map(|(j, _)| j);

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
                line = line.child(matrix_cell(s, k, cell, key, selected_job));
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
    if let Some((job, Some(report))) = active_detail {
        wrap = wrap.child(detail_strip(s, k, job, report));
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
        .description(s.t("点击测速将并发采集所有活动屏幕，仅本机编码，不保存、不发送。预热 2 秒，统计 4 秒。静止画面可能降帧。选择下方编码器会让所有屏幕使用该项。",
        "Run captures all active screens together, locally only. No recording or sending. 2 s warmup + 4 s sample. Static screens may slow down. Each candidate runs on all outputs."))
        .open(true).width(840.).height(540.).on_close(close).close_label(s.t("关闭","Close"))
        .child(wrap)
        .footer(footer).build(k,layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use pico_connect_linux::media::encoder_probe::EncoderChoice;

    #[test]
    fn matrix_rows_pivot_hardware_vertically_and_formats_horizontally() {
        let s = Gui::new(true);
        let columns = Format::ALL.to_vec();
        let active = Job {
            routed: true,
            id: None,
            backend: EncoderBackend::Auto,
            format: Format::ALL[1],
            qsv_low_power: None,
        };
        let devices = vec![
            DeviceChoices {
                id: Some("intel".into()),
                label: "Intel UHD".into(),
                desktop_vulkan: None,
                encoders: vec![
                    EncoderChoice {
                        backend: EncoderBackend::Qsv,
                        formats: Format::ALL.to_vec(),
                    },
                    EncoderChoice {
                        backend: EncoderBackend::Vpl,
                        formats: Format::ALL.to_vec(),
                    },
                    EncoderChoice {
                        backend: EncoderBackend::Vaapi,
                        formats: Format::ALL[..3].to_vec(),
                    },
                ],
            },
            DeviceChoices {
                id: Some("nv".into()),
                label: "NVIDIA RTX".into(),
                desktop_vulkan: Some(true),
                encoders: vec![EncoderChoice {
                    backend: EncoderBackend::Nvenc,
                    formats: Format::ALL.to_vec(),
                }],
            },
            DeviceChoices {
                id: None,
                label: "CPU".into(),
                desktop_vulkan: None,
                encoders: vec![EncoderChoice {
                    backend: EncoderBackend::Software,
                    formats: Format::ALL.to_vec(),
                }],
            },
        ];
        let sections = build_matrix(&s, active, &devices, &columns);
        assert_eq!(sections.len(), 4);
        assert!(sections[0].0.is_none());
        assert_eq!(sections[0].1.len(), 1);
        assert!(sections[0].1[0].cells[0].is_none());
        assert!(sections[0].1[0].cells[1].as_ref().is_some_and(|j| j.routed));

        let intel_rows = &sections[1].1;
        assert_eq!(intel_rows.len(), 5);
        // QSV VDENC: H.264/HEVC/HEVC 10-bit = Some(true), AV1 = None
        assert_eq!(intel_rows[0].label, "Intel QSV · VDENC 高效能");
        assert!(intel_rows[0].accent_label);
        assert!(intel_rows[0].cells[0..3].iter().all(|c| c.as_ref().is_some_and(|j| j.qsv_low_power == Some(true))));
        assert!(intel_rows[0].cells[3].is_none());
        // QSV Standard: H.264/HEVC/HEVC 10-bit = Some(false), AV1 = None qsv_low_power
        assert_eq!(intel_rows[1].label, "Intel QSV · 标准管线");
        assert!(intel_rows[1].cells[0..3].iter().all(|c| c.as_ref().is_some_and(|j| j.qsv_low_power == Some(false))));
        assert!(intel_rows[1].cells[3].as_ref().is_some_and(|j| j.qsv_low_power.is_none()));
        // VPL split matches QSV
        assert_eq!(intel_rows[2].label, "Intel VPL · VDENC 高效能");
        assert_eq!(intel_rows[3].label, "Intel VPL · 标准管线");
        assert!(intel_rows[2].cells[3].is_none());
        assert!(intel_rows[3].cells[3].as_ref().is_some_and(|j| j.qsv_low_power.is_none()));
        // VA-API: 3 supported, AV1 empty
        assert_eq!(intel_rows[4].label, "VA-API");
        assert!(intel_rows[4].cells[0..3].iter().all(Option::is_some));
        assert!(intel_rows[4].cells[3].is_none());

        let nv_rows = &sections[2].1;
        assert_eq!(nv_rows.len(), 1);
        assert_eq!(nv_rows[0].label, "NVENC");
        assert!(nv_rows[0].cells.iter().all(Option::is_some));

        let cpu_rows = &sections[3].1;
        assert_eq!(cpu_rows.len(), 1);
        assert_eq!(cpu_rows[0].label, "软件编码");
        assert_eq!(cpu_rows[0].subtitle.as_deref(), Some("x264 · x265 · aom"));
        assert!(cpu_rows[0].cells.iter().all(Option::is_some));
    }

    #[test]
    fn compare_all_excludes_svt_hevc_and_marks_warning() {
        let s = Gui::new(true);
        let columns = Format::ALL.to_vec();
        let active = Job {
            routed: true,
            id: None,
            backend: EncoderBackend::Auto,
            format: Format::ALL[0],
            qsv_low_power: None,
        };
        let devices = vec![DeviceChoices {
            id: None,
            label: "CPU".into(),
            desktop_vulkan: None,
            encoders: vec![
                EncoderChoice {
                    backend: EncoderBackend::Software,
                    formats: Format::ALL.to_vec(),
                },
                EncoderChoice {
                    backend: EncoderBackend::Svt,
                    formats: Format::ALL[1..4].to_vec(),
                },
            ],
        }];
        let sections = build_matrix(&s, active, &devices, &columns);
        let cpu_rows = &sections[1].1;
        assert_eq!(cpu_rows.len(), 2);
        assert_eq!(cpu_rows[0].label, "软件编码");
        assert_eq!(cpu_rows[0].subtitle.as_deref(), Some("x264 · x265 · aom"));
        assert_eq!(cpu_rows[1].label, "Intel SVT");
        assert!(cpu_rows[1].warn_subtitle);
        assert!(cpu_rows[1].subtitle.as_deref().unwrap().contains("2.3"));
        assert!(cpu_rows[1].subtitle.as_deref().unwrap().contains("SVT-AV1"));
        let all_jobs: Vec<_> = sections
            .into_iter()
            .flat_map(|(_, rows)| rows)
            .flat_map(|r| r.cells)
            .flatten()
            .filter(|j| !j.routed)
            .collect();
        let compare_all: Vec<_> = all_jobs.iter().filter(|j| !is_svt_hevc(j)).collect();
        assert!(all_jobs.iter().any(is_svt_hevc));
        assert!(compare_all.iter().all(|j| !is_svt_hevc(j)));
        assert!(
            compare_all
                .iter()
                .any(|j| j.backend == EncoderBackend::Svt && j.format.codec == VideoCodecType::KAv1)
        );
        assert_eq!(compare_all.len(), 5);
    }

    #[test]
    fn queued_benchmark_items_can_be_cancelled_individually() {
        let job = |format, lp| Job {
            routed: false,
            id: Some("intel".into()),
            backend: EncoderBackend::Qsv,
            format,
            qsv_low_power: lp,
        };
        let j1 = job(Format::ALL[0], Some(true));
        let j2 = job(Format::ALL[0], Some(false));
        let j3 = job(Format::ALL[1], Some(true));
        let mut b = Bench {
            current: Some(j1.clone()),
            queue: [j2.clone(), j3.clone()].into(),
            total: 3,
            ..Default::default()
        };
        assert!(!b.cancel_queued(&j1));
        assert_eq!(b.total, 3);
        assert!(b.cancel_queued(&j2));
        assert_eq!(b.total, 2);
        assert!(b.current.as_ref() == Some(&j1));
        assert!(b.queue.iter().collect::<Vec<_>>() == vec![&j3]);
        assert!(!b.cancel_queued(&j2));
        assert_eq!(b.total, 2);
    }

    #[test]
    fn incoming_stream_cancels_current_and_pending_samples() {
        let mut s = Gui::new(true);
        crate::demo::fill(&mut s);
        s.open = Some("encoder-benchmark");
        let job = Job {
            routed: true,
            id: None,
            backend: EncoderBackend::Software,
            format: Format::ALL[0],
            qsv_low_power: None,
        };
        let (tx, mut rx) = oneshot::channel();
        let b = &mut s.encoder_picker.bench;
        b.current = Some(job.clone());
        b.queue.push_back(job);
        b.cancel = Some(tx);
        crate::pages::encoder_picker::stop_if_inactive(&mut s);
        assert!(rx.try_recv().is_ok());
        finish(&mut s, None);
        assert!(!s.encoder_picker.bench.busy());
        assert!(s.encoder_picker.bench.results.is_empty());
    }

    #[test]
    fn late_result_cannot_advance_when_runtime_is_already_streaming() {
        let mut s = Gui::new(true);
        crate::demo::fill(&mut s);
        s.open = Some("encoder-benchmark");
        s.demo = false;
        *s.core.status.write().unwrap() = std::mem::take(&mut s.st);
        assert!(!streaming(&s.st)); // stale frame, live runtime is busy
        assert!(!can_sample(&s));
        let job = Job {
            routed: true,
            id: None,
            backend: EncoderBackend::Software,
            format: Format::ALL[0],
            qsv_low_power: None,
        };
        let (tx, mut rx) = oneshot::channel();
        let b = &mut s.encoder_picker.bench;
        b.current = Some(job.clone());
        b.queue.push_back(job);
        b.cancel = Some(tx);
        finish(
            &mut s,
            Some(Report {
                samples: vec![],
                seconds: 4.0,
            }),
        );
        assert!(rx.try_recv().is_ok());
        let b = &s.encoder_picker.bench;
        assert!(!b.busy() && b.queue.is_empty() && b.results.is_empty());
    }

    #[test]
    #[ignore = "requires a consenting desktop session and FFmpeg with libx264 and libx265"]
    fn live_serial_queue_and_stop() {
        let mut s = Gui::new(true);
        s.demo = false;
        s.open = Some("encoder-benchmark");
        let jobs: Vec<_> = Format::ALL[..2]
            .iter()
            .map(|&format| Job {
                routed: false,
                id: None,
                backend: EncoderBackend::Software,
                format,
                qsv_low_power: None,
            })
            .collect();
        let receive = |s: &mut Gui| {
            let Event::EncoderSpeed(result) = s
                .core
                .rx
                .recv_timeout(std::time::Duration::from_secs(25))
                .unwrap()
            else {
                panic!("unexpected event")
            };
            finish(s, result);
        };
        start(&mut s, jobs.clone());
        start(&mut s, jobs.clone());
        assert_eq!(s.encoder_picker.bench.queue.len(), 1);
        for job in &jobs {
            assert!(s.encoder_picker.bench.current.as_ref() == Some(job));
            receive(&mut s);
        }
        assert!(!s.encoder_picker.bench.busy());
        let results = s.encoder_picker.bench.results.clone();
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .all(|(_, report)| report.as_ref().is_some_and(|r| r.rates().1 > 0.))
        );
        start(&mut s, jobs);
        s.encoder_picker.bench.stop();
        receive(&mut s);
        assert!(!s.encoder_picker.bench.busy());
        assert!(s.encoder_picker.bench.results == results);
    }
}
