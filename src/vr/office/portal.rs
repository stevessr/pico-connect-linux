//! One user grant, one PipeWire remote, one bounded latest texture per panel.
use super::{HEIGHT, Image, Status, WIDTH};
use anyhow::{Context, Result, ensure};
use ashpd::desktop::{
    CreateSessionOptions, Session,
    screencast::{
        CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
        StartCastOptions,
    },
};
use futures_util::StreamExt;
use std::{
    os::fd::{AsRawFd, OwnedFd},
    process::Stdio,
    sync::Arc,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::watch,
};

pub(super) async fn capture(tx: watch::Sender<Status>) {
    let result = share(&tx).await;
    let reason = match result {
        Ok(()) => "ended",
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "VR Office window unavailable");
            "check server log"
        }
    };
    tx.send_replace(Status::Closed(reason.to_owned()));
}

async fn share(tx: &watch::Sender<Status>) -> Result<()> {
    let proxy = Screencast::new()
        .await
        .context("ScreenCast portal unavailable")?;
    ensure!(
        proxy
            .available_source_types()
            .await?
            .contains(SourceType::WINDOW),
        "portal cannot share individual windows"
    );
    if tx.is_closed() {
        return Ok(());
    }
    let session = proxy
        .create_session(CreateSessionOptions::default())
        .await?;
    let result = tokio::select! {
        biased;
        _ = tx.closed() => Ok(()),
        result = stream(&proxy, &session, tx) => result,
    };
    // Immediately stop rendering even if the portal is slow to acknowledge close.
    tx.send_replace(Status::Closed("ended".into()));
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), session.close()).await;
    result
}

async fn stream(
    proxy: &Screencast,
    session: &Session<Screencast>,
    tx: &watch::Sender<Status>,
) -> Result<()> {
    let mut closed = session.receive_closed().await?;
    while_granted(closed.next(), capture_grant(proxy, session, tx)).await
}

// Revocation also cancels a pending picker or remote open, not just frame reads.
async fn while_granted<T>(
    closed: impl Future<Output = T>,
    capture: impl Future<Output = Result<()>>,
) -> Result<()> {
    tokio::select! {
        biased;
        _ = closed => Ok(()),
        result = capture => result,
    }
}

async fn capture_grant(
    proxy: &Screencast,
    session: &Session<Screencast>,
    tx: &watch::Sender<Status>,
) -> Result<()> {
    let mut opts = SelectSourcesOptions::default()
        .set_sources(SourceType::WINDOW)
        .set_multiple(false);
    if proxy
        .available_cursor_modes()
        .await
        .is_ok_and(|m| m.contains(CursorMode::EMBEDDED))
    {
        opts = opts.set_cursor_mode(CursorMode::EMBEDDED);
    }
    proxy.select_sources(session, opts).await?.response()?;
    let response = proxy
        .start(session, None, StartCastOptions::default())
        .await?
        .response()?;
    let [window] = response.streams() else {
        anyhow::bail!("expected one window");
    };
    ensure!(
        window.source_type() == Some(SourceType::WINDOW),
        "portal did not confirm window capture"
    );
    let remote = proxy
        .open_pipe_wire_remote(session, OpenPipeWireRemoteOptions::default())
        .await?;
    let mut child = pipeline(remote, window.pipe_wire_node_id(), window.pipewire_serial())
        .spawn()
        .context("cannot start gst-launch-1.0; install PipeWire and GStreamer plugins")?;
    let mut stdout = child.stdout.take().context("capture output missing")?;
    read_images(&mut stdout, tx).await
}

fn pipeline(remote: OwnedFd, node: u32, serial: Option<u64>) -> Command {
    // Prefer a unique object on ScreenCast v6+. Older portals still scope
    // the node ID to a fresh, restricted remote for the lifetime of this grant.
    let target = match serial {
        Some(serial) => format!("target-object={serial}"),
        None => format!("path={node}"),
    };
    let mut gst = Command::new("gst-launch-1.0");
    gst.args([
        "-q",
        "pipewiresrc",
        "fd=3",
        &target,
        "!",
        "queue",
        "max-size-buffers=1",
        "max-size-bytes=0",
        "max-size-time=0",
        "leaky=downstream",
        "!",
        "videorate",
        "drop-only=true",
        "max-rate=24",
        "!",
        "videoscale",
        "add-borders=true",
        "!",
        "videoconvert",
        "!",
        &format!("video/x-raw,format=RGBA,width={WIDTH},height={HEIGHT},pixel-aspect-ratio=1/1"),
        "!",
        "fdsink",
        "fd=1",
        "sync=false",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .kill_on_drop(true);
    // Only the explicitly authorized portal FD crosses exec. dup2(fd, fd) does
    // not clear CLOEXEC; handle that case with fcntl. Both calls are fork-safe.
    unsafe {
        gst.pre_exec(move || {
            let fd = remote.as_raw_fd();
            let result = if fd == 3 {
                libc::fcntl(3, libc::F_SETFD, 0)
            } else {
                libc::dup2(fd, 3)
            };
            if result < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    gst
}

pub(super) async fn read_images(
    reader: &mut (impl AsyncRead + Unpin),
    tx: &watch::Sender<Status>,
) -> Result<()> {
    let mut frame: Image = Arc::new(vec![0; WIDTH * HEIGHT * 4]);
    loop {
        let buf = Arc::get_mut(&mut frame).expect("exclusive capture buffer");
        reader.read_exact(buf).await.context("window pipe ended")?;
        let last = tx.send_replace(Status::Streaming(frame));
        frame = match last {
            Status::Streaming(old) if Arc::strong_count(&old) == 1 => old,
            _ => Arc::new(vec![0; WIDTH * HEIGHT * 4]),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_home_portal_revocation_wins_before_open_and_during_picker() {
        while_granted(async {}, async { panic!("revoked grant opened") })
            .await
            .unwrap();
        let (revoke, closed) = tokio::sync::oneshot::channel();
        let (pending, mut dropped) = tokio::sync::oneshot::channel::<()>();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            while_granted(closed, async move {
                let _pending = pending;
                revoke.send(()).unwrap();
                std::future::pending().await
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            dropped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
    }
}
