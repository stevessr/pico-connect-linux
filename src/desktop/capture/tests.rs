use tokio::io::{AsyncReadExt, AsyncWriteExt};
use std::process::Stdio;
use std::sync::Arc;

use tokio::sync::{mpsc, watch};

use super::pipewire::{
    Reconnect, inherit_portal_fd, insert_gdp_framing, pipewire_encoder, pipewire_input_caps,
    supports_gst_nvenc, vaapi_gst_args, vbv_kbps,
};
use super::screencopy::{
    OutputTransform, direct_nvenc_args, dmabuf_args, run_qsv_until_fallback,
    should_skip_dmabuf_for_intel_hevc, vaapi_dmabuf_device_eligible,
};
use super::*;
use crate::desktop::virtual_display::PipeWireCrop;
use crate::media::encoder::{EncoderBackend, VideoEncoderConfig, build_ffmpeg_encoder_args};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;

#[test]
fn portal_fd_survives_exec_even_when_already_three() {
    use std::os::unix::process::CommandExt;
    use std::os::fd::AsRawFd;
    let mut file = tempfile::NamedTempFile::new().unwrap();
    std::io::Write::write_all(&mut file, b"portal").unwrap();
    let input = file.reopen().unwrap();
    let fd = input.as_raw_fd();
    let mut cmd = std::process::Command::new("cat");
    cmd.arg("/proc/self/fd/3");
    // Mimic a CLOEXEC portal descriptor already numbered 3 in the child.
    unsafe {
        cmd.pre_exec(move || {
            inherit_portal_fd(fd)?;
            if libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            inherit_portal_fd(3)
        });
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"portal");
}

#[test]
fn desktop_recovery_timeout_covers_one_gop_and_is_bounded() {
    assert_eq!(super::desktop_idr_recovery_timeout(60, 60), std::time::Duration::from_millis(1250));
    assert_eq!(super::desktop_idr_recovery_timeout(45, 90), std::time::Duration::from_millis(750));
    assert_eq!(super::desktop_idr_recovery_timeout(u32::MAX, 0), std::time::Duration::from_secs(2));
}

#[test]
fn pipewire_retry_negotiates_dmabuf_without_changing_pacing() {
    assert_eq!(pipewire_input_caps(false, 165), "video/x-raw,max-framerate=165/1");
    assert_eq!(pipewire_input_caps(true, 165), "video/x-raw(memory:DMABuf),max-framerate=165/1");
}

#[tokio::test]
async fn pipewire_reconnect_stops_on_watch_close_or_budget_exhaustion() {
    let (tx, mut rx) = tokio::sync::watch::channel(false);
    let mut reconnect = Reconnect::new();
    reconnect.recent.extend([std::time::Instant::now(); Reconnect::MAX_PER_WINDOW]);
    assert!(!reconnect.should_retry(&mut rx, "test").await);
    reconnect.recent.clear();
    drop(tx);
    assert!(!reconnect.should_retry(&mut rx, "test").await);
}

use crate::media::encoder::VideoFrameSplitter;

#[cfg(native_qsv)]
#[tokio::test]
async fn qsv_output_loss_unknown_then_absent_does_not_start_external_encoder() {
    use crate::desktop::{native_qsv::OutputUnknown, native_screencopy::OutputUnavailable};
    use std::sync::atomic::AtomicUsize;
    let (_quit, mut stop) = watch::channel(false);
    let peer = PeerSender::new(mpsc::channel(1).0, mpsc::channel(1).0, "test".into(), false);
    let probes = Arc::new(AtomicUsize::new(0));
    let count = probes.clone();
    let result = run_qsv_until_fallback(
        "test", &peer, &AtomicU8::new(3), &mut stop, mpsc::channel(1).1, 12, move |_, index| {
            assert_eq!(*index, 12);
            match count.fetch_add(1, Ordering::Relaxed) {
                0 => Err(anyhow::anyhow!("IPC error").context(OutputUnknown)),
                1 => Err(OutputUnavailable.into()),
                _ => anyhow::bail!("output present; genuine encoder error"),
            }
        },
    ).await;
    assert_eq!(probes.load(Ordering::Relaxed), 3);
    assert_eq!(result.unwrap().1, 12);
}

#[cfg(native_qsv)]
#[tokio::test]
async fn qsv_output_loss_resumes_same_stream_then_allows_encoder_fallback() {
    use crate::desktop::native_screencopy::OutputUnavailable;
    use crate::transport::tcp::DesktopEncoderObservation;
    let format = VideoPacketFormat { kind: PackageType::KDynamic, legacy_dynamic: true };
    let (tx, mut rx) = mpsc::channel(4);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false)
        .observing_desktop_encoder(DesktopEncoderObservation::new(format));
    let worker = peer.clone();
    let (_quit, mut stop) = watch::channel(false);
    let (force, requests) = mpsc::channel(1);
    force.send(()).await.unwrap();
    let (mut requests, next) = run_qsv_until_fallback(
        "test", &peer, &AtomicU8::new(3), &mut stop, requests, 1, move |_, index| {
            let tx = worker.for_desktop_encoder(EncoderBackend::Qsv, None);
            let packet = Bytes::copy_from_slice(&index.to_be_bytes());
            if *index == 1 {
                assert!(tx.try_send_native_desktop_frame(3, packet, true, 90));
                *index += 1;
                return Err(OutputUnavailable.into());
            }
            assert!(!tx.try_send_native_desktop_frame(3, packet.clone(), false, 90));
            assert!(tx.try_send_native_desktop_frame(3, packet, true, 90));
            *index += 1;
            anyhow::bail!("independent encoder error")
        },
    ).await.unwrap();
    assert_eq!(next, 3);
    assert!(requests.try_recv().is_ok());
    for n in 1..=2_u32 {
        let packet = rx.try_recv().unwrap();
        assert_eq!(packet.channel, 3);
        assert_eq!(packet.payload[..], n.to_be_bytes());
    }
}

#[cfg(native_qsv)]
#[tokio::test]
async fn qsv_output_loss_stop_cancels_backoff_without_fallback() {
    let (quit, mut stop) = watch::channel(false);
    let peer = PeerSender::new(mpsc::channel(1).0, mpsc::channel(1).0, "test".into(), false);
    let (notify, mut started) = mpsc::channel(1);
    let ch = AtomicU8::new(3);
    let retry = run_qsv_until_fallback(
        "test", &peer, &ch, &mut stop, mpsc::channel(1).1, 1, move |_, _| {
            notify.try_send(()).unwrap();
            Err(super::super::native_screencopy::OutputUnavailable.into())
        },
    );
    let (result, ()) = tokio::join!(retry, async {
        started.recv().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        quit.send(true).unwrap();
    });
    assert!(result.is_none());
    assert!(started.try_recv().is_err());
}

#[test]
fn desktop_restart_raw_requires_a_codec_specific_sync_picture() {
    use crate::transport::tcp::DesktopEncoderObservation;
    let format = VideoPacketFormat { kind: PackageType::KRaw, legacy_dynamic: false };
    let (tx, mut rx) = mpsc::channel(4);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
    let cases: [(VideoCodecType, &[u8], &[u8]); 3] = [
        (VideoCodecType::KAv1, &[0x12, 0, 0x32, 1, 0x30],
            &[0x12, 0, 0x0a, 2, 0, 0, 0x32, 2, 0x14, 0]),
        (VideoCodecType::KH264, &[0, 0, 1, 0x41, 1], &[0, 0, 1, 0x65, 1]),
        (VideoCodecType::KH265, &[0, 0, 1, 0x02, 1], &[0, 0, 1, 0x26, 1]),
    ];
    for (codec, inter, key) in cases {
        let old = DesktopEncoderObservation::new(format);
        let sender = peer.observing_desktop_encoder(peer.restart_desktop_encoder(&old, 7));
        let (mut index, mut aus, mut sent, mut last, mut wait) = (1, 0, 0, 0, true);
        for au in [inter, key, inter] {
            emit_desktop_au(
                Bytes::copy_from_slice(au), codec, 60, format, &mut index,
                &mut aus, &mut sent, &AtomicU8::new(7), &sender, &mut last,
                &mut wait, "test", None,
            );
        }
        assert_eq!(sent, 2, "{codec:?}");
        assert_eq!(rx.try_recv().unwrap().payload.as_ref(), key);
        assert_eq!(rx.try_recv().unwrap().payload.as_ref(), inter);
        assert!(rx.try_recv().is_err());
    }
    for malformed in [&[0x0a, 1, 0][..], &[0x32, 2, 0x10], &[0x32, 1, 0x80],
        &[0x32, 0x80], &[0x32, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80]]
    {
        assert!(!is_desktop_keyframe_au(VideoCodecType::KAv1, malformed));
    }
}

#[test]
fn live_meter_counts_complete_ivf_frames_without_annex_b_start_codes() {
    let mut ivf = vec![0u8; 32];
    ivf[..4].copy_from_slice(b"DKIF");
    let obu = [0x12, 0x00, 0x32, 0x01, 0x10];
    ivf.extend_from_slice(&(obu.len() as u32).to_le_bytes());
    ivf.extend_from_slice(&[0; 8]);
    ivf.extend_from_slice(&obu);
    let mut splitter = VideoFrameSplitter::new(VideoCodecType::KAv1);
    assert!(splitter.push(&ivf[..45]).is_empty());
    let mut frames = splitter.push(&ivf[45..]);
    assert_eq!(frames.len(), 1);
    let sink = PeerSender::benchmark_sink((0, 0));
    let (mut index, mut aus, mut sent, mut last, mut wait) = (1, 0, 0, 0, true);
    emit_desktop_au(
        frames.pop().unwrap(), VideoCodecType::KAv1, 60,
        crate::session::ServerConfig::default().media_package(None),
        &mut index, &mut aus, &mut sent, &AtomicU8::new(1), &sink, &mut last,
        &mut wait, "local", None,
    );
    assert_eq!(sink.video_counts(1), (1, obu.len() as u64));
    assert_eq!((index, aus, sent), (2, 1, 1));
}

#[test]
fn main10_never_benchmarks_the_eight_bit_gstreamer_pipeline() {
    let cfg = VideoEncoderConfig {
        codec: VideoCodecType::KH265,
        backend: EncoderBackend::Nvenc,
        ..Default::default()
    };
    assert!(supports_gst_nvenc(&cfg, cfg.backend, true));
    let cfg = VideoEncoderConfig { bit_depth_10: true, ..cfg };
    assert!(!supports_gst_nvenc(&cfg, cfg.backend, true));
    let (_, _, args) = build_ffmpeg_encoder_args(&cfg, cfg.backend, None);
    assert!(args.windows(2).any(|w| w == ["-pix_fmt", "p010le"]));
    assert!(args.windows(2).any(|w| w == ["-profile:v", "main10"]));
}

#[test]
fn niri_gpu_route_preserves_virtual_and_padded_output_geometry() {
    let cfg = VideoEncoderConfig {
        codec: VideoCodecType::KH265,
        ..Default::default()
    };
    assert!(niri_gpu_candidate(true, false, 0, &cfg));
    assert!(!niri_gpu_candidate(false, false, 0, &cfg));
    assert!(!niri_gpu_candidate(true, true, 0, &cfg));
    assert!(!niri_gpu_candidate(true, false, 16, &cfg));
    let hdr = VideoEncoderConfig { bit_depth_10: true, ..cfg };
    assert!(!niri_gpu_candidate(true, false, 0, &hdr));
}

#[test]
fn dmabuf_pipeline_uses_only_gpu_filters_and_the_compositors_device() {
    let cfg = VideoEncoderConfig {
        width: 900,
        height: 1440,
        ..Default::default()
    };
    for (name, size, rotate) in [
        ("Normal", "900:h=1440", ""),
        ("90", "1440:h=900", ",transpose_vaapi=dir=clock"),
        ("180", "900:h=1440", ",transpose_vaapi=dir=reversal"),
    ] {
        let args = dmabuf_args(&cfg, "DP-1", OutputTransform::parse(name).unwrap(), true);
        assert!(args.contains(&format!(
            "scale_vaapi=w={size}:format=nv12:mode=fast{rotate}"
        )));
        assert!(args.contains(&"h264_vaapi".into()));
        assert!(args.windows(2).any(|p| p == ["-p", "low_power=1"]));
        assert!(args.windows(2).any(|p| p == ["-p", "rc_mode=CBR"]));
        assert!(args.windows(2).any(|p| p == ["-p", "g=30"]));
        assert!(
            !args
                .iter()
                .any(|s| matches!(s.as_str(), "-d" | "--no-dmabuf")
                    || s.contains("hwupload")
                    || s.contains("hwdownload"))
        );
    }
    assert!(OutputTransform::parse("unknown").is_none());
}

#[test]
fn dmabuf_args_support_explicit_device_p010_and_av1() {
    let hevc10 = VideoEncoderConfig {
        width: 1920,
        height: 1080,
        codec: VideoCodecType::KH265,
        bit_depth_10: true,
        device: Some("/dev/dri/renderD128".into()),
        backend: EncoderBackend::Vaapi,
        ..Default::default()
    };
    let args10 = dmabuf_args(&hevc10, "eDP-1", OutputTransform::parse("Normal").unwrap(), true);
    assert!(args10.contains(&"scale_vaapi=w=1920:h=1080:format=p010:mode=fast".into()));
    assert!(args10.windows(2).any(|p| p == ["-d", "/dev/dri/renderD128"]));
    assert!(args10.windows(2).any(|p| p == ["-p", "profile=main10"]));
    assert!(args10.windows(2).any(|p| p == ["-p", "low_power=1"]));
    assert!(args10.contains(&"hevc_vaapi".into()));

    let av1 = VideoEncoderConfig {
        width: 1920,
        height: 1080,
        codec: VideoCodecType::KAv1,
        device: Some("/dev/dri/renderD128".into()),
        backend: EncoderBackend::Vaapi,
        ..Default::default()
    };
    let args_av1 = dmabuf_args(&av1, "eDP-1", OutputTransform::parse("Normal").unwrap(), true);
    assert!(args_av1.contains(&"av1_vaapi".into()));
    assert!(args_av1.windows(2).any(|p| p == ["-m", "ivf"]));
    assert!(args_av1.windows(2).any(|p| p == ["-d", "/dev/dri/renderD128"]));
    assert!(!args_av1.windows(2).any(|p| p == ["-p", "low_power=1"]));
    assert!(!vaapi_dmabuf_device_eligible(Some("GPU-00000000-0000-0000-0000-000000000000")));
    assert!(vaapi_dmabuf_device_eligible(None));
}

#[test]
fn vaapi_gst_args_stay_zero_copy_on_dmabuf() {
    let h265 = vaapi_gst_args(42, true, 1920, 1080, 60, 20_000, VideoCodecType::KH265, true).unwrap();
    assert!(h265.contains(&"video/x-raw(memory:DMABuf),max-framerate=60/1".into()));
    assert!(h265.contains(&"vapostproc".into()));
    assert!(h265.contains(&"vah265lpenc".into()));
    assert!(h265.contains(&"gdppay".into()));
    assert!(!h265.iter().any(|s| s.contains("gldownload") || s.contains("hwupload")));
    assert!(vaapi_gst_args(42, false, 1920, 1080, 60, 20_000, VideoCodecType::KAv1, true).is_none());
}

#[test]
fn nvenc_scales_before_rotation_and_bounds_keyframe_wait() {
    let cfg = VideoEncoderConfig {
        width: 900,
        height: 1440,
        fps: 30,
        codec: VideoCodecType::KH265,
        ..Default::default()
    };
    for (name, size) in [("90", "1440:900"), ("Normal", "900:1440")] {
        let tf = OutputTransform::parse(name).unwrap();
        let args = direct_nvenc_args(&cfg, "DP-1", tf, 0);
        assert!(args.windows(2).any(|p| p == ["-B", "30"]));
        assert!(!args.iter().any(|s| s == "-r"));
        assert!(args.contains(&format!("fps=30,scale={size}:flags=fast_bilinear")));
        for opt in [
            format!("g={}", keyframe_interval(cfg.fps)),
            format!("bufsize={}k", vbv_kbps(cfg.bitrate_kbps, cfg.fps)),
            "delay=0".into(),
            "rc-lookahead=0".into(),
            "forced-idr=1".into(),
        ] {
            assert!(
                args.windows(2).any(|p| p[0] == "-p" && p[1] == opt),
                "missing -p {opt}"
            );
        }
        // Rate control is re-asserted last so a frame-property change cannot leave the
        // encoder pacing with a stale VBV sized from wf-recorder's 1 fps start.
        let tail = args.last().unwrap();
        assert!(tail.starts_with("rc=cbr|"), "unexpected tail {tail}");
        assert!(tail.contains("|delay=0|rc-lookahead=0"));
        assert!(tail.contains(&format!("g={}", keyframe_interval(cfg.fps))));
        assert!(args.windows(2).any(|p| p[0] == "-o" && p[1] == *tail));
    }
    let portrait_cfg = VideoEncoderConfig {
        width: 1200,
        height: 1920,
        fps: 60,
        codec: VideoCodecType::KH265,
        ..Default::default()
    };
    let args = direct_nvenc_args(
        &portrait_cfg,
        "DP-1",
        OutputTransform::parse("90").unwrap(),
        16,
    );
    assert!(args.contains(
        &"fps=60,scale=1920:1200:flags=fast_bilinear,pad=1920:1216:0:16:black".to_string()
    ));
}

#[test]
fn skips_intel_hevc_dmabuf_when_nvenc_available() {
    assert!(should_skip_dmabuf_for_intel_hevc(
        EncoderBackend::Auto,
        EncoderBackend::Nvenc,
        VideoCodecType::KH265,
        true,
    ));
    assert!(!should_skip_dmabuf_for_intel_hevc(
        EncoderBackend::Auto,
        EncoderBackend::Nvenc,
        VideoCodecType::KH264,
        true,
    ));
    assert!(!should_skip_dmabuf_for_intel_hevc(
        EncoderBackend::Vaapi,
        EncoderBackend::Vaapi,
        VideoCodecType::KH265,
        true,
    ));
    assert!(!should_skip_dmabuf_for_intel_hevc(
        EncoderBackend::Auto,
        EncoderBackend::Nvenc,
        VideoCodecType::KH265,
        false,
    ));
}

#[test]
fn borrowed_native_access_unit_matches_owned_packet_for_10x() {
    let au = Bytes::from_static(&[0, 0, 0, 1, 0x40, 1, 0xAB]);
    for kind in [PackageType::KDynamic, PackageType::KDynamicExtension, PackageType::KRaw] {
        let format = VideoPacketFormat { kind, legacy_dynamic: true };
        assert_eq!(package_desktop_au_slice(format, 42, &au), package_desktop_au(format, 42, au.clone()));
    }
    let raw = VideoPacketFormat { kind: PackageType::KRaw, legacy_dynamic: true };
    assert_eq!(package_desktop_au(raw, 42, au.clone()).as_ptr(), au.as_ptr());
}

#[test]
fn desktop_au_parts_and_emit_preserve_au_pointer_without_copy() {
    let au = Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88, 0xAB]);
    for kind in [PackageType::KDynamic, PackageType::KDynamicExtension, PackageType::KRaw] {
        for legacy_dynamic in [false, true] {
            let format = VideoPacketFormat { kind, legacy_dynamic };
            let (prefix, out_au) = package_desktop_au_parts(format, 19, au.clone());
            assert_eq!(out_au.as_ptr(), au.as_ptr(), "{kind:?} legacy={legacy_dynamic}");
            assert_eq!(prefix.is_none(), kind == PackageType::KRaw);
            if let Some(prefix) = prefix {
                let mut combined = Vec::with_capacity(prefix.len() + out_au.len());
                combined.extend_from_slice(prefix.as_slice());
                combined.extend_from_slice(&out_au);
                if legacy_dynamic && kind != PackageType::KRaw {
                    assert_eq!(combined, package_desktop_au(format, 19, au.clone()).as_ref());
                }
            }
        }
    }

    let (tx, mut rx) = mpsc::channel(4);
    let peer = PeerSender::new(mpsc::channel(1).0, tx, "test".into(), false);
    let format = VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: true };
    let (mut index, mut aus, mut sent, mut last, mut wait) = (1, 0, 0, 0, true);
    emit_desktop_au(
        au.clone(), VideoCodecType::KH264, 60, format, &mut index,
        &mut aus, &mut sent, &AtomicU8::new(5), &peer, &mut last,
        &mut wait, "test", None,
    );
    assert_eq!((index, aus, sent), (2, 1, 1));
    let pkt = rx.try_recv().unwrap();
    assert_eq!(pkt.channel, 5);
    let expected = package_desktop_au(format, 1, au);
    assert_eq!(pkt.payload, expected);
}

#[test]
fn package_desktop_au_slice_timed_records_encode_ms() {
    use crate::media::dynamic_packet::{DynamicExtension, PicoDynamicHeader, parse_dynamic_extension_packet};
    let au = [0, 0, 0, 1, 0x40, 1];
    let ext_pkt = package_desktop_au_slice_timed(
        VideoPacketFormat { kind: PackageType::KDynamicExtension, legacy_dynamic: false },
        7,
        &au,
        2_500,
    );
    let (_, exts, _) = parse_dynamic_extension_packet(&ext_pkt).unwrap();
    let codec_info = exts.iter().find_map(|e| match e {
        DynamicExtension::CodecInfo { start_timestamp_ms, finish_timestamp_ms } => {
            Some((start_timestamp_ms, finish_timestamp_ms))
        }
        _ => None,
    }).unwrap();
    assert_eq!(codec_info.1.saturating_sub(*codec_info.0), 3);

    let dyn_pkt = package_desktop_au_slice_timed(
        VideoPacketFormat { kind: PackageType::KDynamic, legacy_dynamic: false },
        8,
        &au,
        1_800,
    );
    let (hdr, _) = PicoDynamicHeader::parse_versioned(&dyn_pkt, false).unwrap();
    assert_eq!(hdr.stat_encode_finish, 2);
}

#[test]
fn package_desktop_au_slice_timed_into_reuses_slab_and_skips_oversized() {
    let fmt = VideoPacketFormat {
        kind: PackageType::KDynamicExtension,
        legacy_dynamic: true,
    };
    let mut slab = BytesMut::with_capacity(DESKTOP_AU_SLAB_BYTES);
    let slab_start = slab.as_ptr() as usize;
    let slab_end = slab_start + slab.capacity();
    let au = [0u8, 0, 0, 1, 0x40, 1, 0xAB, 0xCD];
    let p1 = package_desktop_au_slice_timed_into(&mut slab, fmt, 11, &au, 0);
    assert_eq!(p1, package_desktop_au_slice_timed(fmt, 11, &au, 0));
    let p1_len = p1.len();
    let first_ptr = p1.as_ptr() as usize;
    assert!(first_ptr >= slab_start && first_ptr + p1_len <= slab_end);
    let p2 = package_desktop_au_slice_timed_into(&mut slab, fmt, 12, &au, 0);
    assert_eq!(p2, package_desktop_au_slice_timed(fmt, 12, &au, 0));
    let second_ptr = p2.as_ptr() as usize;
    assert_eq!(second_ptr, first_ptr + p1_len);
    assert!(second_ptr + p2.len() <= slab_end);
    let cap_before = slab.capacity();
    drop((p1, p2));

    let big = vec![0x5Au8; DESKTOP_AU_SLAB_BYTES + 1024];
    let p_big = package_desktop_au_slice_timed_into(&mut slab, fmt, 13, &big, 0);
    assert_eq!(p_big, package_desktop_au_slice_timed(fmt, 13, &big, 0));
    assert_eq!(slab.capacity(), cap_before);
}

#[test]
fn desktop_sdk_1067_extension_uses_common_tlvs_and_preserves_access_unit() {
    use crate::media::dynamic_packet::parse_dynamic_extension_packet;
    let au = Bytes::from_static(&[0, 0, 0, 1, 0x40, 1]);
    let packet = package_desktop_au(VideoPacketFormat {
        kind: PackageType::KDynamicExtension, legacy_dynamic: true,
    }, 19, au.clone());
    let (index, exts, payload) = parse_dynamic_extension_packet(&packet).unwrap();
    assert_eq!(index, 19);
    assert_eq!(exts, vec![
        DynamicExtension::TimeStatics { pose_generated_timestamp_ns: 0, capture_start_timestamp_ns: 0, present_time_cost_ns: 0 },
        DynamicExtension::CodecInfo { start_timestamp_ms: 0, finish_timestamp_ms: 0 },
    ]);
    assert_eq!(payload, au.as_ref());
}

#[test]
fn desktop_legacy_dynamic_packet_zeros_timestamp_and_sets_min_stats() {
    let au = [0u8, 0, 0, 1, 0x40, 1];
    let pkt = package_desktop_au(
        VideoPacketFormat {
            kind: PackageType::KDynamic,
            legacy_dynamic: true,
        },
        9,
        Bytes::copy_from_slice(&au),
    );
    assert_eq!(&pkt[0..4], &9u32.to_be_bytes());
    assert_eq!(&pkt[32..40], &0i64.to_be_bytes());
    assert_eq!(&pkt[40..44], &1u32.to_be_bytes());
    assert_eq!(&pkt[44..48], &1u32.to_be_bytes());
    assert_eq!(&pkt[48..], &au);
}

fn pipeline(input: NvencInput, encoder: NvencEncoder) -> Vec<String> {
    nvenc_gst_args(&NvencPipeline {
        node_id: 42,
        portal_fd: true,
        input,
        crop: Some(PipeWireCrop {
            left: 8,
            top: 0,
            right: 8,
            bottom: 0,
        }),
        width: 3840,
        height: 2160,
        max_fps: 300,
        bitrate_kbps: 1_010_000,
        encoder,
    })
}

const AUTO: NvencEncoder = NvencEncoder {
    element: "nvautogpuh265enc",
    parser: Some("h265parse"),
    out_caps: "video/x-h265,stream-format=byte-stream,alignment=au",
};
const LEGACY: NvencEncoder = NvencEncoder {
    element: "nvh265enc",
    parser: None,
    ..AUTO
};

#[test]
fn zero_copy_pipeline_paces_and_stays_on_the_gpu() {
    let a = pipeline(NvencInput::ZeroCopy, AUTO);
    assert_eq!(&a[..4], ["-q", "pipewiresrc", "fd=3", "path=42"]);
    assert!(
        !a.iter().any(|x| x.starts_with("keepalive-time")),
        "keepalive holds a compositor buffer"
    );
    assert!(
        a.contains(&"video/x-raw(memory:DMABuf),max-framerate=240/1".to_string()),
        "fps capped at 240"
    );
    assert!(a.contains(
        &"video/x-raw(memory:GLMemory),width=3840,height=2160,format=NV12".to_string()
    ));
    assert!(!a.iter().any(|x| x == "videocrop" || x == "cudaupload"));
    assert!(a.contains(&"bitrate=1000000".to_string()));
    assert!(a.contains(&"rc-lookahead=0".to_string()));
    assert!(a.contains(&format!("vbv-buffer-size={}", vbv_kbps(crate::session::MAX_DESKTOP_BITRATE_KBPS, 240))));
    // A finite GOP is the decoder's only resync point after any dropped frame.
    assert!(
        a.contains(&format!("gop-size={}", keyframe_interval(240))),
        "periodic IDR"
    );
    assert!(!a.iter().any(|x| x == "gop-size=-1"), "infinite GOP freezes on loss");
    // No lookahead-based adaptive I-frames and no frame buffering in the source.
    assert!(a.contains(&"i-adapt=false".to_string()));
    assert!(a.contains(&"max-buffers=2".to_string()), "minimal source buffering KWin accepts");
    assert!(!a.contains(&"max-buffers=1".to_string()), "KWin ScreenCast rejects a max below 2");
    let q = a.iter().position(|x| x == "queue").unwrap();
    assert_eq!(&a[q..q + 5], ["queue", "max-size-buffers=1", "max-size-time=0", "max-size-bytes=0", "leaky=downstream"]);
    let enc = a.iter().position(|x| x == "nvautogpuh265enc").unwrap();
    assert_eq!(
        a[a.len() - 9..],
        [
            "h265parse",
            "config-interval=-1",
            "!",
            AUTO.out_caps,
            "!",
            "fdsink",
            "fd=1",
            "sync=false",
            "async=false"
        ],
        "every keyframe gets VPS/SPS/PPS from the parser"
    );
    assert!(!a[enc..].iter().any(|x| x == "repeat-sequence-header=true"));
    let mut framed = a;
    insert_gdp_framing(&mut framed);
    assert_eq!(framed[framed.len() - 8..], ["!", "gdppay", "crc-header=false", "!", "fdsink", "fd=1", "sync=false", "async=false"]);
}

#[test]
fn rotation_is_expressed_on_the_gpu_chain() {
    // Only the pure rotations map onto glvideoflip; flipped modes stay on the CPU chain.
    assert_eq!(
        OutputTransform::parse("90").unwrap().gl_video_direction(),
        Some(1)
    );
    assert_eq!(
        OutputTransform::parse("180").unwrap().gl_video_direction(),
        Some(2)
    );
    assert_eq!(
        OutputTransform::parse("270").unwrap().gl_video_direction(),
        Some(3)
    );
    assert_eq!(OutputTransform::parse("Normal").unwrap().gl_video_direction(), None);
    assert_eq!(
        OutputTransform::parse("Flipped90").unwrap().gl_video_direction(),
        None
    );
}

#[test]
fn legacy_encoder_repeats_headers_itself() {
    let a = pipeline(NvencInput::ZeroCopy, LEGACY);
    assert!(a.contains(&"repeat-sequence-header=true".to_string()));
    assert!(!a.iter().any(|x| x == "h265parse" || x == "-p"));
}

#[test]
fn system_memory_pipelines_crop_and_scale_to_the_announced_size() {
    let cuda = pipeline(NvencInput::CudaScale, AUTO);
    let crop = cuda.iter().position(|x| x == "videocrop").unwrap();
    let up = cuda.iter().position(|x| x == "cudaupload").unwrap();
    assert!(crop < up && cuda.contains(&"cudaconvertscale".to_string()));
    assert!(
        cuda.contains(&"video/x-raw(memory:CUDAMemory),width=3840,height=2160".to_string())
    );
    assert!(!cuda.iter().any(|x| x.contains("memory:DMABuf")));
    assert!(cuda.contains(&"video/x-raw,max-framerate=240/1".to_string()));
    assert!(cuda.contains(&"sync=false".to_string()));
    let cpu = pipeline(NvencInput::CpuScale, AUTO);
    let scale = cpu.iter().position(|x| x == "videoscale").unwrap();
    assert!(scale < cpu.iter().position(|x| x == "cudaupload").unwrap());
    assert!(cpu.contains(&"video/x-raw,width=3840,height=2160".to_string()));
}

#[test]
fn leading_access_unit_delimiters_are_removed() {
    // H.265: AUD (type 35) + VPS (type 32) + IDR (type 19)
    let au = Bytes::from_static(&[
        0, 0, 0, 1, 0x46, 0x01, 0x50, 0, 0, 0, 1, 0x40, 0x01, 0x0c, 0, 0, 1, 0x26, 0x01,
    ]);
    let out = strip_leading_aud(VideoCodecType::KH265, au);
    assert_eq!(&out[..5], &[0, 0, 0, 1, 0x40], "starts with the VPS");
    // 3-byte start code after the AUD
    let au = Bytes::from_static(&[0, 0, 1, 0x46, 0x01, 0x50, 0, 0, 1, 0x02, 0x01]);
    assert_eq!(
        &strip_leading_aud(VideoCodecType::KH265, au)[..],
        &[0, 0, 1, 0x02, 0x01]
    );
    // No AUD: unchanged
    let au = Bytes::from_static(&[0, 0, 0, 1, 0x40, 0x01, 0, 0, 1, 0x26]);
    assert_eq!(strip_leading_aud(VideoCodecType::KH265, au.clone()), au);
    // H.264 AUD (type 9) before an IDR (type 5)
    let au = Bytes::from_static(&[0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x65, 0x88]);
    assert_eq!(
        &strip_leading_aud(VideoCodecType::KH264, au)[..],
        &[0, 0, 0, 1, 0x65, 0x88]
    );
}

#[test]
fn pq_curve_matches_reference_values() {
    assert!((pq_encode(100.0) - 0.5081).abs() < 1e-3);
    assert!((pq_encode(203.0) - 0.5806).abs() < 1e-3);
    assert!((pq_encode(1000.0) - 0.7518).abs() < 1e-3);
    assert!((pq_encode(10_000.0) - 1.0).abs() < 1e-9);
    assert!(pq_encode(0.0) < 1e-6, "black");
    for nits in [0.5, 50.0, 400.0, 4000.0] {
        assert!(
            (pq_decode(pq_encode(nits)) - nits).abs() / nits < 1e-6,
            "{nits}"
        );
    }
}

#[test]
fn hdr_test_chart_is_p010_with_pq_greys() {
    let (w, h) = (240, 120);
    let f = hdr_test_frame_p010(w, h);
    assert_eq!(
        f.len(),
        240 * 120 * 3 / 2 * 2,
        "P010: 2 bytes per sample, 4:2:0"
    );
    let luma = |x: usize, y: usize| {
        u16::from_le_bytes([f[(y * 240 + x) * 2], f[(y * 240 + x) * 2 + 1]]) >> 6
    };
    // Top row: 12 patches of 20 px (labels at the bottom). Patch 4 = 100 nits, 11 = 10000.
    assert_eq!(
        luma(4 * 20 + 10, 5),
        (64.0 + 876.0 * pq_encode(100.0)).round() as u16
    );
    assert_eq!(
        luma(11 * 20 + 10, 5),
        940,
        "10000 nits = top of the limited range"
    );
    assert_eq!(luma(5, 5), 64, "0 nits = black");
    // Second row (y 30..60): one colour (not grey), brighter with every patch.
    let steps: Vec<u16> = (0..12).map(|i| luma(i * 20 + 10, 35)).collect();
    assert!(steps.windows(2).all(|p| p[0] < p[1]), "{steps:?}");
    let j = 240 * 120 * 2 + (17 * 120 + 5) * 4;
    let cb2 = u16::from_le_bytes([f[j], f[j + 1]]) >> 6;
    let cr2 = u16::from_le_bytes([f[j + 2], f[j + 3]]) >> 6;
    assert!(cb2 < 512 && cr2 > 512, "orange: Cb {cb2} Cr {cr2}");
    // Grey chroma sits at the neutral 512.
    let cb = u16::from_le_bytes([f[240 * 120 * 2], f[240 * 120 * 2 + 1]]) >> 6;
    assert_eq!(cb, 512);
}

#[test]
fn content_light_level_sei_goes_before_the_first_slice() {
    // VPS, SPS, PPS, IDR slice.
    let au = Bytes::from_static(&[
        0, 0, 0, 1, 0x40, 1, 0xaa, 0, 0, 0, 1, 0x42, 1, 0xbb, 0, 0, 0, 1, 0x44, 1, 0xcc, 0, 0,
        0, 1, 0x26, 1, 0xdd,
    ]);
    let out = insert_hevc_cll_sei(au, 1000, 400);
    let sei = [0, 0, 0, 1, 0x4e, 1, 144, 4, 0x03, 0xe8, 0x01, 0x90, 0x80];
    let at = out
        .windows(sei.len())
        .position(|w| w == sei)
        .expect("SEI inserted");
    assert_eq!(at, 21, "after the PPS");
    assert_eq!(
        &out[at + sei.len()..at + sei.len() + 5],
        &[0, 0, 0, 1, 0x26]
    );
    // Emulation prevention: MaxCLL 0 / MaxFALL 1 would form 00 00 01.
    let out = insert_hevc_cll_sei(Bytes::from_static(&[0, 0, 1, 0x26, 1]), 0, 1);
    assert_eq!(&out[..12], &[0, 0, 0, 1, 0x4e, 1, 144, 4, 0, 0, 3, 0]);
}

#[test]
fn prepare_hevc_cll_sei_avoids_copy_for_vcl_first_pframes() {
    let pframe = Bytes::from_static(&[0, 0, 0, 1, 0x02, 0x01, 0xDE, 0xAD]);
    let (sei_prefix, out) = prepare_hevc_cll_sei(pframe.clone(), 1000, 400);
    let (sei, len) = sei_prefix.expect("expected stack SEI prefix for VCL-first AU");
    assert_eq!(out.as_ptr(), pframe.as_ptr());
    let mut combined = Vec::with_capacity(len + out.len());
    combined.extend_from_slice(&sei[..len]);
    combined.extend_from_slice(&out);
    assert_eq!(combined, insert_hevc_cll_sei(pframe, 1000, 400).as_ref());

    let idr = Bytes::from_static(&[
        0, 0, 0, 1, 0x40, 1, 0xaa, 0, 0, 0, 1, 0x42, 1, 0xbb, 0, 0, 0, 1, 0x26, 1, 0xdd,
    ]);
    let (sei_prefix, spliced) = prepare_hevc_cll_sei(idr.clone(), 1000, 400);
    assert!(sei_prefix.is_none());
    assert_eq!(spliced, insert_hevc_cll_sei(idr, 1000, 400));
}

fn gdp_packet(kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![0u8; 62];
    p[0] = 1;
    p[4..6].copy_from_slice(&kind.to_be_bytes());
    p[6..10].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    p.extend_from_slice(payload);
    p
}

#[test]
fn static_direct_output_requires_gdp_and_releases_each_isolated_edit() {
    let cfg = VideoEncoderConfig::default();
    assert!(!supports_gst_nvenc(&cfg, EncoderBackend::Nvenc, false));
    let mut gdp = GdpFrames::default();
    for frame in [[0, 0, 1, 0x65, 0x80], [0, 0, 1, 0x41, 0x80]] {
        let mut out = gdp.push(&gdp_packet(1, &frame)).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out.pop().unwrap().as_ref(), frame);
        assert!(gdp.push(&[]).unwrap().is_empty());
    }
}

#[tokio::test]
#[ignore = "requires FFmpeg with libx264"]
async fn desktop_restart_preserves_wire_sequence_with_software_capture_isolated_pipewire_edits() {
    let cfg = VideoEncoderConfig {
        codec: VideoCodecType::KH264, width: 320, height: 240, fps: 60,
        backend: EncoderBackend::Software, ..Default::default()
    };
    let (_, args, mut reader) = pipewire_encoder(&cfg, cfg.backend);
    let mut child = cfg.ffmpeg_command().args(args).stdin(Stdio::piped())
        .stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut buf = [0; 4096];
    let mut frames = Vec::new();
    for value in [80, 128] {
        // Do not send a keepalive, next picture or EOF to release this AU.
        tokio::time::timeout(Duration::from_secs(5), async {
            input.write_all(&vec![value; 320 * 240 * 3 / 2]).await.unwrap();
            loop {
                let n = stdout.read(&mut buf).await.unwrap();
                assert_ne!(n, 0);
                reader.push(&buf[..n], &mut frames).unwrap();
                if !frames.is_empty() { break; }
            }
            assert_eq!(frames.len(), 1);
            assert_eq!(is_desktop_keyframe_au(cfg.codec, &frames[0]), value == 80);
        }).await.unwrap();
    }
    drop(input);
    assert!(tokio::time::timeout(Duration::from_secs(5), child.wait()).await.unwrap().unwrap().success());
}

#[test]
fn gdp_frames_keep_buffer_boundaries_across_reads() {
    let mut stream = gdp_packet(2, b"video/x-h264"); // caps
    stream.extend(gdp_packet(64, b"stream-start")); // event
    stream.extend(gdp_packet(1, &[0, 0, 0, 1, 0x65, 1, 2, 3]));
    stream.extend(gdp_packet(1, &[0, 0, 0, 1, 0x41, 9]));
    // Split mid-header and mid-payload.
    for chunk in [1, 7, 61, 63, 100] {
        let mut gdp = GdpFrames::default();
        let frames: Vec<Bytes> = stream
            .chunks(chunk)
            .flat_map(|c| gdp.push(c).unwrap())
            .collect();
        assert_eq!(
            frames,
            [
                Bytes::from_static(&[0, 0, 0, 1, 0x65, 1, 2, 3]),
                Bytes::from_static(&[0, 0, 0, 1, 0x41, 9]),
            ],
            "chunk {chunk}"
        );
    }
    assert!(GdpFrames::default().push(&[0u8; 62]).is_err());
}

/// Needs GStreamer with nvcodec and an NVIDIA GPU:
/// `cargo test --lib gdp_frames_match_annex_b_from_nvenc -- --ignored`.
#[test]
#[ignore]
fn gdp_frames_match_annex_b_from_nvenc() {
    let run = |gdp: bool| {
        let mut args: Vec<&str> = "-q videotestsrc num-buffers=30 pattern=ball ! \
            video/x-raw,width=1280,height=720,framerate=60/1 ! cudaupload ! \
            nvautogpuh264enc preset=p1 tune=low-latency zerolatency=true gop-size=-1 \
            bframes=0 aud=false ! h264parse config-interval=-1 ! \
            video/x-h264,stream-format=byte-stream,alignment=au ! fdsink fd=1"
            .split_whitespace()
            .collect();
        if gdp {
            let sink = args.len() - 2;
            args.splice(sink..sink, ["gdppay", "crc-header=false", "!"]);
        }
        let out = std::process::Command::new("gst-launch-1.0")
            .args(&args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    let raw = run(false);
    let mut gdp = GdpFrames::default();
    let frames: Vec<Bytes> = run(true)
        .chunks(4096)
        .flat_map(|c| gdp.push(c).unwrap())
        .collect();
    assert_eq!(frames.len(), 30);
    assert!(
        frames
            .iter()
            .all(|f| f.starts_with(&[0, 0, 0, 1]) || f.starts_with(&[0, 0, 1]))
    );
    assert_eq!(frames.concat(), raw);
    let mut splitter = VideoFrameSplitter::new(VideoCodecType::KH264);
    let mut annexb = splitter.push(&raw);
    // The Annex-B splitter only ends an access unit when the next one starts.
    assert_eq!(annexb.len(), 29);
    annexb.push(Bytes::copy_from_slice(
        &raw[annexb.iter().map(|f| f.len()).sum::<usize>()..],
    ));
    assert_eq!(annexb, frames);
}
