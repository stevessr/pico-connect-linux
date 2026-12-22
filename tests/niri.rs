//! Manual integration checks for a running niri desktop.
use pico_connect_linux::desktop::{
    display::{apply_os_display_layout, detect_displays, detect_logical_rects},
    virtual_display::VirtualDisplayManager,
};
use std::process::{Command, Stdio};

#[test]
#[ignore = "requires an active niri session"]
fn live_niri_layout() {
    assert!(std::env::var_os("NIRI_SOCKET").is_some());
    let displays = detect_displays();
    let rects = detect_logical_rects();
    assert!(!displays.is_empty());
    assert_eq!(displays.len(), rects.len());
    for d in &displays {
        let r = &rects[&d.display_name];
        let mode = d.current_resolution.as_ref().unwrap();
        eprintln!(
            "{}: {}x{} @ {} mHz; logical {}x{} at {},{}",
            d.display_name,
            mode.width,
            mode.height,
            d.refresh_rate_khz,
            r.width,
            r.height,
            r.x,
            r.y
        );
    }
    // A read/apply round trip should be a no-op, even at fractional scales.
    assert!(
        apply_os_display_layout(&displays)
            .unwrap()
            .contains("via niri")
    );
}

#[tokio::test]
#[ignore = "requires a niri session, GStreamer and interactive portal approval"]
async fn live_niri_monitor_frame() {
    assert!(std::env::var_os("NIRI_SOCKET").is_some());
    let displays = detect_displays();
    let mgr = VirtualDisplayManager::new();
    mgr.ensure_physical_monitors(&displays).await;
    let mut captured = 0;
    for d in displays {
        let Some(source) = mgr.open_pipewire_source(&d.display_id).await else {
            continue;
        };
        let status = Command::new("timeout")
            .args([
                "15s",
                "gst-launch-1.0",
                "-q",
                "pipewiresrc",
                "fd=0",
                &format!("path={}", source.node_id),
                "num-buffers=1",
                "!",
                "fakesink",
            ])
            .stdin(Stdio::from(source.pw_fd.expect("portal remote fd")))
            .status()
            .unwrap();
        assert!(
            status.success(),
            "failed to receive frame for {}",
            d.display_name
        );
        eprintln!("received a PipeWire frame for {}", d.display_name);
        captured += 1;
    }
    mgr.close_all().await;
    assert!(captured > 0, "no authorized monitor mapped");
}

/// Exercises the actual Auto pipeline, including encoder and PICO channel
/// delivery. Decode in memory to prove it is a usable elementary stream.
#[tokio::test]
#[ignore = "captures physical screens inside the current niri session"]
async fn live_niri_screencopy_stream() {
    use pico_connect_linux::{
        desktop::capture::spawn_desktop_video_streamer,
        media::dynamic_packet::VideoPacketFormat,
        media::encoder::{CaptureSource, EncoderBackend, VideoEncoderConfig},
        proto::ps_rpc::package_config::PackageType,
        transport::tcp::PeerSender,
    };
    use std::{
        io::Write,
        sync::{Arc, atomic::AtomicU8},
        time::Duration,
    };
    use tokio::sync::{mpsc, watch};
    assert!(std::env::var_os("NIRI_SOCKET").is_some());
    assert!(
        Command::new("wf-recorder")
            .arg("--version")
            .status()
            .unwrap()
            .success()
    );
    assert!(std::env::var_os("PICO_PW_NODE").is_none());
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_test_writer()
        .try_init();
    let displays = detect_displays();
    assert!(!displays.is_empty());
    for d in displays {
        let (ctrl, _) = mpsc::channel(4);
        let (video, mut rx) = mpsc::channel(16);
        let (_key, key_rx) = mpsc::channel(4);
        let (stop, stop_rx) = watch::channel(false);
        let sender = PeerSender::new(ctrl, video, "local smoke test".into(), false);
        let mode = d.current_resolution.unwrap();
        let (width, height) = ((mode.width as u32 / 2) & !1, (mode.height as u32 / 2) & !1);
        spawn_desktop_video_streamer(
            d.display_id,
            Some(d.display_name.clone()),
            Arc::new(AtomicU8::new(7)),
            VideoPacketFormat { kind: PackageType::KRaw, legacy_dynamic: false },
            CaptureSource::Auto,
            VirtualDisplayManager::new(),
            VideoEncoderConfig {
                width,
                height,
                fps: 30,
                backend: EncoderBackend::Software,
                ..Default::default()
            },
            0,
            sender,
            key_rx,
            stop_rx,
        );
        let packet = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        stop.send(true).unwrap();
        assert_eq!(packet.channel, 7);
        let mut decoder = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "h264",
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-f",
                "framemd5",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        decoder
            .stdin
            .take()
            .unwrap()
            .write_all(&packet.payload)
            .unwrap();
        let out = decoder.wait_with_output().unwrap();
        let md5 = String::from_utf8(out.stdout).unwrap();
        assert!(
            out.status.success()
                && md5.contains(&format!("{width}x{height}"))
                && md5.lines().any(|s| s.starts_with("0,")),
            "{md5}"
        );
        eprintln!(
            "{}: decoded {width}x{height} H.264 access unit on channel 7",
            d.display_name
        );
    }
}

/// A foreground slurp layer receives a real click. Only run on a test desktop.
#[test]
#[ignore = "moves the pointer and clicks into a temporary slurp layer on each monitor"]
fn live_niri_pointer() {
    use pico_connect_linux::{
        desktop::input::VirtualInputDevice, proto::ps_rpc::pico_connect::MotionEvent,
    };
    use std::{thread::sleep, time::Duration};
    let displays = detect_displays();
    let rects = detect_logical_rects();
    let mut input = VirtualInputDevice::try_open();
    input.set_layout(&displays);
    let mut other_mouse = VirtualInputDevice::try_open();
    other_mouse.set_layout(&displays);
    for (i, d) in displays.into_iter().enumerate() {
        let r = &rects[&d.display_name];
        let child = Command::new("timeout")
            .args(["4", "slurp", "-p", "-f", "%x %y"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = false;
        for _ in 0..30 {
            let layers = Command::new("niri")
                .args(["msg", "--json", "layers"])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&layers.stdout).contains("\"namespace\":\"selection\"") {
                ready = true;
                break;
            }
            sleep(Duration::from_millis(40));
        }
        assert!(ready, "slurp input layer not ready; refusing to click");
        sleep(Duration::from_millis(250));
        let mut ev = MotionEvent {
            display_id: d.display_id,
            normalized_x: 0.35,
            normalized_y: 0.62,
            ..Default::default()
        };
        if i == 0 && std::env::var_os("PICO_POINTER_HOVER").is_none() {
            // Another mouse positions the seat; an idle headset must not steal
            // its position before the button-only event that follows.
            let mut move_event = ev.clone();
            move_event.action_event = 2;
            other_mouse.handle_motion(&move_event);
            let mut passive = ev.clone();
            passive.normalized_x = 0.9;
            for action in [7, 9, 10] {
                passive.action_event = action;
                input.handle_motion(&passive);
            }
            use pico_connect_linux::proto::ps_rpc::pico_connect::{
                InputDeviceEvent, InputDeviceType,
            };
            let mut click = InputDeviceEvent {
                r#type: InputDeviceType::KInputDeviceMouse as i32,
                keycode: 1,
                down: true,
                ..Default::default()
            };
            other_mouse.handle_input_device(&click);
            click.down = false;
            other_mouse.handle_input_device(&click);
        } else {
            input.handle_motion(&ev);
        }
        sleep(Duration::from_millis(50));
        ev.action_event = 1;
        input.handle_motion(&ev);
        let out = child.wait_with_output().unwrap();
        let pos = String::from_utf8(out.stdout).unwrap();
        let xy: Vec<i32> = pos.split_whitespace().map(|s| s.parse().unwrap()).collect();
        let expected = (
            r.x + ((r.width - 1) as f32 * 0.35).round() as i32,
            r.y + ((r.height - 1) as f32 * 0.62).round() as i32,
        );
        eprintln!(
            "{}: expected {:?}, slurp received {:?}",
            d.display_name, expected, xy
        );
        assert!(
            out.status.success()
                && xy.len() == 2
                && (xy[0] - expected.0).abs() <= 1
                && (xy[1] - expected.1).abs() <= 1
        );
    }
}

#[tokio::test]
#[ignore = "requires niri native virtual output or VKMS setup, and a capture encoder"]
async fn live_niri_virtual_display_stream_and_input() {
    use pico_connect_linux::{
        desktop::capture::spawn_desktop_video_streamer,
        media::dynamic_packet::VideoPacketFormat,
        media::encoder::{CaptureSource, EncoderBackend, VideoEncoderConfig},
        proto::ps_rpc::{package_config::PackageType, pico_connect::DisplayType},
        transport::tcp::PeerSender,
    };
    use std::{
        sync::{Arc, atomic::AtomicU8},
        time::Duration,
    };
    use tokio::sync::{mpsc, watch};

    assert!(std::env::var_os("NIRI_SOCKET").is_some());
    let mgr = VirtualDisplayManager::new();
    let (vdisp, node_id) = mgr
        .create_virtual_display(1920, 1080, 60)
        .await
        .expect("create niri Virtual-* display (ensure vkms is loaded)");
    assert_eq!(
        vdisp.display_type,
        DisplayType::KDisplayTypePicoVirtual as i32
    );
    assert!(node_id.is_none());
    assert!(vdisp.display_name.starts_with("Virtual-") || vdisp.display_name.starts_with("PICO-Virtual-"));
    if std::env::var("PICO_NIRI_REQUIRE_NATIVE").is_ok_and(|value| value == "1") {
        assert!(vdisp.display_name.starts_with("PICO-Virtual-"));
    }

    let (ctrl, _) = mpsc::channel(4);
    let (video, mut rx) = mpsc::channel(16);
    let (_key, key_rx) = mpsc::channel(4);
    let (stop, stop_rx) = watch::channel(false);
    let sender = PeerSender::new(ctrl, video, "virtual display smoke test".into(), false);
    spawn_desktop_video_streamer(
        vdisp.display_id.clone(),
        None,
        Arc::new(AtomicU8::new(1)),
        VideoPacketFormat {
            kind: PackageType::KDynamic,
            legacy_dynamic: false,
        },
        CaptureSource::Auto,
        mgr.clone(),
        VideoEncoderConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            backend: EncoderBackend::Software,
            ..Default::default()
        },
        0,
        sender,
        key_rx,
        stop_rx,
    );

    let mut frames = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while frames < 5 && tokio::time::Instant::now() < deadline {
        if let Ok(Some(pkt)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
            && !pkt.payload.is_empty()
        {
            frames += 1;
        }
    }
    let _ = stop.send(true);
    assert!(
        frames >= 5,
        "expected >= 5 encoded frames from niri virtual display, got {frames}"
    );

    let resized = mgr
        .resize_virtual_display(&vdisp.display_id, 1280, 720)
        .await
        .expect("resize niri Virtual-* display");
    let res = resized.current_resolution.unwrap();
    assert_eq!((res.width, res.height), (1280.0, 720.0));
    assert_eq!(
        mgr.pipewire_capture_size(&vdisp.display_id).await,
        Some((1280, 720))
    );

    assert!(mgr.close_virtual_display(&vdisp.display_id).await);
}


#[test]
fn standalone_niri_native_lifecycle_does_not_elevate_or_adopt_other_outputs() {
    use std::{fs, os::unix::{fs::PermissionsExt, net::UnixListener}};
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("niri.sock");
    let _session = UnixListener::bind(&socket).unwrap();
    let state = tmp.path().join("state.json");
    let elevated = tmp.path().join("pkexec");
    let fake_niri = tmp.path().join("niri");
    fs::write(&fake_niri, include_str!("fixtures/niri_virtual_mock.py")).unwrap();
    fs::set_permissions(&fake_niri, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&elevated, "#!/bin/sh\n: > \"$TEST_ELEVATED\"\nexit 1\n").unwrap();
    fs::set_permissions(&elevated, fs::Permissions::from_mode(0o700)).unwrap();
    let marker = tmp.path().join("attempted-elevation");
    let path = std::env::join_paths(
        std::iter::once(tmp.path().to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    ).unwrap();
    let run = |kind: &str, require_native: bool, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_pico-connect-linux"))
            .arg("vd")
            .args(args)
            .env("PATH", &path)
            .env("NIRI_SOCKET", &socket)
            .env("XDG_RUNTIME_DIR", tmp.path())
            .env("TEST_STATE", &state)
            .env("TEST_ELEVATED", &marker)
            .env("TEST_NIRI", kind)
            .env("PICO_NIRI_REQUIRE_NATIVE", if require_native { "1" } else { "0" })
            .output()
            .unwrap()
    };
    let check = |output: std::process::Output| {
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    // Even when legacy VKMS setup would be possible, a failing native server
    // must never enter the privileged path or silently reuse another output.
    let failed = run("fail", false, &["create", "1200x1920"]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("native request rejected"));
    assert!(!marker.exists());
    assert!(check(run("native", true, &["list"])).lines().all(|s| !s.contains("external")));
    check(run("native", true, &["create", "1200x1920"]));
    let list = check(run("native", true, &["list"]));
    let name = list.lines().find_map(|line| line.split_whitespace().next()
        .filter(|name| name.starts_with("PICO-Virtual-"))).unwrap();
    assert!(list.contains("1200x1920@60.000Hz"), "{list}");
    assert!(!run("native", true, &["delete", "external"]).status.success());
    check(run("native", true, &["disable", name]));
    let list = check(run("native", true, &["list"]));
    assert!(list.contains(name) && !list.contains("1200x1920"));
    check(run("native", true, &["delete", name]));
    assert!(!check(run("native", true, &["list"])).contains(name));
    assert!(fs::read_to_string(&state).unwrap().contains("external"));
    let strict_stock = run("stock", true, &["create", "1200x1920"]);
    assert!(!strict_stock.status.success());
    assert!(String::from_utf8_lossy(&strict_stock.stderr).contains("PICO_NIRI_REQUIRE_NATIVE"));
    assert!(check(run("stock", false, &["list"])).contains("Virtual-1"));
    assert!(check(run("stock", false, &["create", "1200x1920"])).contains("Virtual-1"));
    assert!(!marker.exists());
}
