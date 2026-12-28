use super::*;

#[tokio::test]
#[ignore = "requires ffmpeg with libx264 and local TCP loopback"]
async fn desktop_restart_preserves_wire_sequence_with_software_capture_start_burst() {
    use crate::media::dynamic_packet::PicoDynamicHeader;
    use crate::media::encoder::annexb_is_keyframe;
    use tokio::io::AsyncReadExt;
    let (mut s, mut client, _rx) = loopback_stereo().await;
    start_burst(&mut s).await;
    for (id, channel) in [("3", 90), ("1", 91), ("2", 92)] {
        assert_eq!(s.pending_desktop.as_ref().unwrap().videos[0].display_id, id);
        let ack = compact_reply(&s, channel);
        deliver_ack(&mut s, &ack).await;
        assert!(s.active_desktop.contains_key(id));
    }
    assert!(s.pending_desktop.is_none());
    let format = s.cfg.media_package(None);
    let mut ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    tokio::time::timeout(Duration::from_secs(12), async {
        while seen.len() < 3 || ids.len() < 3 {
            let channel = client.read_u8().await.unwrap();
            let mut bytes = vec![0; client.read_u32().await.unwrap() as usize];
            client.read_exact(&mut bytes).await.unwrap();
            if channel == 1 {
                let em = EventMessage::decode(bytes.as_slice()).unwrap();
                if em.event_type == event_types::START_DISPLAY_STREAMING_RESP.as_bytes() {
                    let r = StartDisplayStreamingResponse::decode(em.contents.as_slice()).unwrap();
                    assert_eq!(r.result.unwrap().result_code, 0);
                    assert_eq!(r.streaming_params[0].display_id, r.request_id);
                    ids.push(r.request_id);
                }
            } else if seen.insert(channel) {
                assert!((90..=92).contains(&channel));
                let (_, au) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                assert_eq!(annexb_is_keyframe(VideoCodecType::KH264, au), Some(true));
            }
        }
    }).await.unwrap();
    assert_eq!(ids, ["3", "1", "2"]);
    s.stop_desktop_streaming();
}

#[tokio::test]
#[ignore = "requires ffmpeg with libx264 and local TCP loopback"]
async fn desktop_restart_preserves_wire_sequence_with_software_capture_1080p60_motion() {
    use crate::media::dynamic_packet::PicoDynamicHeader;
    use crate::media::encoder::CaptureSource;
    use crate::transport::tcp::DesktopEncoderObservation;
    use tokio::io::AsyncReadExt;
    let (mut session, mut client, _rx) = loopback_stereo().await;
    session.cfg.app_version_name = Some("10.6.7".into());
    session.cfg.capture_source = CaptureSource::TestPattern;
    session.cfg.encoder_backend = EncoderBackend::Software;
    session.cfg.codec = VideoCodecType::KH264;
    session.cfg.package_type = PackageType::KDynamic;
    let id = b"test-output".to_vec();
    let format = session.cfg.media_package(None);
    let original = DesktopEncoderObservation::new(format);
    session.desktop_video_streams.insert("test".into(), VideoStream {
        stream_id: id.clone(),
        connection_config: Some(ConnectionConfig { channel: 5, ..Default::default() }),
        video_codec_config: Some(VideoCodecConfig::default()),
        ..Default::default()
    });
    session.active_desktop.insert("test".into(), ActiveStreamGroup {
        stop_tx: watch::channel(false).0, channels: vec![5], desktop_encoder: Some(original),
    });
    session.video_tx_channels.insert(id.clone(), (Arc::new(AtomicU8::new(9)), mpsc::channel(1).0));
    assert_eq!(session.restart_active_desktop_stream("test", 1920, 1080, 60, 20_000), Some(true));
    let mut frames = Vec::new();
    let mut samples = Vec::new();
    let mut prev = 0;
    const COUNT: usize = 120;
    tokio::time::timeout(Duration::from_secs(20), async {
        for _ in 0..COUNT {
            assert_eq!(client.read_u8().await.unwrap(), 9);
            let mut bytes = vec![0; client.read_u32().await.unwrap() as usize];
            client.read_exact(&mut bytes).await.unwrap();
            samples.push(std::time::Instant::now());
            let (head, au) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
            assert!(head.frame_index > prev);
            prev = head.frame_index;
            frames.extend_from_slice(au);
        }
    }).await.unwrap();
    session.stop_desktop_streaming();
    // FFmpeg -re may emit an initial half-second burst. Report steady
    // intervals separately; hosted runner timing is not a hardware SLA.
    let mut gaps: Vec<_> = samples[40..].windows(2).map(|t| (t[1] - t[0]).as_micros()).collect();
    gaps.sort_unstable();
    eprintln!("1080p60 TCP: received {COUNT}, span {:?}, post-warmup p50/p95/max gaps (us): {}/{}/{}",
        samples[COUNT-1]-samples[0], gaps[gaps.len()/2], gaps[gaps.len()*95/100], gaps.last().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("motion.h264");
    std::fs::write(&path, frames).unwrap();
    let decode = std::process::Command::new("ffmpeg")
        .args(["-v","error","-xerror","-i"]).arg(path)
        .args(["-fps_mode","passthrough","-f","framecrc","-"]).output().unwrap();
    assert!(decode.status.success(), "{}", String::from_utf8_lossy(&decode.stderr));
    let report = String::from_utf8(decode.stdout).unwrap();
    assert!(report.contains("1920x1080"));
    assert_eq!(report.lines().filter(|l| l.starts_with("0,")).count(), COUNT);
}

#[tokio::test]
#[ignore = "requires ffmpeg with libx264 and local TCP loopback"]
async fn desktop_restart_preserves_wire_sequence_with_software_capture() {
    use crate::media::dynamic_packet::PicoDynamicHeader;
    use crate::media::encoder::{CaptureSource, annexb_is_keyframe};
    use crate::transport::tcp::DesktopEncoderObservation;
    use tokio::io::AsyncReadExt;
    let (mut session, mut client, _rx) = loopback_stereo().await;
    session.cfg.app_version_name = Some("10.6.7".into());
    session.cfg.capture_source = CaptureSource::TestPattern;
    session.cfg.encoder_backend = EncoderBackend::Software;
    session.cfg.codec = VideoCodecType::KH264;
    session.cfg.package_type = PackageType::KDynamic;
    let id = b"test-output".to_vec();
    let format = session.cfg.media_package(None);
    let original = DesktopEncoderObservation::new(format);
    session.desktop_video_streams.insert("test".into(), VideoStream {
        stream_id: id.clone(),
        connection_config: Some(ConnectionConfig { channel: 5, ..Default::default() }),
        video_codec_config: Some(VideoCodecConfig::default()),
        ..Default::default()
    });
    session.active_desktop.insert("test".into(), ActiveStreamGroup {
        stop_tx: watch::channel(false).0, channels: vec![5], desktop_encoder: Some(original),
    });
    session.video_tx_channels.insert(id.clone(), (Arc::new(AtomicU8::new(9)), mpsc::channel(1).0));
    let mut previous = 0;
    for rate in [4_000, 6_000, 5_000] {
        assert_eq!(session.restart_active_desktop_stream("test", 320, 240, 15, rate), Some(true));
        assert_eq!(session.desktop_video_streams["test"].stream_id, id);
        let read = async {
            for _ in 0..3 {
                let channel = client.read_u8().await.unwrap();
                assert_eq!(channel, 9);
                let len = client.read_u32().await.unwrap() as usize;
                let mut bytes = vec![0; len];
                client.read_exact(&mut bytes).await.unwrap();
                let (header, au) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                assert!(header.frame_index > previous);
                previous = header.frame_index;
                if annexb_is_keyframe(VideoCodecType::KH264, au) == Some(true) {
                    return;
                }
            }
            panic!("no fresh IDR");
        };
        tokio::time::timeout(Duration::from_secs(5), read).await.unwrap();
    }
    // Exercise the real switch entry point while libx264 continues sending
    // on the old channel. Neither a pending nor a negative ACK may stop it.
    session.remote_switch_channel = Some(1);
    session.app_connected = true;
    session.active_audio_streams.push(Default::default());
    session.displays.push(DisplayInfo {
        display_id: "test".into(), display_name: "DP-1".into(), connected: true,
        display_type: DisplayType::KDisplayTypePhysical as i32, ..Default::default()
    });
    session.desktop_demands.insert("test".into(), 5_000);
    session.adaptive_resolutions.insert("test".into(),
        crate::desktop::dynamic_resolution::AdaptiveResolution::new((320,240), Instant::now()));
    let req = StartDisplayStreamingRequest {
        request_id: "replace".into(),
        streaming_params: vec![DisplayStreamingParam {
            display_id: "test".into(), bitrate_kbps: 6_000, frame_rate: 15, ..Default::default()
        }],
    };
    let kind = event_types::START_DISPLAY_STREAMING_REQ;
    session.dispatch_switch_event(kind, &make_event_message(kind, &req), None, 1).await.unwrap();
    let mut reject = desktop_ack(&session);
    reject.result = err_result(-1, "rejected");
    for reject_now in [false, true] {
        if reject_now { deliver_ack(&mut session, &reject).await; }
        let read = async {
            let mut frames = 0;
            while frames < 3 {
                let channel = client.read_u8().await.unwrap();
                let len = client.read_u32().await.unwrap() as usize;
                let mut bytes = vec![0; len];
                client.read_exact(&mut bytes).await.unwrap();
                if channel == 1 { continue; }
                assert_eq!(channel, 9);
                let (header, _) = PicoDynamicHeader::parse_versioned(&bytes, format.legacy_dynamic).unwrap();
                assert!(header.frame_index > previous);
                previous = header.frame_index;
                frames += 1;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), read).await.unwrap();
        assert_eq!(session.desktop_video_streams["test"].stream_id, id);
    }
    session.stop_desktop_video_only(None);
}

#[tokio::test]
async fn qsv_desktop_depth_tracks_protocol_without_changing_vr() {
    let (mut session, _client, _rx) = loopback_stereo().await;
    session.cfg.encoder_backend = EncoderBackend::Qsv;
    session.cfg.codec = VideoCodecType::KH265;
    session.cfg.qsv_color.p010 = true;
    session.cfg.qsv_color.full_range = true;
    for (version, ten) in [("10.6.6", false), ("10.6.7", false), ("20.6.7", true)] {
        session.cfg.app_version_name = Some(version.into());
        let enc = session.desktop_encoder_config(900, 1440, 60, 4000);
        assert_eq!(enc.bit_depth_10, ten);
        assert!(enc.qsv_color.full_range);
        assert_eq!(session.cfg.effective_bit_depth(), 8);
    }
    session.cfg.capture_source = CaptureSource::PipeWire;
    assert!(!session.desktop_qsv_10bit());
}

fn display(id: &str, khz: i32) -> DisplayInfo {
    DisplayInfo {
        display_id: id.into(),
        refresh_rate_khz: khz,
        ..Default::default()
    }
}

#[test]
fn reported_refresh_rate_follows_the_desktop_frame_rate() {
    let out = cap_refresh_rates(
        &[display("1", 240_000), display("2", 60_000), display("3", 0)],
        90,
    );
    let rates: Vec<i32> = out.iter().map(|d| d.refresh_rate_khz).collect();
    assert_eq!(rates, [90_000, 60_000, 90_000]);
    assert_eq!(out[0].display_id, "1");

    let auto = cap_refresh_rates(
        &[
            display("1", 240_000),
            display("2", 120_006),
            display("3", 60_002),
            display("4", 0),
        ],
        0,
    );
    let auto_rates: Vec<i32> = auto.iter().map(|d| d.refresh_rate_khz).collect();
    assert_eq!(auto_rates, [240_000, 120_006, 60_002, 60_000]);
}

#[test]
fn padded_input_compensation_is_default_and_independent_of_render_geometry() {
    use std::ffi::OsStr;
    assert!(desktop_coded_input(None));
    assert!(desktop_coded_input(Some(OsStr::new("1"))));
    assert!(!desktop_coded_input(Some(OsStr::new("0"))));
    let geometry = DesktopStreamGeometry::new(1200, 16, true, desktop_coded_input(None));
    assert_eq!(geometry.render_width, 1200);
    assert_eq!(geometry.coded_width, 1216);
    assert_eq!(geometry.input_pad, 16);
    assert_eq!(DesktopStreamGeometry::new(2560, 0, true, desktop_coded_input(None)).input_pad, 0);
}

#[test]
fn native_portrait_geometry_keeps_all_pixels_and_black_padding() {
    for requested in [1200., 1216.] {
        assert_eq!(fit_desktop_content(requested, 1920., 1200, 1920), (1200, 1920));
    }
    assert_eq!(fit_desktop_content(600., 960., 1200, 1920), (600, 960));
    assert_eq!(fit_desktop_content(2560., 1600., 2560, 1600), (2560, 1600));
    let pad = nvenc_hevc_pad_right(1200, VideoCodecType::KH265, EncoderBackend::Nvenc);
    assert_eq!(DesktopStreamGeometry::new(1200, pad, true, false), DesktopStreamGeometry {
        coded_width: 1216, render_width: 1200, pad_right: 16, input_pad: 0,
    });
    assert_eq!(DesktopStreamGeometry::new(1200, pad, true, true).input_pad, 16);
    assert_eq!(DesktopStreamGeometry::new(1200, pad, false, false), DesktopStreamGeometry {
        coded_width: 1216, render_width: 1216, pad_right: 16, input_pad: 16,
    });
    assert_eq!(DesktopStreamGeometry::new(2560, 0, true, false), DesktopStreamGeometry {
        coded_width: 2560, render_width: 2560, pad_right: 0, input_pad: 0,
    });
}

#[test]
fn nvenc_hevc_pads_non_32_aligned_portrait_width_to_32() {
    assert_eq!(
        nvenc_hevc_pad_right(1200, VideoCodecType::KH265, EncoderBackend::Nvenc),
        16
    );
    assert_eq!(
        nvenc_hevc_pad_right(1080, VideoCodecType::KH265, EncoderBackend::Nvenc),
        8
    );
    assert_eq!(
        nvenc_hevc_pad_right(1920, VideoCodecType::KH265, EncoderBackend::Nvenc),
        0
    );
    assert_eq!(
        nvenc_hevc_pad_right(1200, VideoCodecType::KH264, EncoderBackend::Nvenc),
        0
    );
    assert_eq!(
        nvenc_hevc_pad_right(1200, VideoCodecType::KH265, EncoderBackend::Vaapi),
        0
    );
}
