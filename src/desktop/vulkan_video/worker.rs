//! A Vulkan driver may never return, including on device destruction. Never
//! execute it on Tokio, never let a worker own a peer, and never destroy an
//! in-flight device from the watchdog. The permit lives *through* teardown.
use anyhow::{Context, Result};
use std::{
    sync::mpsc::{SyncSender, sync_channel},
    time::Duration,
};
use tokio::sync::{Semaphore, oneshot, watch};

static LIMIT: Semaphore = Semaphore::const_new(8);

struct Request<I, O> {
    input: I,
    answer: oneshot::Sender<Result<O>>,
}
pub(super) struct Worker<I, O> {
    tx: SyncSender<Request<I, O>>,
}
impl<I: Send + 'static, O: Send + 'static> Worker<I, O> {
    pub fn start<F: FnMut(I) -> Result<O> + 'static>(
        init: impl FnOnce() -> Result<F> + Send + 'static,
    ) -> Result<Self> {
        Self::with_limit(&LIMIT, init)
    }

    fn with_limit<F: FnMut(I) -> Result<O> + 'static>(
        limit: &'static Semaphore,
        init: impl FnOnce() -> Result<F> + Send + 'static,
    ) -> Result<Self> {
        let permit = limit
            .try_acquire()
            .context("Vulkan Video worker limit reached (active or quarantined)")?;
        let (tx, rx) = sync_channel::<Request<I, O>>(1);
        std::thread::Builder::new()
            .name("pico-vk-video".into())
            .spawn(move || {
                let _permit = permit;
                let Ok(mut req) = rx.recv() else { return };
                if req.answer.is_closed() {
                    return;
                }
                let mut process = match init() {
                    Ok(process) => process,
                    Err(e) => {
                        let _ = req.answer.send(Err(e));
                        return;
                    }
                };
                loop {
                    if req.answer.is_closed() {
                        break;
                    }
                    let result = process(req.input);
                    let failed = result.is_err();
                    if req.answer.send(result).is_err() || failed {
                        break;
                    }
                    let Ok(next) = rx.recv() else { break };
                    req = next;
                }
            })?;
        Ok(Self { tx })
    }

    pub async fn step(
        &mut self,
        input: I,
        stop: &mut watch::Receiver<bool>,
        deadline: Duration,
    ) -> Result<Option<O>> {
        if *stop.borrow() || stop.has_changed().is_err() {
            return Ok(None);
        }
        let (answer, reply) = oneshot::channel();
        self.tx
            .try_send(Request { input, answer })
            .map_err(|_| anyhow::anyhow!("Vulkan Video worker unavailable"))?;
        tokio::select! {
            biased;
            _=stop.wait_for(|stopped|*stopped)=>Ok(None),
            response=tokio::time::timeout(deadline,reply)=>{
                let result=response.context("Vulkan Video worker stalled; quarantined until driver completion")?
                    .context("Vulkan Video worker terminated")??;
                Ok(Some(result))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn quarantined_worker_cannot_send_or_release_a_slot_early() {
        static ONE: Semaphore = Semaphore::const_new(1);
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let (started, seen) = oneshot::channel();
        let mut worker = Worker::with_limit(&ONE, move || {
            let _ = started.send(());
            Ok(move |()| {
                let _ = hold.recv();
                Ok(())
            })
        })
        .unwrap();
        let (_tx, mut stop) = watch::channel(false);
        let (expired, _) =
            tokio::join!(worker.step((), &mut stop, Duration::from_millis(100)), seen);
        assert!(expired.is_err());
        drop(worker);
        assert!(Worker::with_limit(&ONE, || Ok(|()| Ok(()))).is_err());
        release.send(()).unwrap();
        let _permit = tokio::time::timeout(Duration::from_secs(2), ONE.acquire())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn stop_does_not_wait_for_driver_or_teardown() {
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let (tx, mut stop) = watch::channel(false);
        let mut worker = Worker::start(move || {
            Ok(move |()| {
                tx.send(true).unwrap();
                let _ = hold.recv_timeout(Duration::from_secs(2));
                Ok(())
            })
        })
        .unwrap();
        let answer = worker
            .step((), &mut stop, Duration::from_millis(500))
            .await
            .unwrap();
        assert!(answer.is_none());
        drop(worker);
        release.send(()).unwrap();
    }
}
