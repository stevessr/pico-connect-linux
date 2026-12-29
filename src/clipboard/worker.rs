use std::{sync::mpsc, time::Instant};

use anyhow::{Result, ensure};

use crate::{clipboard_image, clipboard_wayland, clipboard_x11::Watcher as X11, gnome_clipboard};

use super::Grant;
use super::payload::{Payload, from_parts};

pub(super) enum ReadOutcome {
    Unchanged,
    Updated(Option<Payload>),
}

// At most one in-flight operation, plus one coalesced remote update. Dropping the
// session closes the request channel; the worker never polls on its own.
pub(super) struct Worker {
    pub(super) request: mpsc::SyncSender<Option<Payload>>,
    pub(super) result: tokio::sync::mpsc::Receiver<Result<ReadOutcome>>,
    pub(super) started: Option<Instant>,
    pub(super) next_read: Instant,
}

impl Worker {
    pub(super) fn start(grant: Grant) -> Result<Self> {
        let runtime = tokio::runtime::Handle::try_current().ok();
        Self::start_with(grant, move |grant| Backend::open(runtime.as_ref(), grant))
    }

    pub(super) fn start_with(
        grant: Grant,
        open: impl Fn(Grant) -> Result<Backend> + Send + 'static,
    ) -> Result<Self> {
        let (request, rx) = mpsc::sync_channel::<Option<Payload>>(1);
        let (tx, result) = tokio::sync::mpsc::channel(1);
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                let mut backend = None;
                while let Ok(write) = rx.recv() {
                    if tx.is_closed() || !grant.active() {
                        break;
                    }
                    if backend.is_none() {
                        match open(grant.clone()) {
                            Ok(opened) => backend = Some(opened),
                            Err(err) => {
                                // Exit so the session's bounded backoff retries, then stops.
                                tracing::warn!(%err, "clipboard backend unavailable");
                                break;
                            }
                        }
                    }
                    // A failed display call may leave a dead watcher or connection
                    // behind: reopen the backend on the next request.
                    let mut reopen = false;
                    let value = (|| {
                        let backend = backend.as_mut().unwrap();
                        let mut value = write;
                        if let Some(p) = &mut value
                            && p.mime.starts_with("image/")
                        {
                            let (mime, data) = clipboard_image::normalize(
                                &p.mime,
                                std::mem::take(&mut p.data),
                                false,
                            )
                            .ok_or_else(|| anyhow::anyhow!("invalid clipboard image"))?;
                            p.mime = mime;
                            p.data = data;
                        }
                        ensure!(
                            !tx.is_closed() && grant.active(),
                            "clipboard sharing stopped"
                        );
                        if let Some(p) = value {
                            let written = backend.write(&p, &grant);
                            reopen = written.is_err();
                            written?;
                            if p.mime == "image/jpeg" && matches!(backend, Backend::Wayland(_)) {
                                return Ok(ReadOutcome::Updated(from_parts(&p.mime, p.data, None)));
                            }
                            Ok(ReadOutcome::Updated(Some(p)))
                        } else {
                            let read = backend.read_if_changed();
                            reopen = read.is_err();
                            read
                        }
                    })();
                    if reopen {
                        backend = None;
                    }
                    if tx.try_send(value).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            request,
            result,
            started: None,
            next_read: Instant::now(),
        })
    }
}

pub(super) enum Backend {
    Wayland(clipboard_wayland::Wayland),
    Gnome(gnome_clipboard::Writer),
    X11(X11),
}

impl Backend {
    fn open(runtime: Option<&tokio::runtime::Handle>, grant: Grant) -> Result<Self> {
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("WAYLAND_SOCKET").is_some()
        {
            let seat = clipboard_wayland::seat()?;
            match clipboard_wayland::Wayland::open(seat, grant.clone()) {
                Ok(watcher) => return Ok(Self::Wayland(watcher)),
                Err(err)
                    if matches!(
                        err.downcast_ref::<wl_clipboard_rs::paste::Error>(),
                        Some(wl_clipboard_rs::paste::Error::MissingProtocol { .. })
                    ) =>
                {
                    tracing::debug!(%err, "Wayland data-control unavailable");
                }
                // A disappearing seat or failed watcher must not silently route
                // the transfer through another backend.
                Err(err) => return Err(err),
            }
            if let Some(rt) = runtime
                && std::env::var("XDG_CURRENT_DESKTOP")
                    .unwrap_or_default()
                    .split(':')
                    .any(|name| name.eq_ignore_ascii_case("GNOME"))
            {
                return Ok(Self::Gnome(gnome_clipboard::Writer::new(rt, grant)));
            }
        }
        Ok(Self::X11(X11::open()?))
    }

    fn write(&mut self, value: &Payload, grant: &Grant) -> Result<()> {
        ensure!(grant.active(), "clipboard sharing stopped");
        match self {
            Self::Wayland(w) => w.write(value),
            Self::X11(x) => x.write(value),
            Self::Gnome(g) => {
                if !g.closed() && g.offer(value).is_ok() {
                    return Ok(());
                }
                tracing::warn!("GNOME selection unavailable; trying XWayland");
                *self = Self::X11(X11::open()?);
                self.write(value, grant)
            }
        }
    }

    fn read_if_changed(&mut self) -> Result<ReadOutcome> {
        match self {
            Self::Wayland(w) => Ok(match w.read_if_changed()? {
                Some(v) => ReadOutcome::Updated(v),
                None => ReadOutcome::Unchanged,
            }),
            Self::X11(x) => Ok(match x.read_if_changed()? {
                Some(v) => ReadOutcome::Updated(v),
                None => ReadOutcome::Unchanged,
            }),
            Self::Gnome(g) => {
                if !g.closed() {
                    return g.read().map(ReadOutcome::Updated);
                }
                tracing::warn!("GNOME selection closed; trying XWayland");
                *self = Self::X11(X11::open()?);
                self.read_if_changed()
            }
        }
    }
}
