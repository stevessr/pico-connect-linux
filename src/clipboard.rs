//! Opt-in regular clipboard only. Keep display-server I/O off the session loop.
use crate::proto::{event_types, make_event_message, ps_rpc::pico_connect::ClipboardUpdateEvent};
use crate::{clipboard_image, clipboard_wayland, clipboard_x11::Watcher as X11, gnome_clipboard};
use anyhow::{Result, ensure};
use bytes::Bytes;
use prost::Message;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc::error::TryRecvError, watch};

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

// Windows measures text/markup in JS UTF-16 units and encoded images in bytes.
const LIMIT: usize = 1_000_000;
pub(crate) const MAX_BYTES: usize = 4 * LIMIT;
// Text and markup are each under LIMIT UTF-16 units, so under 3 bytes per unit;
// images are under LIMIT bytes. Nothing larger can pass validation.
pub(crate) const MAX_EVENT: usize = 2 * 3 * LIMIT + 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Payload {
    pub(crate) mime: String,
    pub(crate) text: String,
    pub(crate) data: Vec<u8>,
}

fn kind(mime: &str) -> Option<&'static str> {
    if plain(mime) || mime.eq_ignore_ascii_case("UTF8_STRING") {
        return Some("text/plain");
    }
    match mime.split(';').next()?.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" => Some("image/jpeg"),
        "text/html" => Some("text/html"),
        "application/rtf" | "text/rtf" => Some("application/rtf"),
        _ => None,
    }
}

pub(crate) fn choose(formats: &[String]) -> Option<String> {
    if !allowed(formats.iter().map(String::as_str)) {
        return None;
    }
    [
        "image/png",
        "image/jpeg",
        "text/html",
        "application/rtf",
        "text/plain",
    ]
    .into_iter()
    .find_map(|wanted| formats.iter().find(|m| kind(m) == Some(wanted)).cloned())
}
fn plain(mime: &str) -> bool {
    matches!(
        mime.to_ascii_lowercase().replace(' ', "").as_str(),
        "text/plain" | "text/plain;charset=utf-8" | "text/plain;charset=utf8"
    )
}

fn allowed<'a>(formats: impl Iterator<Item = &'a str>) -> bool {
    let mut supported = false;
    for mime in formats {
        let name = mime.to_ascii_lowercase();
        if [
            "password",
            "sensitive",
            "secret",
            "concealed",
            "x-kde-passwordmanagerhint",
            "x-kde-cutselection",
            "uri-list",
            "gnome-copied-files",
            "filetransfer",
            "file-transfer",
            "ignoreclipboard",
            "excludeclipboard",
            "keepass",
            "1password",
            "x-kde-clipboardhistory",
            "x-special/",
        ]
        .iter()
        .any(|m| name.contains(m))
        {
            return false;
        }
        supported |= kind(&name).is_some();
    }
    supported
}

fn valid(text: &str) -> bool {
    !text.is_empty()
        && text.len() < MAX_BYTES
        && text.encode_utf16().count() < LIMIT
        && !text.contains('\0')
        && !text.trim_start().to_ascii_lowercase().starts_with("file:")
}

fn plain_value(text: String) -> Option<Payload> {
    valid(&text).then(|| Payload {
        mime: "text/plain".into(),
        text,
        data: vec![],
    })
}

fn rich(mime: &str, data: Vec<u8>, text: String) -> Option<Payload> {
    if !text.is_empty() && !valid(&text) {
        return None;
    }
    if data.is_empty() {
        return plain_value(text);
    }
    if data.len() >= MAX_BYTES {
        return None;
    }
    let markup = std::str::from_utf8(&data).ok()?;
    if markup.contains('\0') || markup.encode_utf16().count() >= LIMIT {
        return None;
    }
    Some(Payload {
        mime: mime.into(),
        text,
        data,
    })
}

// Only called by the display worker. Never parse markup or launch a viewer.
pub(crate) fn from_parts(mime: &str, data: Vec<u8>, text: Option<String>) -> Option<Payload> {
    let mime = kind(mime)?;
    match mime {
        "text/plain" => plain_value(String::from_utf8(data).ok()?),
        "image/png" | "image/jpeg" => {
            let (mime, data) = clipboard_image::normalize(mime, data, true)?;
            Some(Payload {
                mime,
                data,
                text: String::new(),
            })
        }
        _ => rich(mime, data, text.unwrap_or_default()),
    }
}

fn incoming(ev: ClipboardUpdateEvent) -> Option<Payload> {
    let mime = kind(&ev.mime_type)?;
    match mime {
        "text/plain" if ev.data.is_empty() || ev.data == ev.text.as_bytes() => plain_value(ev.text),
        "text/html" | "application/rtf" => rich(mime, ev.data, ev.text),
        "image/png" | "image/jpeg" if !ev.data.is_empty() && ev.data.len() < LIMIT => {
            // Full image validation is done off the transport thread before writing.
            Some(Payload {
                mime: mime.into(),
                data: ev.data,
                text: String::new(),
            })
        }
        _ => None,
    }
}

#[derive(Default)]
struct History {
    initialized: bool,
    previous: Option<Payload>,
    index: i32,
}

impl History {
    fn observe(&mut self, value: Option<Payload>, publish: bool) -> Option<ClipboardUpdateEvent> {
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

// At most one in-flight operation, plus one coalesced remote update. Dropping the
// session closes the request channel; the worker never polls on its own.
struct Worker {
    request: mpsc::SyncSender<Option<Payload>>,
    result: tokio::sync::mpsc::Receiver<Result<Option<Payload>>>,
    started: Option<Instant>,
    next_read: Instant,
}

impl Worker {
    fn start(grant: Grant) -> Result<Self> {
        let runtime = tokio::runtime::Handle::try_current().ok();
        Self::start_with(grant, move |grant| Backend::open(runtime.as_ref(), grant))
    }

    fn start_with(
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
                                return Ok(from_parts(&p.mime, p.data, None));
                            }
                            Ok(Some(p))
                        } else {
                            let read = backend.read();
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

#[derive(Default)]
pub(crate) struct Bridge {
    grant: Grant,
    outgoing: Option<Bytes>,
    worker: Option<Worker>,
    history: History,
    pending: Option<Payload>,
    writing: bool,
    stopped: bool,
    warned: bool,
    retry_at: Option<Instant>,
    restarts: u8,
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
        if !self.grant.active() {
            self.worker = None;
            self.outgoing = None;
            self.pending = None;
            return Ok(());
        }
        if let Some(ev) = self.poll() {
            let msg = make_event_message(event_types::CLIPBOARD_UPDATE, &ev);
            self.outgoing = Some(msg.encode_to_vec().into());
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
                Ok(Ok(value)) => {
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

enum Backend {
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

    fn read(&mut self) -> Result<Option<Payload>> {
        match self {
            Self::Wayland(w) => w.read(),
            Self::X11(x) => x.read(),
            Self::Gnome(g) => {
                if !g.closed() {
                    return g.read();
                }
                tracing::warn!("GNOME selection closed; trying XWayland");
                *self = Self::X11(X11::open()?);
                self.read()
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    impl From<&str> for Payload {
        fn from(s: &str) -> Self {
            plain_value(s.to_owned()).unwrap()
        }
    }

    fn message(text: &str) -> ClipboardUpdateEvent {
        ClipboardUpdateEvent {
            mime_type: "text/plain; charset=UTF-8".into(),
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn clipboard_config_defaults_off() {
        let mut config = crate::session::ServerConfig::default();
        assert!(!config.desktop_clipboard);
        for enabled in [false, true] {
            config.desktop_clipboard = enabled;
            let value: serde_json::Value =
                serde_json::from_str(&config.default_config_json()).unwrap();
            assert_eq!(value["desktop"]["clipboard"], enabled);
        }
        config.protocol = crate::headset::ProtocolMode::Connect10;
        let config: serde_json::Value =
            serde_json::from_str(&config.default_config_json()).unwrap();
        assert_eq!(config["desktop"]["clipboard"], false);
    }

    #[test]
    fn rejects_files_sensitive_offers_and_invalid_messages() {
        assert!(allowed(["text/plain", "text/html"].into_iter()));
        for marker in [
            "text/uri-list",
            "x-special/gnome-copied-files",
            "x-kde-passwordManagerHint",
            "application/x-keepass",
            "application/x-sensitive",
        ] {
            assert!(!allowed(["UTF8_STRING", marker].into_iter()));
        }
        let mut bridge = Bridge::default();
        for ev in [
            message(""),
            message("a\0b"),
            message("file:///tmp/file"),
            message(&"a".repeat(LIMIT + 1)),
            ClipboardUpdateEvent {
                mime_type: "text/html".into(),
                data: vec![0xff],
                ..message("")
            },
            ClipboardUpdateEvent {
                mime_type: "image/png".into(),
                ..message("a")
            },
            ClipboardUpdateEvent {
                data: vec![1],
                ..message("a")
            },
        ] {
            bridge.receive(&ev.encode_to_vec());
            assert!(bridge.pending.is_none());
        }
    }

    #[test]
    fn selection_priority_and_format_changes() {
        let mut types = Vec::new();
        for mime in [
            "UTF8_STRING",
            "text/rtf",
            "text/html;charset=utf-8",
            "image/jpeg",
            "image/png",
        ] {
            types.push(mime.to_string());
            assert_eq!(choose(&types).as_deref(), Some(mime));
        }
        types.push("x-kde-passwordManagerHint".into());
        assert_eq!(choose(&types), None);
        let mut history = History::default();
        history.observe(None, false);
        for (i, mime) in ["text/html", "application/rtf"].iter().enumerate() {
            let p = from_parts(mime, b"format".to_vec(), Some("same".into())).unwrap();
            let event = history.observe(Some(p.clone()), true).unwrap();
            assert_eq!(event.index, i as i32 + 1);
            assert_eq!(incoming(event).unwrap(), p);
            assert!(history.observe(Some(p), true).is_none());
        }
        assert!(valid(&"字".repeat(LIMIT - 1)));
        assert!(!valid(&"字".repeat(LIMIT)));
        assert!(rich("text/html", vec![b'a'; LIMIT], "short".into()).is_none());
    }
    #[test]
    #[ignore = "requires private D-Bus, headless GNOME and a GTK4 Wayland client"]
    fn isolated_gnome_paste() {
        assert_eq!(std::env::var("WAYLAND_DISPLAY").unwrap(), "wayland-test");
        assert!(
            std::env::var("XDG_RUNTIME_DIR")
                .unwrap()
                .starts_with("/tmp/test-mutter.")
        );
        assert!(std::env::var_os("DISPLAY").is_none());
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .unwrap();
        let _guard = rt.enter();
        let mut bridge = Bridge::default();
        for value in ["第一次复制", "second\n中文", "第一次复制"] {
            bridge.receive(&message(value).encode_to_vec());
            let start = Instant::now();
            loop {
                assert!(bridge.poll().is_none());
                if bridge.history.previous.as_ref().map(|p| p.text.as_str()) == Some(value) {
                    break;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(6),
                    "native offer failed"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let status = std::process::Command::new("python3")
                .arg("-c")
                .arg(
                    r#"
import gi,sys
gi.require_version('Gtk','4.0')
from gi.repository import Gtk,GLib
Gtk.init()
w=Gtk.Window();w.present();loop=GLib.MainLoop();results=[]
def done(c,r):
    results.append(c.read_text_finish(r))
    if len(results)==2:loop.quit()
    else:c.read_text_async(None,done)
def start():
    if not w.is_active() or not w.get_clipboard().get_formats().get_mime_types():return True
    w.get_clipboard().read_text_async(None,done);return False
GLib.timeout_add(50,start);GLib.timeout_add_seconds(5,loop.quit);loop.run()
assert results==[sys.argv[1]]*2
    "#,
                )
                .arg(value)
                .status()
                .unwrap();
            assert!(status.success());
        }
        // A separate GTK owner must publish one rich event with a plain fallback.
        let mut owner = std::process::Command::new("python3").arg("-c").arg(r#"
import gi
gi.require_version('Gtk','4.0')
from gi.repository import Gtk,GLib,Gdk
Gtk.init()
w=Gtk.Window();w.present();loop=GLib.MainLoop()
def offer():
    if not w.is_active():return True
    items=[Gdk.ContentProvider.new_for_bytes(m,GLib.Bytes.new(b)) for m,b in [('text/html',b'<b>local</b>'),('text/plain;charset=utf-8',b'local')]]
    w.get_clipboard().set_content(Gdk.ContentProvider.new_union(items));return False
GLib.timeout_add(50,offer);GLib.timeout_add_seconds(9,loop.quit);loop.run()
"#).spawn().unwrap();
        let start = Instant::now();
        let event = loop {
            if let Some(event) = bridge.poll() {
                break event;
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "native read failed"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        owner.kill().unwrap();
        owner.wait().unwrap();
        assert_eq!(event.mime_type, "text/html");
        assert_eq!(event.text, "local");
        assert_eq!(event.data, b"<b>local</b>");
        bridge.receive(&event.encode_to_vec());
        assert!(bridge.pending.is_none());
    }

    #[test]
    fn repeated_remote_updates_and_interleaved_local_changes() {
        let (request, rx) = mpsc::sync_channel(1);
        let (tx, result) = tokio::sync::mpsc::channel(1);
        let mut bridge = Bridge {
            worker: Some(Worker {
                request,
                result,
                started: None,
                next_read: Instant::now(),
            }),
            ..Default::default()
        };
        let begin_read = |b: &mut Bridge| {
            b.worker.as_mut().unwrap().next_read = Instant::now();
            assert!(b.poll().is_none());
            assert_eq!(rx.try_recv().unwrap(), None);
        };
        let finish = |b: &mut Bridge, value: &str| {
            tx.try_send(Ok(Some(value.into()))).unwrap();
            b.poll()
        };
        begin_read(&mut bridge);
        assert!(finish(&mut bridge, "baseline").is_none());
        for (mime, text, data) in [
            ("text/plain", "first", ""),
            ("text/html; charset=UTF-8", "second", "<b>second</b>"),
            ("application/rtf", "third", "{rtf}"),
            ("text/plain", "first", "first"),
        ] {
            let update = ClipboardUpdateEvent {
                mime_type: mime.into(),
                data: data.as_bytes().to_vec(),
                ..message(text)
            }
            .encode_to_vec();
            bridge.receive(&update);
            assert!(bridge.poll().is_none());
            let written = rx.try_recv().unwrap().unwrap();
            assert_eq!(written.text, text);
            bridge.receive(&update);
            tx.try_send(Ok(Some(written.clone()))).unwrap();
            assert!(bridge.poll().is_none());
            begin_read(&mut bridge);
            tx.try_send(Ok(Some(written))).unwrap();
            assert!(bridge.poll().is_none());
        }
        for index in 1..=2 {
            begin_read(&mut bridge);
            let outgoing = finish(&mut bridge, "local").unwrap();
            assert_eq!(outgoing.index, index);
            bridge.receive(&outgoing.encode_to_vec());
            assert!(bridge.pending.is_none());
            bridge.receive(&message("obsolete").encode_to_vec());
            bridge.receive(&message("local").encode_to_vec());
            assert!(bridge.pending.is_none());
            begin_read(&mut bridge);
            bridge.receive(&message("local").encode_to_vec());
            assert!(finish(&mut bridge, "racing change").is_none());
            assert_eq!(
                rx.try_recv().unwrap().as_ref().map(|p| p.text.as_str()),
                Some("local")
            );
            bridge.receive(&message("remote").encode_to_vec());
            assert!(finish(&mut bridge, "local").is_none());
            assert_eq!(
                rx.try_recv().unwrap().as_ref().map(|p| p.text.as_str()),
                Some("remote")
            );
            assert!(finish(&mut bridge, "remote").is_none());
        }
    }

    #[test]
    fn mock_baseline_change_echo_and_timeout() {
        let (request, rx) = mpsc::sync_channel(1);
        let (tx, result) = tokio::sync::mpsc::channel(1);
        let mut bridge = Bridge {
            worker: Some(Worker {
                request,
                result,
                started: None,
                next_read: Instant::now(),
            }),
            ..Default::default()
        };
        for (value, expected) in [
            ("旧内容", None),
            ("新内容", Some("新内容")),
            ("新内容", None),
        ] {
            bridge.worker.as_mut().unwrap().next_read = Instant::now();
            assert!(bridge.poll().is_none());
            assert_eq!(rx.try_recv().unwrap(), None);
            tx.try_send(Ok(Some(value.into()))).unwrap();
            assert_eq!(bridge.poll().map(|ev| ev.text).as_deref(), expected);
        }
        bridge.receive(&message("新内容").encode_to_vec());
        assert!(bridge.pending.is_none());
        bridge.receive(&message("远端").encode_to_vec());
        assert!(bridge.poll().is_none());
        assert_eq!(
            rx.try_recv().unwrap().as_ref().map(|p| p.text.as_str()),
            Some("远端")
        );
        tx.try_send(Ok(Some("远端".into()))).unwrap();
        assert!(bridge.poll().is_none());
        bridge.worker.as_mut().unwrap().next_read = Instant::now();
        assert!(bridge.poll().is_none());
        assert_eq!(rx.try_recv().unwrap(), None);
        bridge.worker.as_mut().unwrap().started = Some(Instant::now() - Duration::from_secs(3));
        assert!(bridge.poll().is_none());
        assert!(bridge.warned && !bridge.stopped && bridge.worker.is_some());
        bridge.receive(&message("过时").encode_to_vec());
        bridge.receive(&message("最新").encode_to_vec());
        assert!(bridge.poll().is_none());
        assert!(rx.try_recv().is_err());
        tx.try_send(Ok(Some("迟到的本机读取".into()))).unwrap();
        assert!(bridge.poll().is_none());
        assert_eq!(
            rx.try_recv().unwrap().as_ref().map(|p| p.text.as_str()),
            Some("最新")
        );
        tx.try_send(Ok(Some("最新".into()))).unwrap();
        assert!(bridge.poll().is_none());
        assert!(!bridge.warned && bridge.restarts == 0);
    }

    #[test]
    fn clipboard_backpressure_coalesces_until_success_and_revoke_discards() {
        let (access, rx) = watch::channel(true);
        let (request, _requests) = mpsc::sync_channel(1);
        let (tx, result) = tokio::sync::mpsc::channel(1);
        let mut bridge = Bridge::new(Grant(Some(rx)));
        bridge.worker = Some(Worker {
            request,
            result,
            started: None,
            next_read: Instant::now() + Duration::from_secs(60),
        });
        bridge.history.observe(None, false);
        for text in ["old", "latest"] {
            bridge.worker.as_mut().unwrap().started = Some(Instant::now());
            tx.try_send(Ok(Some(text.into()))).unwrap();
            bridge.flush(|_| Ok(false)).unwrap();
            assert!(bridge.outgoing.is_some());
        }
        let mut delivered = None;
        bridge
            .flush(|wire| {
                delivered = Some(wire);
                Ok(true)
            })
            .unwrap();
        let expected = make_event_message(
            event_types::CLIPBOARD_UPDATE,
            &ClipboardUpdateEvent {
                mime_type: "text/plain".into(),
                index: 2,
                text: "latest".into(),
                ..Default::default()
            },
        );
        assert_eq!(delivered.unwrap().as_ref(), expected.encode_to_vec());
        bridge.flush(|_| panic!("duplicate delivery")).unwrap();
        bridge.outgoing = Some(Bytes::from_static(b"pending"));
        access.send_replace(false);
        access.send_replace(true);
        assert!(!bridge.grant.active());
        bridge.flush(|_| panic!("revoked grant")).unwrap();
        assert!(bridge.outgoing.is_none());
        assert!(Grant(Some(access.subscribe())).active());
    }

    #[test]
    fn backend_open_failure_uses_the_worker_backoff() {
        let mut bridge = Bridge::default();
        bridge.worker =
            Some(Worker::start_with(Grant::default(), |_| anyhow::bail!("no display")).unwrap());
        assert!(bridge.poll().is_none());
        let start = Instant::now();
        while bridge.worker.is_some() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "worker kept running"
            );
            std::thread::sleep(Duration::from_millis(5));
            assert!(bridge.poll().is_none());
        }
        assert_eq!(bridge.restarts, 1);
        assert!(bridge.retry_at.is_some() && !bridge.stopped);
    }

    #[test]
    fn disconnected_worker_retries_are_bounded() {
        let mut bridge = Bridge::default();
        for attempt in 1..=4 {
            let (request, _rx) = mpsc::sync_channel(1);
            let (tx, result) = tokio::sync::mpsc::channel(1);
            drop(tx);
            bridge.worker = Some(Worker {
                request,
                result,
                started: Some(Instant::now()),
                next_read: Instant::now(),
            });
            bridge.retry_at = None;
            bridge.receive(&message("remote").encode_to_vec());
            assert!(bridge.poll().is_none());
            assert!(bridge.worker.is_none());
            if attempt <= 3 {
                assert_eq!(bridge.restarts, attempt);
                assert!(bridge.retry_at.is_some());
                assert_eq!(
                    bridge.pending.as_ref().map(|p| p.text.as_str()),
                    Some("remote")
                );
            }
        }
        assert!(bridge.stopped && bridge.pending.is_none());
    }

    #[test]
    #[ignore = "requires an isolated Xvfb started with -displayfd and WAYLAND_DISPLAY unset"]
    fn isolated_xvfb_roundtrip() {
        let display = std::env::var("PICO_TEST_XVFB_DISPLAY").unwrap();
        assert_eq!(std::env::var("DISPLAY").unwrap(), display);
        assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
        assert!(std::env::var_os("WAYLAND_SOCKET").is_none());
        let mut local = arboard::Clipboard::new().unwrap();
        let mut bridge = Bridge::default();
        let cycle = |bridge: &mut Bridge| {
            if let Some(worker) = bridge.worker.as_mut() {
                worker.next_read = Instant::now();
            }
            assert!(bridge.poll().is_none());
            loop {
                let event = bridge.poll();
                assert!(!bridge.stopped && !bridge.warned);
                if bridge.worker.as_ref().unwrap().started.is_none() {
                    break event;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        // arboard flushes SetSelectionOwner without waiting for the server. The
        // first nonblocking poll on our separate XFixes connection can precede
        // the notification. Keep driving the bridge as the session would.
        let next_local = |bridge: &mut Bridge| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(event) = cycle(bridge) {
                    break event;
                }
                assert!(Instant::now() < deadline, "missing X11 clipboard update");
            }
        };
        local.set_text("旧剪贴板内容").unwrap();
        assert!(cycle(&mut bridge).is_none());
        assert!(bridge.history.previous.is_none());
        local.set_text("本机中文\n第二行").unwrap();
        let outgoing = next_local(&mut bridge);
        assert_eq!(outgoing.text, "本机中文\n第二行");
        bridge.receive(&outgoing.encode_to_vec());
        assert!(bridge.pending.is_none());
        for text in ["头显中文", "第二次", "第三次", "第三次", "头显中文"] {
            bridge.receive(&message(text).encode_to_vec());
            assert!(cycle(&mut bridge).is_none());
            assert_eq!(local.get_text().ok().as_deref(), Some(text));
            assert!(cycle(&mut bridge).is_none());
        }
        local.set_text("本地再次复制").unwrap();
        let next = next_local(&mut bridge);
        assert_eq!(next.text, "本地再次复制");
        assert_eq!(next.index, outgoing.index + 1);
        bridge.receive(&message("头显中文").encode_to_vec());
        assert!(cycle(&mut bridge).is_none());
        assert_eq!(local.get_text().ok().as_deref(), Some("头显中文"));
        // Each paste must actually request data rather than read a watcher's cache.
        let mut peer = crate::clipboard_x11::X11::open().unwrap();
        for pixel in [17, 42] {
            let mut data = Vec::new();
            let mut encoder = png::Encoder::new(&mut data, 1, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[pixel, 0, 0])
                .unwrap();
            let value = from_parts("image/png", data, None).unwrap();
            if pixel == 17 {
                let event = ClipboardUpdateEvent {
                    mime_type: value.mime.clone(),
                    data: value.data.clone(),
                    ..Default::default()
                };
                bridge.receive(&event.encode_to_vec());
                assert!(cycle(&mut bridge).is_none());
                for _ in 0..2 {
                    assert_eq!(peer.read().unwrap().as_ref(), Some(&value));
                    assert!(cycle(&mut bridge).is_none());
                }
            } else {
                peer.write(&value).unwrap();
                let event = next_local(&mut bridge);
                bridge.receive(&event.encode_to_vec());
                assert!(bridge.pending.is_none());
                assert_eq!(incoming(event), Some(value));
            }
        }
    }
}
