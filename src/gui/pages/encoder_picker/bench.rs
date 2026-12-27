//! Compare candidates sequentially, but sample every active display together.
//! The current-route job respects per-output overrides and nearest-GPU policy.
use super::*;
use pico_connect_linux::desktop::benchmark::{self, Missing, Report};
use pico_connect_linux::media::gpu::EncoderSelection;
use pico_connect_linux::runtime::RuntimeState;
use std::collections::VecDeque;
use tokio::sync::oneshot;

#[derive(Clone, PartialEq, Eq)]
struct Job {
    routed: bool,
    id: Option<String>,
    backend: EncoderBackend,
    format: Format,
    qsv_low_power: Option<bool>,
}

fn qsv_modes(backend: EncoderBackend, format: Format) -> &'static [Option<bool>] {
    if backend == EncoderBackend::Qsv
        && matches!(format.codec, VideoCodecType::KH264 | VideoCodecType::KH265)
    {
        &[Some(true), Some(false)]
    } else {
        &[None]
    }
}

#[derive(Default)]
pub(super) struct Bench {
    current: Option<Job>,
    cancel: Option<oneshot::Sender<()>>,
    queue: VecDeque<Job>,
    results: Vec<(Job, Option<Report>)>,
    total: usize,
}

impl Bench {
    pub(super) fn busy(&self) -> bool {
        self.current.is_some()
    }

    pub(super) fn stop(&mut self) {
        self.queue.clear();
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
        b.results.push((job, report));
    }
    advance(s);
}

const COL_ENCODER: f32 = 118.0;
const COL_FORMAT: f32 = 104.0;
const COL_MODE: f32 = 122.0;
const COL_ACTION: f32 = 84.0;

fn divider(k: &Kit) -> El {
    rune::el().w_full().h(1.0).fill(k.c.border_weak)
}

fn table_header(s: &Gui, k: &Kit) -> El {
    let hdr = |label: &str| {
        text(label.to_owned())
            .font(ui::EYEBROW)
            .color(k.c.text_muted)
    };
    row()
        .w_full()
        .center_y()
        .gap(10.0)
        .px(12.0)
        .py(8.0)
        .fill(k.c.layer_02)
        .child(hdr(s.t("编码器", "Encoder")).w(COL_ENCODER))
        .child(hdr(s.t("格式", "Format")).w(COL_FORMAT))
        .child(hdr(s.t("管线", "Pipeline")).w(COL_MODE))
        .child(hdr(s.t("测速结果", "Throughput")).grow(1.0).min_w(160.0))
        .child(
            row()
                .w(COL_ACTION)
                .justify_end()
                .child(hdr(s.t("操作", "Action"))),
        )
        .key("bench-header")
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

fn entry(s: &Gui, k: &Kit, job: Job, key: String) -> El {
    let b = &s.encoder_picker.bench;
    let found = b.results.iter().find(|(old, _)| *old == job);
    let running = b.current.as_ref() == Some(&job);
    let queued = b.queue.contains(&job);
    let busy = running || queued;
    let (result, result_color) = if running {
        (s.t("测速中…", "Running…").to_owned(), k.c.bg_accent)
    } else if queued {
        (s.t("等待中", "Queued").to_owned(), k.c.text_muted)
    } else {
        match found {
            Some((_, Some(report))) => {
                let (n, fps) = report.rates();
                if n == 0 {
                    (s.t("无有效样本", "No samples").to_owned(), k.c.text_muted)
                } else {
                    (
                        format!("Σ {fps:.1} FPS · {n}/{}", report.samples.len()),
                        k.c.text_accent,
                    )
                }
            }
            Some((_, None)) => (
                s.t("无法采集或超时", "Unavailable or timed out").to_owned(),
                k.c.danger.icon,
            ),
            None => ("—".into(), k.c.text_faint),
        }
    };
    let encoder_label = if job.routed {
        s.t("当前分屏路由", "Current routes")
    } else {
        backend_name(s, job.backend)
    };
    let format_label = format_name(job.format);
    let (mode_label, mode_color) = if job.routed {
        (s.t("当前配置", "Active"), k.c.text_muted)
    } else {
        match job.qsv_low_power {
            Some(true) => (s.t("VDENC 高效能", "VDENC"), k.c.text_accent),
            Some(false) => (s.t("标准管线", "Standard"), k.c.text_muted),
            None => (s.t("默认", "Default"), k.c.text_muted),
        }
    };
    let action_job = job.clone();
    let action_btn = if queued {
        Button::new(s.t("取消", "Cancel"))
            .variant(ButtonVariant::Outline)
            .on_press(move |s: &mut Gui| {
                s.encoder_picker.bench.cancel_queued(&action_job);
            })
            .build(k)
            .key(key)
    } else {
        Button::new(s.t("测速", "Run"))
            .variant(ButtonVariant::Outline)
            .disabled(b.busy() || s.demo || streaming(&s.st))
            .on_press(move |s: &mut Gui| start(s, vec![action_job.clone()]))
            .build(k)
            .key(key)
    };
    let mut output = col().w_full().child(
        row()
            .w_full()
            .center_y()
            .gap(10.0)
            .px(12.0)
            .py(7.0)
            .child(
                text(encoder_label.to_owned())
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .w(COL_ENCODER),
            )
            .child(
                text(format_label.to_owned())
                    .font(k.ty.ui)
                    .color(k.c.text_base)
                    .w(COL_FORMAT),
            )
            .child(
                text(mode_label.to_owned())
                    .font(k.ty.ui_medium)
                    .color(mode_color)
                    .w(COL_MODE),
            )
            .child(
                text(result)
                    .font(k.ty.ui_medium.features("'tnum' 1"))
                    .color(result_color)
                    .grow(1.0)
                    .min_w(160.0),
            )
            .child(row().w(COL_ACTION).justify_end().child(action_btn)),
    );
    if !busy && let Some((_, Some(report))) = found && !report.samples.is_empty() {
        let mut details = col()
            .w_full()
            .fill(k.c.layer_02)
            .px(12.0)
            .py(6.0)
            .gap(4.0);
        for sample in &report.samples {
            let (rate, rate_color) = match sample.frames {
                Ok(n) => (
                    format!(
                        "{:.1} FPS · {} {}",
                        n as f64 / report.seconds,
                        n,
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
            details = details.child(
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
        output = output.child(divider(k)).child(details);
    }
    output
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
    let mut body = col()
        .w_full()
        .child(entry(s, k, active, "bench-routed".into()));
    let mut jobs = Vec::new();
    for device in picker.devices.iter().flatten() {
        let mut rows = Vec::new();
        for enc in &device.encoders {
            for &format in &enc.formats {
                if !allowed(s, format) {
                    continue;
                }
                for &qsv_low_power in qsv_modes(enc.backend, format) {
                    let job = Job {
                        routed: false,
                        id: device.id.clone(),
                        backend: enc.backend,
                        format,
                        qsv_low_power,
                    };
                    jobs.push(job.clone());
                    rows.push(entry(s, k, job, format!("bench-run-{}", jobs.len())));
                }
            }
        }
        if !rows.is_empty() {
            body = body.child(divider(k)).child(section_row(k, &device.label));
            for item in rows {
                body = body.child(divider(k)).child(item);
            }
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
        .child(table_header(s, k))
        .child(divider(k))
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
                    .disabled(jobs.is_empty() || s.demo || streaming(&s.st))
                    .on_press(move |s: &mut Gui| start(s, jobs.clone()))
                    .build(k)
                    .key("bench-all"),
            );
    }
    Dialog::new("encoder-benchmark-dialog",s.t("编码测速","Encoder benchmark"))
        .description(s.t("点击测速将并发采集所有活动屏幕，仅本机编码，不保存、不发送。预热 2 秒，统计 4 秒。静止画面可能降帧。选择下方编码器会让所有屏幕使用该项。",
        "Run captures all active screens together, locally only. No recording or sending. 2 s warmup + 4 s sample. Static screens may slow down. Each candidate runs on all outputs."))
        .open(true).width(780.).height(520.).on_close(close).close_label(s.t("关闭","Close"))
        .child(wrap)
        .footer(footer).build(k,layer);
}

#[cfg(test)]
mod tests {
    use super::*;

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
