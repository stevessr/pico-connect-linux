//! End-to-end X11 capture -> production encoder -> PICO 4 packet -> FFmpeg decode.
use super::*;
use pico_connect_linux::{
    desktop::{capture::spawn_desktop_video_streamer, virtual_display::VirtualDisplayManager},
    media::{dynamic_packet::VideoPacketFormat, encoder::*},
    proto::ps_rpc::video_codec_config::VideoCodecType::{self, KH264, KH265},
    transport::{TransportPacket, tcp::PeerSender},
};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
use tokio::sync::{mpsc, watch};
use x11rb::protocol::xproto::{ChangeGCAux, CreateGCAux, Rectangle};

fn paint(
    conn: &x11rb::rust_connection::RustConnection,
    root: u32,
    flip: bool,
) -> anyhow::Result<()> {
    let gc = conn.generate_id()?;
    conn.create_gc(gc, root, &CreateGCAux::new())?.check()?;
    for (i, color) in [0xe02020, 0x20d020, 0x2020f0, 0xe0e0e0]
        .into_iter()
        .enumerate()
    {
        let index = if flip { 3 - i } else { i };
        conn.change_gc(gc, &ChangeGCAux::new().foreground(color))?;
        conn.poly_fill_rectangle(
            root,
            gc,
            &[Rectangle {
                x: (index % 2) as i16 * 1920,
                y: (index / 2) as i16 * 1080,
                width: 1920,
                height: 1080,
            }],
        )?
        .check()?;
    }
    conn.free_gc(gc)?.check()?;
    Ok(())
}

fn check_picture(
    data: &[u8],
    codec: VideoCodecType,
    w: usize,
    h: usize,
    flip: bool,
) -> anyhow::Result<()> {
    assert_eq!(annexb_is_keyframe(codec, data), Some(true));
    let demux = if codec == KH265 { "hevc" } else { "h264" };
    let mut child = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-xerror",
            "-f",
            demux,
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(data)?;
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout.len(), w * h * 3);
    for y in [8, h / 4, h * 3 / 4, h - 9] {
        for x in [8, w / 4, w * 3 / 4, w - 9] {
            let index = usize::from(x >= w / 2) + 2 * usize::from(y >= h / 2);
            let expected = if flip { 3 - index } else { index };
            let offset = (y * w + x) * 3;
            for c in 0..3 {
                let value = out.stdout[offset + c];
                assert!(
                    if expected == 3 || expected == c {
                        value > 155
                    } else {
                        value < 95
                    },
                    "wrong quadrant at ({x},{y}) RGB={:?}",
                    &out.stdout[offset..offset + 3]
                );
            }
        }
    }
    Ok(())
}

async fn receive(
    rx: &mut mpsc::Receiver<TransportPacket>,
    id: u32,
) -> anyhow::Result<TransportPacket> {
    let p = tokio::time::timeout(Duration::from_secs(6), rx.recv())
        .await?
        .ok_or_else(|| anyhow::anyhow!("encoder stopped before frame {id}"))?;
    assert!(p.payload.len() > 52);
    assert_eq!(p.payload[..4], id.to_be_bytes());
    assert_eq!(p.payload[16..20], 1f32.to_le_bytes());
    assert!(i64::from_be_bytes(p.payload[32..40].try_into()?) > 0);
    assert_eq!(p.payload[40..48], [0; 8]);
    assert!(p.payload[48..].starts_with(&[0, 0, 0, 1]) || p.payload[48..].starts_with(&[0, 0, 1]));
    Ok(p)
}

async fn stream(
    codec: VideoCodecType,
    backend: EncoderBackend,
    width: u32,
    height: u32,
    fps: u32,
    recovery: bool,
) -> anyhow::Result<()> {
    let (conn, root) = isolated_display()?;
    // Keep the visible X11 cursor off all colour samples.
    conn.warp_pointer(0u32, root, 0, 0, 0, 0, 1920, 1080)?
        .check()?;
    paint(&conn, root, false)?;
    let display = detect_displays().remove(0);
    let (ctrl, _) = mpsc::channel(1);
    let (tx, mut rx) = mpsc::channel(256);
    let sender = PeerSender::new(ctrl, tx, "xvfb".into(), false);
    let (kf, requests) = mpsc::channel(8);
    let (stop, stopped) = watch::channel(false);
    let channel = Arc::new(AtomicU8::new(2));
    let (width, height) = align_stream_size(codec, width, height);
    spawn_desktop_video_streamer(
        display.display_id,
        Some(display.display_name),
        channel.clone(),
        VideoPacketFormat {
            kind: pico_connect_linux::proto::ps_rpc::package_config::PackageType::KDynamic,
            legacy_dynamic: true,
        },
        CaptureSource::X11,
        VirtualDisplayManager::new(),
        VideoEncoderConfig {
            width,
            height,
            codec,
            backend,
            fps,
            gop: fps * 30,
            bitrate_kbps: 4000,
            bit_depth_10: false,
            ..Default::default()
        },
        0,
        sender,
        requests,
        stopped,
    );
    let first = receive(&mut rx, 1).await?;
    assert_eq!(first.channel, 2);
    check_picture(
        &first.payload[48..],
        codec,
        width as usize,
        height as usize,
        false,
    )?;
    if recovery {
        paint(&conn, root, true)?;
        channel.store(7, Ordering::Relaxed);
        kf.send(()).await?;
        let mut recovered = false;
        for i in 2..=120 {
            let p = receive(&mut rx, i).await?;
            if p.channel == 7 && annexb_is_keyframe(codec, &p.payload[48..]) == Some(true) {
                check_picture(
                    &p.payload[48..],
                    codec,
                    width as usize,
                    height as usize,
                    true,
                )?;
                recovered = true;
                break;
            }
        }
        assert!(recovered, "missing fresh IDR on reassigned channel");
    }
    stop.send(true)?;
    tokio::time::timeout(Duration::from_secs(3), async {
        while rx.recv().await.is_some() {}
    })
    .await?;
    Ok(())
}

macro_rules! picture {
    ($case:ident,$codec:expr,$backend:ident,$w:literal,$h:literal,$fps:literal,$recover:literal) => {
        #[tokio::test]
        #[ignore = "disposable 4K Xvfb plus FFmpeg"]
        async fn $case() -> anyhow::Result<()> {
            stream($codec, EncoderBackend::$backend, $w, $h, $fps, $recover).await
        }
    };
}
picture!(
    hevc_1080p_channel_change_and_idr,
    KH265,
    Nvenc,
    1920,
    1080,
    60,
    true
);
picture!(
    avc_720p_software_recovery,
    KH264,
    Software,
    1280,
    720,
    30,
    true
);
picture!(hevc_native_4k_padding, KH265, Nvenc, 3840, 2160, 30, false);
picture!(avc_1080p_60, KH264, Nvenc, 1920, 1080, 60, false);
picture!(hevc_1440p_30, KH265, Nvenc, 2560, 1440, 30, false);
picture!(avc_minimum_15, KH264, Software, 320, 240, 15, false);
