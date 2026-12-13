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
    let cfg = s.cfg.clone();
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

fn entry(s: &Gui, k: &Kit, job: Job, key: String) -> El {
    let b = &s.encoder_picker.bench;
    let found = b.results.iter().find(|(old, _)| *old == job);
    let busy = b.current.as_ref() == Some(&job) || b.queue.contains(&job);
    let result = if b.current.as_ref() == Some(&job) {
        s.t("测速中…", "Running…").to_owned()
    } else if busy {
        s.t("等待中", "Queued").to_owned()
    } else {
        match found {
            Some((_, Some(report))) => {
                let (n, fps) = report.rates();
                if n == 0 {
                    s.t("无有效样本", "No samples").to_owned()
                } else {
                    format!("Σ {fps:.1} FPS · {n}/{}", report.samples.len())
                }
            }
            Some((_, None)) => s.t("无法采集或超时", "Unavailable or timed out").to_owned(),
            None => "—".into(),
        }
    };
    let label = if job.routed {
        s.t("当前分屏路由", "Current routes").to_owned()
    } else {
        format!(
            "{} · {}",
            backend_name(s, job.backend),
            format_name(job.format)
        )
    };
    let mut output = col().w_full().gap(4.).px(12.).py(6.).child(
        row()
            .w_full()
            .center_y()
            .gap(12.)
            .child(text(label).font(k.ty.ui_medium).color(k.c.text_base))
            .child(spacer())
            .child(text(result).font(k.ty.ui_medium).color(k.c.text_accent))
            .child(
                Button::new(s.t("测速", "Run"))
                    .variant(ButtonVariant::Outline)
                    .disabled(b.busy() || s.demo || streaming(&s.st))
                    .on_press(move |s: &mut Gui| start(s, vec![job.clone()]))
                    .build(k)
                    .key(key),
            ),
    );
    if !busy && let Some((_, Some(report))) = found {
        for row in &report.samples {
            let rate = match row.frames {
                Ok(n) => format!(
                    "{:.1} FPS · {} {}",
                    n as f64 / report.seconds,
                    n,
                    s.t("帧", "frames")
                ),
                Err(Missing::Route) => s.t("路由或尺寸不可用", "Invalid route or size").to_owned(),
                Err(Missing::NotShared) => s.t("未共享", "Not shared").to_owned(),
                Err(Missing::Stopped) => {
                    s.t("采集或编码中断", "Capture/encoder stopped").to_owned()
                }
                Err(Missing::NoFrames) => s.t("未收到完整帧", "No complete frames").to_owned(),
            };
            output = output.child(ui::muted(
                k,
                format!(
                    "{} · {}×{} @ {} · {} · {rate}",
                    row.output,
                    row.size.0,
                    row.size.1,
                    row.target,
                    row.route.trim()
                ),
            ));
        }
    }
    output
}

pub(super) fn dialog(s: &Gui, k: &Kit, layer: &mut Vec<El>) {
    let picker = &s.encoder_picker;
    let b = &picker.bench;
    let mut list = col().w_full().px(16.).gap(12.).pb(12.);
    if streaming(&s.st) {
        list = list.child(ui::muted(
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
    };
    list = list.child(entry(s, k, active, "bench-routed".into()));
    let mut jobs = Vec::new();
    for device in picker.devices.iter().flatten() {
        let mut rows = Vec::new();
        for enc in &device.encoders {
            for &format in &enc.formats {
                if !allowed(s, format) {
                    continue;
                }
                let job = Job {
                    routed: false,
                    id: device.id.clone(),
                    backend: enc.backend,
                    format,
                };
                jobs.push(job.clone());
                rows.push(entry(s, k, job, format!("bench-run-{}", jobs.len())));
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
        .open(true).width(720.).height(520.).on_close(close).close_label(s.t("关闭","Close"))
        .child(col().w_full().grow(1.).shrink().min_h(0.).scroll(ScrollSpec::default()).child(list).key("bench-list"))
        .footer(footer).build(k,layer);
}

#[cfg(test)]
mod tests {
    use super::*;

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
