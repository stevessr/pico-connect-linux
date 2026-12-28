//! Compare candidates sequentially, but sample every active display together.
//! The current-route row respects per-output overrides and nearest-GPU policy.
use std::collections::VecDeque;

use pico_connect_linux::desktop::benchmark::{self, Missing, Report};
use pico_connect_linux::media::gpu::EncoderSelection;
use pico_connect_linux::runtime::RuntimeState;
use tokio::sync::oneshot;

use super::{EncoderBackend, Event, Format, Gui, VideoCodecType};

mod dialog;
mod matrix;
#[cfg(test)]
mod tests;

pub(super) use dialog::dialog;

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

#[derive(Default)]
pub(super) struct Bench {
    current: Option<Job>,
    cancel: Option<oneshot::Sender<()>>,
    queue: VecDeque<Job>,
    results: Vec<(Job, Option<Report>)>,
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
        b.results.push((job, report));
    }
    advance(s);
}
