use std::time::{Duration, Instant};

use anyhow::Result;
use bytes::Bytes;
use prost::Message;
use tokio::sync::{mpsc::error::TryRecvError, watch};

use crate::proto::{event_types, make_event_message, ps_rpc::pico_connect::ClipboardUpdateEvent};

use super::Grant;
use super::payload::{MAX_EVENT, Payload, incoming};
use super::worker::Worker;

#[derive(Default)]
pub(super) struct History {
    initialized: bool,
    pub(super) previous: Option<Payload>,
    index: i32,
}

impl History {
    pub(super) fn observe(
        &mut self,
        value: Option<Payload>,
        publish: bool,
    ) -> Option<ClipboardUpdateEvent> {
        let changed = self.initialized && value != self.previous;
        self.initialized = true;
        self.previous = value;
        if !publish || !changed {
            return None;
        }
        let Payload { mime, text, data } = self.previous.clone()?;
        self.index = self.index.wrapping_add(1);
        Some(ClipboardUpdateEvent {
            index: self.index,
            mime_type: mime,
            text,
            data,
        })
    }
}

#[derive(Default)]
pub(crate) struct Bridge {
    pub(super) grant: Grant,
    pub(super) outgoing: Option<Bytes>,
    pub(super) worker: Option<Worker>,
    pub(super) history: History,
    pub(super) pending: Option<Payload>,
    pub(super) writing: bool,
    pub(super) stopped: bool,
    pub(super) warned: bool,
    pub(super) retry_at: Option<Instant>,
    pub(super) restarts: u8,
}

impl Bridge {
    pub(crate) fn new(grant: Grant) -> Self {
        Self {
            grant,
            ..Self::default()
        }
    }

    /// Never block session traffic or repeatedly encode a large payload. A full or
    /// not-yet-bound switch queue retains only the latest local change.
    pub(crate) fn flush(&mut self, send: impl FnOnce(Bytes) -> Result<bool>) -> Result<()> {
        self.flush_with(
            |ev| make_event_message(event_types::CLIPBOARD_UPDATE, ev).encode_to_vec().into(),
            send,
        )
    }

    /// Like [`Self::flush`], allowing an alternate wire envelope (e.g. `DynamicCommandEvent`
    /// for modded 10.6.6 headsets).
    pub(crate) fn flush_with(
        &mut self,
        encode: impl FnOnce(&ClipboardUpdateEvent) -> Bytes,
        send: impl FnOnce(Bytes) -> Result<bool>,
    ) -> Result<()> {
        if !self.grant.active() {
            self.worker = None;
            self.outgoing = None;
            self.pending = None;
            return Ok(());
        }
        if let Some(ev) = self.poll() {
            self.outgoing = Some(encode(&ev));
        }
        if let Some(wire) = self.outgoing.take() {
            // Linearize queue insertion with revocation; never hold this across I/O.
            let access = self.grant.0.as_ref().map(watch::Receiver::borrow);
            if access.as_ref().is_none_or(|r| **r && !r.has_changed()) && !send(wire.clone())? {
                self.outgoing = Some(wire);
            }
        }
        Ok(())
    }

    pub(crate) fn receive(&mut self, bytes: &[u8]) {
        if self.stopped || bytes.len() > MAX_EVENT {
            tracing::info!(
                stopped = self.stopped,
                "clipboard update ignored: disabled or oversized"
            );
            return;
        }
        let Ok(ev) = ClipboardUpdateEvent::decode(bytes) else {
            tracing::info!("clipboard update ignored: malformed event");
            return;
        };
        self.receive_event(ev);
    }

    pub(crate) fn receive_event(&mut self, ev: ClipboardUpdateEvent) {
        if self.stopped {
            tracing::info!(stopped = self.stopped, "clipboard update ignored: disabled");
            return;
        }
        let index = ev.index;
        let Some(text) = incoming(ev) else {
            tracing::info!(
                index,
                "clipboard update ignored: unsupported or invalid format"
            );
            return;
        };
        // A later remote copy supersedes an unsent local update as well.
        self.outgoing = None;
        // Always replace an earlier queued value, even when the newest copy
        // matches the old baseline. An in-flight read may change that baseline.
        self.pending = (self.worker.as_ref().is_some_and(|w| w.started.is_some())
            || self.history.previous.as_ref() != Some(&text))
        .then_some(text);
        if self.pending.is_some() {
            tracing::info!(index, "clipboard update received");
        } else {
            tracing::info!(index, "clipboard update ignored: unchanged");
        }
    }

    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn poll(&mut self) -> Option<ClipboardUpdateEvent> {
        if self.stopped || self.retry_at.is_some_and(|at| Instant::now() < at) {
            return None;
        }
        self.retry_at = None;
        match self.step() {
            Ok(event) => event,
            Err(_) if self.restarts < 3 => {
                let delay = Duration::from_secs(1 << self.restarts);
                self.restarts += 1;
                self.retry_at = Some(Instant::now() + delay);
                self.worker = None;
                self.writing = false;
                self.warned = false;
                self.history.initialized = false;
                self.history.previous = None;
                tracing::warn!(attempt = self.restarts, "clipboard worker lost; retrying");
                None
            }
            Err(_) => {
                tracing::warn!("clipboard unavailable; disabling sharing for this stream");
                *self = Self {
                    stopped: true,
                    ..Default::default()
                };
                None
            }
        }
    }

    fn step(&mut self) -> Result<Option<ClipboardUpdateEvent>> {
        if self.worker.is_none() {
            self.worker = Some(Worker::start(self.grant.clone())?);
        }
        let worker = self.worker.as_mut().unwrap();
        let mut event = None;
        if let Some(started) = worker.started {
            match worker.result.try_recv() {
                Err(TryRecvError::Empty) => {
                    // A display call cannot be cancelled. Keep this worker until
                    // it replies or exits; concurrent workers could reorder writes.
                    if !self.warned && started.elapsed() >= Duration::from_secs(2) {
                        tracing::warn!("clipboard operation slow; waiting for display server");
                        self.warned = true;
                    }
                    return Ok(None);
                }
                Err(TryRecvError::Disconnected) => anyhow::bail!("worker exited"),
                Ok(Ok(super::worker::ReadOutcome::Unchanged)) => {
                    self.warned = false;
                }
                Ok(Ok(super::worker::ReadOutcome::Updated(value))) => {
                    if self.writing {
                        tracing::info!("clipboard update applied");
                    }
                    event = self
                        .history
                        .observe(value, !self.writing && self.pending.is_none());
                    if self.pending == self.history.previous {
                        self.pending = None;
                    }
                    self.warned = false;
                }
                Ok(Err(err)) => {
                    if !self.warned {
                        tracing::warn!(%err, "clipboard operation failed; check clipboard access for this desktop");
                        self.warned = true;
                    }
                }
            }
            worker.started = None;
            self.writing = false;
        }
        let now = Instant::now();
        if self.pending.is_some() || now >= worker.next_read {
            self.writing = self.pending.is_some();
            worker
                .request
                .try_send(self.pending.take())
                .map_err(|_| anyhow::anyhow!("worker busy"))?;
            worker.started = Some(now);
            worker.next_read = now + Duration::from_millis(500);
        }
        Ok(event)
    }
}
