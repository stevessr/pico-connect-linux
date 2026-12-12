//! Only advance after the previous FFmpeg process has exited, including
//! cancellation. The selection and live streaming configuration stay untouched.
use super::*;
use std::collections::VecDeque;
use tokio::sync::oneshot;

#[derive(Clone, PartialEq, Eq)]
struct Job {
    id: Option<String>,
    backend: EncoderBackend,
    format: Format,
}

#[derive(Default)]
pub(super) struct Bench {
    current: Option<Job>,
    cancel: Option<oneshot::Sender<()>>,
    queue: VecDeque<Job>,
    results: Vec<(Job, Option<f64>)>,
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
}

fn start(s: &mut Gui, jobs: Vec<Job>) {
    let picker = &mut s.encoder_picker;
    if picker.scanning || picker.bench.busy() || s.demo {
        return;
    }
    picker.bench.total = jobs.len();
    picker.bench.queue = jobs.into();
    advance(s);
}

fn advance(s: &mut Gui) {
    let b = &mut s.encoder_picker.bench;
    let Some(job) = b.queue.pop_front() else {
        return;
    };
    let (cancel, rx) = oneshot::channel();
    b.cancel = Some(cancel);
    b.current = Some(job.clone());
    let tx = s.core.tx.clone();
    s.core.rt.spawn(async move {
        let result = encoder_probe::benchmark(job.backend, job.id.as_deref(), job.format, rx).await;
        if let Err(ref error) = result {
            tracing::debug!(%error, backend=?job.backend, format=?job.format, "encoder benchmark stopped or failed");
        }
        let _ = tx.send(Event::EncoderSpeed(result.ok()));
    });
}

pub(super) fn finish(s: &mut Gui, fps: Option<f64>) {
    let b = &mut s.encoder_picker.bench;
    let Some(job) = b.current.take() else { return };
    if b.cancel.take().is_some() {
        b.results.retain(|(old, _)| *old != job);
        b.results.push((job, fps));
    }
    advance(s);
}

pub(super) fn dialog(s: &Gui, k: &Kit, layer: &mut Vec<El>) {
    let picker = &s.encoder_picker;
    let b = &picker.bench;
    let mut list = col().w_full().px(16.).gap(12.).pb(12.);
    let mut jobs = Vec::new();
    for device in picker.devices.iter().flatten() {
        let mut rows = Vec::new();
        for enc in &device.encoders {
            for &format in &enc.formats {
                if !allowed(s, format) {
                    continue;
                }
                let job = Job {
                    id: device.id.clone(),
                    backend: enc.backend,
                    format,
                };
                jobs.push(job.clone());
                let result = if b.current.as_ref() == Some(&job) {
                    s.t("测速中…", "Running…").to_owned()
                } else if b.queue.contains(&job) {
                    s.t("等待中", "Queued").to_owned()
                } else {
                    match b.results.iter().find(|(old, _)| *old == job) {
                        Some((_, Some(fps))) => format!("{fps:.1} FPS"),
                        Some((_, None)) => s.t("失败或超时", "Failed or timed out").to_owned(),
                        None => "—".into(),
                    }
                };
                rows.push(
                    row()
                        .w_full()
                        .center_y()
                        .gap(16.)
                        .px(12.)
                        .py(6.)
                        .child(
                            text(format!(
                                "{}  ·  {}",
                                backend_name(s, job.backend),
                                format_name(format)
                            ))
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base),
                        )
                        .child(spacer())
                        .child(text(result).font(k.ty.ui_medium).color(k.c.text_accent))
                        .child(
                            Button::new(s.t("测速", "Run"))
                                .variant(ButtonVariant::Outline)
                                .disabled(b.busy() || s.demo)
                                .on_press(move |s: &mut Gui| start(s, vec![job.clone()]))
                                .build(k)
                                .key(format!("bench-run-{}", jobs.len())),
                        ),
                );
            }
        }
        if !rows.is_empty() {
            list = list.child(ui::group(k, &device.label, None, rows));
        }
    }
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
                Button::new(s.t("串行测速全部", "Run all serially"))
                    .disabled(jobs.is_empty() || s.demo)
                    .on_press(move |s: &mut Gui| start(s, jobs.clone()))
                    .build(k)
                    .key("bench-all"),
            );
    }
    Dialog::new("encoder-benchmark-dialog",s.t("编码测速","Encoder benchmark"))
        .description(s.t("FFmpeg 合成画面 · 1080p60 · 20 Mbps · 120 帧。含启动耗时，不代表串流帧率。测速会占用 GPU / CPU。",
        "FFmpeg synthetic 1080p60 · 20 Mbps · 120 frames. Includes startup, not streaming FPS. Uses GPU / CPU."))
        .open(true).width(720.).height(520.).on_close(close).close_label(s.t("关闭","Close"))
        .child(col().w_full().grow(1.).shrink().min_h(0.).scroll(ScrollSpec::default()).child(list).key("bench-list"))
        .footer(footer).build(k,layer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires FFmpeg with libx264 and libx265"]
    fn live_serial_queue_and_stop() {
        let mut s = Gui::new(true);
        s.demo = false;
        let jobs: Vec<_> = Format::ALL[..2]
            .iter()
            .map(|&format| Job {
                id: None,
                backend: EncoderBackend::Software,
                format,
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
        assert!(results.iter().all(|(_, fps)| fps.is_some_and(|v| v > 0.)));
        start(&mut s, jobs);
        s.encoder_picker.bench.stop();
        receive(&mut s);
        assert!(!s.encoder_picker.bench.busy());
        assert!(s.encoder_picker.bench.results == results);
    }
}
