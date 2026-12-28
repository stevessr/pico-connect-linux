//! Opt-in regular clipboard only. Keep display-server I/O off the session loop.
use tokio::sync::watch;

mod bridge;
mod payload;
mod worker;

#[cfg(test)]
use bridge::History;
pub(crate) use bridge::Bridge;
#[cfg(test)]
use payload::{LIMIT, allowed, incoming, plain_value, rich, valid};
pub(crate) use payload::{MAX_BYTES, MAX_EVENT, Payload, choose, from_parts};
#[cfg(test)]
use worker::Worker;

// A worker is valid for exactly one uninterrupted grant. Even off -> on
// between session ticks must invalidate the old worker and its buffered data.
#[derive(Clone, Default)]
pub(crate) struct Grant(pub(crate) Option<watch::Receiver<bool>>);

impl Grant {
    pub(crate) async fn revoked(&mut self) {
        if let Some(rx) = &mut self.0 {
            let _ = rx.changed().await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.0.as_ref().is_none_or(|rx| {
            let enabled = rx.borrow();
            *enabled && !enabled.has_changed() && rx.has_changed().is_ok()
        })
    }
}

#[cfg(test)]
mod tests;
