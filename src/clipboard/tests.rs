use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use prost::Message;
use tokio::sync::watch;

use crate::proto::{event_types, make_event_message, ps_rpc::pico_connect::ClipboardUpdateEvent};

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
fn clipboard_unchanged_outcome_skips_history_update() {
    let (_req, req_rx) = mpsc::sync_channel(1);
    let (tx, result) = tokio::sync::mpsc::channel(1);
    let mut bridge = Bridge {
        worker: Some(Worker {
            request: _req,
            result,
            started: Some(Instant::now()),
            next_read: Instant::now() + Duration::from_secs(60),
        }),
        ..Default::default()
    };
    let _keep = req_rx;
    let payload: Payload = "baseline".into();
    bridge.history.observe(Some(payload.clone()), false);
    tx.try_send(Ok(worker::ReadOutcome::Unchanged)).unwrap();
    assert!(bridge.poll().is_none());
    assert_eq!(bridge.history.previous.as_ref(), Some(&payload));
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
        tx.try_send(Ok(worker::ReadOutcome::Updated(Some(value.into())))).unwrap();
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
        tx.try_send(Ok(worker::ReadOutcome::Updated(Some(written.clone())))).unwrap();
        assert!(bridge.poll().is_none());
        begin_read(&mut bridge);
        tx.try_send(Ok(worker::ReadOutcome::Updated(Some(written)))).unwrap();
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
        tx.try_send(Ok(worker::ReadOutcome::Updated(Some(value.into())))).unwrap();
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
    tx.try_send(Ok(worker::ReadOutcome::Updated(Some("远端".into())))).unwrap();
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
    tx.try_send(Ok(worker::ReadOutcome::Updated(Some("迟到的本机读取".into())))).unwrap();
    assert!(bridge.poll().is_none());
    assert_eq!(
        rx.try_recv().unwrap().as_ref().map(|p| p.text.as_str()),
        Some("最新")
    );
    tx.try_send(Ok(worker::ReadOutcome::Updated(Some("最新".into())))).unwrap();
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
        tx.try_send(Ok(worker::ReadOutcome::Updated(Some(text.into())))).unwrap();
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
