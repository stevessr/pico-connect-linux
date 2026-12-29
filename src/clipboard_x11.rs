//! X11 CLIPBOARD only. Serve selection requests independently of the polling
//! worker: a client can ask us for data while that same worker is reading it.
use crate::clipboard::{MAX_BYTES, Payload, choose, from_parts};
use anyhow::{Result, ensure};
use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    CURRENT_TIME, NONE,
    connection::Connection,
    protocol::{Event, xproto::*},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

const TIMEOUT: Duration = Duration::from_millis(800);

fn poll_fds(fds: &mut [libc::pollfd], timeout_ms: i32) -> std::io::Result<i32> {
    loop {
        // SAFETY: `fds` is a valid mutable slice of `pollfd` structs.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if rc >= 0 {
            return Ok(rc);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn new_wake_eventfd() -> Result<Arc<OwnedFd>> {
    // SAFETY: creating a non-blocking close-on-exec eventfd.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    ensure!(fd >= 0, "eventfd failed: {}", std::io::Error::last_os_error());
    // SAFETY: `fd` is freshly created and uniquely owned.
    Ok(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }))
}

fn signal_wake_eventfd(fd: &OwnedFd) {
    let val: u64 = 1;
    // SAFETY: `fd` is a valid non-blocking eventfd and `val` is 8 bytes.
    let _ = unsafe { libc::write(fd.as_raw_fd(), (&val as *const u64).cast(), 8) };
}

struct Endpoint {
    conn: RustConnection,
    window: Window,
    selection: Atom,
    targets: Atom,
    incr: Atom,
}

impl Endpoint {
    fn open() -> Result<Self> {
        let (conn, screen) = RustConnection::connect(None)?;
        let window = conn.generate_id()?;
        conn.create_window(
            0,
            window,
            conn.setup().roots[screen].root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?
        .check()?;
        let atom =
            |name: &[u8]| -> Result<Atom> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        Ok(Self {
            selection: atom(b"CLIPBOARD")?,
            targets: atom(b"TARGETS")?,
            incr: atom(b"INCR")?,
            conn,
            window,
        })
    }

    fn owner(&self) -> Result<Window> {
        Ok(self
            .conn
            .get_selection_owner(self.selection)?
            .reply()?
            .owner)
    }

    fn next(&self, deadline: Instant) -> Result<Event> {
        let fd = self.conn.stream().as_raw_fd();
        loop {
            if let Some(event) = self.conn.poll_for_event()? {
                return Ok(event);
            }
            let rem = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or_else(|| anyhow::anyhow!("X11 clipboard timeout"))?;
            let timeout_ms = rem.as_millis().clamp(1, i32::MAX as u128) as i32;
            let mut pfd = [libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            }];
            let rc = poll_fds(&mut pfd, timeout_ms)?;
            ensure!(rc > 0, "X11 clipboard timeout");
        }
    }

    fn convert(&self, target: Atom, deadline: Instant) -> Result<Vec<u8>> {
        self.conn
            .convert_selection(self.window, self.selection, target, target, CURRENT_TIME)?;
        self.conn.flush()?;
        loop {
            if let Event::SelectionNotify(ev) = self.next(deadline)?
                && ev.requestor == self.window
                && ev.selection == self.selection
                && ev.target == target
            {
                ensure!(ev.property == target, "X11 conversion refused");
                break;
            }
        }
        let targets = target == self.targets;
        let limit = if targets { 128 * 4 } else { MAX_BYTES };
        let mut bytes = Vec::new();
        let mut incremental = false;
        loop {
            // Deleting the property acknowledges each INCR chunk, including
            // the initial length hint. Never allocate based on that hint.
            let remaining = limit - bytes.len();
            let prop = self
                .conn
                .get_property(
                    true,
                    self.window,
                    target,
                    AtomEnum::ANY,
                    0,
                    remaining.div_ceil(4).max(1) as u32,
                )?
                .reply()?;
            ensure!(prop.bytes_after == 0 && prop.value.len() <= remaining);
            if !incremental && prop.type_ == self.incr {
                ensure!(prop.format == 32 && prop.value.len() <= 4);
                incremental = true;
            } else {
                if targets {
                    ensure!(prop.type_ == u32::from(AtomEnum::ATOM) && prop.format == 32);
                } else {
                    ensure!(prop.type_ == target && prop.format == 8);
                }
                if !incremental {
                    return Ok(prop.value);
                }
                if prop.value.is_empty() {
                    return Ok(bytes);
                }
                bytes.extend_from_slice(&prop.value);
            }
            loop {
                if let Event::PropertyNotify(ev) = self.next(deadline)?
                    && ev.window == self.window
                    && ev.atom == target
                    && ev.state == Property::NEW_VALUE
                {
                    break;
                }
            }
        }
    }

    fn read(&self, source: Window) -> Result<Option<Payload>> {
        let deadline = Instant::now() + TIMEOUT;
        let list = self.convert(self.targets, deadline)?;
        let mut ids = Vec::new();
        let mut names = Vec::new();
        for raw in list.chunks_exact(4) {
            let id = Atom::from_ne_bytes(raw.try_into()?);
            let name = String::from_utf8(self.conn.get_atom_name(id)?.reply()?.name)?;
            ids.push(id);
            names.push(name);
        }
        // Give the policy the entire offer before requesting any contents.
        let Some(mime) = choose(&names) else {
            return Ok(None);
        };
        ensure!(self.owner()? == source);
        let fetch = |name: &str| -> Result<Vec<u8>> {
            let pos = names
                .iter()
                .position(|s| s == name)
                .ok_or_else(|| anyhow::anyhow!("missing X11 target"))?;
            self.convert(ids[pos], deadline)
        };
        let data = fetch(&mime)?;
        let text = if matches!(
            mime.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "text/html" | "text/rtf" | "application/rtf"
        ) {
            let plain = names
                .iter()
                .filter(|s| *s == "UTF8_STRING" || s.to_ascii_lowercase().starts_with("text/plain"))
                .cloned()
                .collect::<Vec<_>>();
            choose(&plain)
                .and_then(|s| fetch(&s).ok())
                .and_then(|v| String::from_utf8(v).ok())
        } else {
            None
        };
        ensure!(self.owner()? == source);
        Ok(from_parts(&mime, data, text))
    }

    fn reply(&self, ev: SelectionRequestEvent, offers: &[(Atom, &[u8])]) -> Result<()> {
        let property = if ev.property == NONE {
            ev.target
        } else {
            ev.property
        };
        let mut notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: ev.time,
            requestor: ev.requestor,
            selection: ev.selection,
            target: ev.target,
            property: NONE,
        };
        if ev.target == self.targets {
            let atoms: Vec<_> = std::iter::once(self.targets)
                .chain(offers.iter().map(|x| x.0))
                .collect();
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    ev.requestor,
                    property,
                    AtomEnum::ATOM,
                    &atoms,
                )?
                .check()?;
            notify.property = property;
        } else if let Some((_, data)) = offers.iter().find(|x| x.0 == ev.target) {
            // Assemble the bounded property before notifying the requestor;
            // even X servers without BIG-REQUESTS accept these fragments.
            let chunk = usize::from(self.conn.setup().maximum_request_length) * 4 - 24;
            for (i, part) in data.chunks(chunk).enumerate() {
                let mode = if i == 0 {
                    PropMode::REPLACE
                } else {
                    PropMode::APPEND
                };
                self.conn
                    .change_property8(mode, ev.requestor, property, ev.target, part)?
                    .check()?;
            }
            notify.property = property;
        }
        self.conn
            .send_event(false, ev.requestor, EventMask::NO_EVENT, notify)?;
        self.conn.flush()?;
        Ok(())
    }

    fn serve(
        self,
        value: Arc<Payload>,
        formats: Vec<(Atom, bool)>,
        stop_fd: Arc<OwnedFd>,
    ) -> Result<()> {
        let offers: Vec<_> = formats
            .into_iter()
            .map(|(id, plain)| {
                (
                    id,
                    if plain {
                        value.text.as_bytes()
                    } else {
                        value.data.as_slice()
                    },
                )
            })
            .collect();
        let x11_fd = self.conn.stream().as_raw_fd();
        let wake_fd = stop_fd.as_raw_fd();
        loop {
            match self.conn.poll_for_event()? {
                Some(Event::SelectionClear(_)) => break,
                Some(Event::SelectionRequest(ev))
                    if ev.owner == self.window && ev.selection == self.selection =>
                {
                    // The requestor can disappear mid-transfer.
                    let _ = self.reply(ev, &offers);
                }
                Some(_) => (),
                None => {
                    let mut pfds = [
                        libc::pollfd {
                            fd: x11_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: wake_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    let _ = poll_fds(&mut pfds, -1)?;
                    if (pfds[1].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0 {
                        break;
                    }
                    if (pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

struct Owner {
    window: Window,
    value: Weak<Payload>,
    stop_fd: Arc<OwnedFd>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        signal_wake_eventfd(&self.stop_fd);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // Closing this connection releases only our own selection, never a
        // replacement another application may already have acquired. Content the
        // headset provided is withdrawn from the desktop here: when sharing stops,
        // the session ends or the worker restarts (unlike Wayland, where
        // wl-clipboard-rs keeps serving it until replaced).
    }
}

/// Follow owner notifications on a persistent window; even the same client
/// copying again resets the selection timestamp. An initial read would consume
/// data from a pre-existing, possibly single-use selection.
pub(crate) struct Watcher {
    monitor: Endpoint,
    clipboard: X11,
    current: Option<Payload>,
}

impl Watcher {
    pub(crate) fn open() -> Result<Self> {
        use x11rb::protocol::xfixes::{ConnectionExt, SelectionEventMask};
        let monitor = Endpoint::open()?;
        monitor.conn.xfixes_query_version(5, 0)?.reply()?;
        monitor
            .conn
            .xfixes_select_selection_input(
                monitor.window,
                monitor.selection,
                SelectionEventMask::SET_SELECTION_OWNER
                    | SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | SelectionEventMask::SELECTION_CLIENT_CLOSE,
            )?
            .check()?;
        Ok(Self {
            monitor,
            clipboard: X11::new(),
            current: None,
        })
    }

    pub(crate) fn read_if_changed(&mut self) -> Result<Option<Option<Payload>>> {
        let mut changed = false;
        while let Some(event) = self.monitor.conn.poll_for_event()? {
            changed |= matches!(event, Event::XfixesSelectionNotify(_));
        }
        if !changed {
            return Ok(None);
        }
        self.current = None;
        self.current = self.clipboard.read()?;
        Ok(Some(self.current.clone()))
    }

    pub(crate) fn write(&mut self, value: &Payload) -> Result<()> {
        self.clipboard.write(value)?;
        self.current = Some(value.clone());
        Ok(())
    }
}

pub(crate) struct X11 {
    owner: Option<Owner>,
    reader: Mutex<Option<Endpoint>>,
}

impl X11 {
    fn new() -> Self {
        Self {
            owner: None,
            reader: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn open() -> Result<Self> {
        let ep = Endpoint::open()?;
        Ok(Self {
            owner: None,
            reader: Mutex::new(Some(ep)),
        })
    }

    pub(crate) fn read(&self) -> Result<Option<Payload>> {
        let mut reader = self.reader.lock().unwrap();
        if reader.is_none() {
            *reader = Some(Endpoint::open()?);
        }
        let endpoint = reader.as_ref().unwrap();
        let owner = match endpoint.owner() {
            Ok(o) => o,
            Err(e) => {
                *reader = None;
                return Err(e);
            }
        };
        if owner == NONE {
            return Ok(None);
        }
        // Avoid re-encoding our own JPEG as PNG and echoing it to the peer.
        if let Some(ours) = &self.owner
            && ours.window == owner
            && let Some(value) = ours.value.upgrade()
        {
            return Ok(Some((*value).clone()));
        }
        // Drain stale queued notifications only when an earlier read failed; on
        // error/timeout, drop the cached connection so stale events stay isolated.
        match endpoint.read(owner) {
            Ok(payload) => Ok(payload),
            Err(e) => {
                *reader = None;
                Err(e)
            }
        }
    }

    pub(crate) fn write(&mut self, value: &Payload) -> Result<()> {
        ensure!(value.data.len() <= MAX_BYTES && value.text.len() <= MAX_BYTES);
        let endpoint = Endpoint::open()?;
        let mut formats = Vec::new();
        let mut add = |name: &str, plain| -> Result<()> {
            let atom = endpoint
                .conn
                .intern_atom(false, name.as_bytes())?
                .reply()?
                .atom;
            formats.push((atom, plain));
            Ok(())
        };
        if value.mime != "text/plain" && !value.data.is_empty() {
            add(&value.mime, false)?;
            if value.mime == "application/rtf" {
                add("text/rtf", false)?;
            }
        }
        if !value.text.is_empty() {
            for name in ["UTF8_STRING", "text/plain;charset=utf-8", "text/plain"] {
                add(name, true)?;
            }
        }
        ensure!(!formats.is_empty());
        endpoint
            .conn
            .set_selection_owner(endpoint.window, endpoint.selection, CURRENT_TIME)?
            .check()?;
        ensure!(endpoint.owner()? == endpoint.window);
        let stop_fd = new_wake_eventfd()?;
        let stop_fd_thread = Arc::clone(&stop_fd);
        let window = endpoint.window;
        let value = Arc::new(value.clone());
        let cached = Arc::downgrade(&value);
        let thread = thread::Builder::new()
            .name("clipboard-x11".into())
            .spawn(move || {
                let _ = endpoint.serve(value, formats, stop_fd_thread);
            })?;
        self.owner = Some(Owner {
            window,
            value: cached,
            stop_fd,
            thread: Some(thread),
        });
        Ok(())
    }
}

#[test]
#[ignore = "requires a disposable Xvfb display with PICO_TEST_XVFB set to DISPLAY"]
fn x11_large_rich_selection() -> Result<()> {
    ensure!(std::env::var("PICO_TEST_XVFB")? == std::env::var("DISPLAY")?);
    let mut a = X11::open()?;
    let mut b = X11::open()?;
    for mime in ["text/html", "application/rtf"] {
        let value = Payload {
            mime: mime.into(),
            text: "中文".repeat(180_000),
            data: "富文本".repeat(150_000).into_bytes(),
        };
        a.write(&value)?;
        ensure!(b.read()?.as_ref() == Some(&value));
        std::mem::swap(&mut a, &mut b);
    }
    drop(a);
    ensure!(b.read()?.is_some());
    drop(b);
    ensure!(X11::open()?.read()?.is_none());
    Ok(())
}
