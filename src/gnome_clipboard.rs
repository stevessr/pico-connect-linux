//! Native clipboard for opted-in GNOME Wayland sessions. No input injection or video.
use crate::clipboard::{MAX_BYTES, Payload, choose, from_parts};
use anyhow::{Result, ensure};
use ashpd::zbus::{
    self, Proxy,
    wire::{OwnedFd, OwnedObjectPath, Type, as_variant},
};
use futures_util::{FutureExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::{sync::mpsc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    runtime::Handle,
    time::timeout,
};

const BUS: &str = "org.gnome.Mutter.RemoteDesktop";
const ROOT: &str = "/org/gnome/Mutter/RemoteDesktop";
const SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const PLAIN: &[&str] = &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
const DEADLINE: Duration = Duration::from_secs(2);

#[derive(Serialize, Type)]
#[zbus(signature = "dict", crate = "ashpd::zbus::wire")]
struct Options {
    #[serde(
        rename = "mime-types",
        with = "as_variant",
        skip_serializing_if = "Vec::is_empty"
    )]
    types: Vec<String>,
}

#[derive(Deserialize, Type)]
#[zbus(signature = "dict", crate = "ashpd::zbus::wire")]
struct Owner {
    #[serde(default, rename = "session-is-owner", with = "as_variant")]
    ours: bool,
    // Mutter can wrap the MIME array inside a one-field D-Bus struct.
    #[serde(default, rename = "mime-types", with = "as_variant")]
    types: (Vec<String>,),
}

#[derive(Deserialize, Type)]
#[zbus(signature = "dict", crate = "ashpd::zbus::wire")]
struct FlatOwner {
    #[serde(default, rename = "session-is-owner", with = "as_variant")]
    ours: bool,
    #[serde(default, rename = "mime-types", with = "as_variant")]
    types: Vec<String>,
}

// Use the same table to advertise formats and to route every paste request.
fn formats(value: &Payload) -> Vec<(&str, &[u8])> {
    let mut formats = Vec::new();
    if value.mime != "text/plain" {
        formats.push((value.mime.as_str(), value.data.as_slice()));
        if value.mime == "application/rtf" {
            formats.push(("text/rtf", value.data.as_slice()));
        }
    }
    if !value.mime.starts_with("image/") && !value.text.is_empty() {
        formats.extend(PLAIN.iter().map(|&mime| (mime, value.text.as_bytes())));
    }
    formats
}

enum Request {
    Offer(Payload, mpsc::SyncSender<Result<()>>),
    Read(mpsc::SyncSender<Result<Option<Payload>>>),
}

pub(crate) struct Writer(tokio::sync::mpsc::Sender<Request>);

impl Writer {
    pub fn new(rt: &Handle, mut grant: crate::clipboard::Grant) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        rt.spawn(async move {
            tokio::select! {
                biased;
                _ = grant.revoked() => (),
                result = serve(rx) => if let Err(err) = result {
                    tracing::warn!(%err, "GNOME native clipboard session ended");
                }
            }
        });
        Self(tx)
    }

    pub fn closed(&self) -> bool {
        self.0.is_closed()
    }

    // Called on the dedicated clipboard thread, never on the async executor.
    fn request<T>(&self, make: impl FnOnce(mpsc::SyncSender<Result<T>>) -> Request) -> Result<T> {
        let (ready, result) = mpsc::sync_channel(1);
        self.0
            .try_send(make(ready))
            .map_err(|_| anyhow::anyhow!("GNOME selection service unavailable"))?;
        result.recv_timeout(DEADLINE * 2)?
    }

    pub fn offer(&self, value: &Payload) -> Result<()> {
        self.request(|ready| Request::Offer(value.clone(), ready))
    }

    pub fn read(&self) -> Result<Option<Payload>> {
        self.request(Request::Read)
    }
}

async fn open() -> Result<Proxy<'static>> {
    // A private connection ensures disconnect tears down even an interrupted session.
    let bus = zbus::Connection::session().await?;
    let manager = Proxy::new(&bus, BUS, ROOT, BUS).await?;
    let path: OwnedObjectPath = manager.call("CreateSession", &()).await?;
    let session = Proxy::new_owned(bus, BUS, path, SESSION).await?;
    session.call::<_, _, ()>("Start", &()).await?;
    Ok(session)
}

async fn write_pipe(session: &Proxy<'_>, serial: u32, data: &[u8]) -> Result<()> {
    let fd: OwnedFd = session.call("SelectionWrite", &(serial,)).await?;
    let mut pipe = tokio::net::unix::pipe::Sender::from_owned_fd(fd.into())?;
    pipe.write_all(data).await?;
    Ok(())
}

async fn read_pipe(session: &Proxy<'_>, mime: &str) -> Result<Vec<u8>> {
    let fd: OwnedFd = session.call("SelectionRead", &(mime,)).await?;
    let pipe = tokio::net::unix::pipe::Receiver::from_owned_fd(fd.into())?;
    let mut data = Vec::new();
    pipe.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .await?;
    ensure!(data.len() <= MAX_BYTES, "GNOME selection too large");
    Ok(data)
}

async fn read_selection(session: &Proxy<'_>, types: &[String]) -> Option<Payload> {
    let mime = choose(types)?;
    let data = read_pipe(session, &mime).await.ok()?;
    let base = mime.split(';').next()?.trim().to_ascii_lowercase();
    let mut text = None;
    if matches!(base.as_str(), "text/html" | "application/rtf" | "text/rtf") {
        let plain = types
            .iter()
            .filter(|m| {
                m.eq_ignore_ascii_case("UTF8_STRING")
                    || m.split(';')
                        .next()
                        .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/plain"))
            })
            .cloned()
            .collect::<Vec<_>>();
        if let Some(fallback) = choose(&plain)
            && let Ok(bytes) = read_pipe(session, &fallback).await
        {
            text = String::from_utf8(bytes).ok();
        }
    }
    tokio::task::spawn_blocking(move || from_parts(&mime, data, text))
        .await
        .ok()
        .flatten()
}

async fn serve(mut requests: tokio::sync::mpsc::Receiver<Request>) -> Result<()> {
    let session = timeout(DEADLINE, open()).await??;
    let mut transfers = session.receive_signal("SelectionTransfer").await?;
    let mut changes = Box::pin(
        session
            .receive_signal("SelectionOwnerChanged")
            .await?
            .peekable(),
    );
    let mut closed = session.receive_signal("Closed").await?;
    timeout(
        DEADLINE,
        session.call::<_, _, ()>("EnableClipboard", &(Options { types: vec![] },)),
    )
    .await??;
    let mut offered = None;
    let mut current = None;
    let mut pending = None;
    // Owner notifications queued during EnableClipboard describe the pre-existing
    // selection. Never request its bytes, even for baseline comparison.
    while matches!(changes.next().now_or_never(), Some(Some(_))) {}
    tracing::info!("GNOME native clipboard selection ready");
    loop {
        tokio::select! {
            biased;
            _ = closed.next() => break,
            msg = changes.next() => {
                let Some(msg) = msg else { break };
                let owner = match msg.body().deserialize::<Owner>() {
                    Ok(o) => FlatOwner { ours: o.ours, types: o.types.0 },
                    Err(_) => msg.body().deserialize::<FlatOwner>()?,
                };
                current = None;
                pending = (!owner.ours).then_some(owner.types);
                // A local change may already be queued when SetSelection returns.
                // Don't discard our new offer until ownership has settled.
            }
            request = requests.recv() => match request {
                None => break,
                Some(Request::Offer(value, ready)) => {
                    let types = formats(&value).into_iter().map(|(m, _)| m.to_owned()).collect();
                    let result = timeout(DEADLINE, session.call::<_, _, ()>("SetSelection", &(Options { types },))).await?;
                    let ok = result.is_ok();
                    if ok {
                        offered = Some(value);
                        current = None;
                        pending = None;
                    }
                    let _ = ready.send(result.map_err(Into::into));
                    if !ok { break; }
                }
                Some(Request::Read(ready)) => {
                    // Coalesce owner notifications. Never request our own selection via
                    // D-Bus: we would be waiting for ourselves to service the transfer.
                    if let Some(types) = pending.take() {
                        offered = None;
                        current = timeout(DEADLINE, read_selection(&session, &types)).await.unwrap_or(None);
                        // Never forward content obtained across different owners, e.g.
                        // when a sensitive selection replaced a rich-text source.
                        if changes.as_mut().peek().now_or_never().is_some() {
                            current = None;
                        }
                    }
                    let _ = ready.send(Ok(offered.as_ref().or(current.as_ref()).cloned()));
                }
            },
            msg = transfers.next() => {
                let Some(msg) = msg else { break };
                let (mime, serial): (String, u32) = msg.body().deserialize()?;
                let data = offered.as_ref().and_then(|value| formats(value).into_iter().find(|(m, _)| *m == mime));
                let success = if let Some((_, bytes)) = data {
                    matches!(timeout(DEADLINE, write_pipe(&session, serial, bytes)).await, Ok(Ok(())))
                } else { false };
                timeout(DEADLINE, session.call::<_, _, ()>("SelectionWriteDone", &(serial, success))).await??;
                tracing::info!(success, "GNOME clipboard transfer completed");
                // A paste target can close its pipe before consuming the data.
                // Keep serving subsequent requests until the owner session ends.
            }
        }
    }
    // Stopping the session also withdraws a selection we offered for the headset,
    // so its content leaves the desktop clipboard when sharing stops.
    let _ = timeout(DEADLINE, session.call::<_, _, ()>("Stop", &())).await;
    Ok(())
}
