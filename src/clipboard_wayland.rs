//! Regular Wayland clipboard via ext/wlr data-control.
use crate::clipboard::{MAX_BYTES, Payload, choose, from_parts};
use anyhow::{Result, ensure};
use std::{
    io::{self, Read},
    os::fd::AsRawFd,
    time::{Duration, Instant},
};
use wl_clipboard_rs::{
    copy::{MimeSource, MimeType, Options, Source},
    paste::Seat,
    watch::{ClipboardEvent, ClipboardType, Watcher},
};

use crate::clipboard::Grant;
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{wl_registry, wl_seat},
};

#[derive(Default)]
struct Seats(Vec<Option<String>>);

impl Dispatch<wl_registry::WlRegistry, ()> for Seats {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
            && interface == "wl_seat"
        {
            let index = state.0.len();
            state.0.push(None);
            registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(2), qh, index);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, usize> for Seats {
    fn event(
        state: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Name { name } = event {
            state.0[*index] = Some(name);
        }
    }
}

impl Seats {
    fn single(self) -> Result<String> {
        ensure!(
            self.0.len() == 1,
            "clipboard requires exactly one Wayland seat (found {})",
            self.0.len()
        );
        self.0
            .into_iter()
            .next()
            .flatten()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Wayland seat has no name; refusing clipboard access"))
    }
}

// Validate before considering *any* backend, including XWayland/Mutter, which
// cannot target a particular Wayland seat. Never guess from XDG_SEAT.
pub(crate) fn seat() -> Result<String> {
    let connection = Connection::connect_to_env()?;
    let mut queue = connection.new_event_queue();
    let mut seats = Seats::default();
    connection.display().get_registry(&queue.handle(), ());
    queue.roundtrip(&mut seats)?;
    queue.roundtrip(&mut seats)?;
    seats.single()
}

pub(crate) struct Wayland {
    seat: String,
    cancel: wl_clipboard_rs::watch::CancelHandle,
    current: tokio::sync::watch::Receiver<Option<Payload>>,
}

impl Drop for Wayland {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Wayland {
    pub(crate) fn open(seat: String, grant: Grant) -> Result<Self> {
        let mut watcher = Watcher::new(ClipboardType::Regular, Seat::Specific(&seat))?;
        let cancel = watcher.cancel_handle();
        let (tx, current) = tokio::sync::watch::channel(None);
        std::thread::Builder::new()
            .name("clipboard-wayland".into())
            .spawn(move || {
                // Discard the initial notification *without* requesting any bytes:
                // asking for an existing selection may consume a one-paste secret.
                let mut initial = true;
                while !tx.is_closed() && grant.active() {
                    let event = match watcher.next_event() {
                        Ok(Some(event)) => event,
                        Ok(None) => break,
                        Err(err) => {
                            tracing::warn!(%err, "Wayland clipboard watcher ended");
                            break;
                        }
                    };
                    if std::mem::take(&mut initial) {
                        continue;
                    }
                    if tx.is_closed() || !grant.active() {
                        break;
                    }
                    let value = read(event).unwrap_or_else(|err| {
                        tracing::warn!(%err, "Wayland clipboard transfer failed");
                        None
                    });
                    if tx.send(value).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            seat,
            cancel,
            current,
        })
    }

    pub(crate) fn read_if_changed(&mut self) -> Result<Option<Option<Payload>>> {
        if !self.current.has_changed()? {
            return Ok(None);
        }
        Ok(Some(self.current.borrow_and_update().clone()))
    }

    #[cfg(test)]
    pub(crate) fn read(&mut self) -> Result<Option<Payload>> {
        self.current.has_changed()?;
        Ok(self.current.borrow_and_update().clone())
    }

    pub(crate) fn write(&mut self, value: &Payload) -> Result<()> {
        let mut options = Options::new();
        options.seat(wl_clipboard_rs::copy::Seat::Specific(self.seat.clone()));
        options.omit_additional_text_mime_types(value.text.is_empty());
        options.copy_multi(sources(value))?;
        Ok(())
    }
}

fn receive(
    mut pipe: impl Read + AsRawFd,
    deadline: Instant,
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    let mut fd = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut bytes = Vec::new();
    let mut buf = [0; 16384];
    loop {
        let ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as i32;
        ensure!(ms > 0, "Wayland clipboard timed out");
        // SAFETY: fd is one live pollfd and the pipe owns its descriptor.
        let ready = unsafe { libc::poll(&mut fd, 1, ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        ensure!(ready > 0, "Wayland clipboard timed out");
        let n = pipe.read(&mut buf)?;
        if n == 0 {
            return Ok(Some(bytes));
        }
        if bytes.len() + n > limit {
            return Ok(None);
        }
        bytes.extend_from_slice(&buf[..n]);
    }
}

fn read(event: ClipboardEvent<'_>) -> Result<Option<Payload>> {
    let deadline = Instant::now() + Duration::from_millis(800);
    // Both transfers and the sensitivity check refer to one immutable offer.
    let ClipboardEvent::Changed {
        mime_types,
        mut offer,
        ..
    } = event
    else {
        return Ok(None);
    };
    let Some(mime) = choose(&mime_types) else {
        return Ok(None);
    };
    let Some(data) = receive(offer.receive(&mime)?, deadline, MAX_BYTES)? else {
        return Ok(None);
    };
    let base = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let mut text = None;
    if matches!(base.as_str(), "text/html" | "text/rtf" | "application/rtf") {
        let plain: Vec<_> = mime_types
            .into_iter()
            .filter(|name| {
                name.eq_ignore_ascii_case("UTF8_STRING")
                    || name
                        .split(';')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .eq_ignore_ascii_case("text/plain")
            })
            .collect();
        if let Some(name) = choose(&plain)
            && let Some(bytes) = receive(offer.receive(&name)?, deadline, MAX_BYTES)?
        {
            text = String::from_utf8(bytes).ok();
        }
    }
    Ok(from_parts(&mime, data, text))
}

fn sources(value: &Payload) -> Vec<MimeSource> {
    let mut sources = Vec::new();
    // wl-clipboard-rs derives all text aliases from the first text source.
    if !value.text.is_empty() {
        sources.push(MimeSource {
            source: Source::Bytes(value.text.as_bytes().into()),
            mime_type: MimeType::Text,
        });
    }
    if value.mime != "text/plain" {
        sources.push(MimeSource {
            source: Source::Bytes(value.data.as_slice().into()),
            mime_type: MimeType::Specific(value.mime.clone()),
        });
    }
    sources
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn seat_must_be_unambiguous_and_named() {
        assert_eq!(
            Seats(vec![Some("seat-A".into())]).single().unwrap(),
            "seat-A"
        );
        for seats in [
            vec![],
            vec![None],
            vec![Some(String::new())],
            vec![Some("a".into()), Some("b".into())],
            vec![Some("a".into()), None],
        ] {
            assert!(Seats(seats).single().is_err());
        }
    }

    #[test]
    fn pipe_limits_and_timeout() {
        for limit in [2, 3] {
            let (reader, mut writer) = io::pipe().unwrap();
            writer.write_all(b"abc").unwrap();
            drop(writer);
            let result = receive(reader, Instant::now() + Duration::from_secs(1), limit).unwrap();
            assert_eq!(result, (limit == 3).then(|| b"abc".to_vec()));
        }
        let (reader, _writer) = io::pipe().unwrap();
        assert!(receive(reader, Instant::now() + Duration::from_millis(10), 3).is_err());
    }

    #[test]
    fn plain_aliases_use_fallback_not_markup() {
        let html = Payload {
            mime: "text/html".into(),
            text: "hello".into(),
            data: b"<b>hello</b>".to_vec(),
        };
        let offers = sources(&html);
        assert_eq!(offers[0].mime_type, MimeType::Text);
        assert_eq!(offers[0].source, Source::Bytes(html.text.as_bytes().into()));
        assert_eq!(offers[1].mime_type, MimeType::Specific(html.mime));
        assert_eq!(offers[1].source, Source::Bytes(html.data.into()));
    }
}
