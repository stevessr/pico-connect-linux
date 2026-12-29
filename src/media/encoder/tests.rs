use super::*;

#[test]
fn desktop_recovery_requires_a_random_access_picture() {
    for (codec, parameter, inter, random_access) in [
        (VideoCodecType::KH264, 0x67, 0x41, 0x65),
        (VideoCodecType::KH265, 0x40, 0x02, 0x26),
    ] {
        let parameter_au = [0, 0, 0, 1, parameter, 1, 0x80];
        let with_picture = |nal| [parameter_au.as_slice(), &[0, 0, 1, nal, 1, 0x80]].concat();
        assert!(!is_desktop_keyframe_au(codec, &parameter_au));
        assert!(!is_desktop_keyframe_au(codec, &with_picture(inter)));
        assert!(is_desktop_keyframe_au(codec, &with_picture(random_access)));
    }
}

/// Spawn an FFmpeg raw-RGB24 stdin -> encoded Access Unit stdout pipeline with:

mod tests {
    use super::*;

    #[test]
    fn qsv_p010_requires_opt_in_modern_hevc() {
        use EncoderBackend::{Qsv, Nvenc};
        use VideoCodecType::{KH264, KH265};
        let color = QsvColor { p010: true, ..Default::default() };
        assert!(color.ten_bit(Qsv, KH265, true));
        assert!(!color.ten_bit(Qsv, KH265, false));
        assert!(!color.ten_bit(Qsv, KH264, true));
        assert!(!color.ten_bit(Nvenc, KH265, true));
        assert!(!QsvColor::default().ten_bit(Qsv, KH265, true));
    }


    #[tokio::test]
    #[ignore = "requires FFmpeg with libx264"]
    async fn ffmpeg_rate_changes_restart_with_fresh_idr_and_matching_metadata() {
        let cfg = VideoEncoderConfig {
            width: 128,
            height: 96,
            bitrate_kbps: 8_000,
            backend: EncoderBackend::Software,
            ..Default::default()
        };
        let (raw, raw_rx) = mpsc::channel(2);
        let (encoded, mut output) = mpsc::channel(2);
        let (_kf, keyframes) = mpsc::channel(1);
        let (stop, stop_rx) = watch::channel(false);
        let (rate, rate_rx) = watch::channel(cfg.bitrate_kbps);
        spawn_rate_controlled_encoder(cfg, "rgb0", raw_rx, encoded, keyframes, stop_rx, rate_rx);
        for (stage, kbps) in [8_000, 5_000, 10_000].into_iter().enumerate() {
            if stage != 0 {
                rate.send_replace(kbps);
                // No old frames outstanding: observe the change before feeding more.
                tokio::task::yield_now().await;
            }
            for n in 0..2 {
                let index = stage * 2 + n;
                raw.send((vec![100; 128 * 96 * 4], index)).await.unwrap();
                let (au, meta) = tokio::time::timeout(Duration::from_secs(4), output.recv())
                    .await.expect("FFmpeg stalled").unwrap();
                assert_eq!(meta, Some(index));
                assert_eq!(annexb_is_keyframe(VideoCodecType::KH264, &au), Some(n == 0));
            }
        }
        stop.send_replace(true);
        assert!(tokio::time::timeout(Duration::from_secs(2), output.recv()).await.unwrap().is_none());
    }

    #[test]
    fn stream_sizes_align_to_the_coding_block() {
        use VideoCodecType::*;
        assert_eq!(align_stream_size(KH265, 3840, 2160), (3840, 2176));
        assert_eq!(align_stream_size(KH264, 3840, 2160), (3840, 2160));
        assert_eq!(align_stream_size(KH264, 1920, 1080), (1920, 1088));
        assert_eq!(align_stream_size(KH265, 2560, 1440), (2560, 1440));
        assert_eq!(align_stream_size(KAv1, 1366, 768), (1366, 768));
    }

    /// The aligned sizes need no cropping, so the headset shows every coded row.
    /// Needs GStreamer nvcodec and ffprobe: `cargo nextest run --locked --lib --run-ignored only aligned_nvenc`.
    #[test]
    #[ignore]
    fn aligned_nvenc_streams_are_not_cropped() {
        for (codec, enc, parse, w, h) in [
            (
                VideoCodecType::KH265,
                "nvautogpuh265enc",
                "h265parse",
                3840,
                2160,
            ),
            (
                VideoCodecType::KH264,
                "nvautogpuh264enc",
                "h264parse",
                1920,
                1080,
            ),
            (
                VideoCodecType::KH265,
                "nvautogpuh265enc",
                "h265parse",
                1920,
                1080,
            ),
        ] {
            let (w, h) = align_stream_size(codec, w, h);
            let scratch = tempfile::tempdir().unwrap();
            let file = scratch.path().join("aligned.es");
            let format = if codec == VideoCodecType::KH265 {
                "hevc"
            } else {
                "h264"
            };
            let stream = format!(
                "video/x-{},stream-format=byte-stream,alignment=au",
                if codec == VideoCodecType::KH265 { "h265" } else { "h264" }
            );
            let caps = format!("video/x-raw,width={w},height={h},framerate=60/1");
            let ok = std::process::Command::new("gst-launch-1.0")
                .args([
                    "-q",
                    "videotestsrc",
                    "num-buffers=3",
                    "!",
                    &caps,
                    "!",
                    "cudaupload",
                ])
                .args(["!", enc, "!", parse, "!", &stream, "!", "filesink"])
                .arg(format!("location={}", file.display()))
                .status()
                .unwrap();
            assert!(ok.success());
            let out = std::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=coded_width,coded_height",
                ])
                .args(["-of", "csv=p=0", "-f", format])
                .arg(&file)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                format!("{w},{h}"),
                "{enc}"
            );
        }
    }

    #[test]
    fn splits_h264_annexb_access_units() {
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH264);
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9B, 0x03, 0x04]);

        let aus = s.push(&stream);
        assert_eq!(aus.len(), 2);
        assert!(aus[0].starts_with(&[0, 0, 0, 1, 0x67]));
        assert!(aus[1].starts_with(&[0, 0, 0, 1, 0x41, 0x9A]));
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg with libx265"]
    async fn ffmpeg_hevc_startup_feedback_preserves_first_pose_and_idr() {
        let cfg = VideoEncoderConfig {
            width: 256,
            height: 256,
            codec: VideoCodecType::KH265,
            backend: EncoderBackend::Software,
            ..Default::default()
        };
        let (raw, raw_rx) = mpsc::channel(1);
        let (encoded, mut output) = mpsc::channel(16);
        let (kf, keyframes) = mpsc::channel(1);
        let (stop, stop_rx) = watch::channel(false);
        let (_rate, rate_rx) = watch::channel(cfg.bitrate_kbps);
        spawn_rate_controlled_encoder(cfg, "rgb0", raw_rx, encoded, keyframes, stop_rx, rate_rx);
        tokio::time::timeout(Duration::from_secs(8), async {
            raw.send((vec![80; 256 * 256 * 4], 1)).await.unwrap();
            // Wait for the process to take frame 1, then request an IDR before
            // feeding frame 2. Restarting here loses the first pose and picture.
            drop(raw.reserve().await.unwrap());
            kf.send(()).await.unwrap();
            drop(kf.reserve().await.unwrap());
            // libx265 can buffer multiple frames for worker threads.
            for n in 2..=16 {
                raw.send((vec![80; 256 * 256 * 4], n)).await.unwrap();
            }
            for n in 1..=3 {
                let (au, pose) = output.recv().await.unwrap();
                assert_eq!(pose, Some(n));
                assert_eq!(is_vr_keyframe_au(VideoCodecType::KH265, &au), n == 1);
            }
            stop.send_replace(true);
            while output.recv().await.is_some() {}
        }).await.expect("HEVC encoder stalled");
    }

    #[test]
    fn hevc_raw_pipe_preserves_fragmented_idr_tiles_and_pose_order() {
        let mut idr = vec![0, 0, 0, 1, 0x40, 1, 12, 0, 0, 1, 0x42, 1, 1, 0, 0, 1, 0x44, 1, 1];
        assert!(!is_vr_keyframe_au(VideoCodecType::KH265, &idr));
        idr.extend_from_slice(&[0, 0, 1, 0x26, 1, 0x80]);
        idr.resize(300_000, 0xAB);
        idr.extend_from_slice(&[0, 0, 1, 0x26, 1, 0x01, 0xCD, 0, 0, 1, 0x50, 1, 0x11]);
        let p = [0, 0, 0, 1, 0x02, 1, 0x80, 0x33];
        for chunk in [4096, 65536, 256 * 1024] {
            let mut splitter = VideoFrameSplitter::new(VideoCodecType::KH265);
            let mut aus = Vec::new();
            for part in idr.chunks(chunk) {
                splitter.push_into(part, &mut aus);
                assert!(aus.is_empty(), "released an incomplete frame");
            }
            // A start code split between reads must not consume a pose early.
            splitter.push_into(&p[..3], &mut aus);
            assert!(aus.is_empty());
            splitter.push_into(&p[3..], &mut aus);
            assert_eq!(aus.len(), 1);
            assert_eq!(&aus[0][..], &idr);
            assert!(is_vr_keyframe_au(VideoCodecType::KH265, &aus[0]));
            splitter.push_into(&p, &mut aus);
            assert_eq!(aus.len(), 1);
            assert_eq!(&aus[0][..], &p);
            assert!(!is_vr_keyframe_au(VideoCodecType::KH265, &aus[0]));
        }
    }

    #[test]
    fn merges_hevc_multislice_frame() {
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH265);
        let mut stream = Vec::new();
        // VPS (nal_type 32 -> b0 = 32<<1 = 0x40)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C]);
        // Slice 1 of IDR (nal_type 19 -> b0 = 19<<1 = 0x26, b2 = 0x80 first_slice=1)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x11]);
        // Slice 2 of same IDR (nal_type 19 -> b2 = 0x00 first_slice=0 -> MUST NOT split!)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x20, 0x22]);
        // Next frame TRAIL_R (nal_type 1 -> b0 = 0x02, b2 = 0x80 first_slice=1 -> splits here!)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x02, 0x01, 0xD0, 0x33]);

        let aus = s.push(&stream);
        assert_eq!(aus.len(), 1);
        // Must contain VPS + both IDR slices together
        assert!(aus[0].starts_with(&[0, 0, 0, 1, 0x40]));
        assert!(aus[0].windows(4).any(|w| w == [0x26, 0x01, 0x20, 0x22]));
    }

    #[test]
    fn splits_av1_ivf_frames() {
        let mut s = IvfFrameSplitter::new();
        let mut ivf = Vec::new();
        // 32-byte DKIF header
        ivf.extend_from_slice(b"DKIF");
        ivf.extend_from_slice(&0u16.to_le_bytes()); // version
        ivf.extend_from_slice(&32u16.to_le_bytes()); // header size
        ivf.extend_from_slice(b"AV01");
        ivf.extend_from_slice(&[0u8; 20]);
        // Frame 1: 5 bytes
        ivf.extend_from_slice(&5u32.to_le_bytes());
        ivf.extend_from_slice(&0u64.to_le_bytes());
        ivf.extend_from_slice(&[0x12, 0x00, 0x00, 0x01, 0xAA]); // intentionally contains 00 00 01!
        // Frame 2: 3 bytes
        ivf.extend_from_slice(&3u32.to_le_bytes());
        ivf.extend_from_slice(&1u64.to_le_bytes());
        ivf.extend_from_slice(&[0x32, 0xBB, 0xCC]);

        let frames = s.push(&ivf);
        assert_eq!(frames.len(), 2);
        assert_eq!(&frames[0][..], &[0x12, 0x00, 0x00, 0x01, 0xAA]);
        assert_eq!(&frames[1][..], &[0x32, 0xBB, 0xCC]);
    }

    #[test]
    fn qsv_selects_device_format_and_low_delay_options() {
        for (codec, ten, name, pixel) in [
            (VideoCodecType::KH264, false, "h264_qsv", "nv12"),
            (VideoCodecType::KH265, false, "hevc_qsv", "nv12"),
            (VideoCodecType::KH265, true, "hevc_qsv", "p010le"),
            (VideoCodecType::KAv1, false, "av1_qsv", "nv12"),
        ] {
            let cfg = VideoEncoderConfig {
                codec,
                bit_depth_10: ten,
                backend: EncoderBackend::Qsv,
                device: Some("/dev/dri/renderD130".into()),
                ..Default::default()
            };
            assert!(!cfg.direct_nvenc());
            let (enc, pre, post) = build_ffmpeg_encoder_args(&cfg, cfg.backend, Some("scale=640:480"));
            assert_eq!(enc, name);
            assert_eq!(
                pre,
                [
                    "-init_hw_device",
                    "vaapi=va:/dev/dri/renderD130",
                    "-init_hw_device",
                    "qsv=qs@va",
                    "-filter_hw_device",
                    "qs",
                ]
            );
            let vf = format!("scale=640:480,format={pixel},hwupload=extra_hw_frames=16");
            for pair in [
                ["-vf", vf.as_str()],
                ["-async_depth", "1"],
                ["-bf", "0"],
                ["-refs", "1"],
            ] {
                assert!(post.windows(2).any(|w| w == pair), "{post:?}");
            }
            if codec == VideoCodecType::KH265 {
                assert!(post.windows(2).any(|w| w == ["-gpb", "0"]), "{post:?}");
                let bufsize = post
                    .windows(2)
                    .find_map(|w| (w[0] == "-bufsize").then_some(w[1].as_str()))
                    .and_then(|s| s.strip_suffix('k'))
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap();
                assert!(bufsize >= 4000, "{post:?}");
            }
            let (_, pre, _) = build_ffmpeg_encoder_args(&cfg, EncoderBackend::Software, None);
            assert!(pre.is_empty());
            let (_, pre, _) = build_ffmpeg_encoder_args(&cfg, EncoderBackend::Vaapi, None);
            assert_eq!(pre, ["-vaapi_device", "/dev/dri/renderD130"]);
        }
    }

    #[test]
    #[ignore = "requires an Intel GPU with H.264 and HEVC Main10 QSV encoding"]
    fn live_qsv_annex_b_frames() {
        let (backend, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Qsv, None).unwrap();
        for (codec, bit_depth_10) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
        ] {
            let cfg = VideoEncoderConfig {
                codec, backend, bit_depth_10, device: device.clone(), ..Default::default()
            };
            let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, backend, None);
            let output = std::process::Command::new("ffmpeg")
                .args(["-v", "error"]).args(pre)
                .args(["-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=60", "-frames:v", "60"])
                .args(post).output().unwrap();
            assert!(output.status.success(), "{name}: {}", String::from_utf8_lossy(&output.stderr));
            let mut splitter = VideoFrameSplitter::new(codec);
            let mut frames = splitter.push(&output.stdout);
            frames.extend(splitter.flush_pending());
            assert_eq!(frames.len(), 60, "{name}, 10-bit={bit_depth_10}");
            assert!(is_keyframe_au(codec, &frames[0]));
        }
    }

    #[test]
    fn svt_av1_uses_svt_low_delay_params() {
        let (name, args) = resolve_ffmpeg_encoder(VideoCodecType::KAv1, EncoderBackend::Svt);
        assert_eq!(name, "libsvtav1");
        let preset = args
            .windows(2)
            .find_map(|w| (w[0] == "-preset").then_some(w[1]))
            .expect("missing -preset");
        assert_eq!(preset, "12");
        let params = args
            .windows(2)
            .find_map(|w| (w[0] == "-svtav1-params").then_some(w[1]))
            .expect("missing -svtav1-params");
        assert!(params.contains("pred-struct=1"), "{params}");
        assert!(params.contains("rc=2"), "{params}");
        assert!(params.contains("lookahead=0"), "{params}");
        assert!(!params.contains("low-delay=1"), "{params}");
        let (sw_name, _) = resolve_ffmpeg_encoder(VideoCodecType::KAv1, EncoderBackend::Software);
        assert_eq!(sw_name, "libaom-av1");
    }

    #[test]
    #[ignore = "requires FFmpeg built with libsvtav1"]
    fn live_svt_av1_ivf_frames() {
        let cfg = VideoEncoderConfig {
            width: 1280,
            height: 720,
            fps: 60,
            gop: 60,
            bitrate_kbps: 15_000,
            codec: VideoCodecType::KAv1,
            backend: EncoderBackend::Svt,
            ..Default::default()
        };
        let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, EncoderBackend::Svt, None);
        let output = std::process::Command::new("ffmpeg")
            .args(["-v", "error"])
            .args(pre)
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1280x720:rate=60",
                "-frames:v",
                "60",
            ])
            .args(post)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut splitter = VideoFrameSplitter::new(VideoCodecType::KAv1);
        let mut frames = splitter.push(&output.stdout);
        frames.extend(splitter.flush_pending());
        assert_eq!(frames.len(), 60, "{name}");
    }

    #[test]
    fn vulkan_video_ffmpeg_args_support_all_four_formats() {
        for (codec, bit_depth_10, expected_name, expected_upload) in [
            (VideoCodecType::KH264, false, "h264_vulkan", "format=nv12,hwupload"),
            (VideoCodecType::KH265, false, "hevc_vulkan", "format=nv12,hwupload"),
            (VideoCodecType::KH265, true, "hevc_vulkan", "format=p010,hwupload"),
            (VideoCodecType::KAv1, false, "av1_vulkan", "format=nv12,hwupload"),
        ] {
            let cfg = VideoEncoderConfig {
                codec,
                bit_depth_10,
                backend: EncoderBackend::Vulkan,
                device: Some("5d1c41e4-618d-d7d1-eb3a-5045544c85f6".into()),
                ..Default::default()
            };
            let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, EncoderBackend::Vulkan, None);
            assert_eq!(name, expected_name);
            assert_eq!(
                pre,
                [
                    "-init_hw_device",
                    "vulkan=vk:5d1c41e4-618d-d7d1-eb3a-5045544c85f6",
                    "-filter_hw_device",
                    "vk",
                ]
            );
            assert!(post.windows(2).any(|w| w == ["-vf", expected_upload]), "{post:?}");
            assert!(post.windows(2).any(|w| w == ["-rc_mode", "cbr"]), "{post:?}");
            assert!(post.windows(2).any(|w| w == ["-tune", "ull"]), "{post:?}");
            if bit_depth_10 {
                assert!(post.windows(2).any(|w| w == ["-profile:v", "main10"]), "{post:?}");
            }
        }
    }

    #[test]
    fn anv_debug_merges_video_encode_token() {
        assert_eq!(merge_anv_debug(None), "video-encode");
        assert_eq!(merge_anv_debug(Some("")), "video-encode");
        assert_eq!(merge_anv_debug(Some("video-encode")), "video-encode");
        assert_eq!(merge_anv_debug(Some("sync,video-encode")), "sync,video-encode");
        assert_eq!(merge_anv_debug(Some("sync")), "sync,video-encode");
    }

    #[test]
    #[ignore = "requires Intel iGPU with Mesa ANV Vulkan Video encode"]
    fn live_vulkan_video_intel_igpu() {
        let intel = crate::media::gpu::encoder_gpus()
            .into_iter()
            .find(|g| g.vendor == 0x8086)
            .expect("expected Intel GPU");
        let (backend, device) =
            crate::media::gpu::resolve_gpu(EncoderBackend::Vulkan, Some(&intel.id)).unwrap();
        assert_eq!(backend, EncoderBackend::Vulkan);
        let anv = anv_debug_with_video_encode();
        for (codec, bit_depth_10) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
        ] {
            let cfg = VideoEncoderConfig {
                codec,
                backend,
                bit_depth_10,
                device: device.clone(),
                ..Default::default()
            };
            let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, backend, None);
            let mut cmd = std::process::Command::new("ffmpeg");
            if let Some(ref v) = anv {
                cmd.env("ANV_DEBUG", v);
            }
            let output = cmd
                .args(["-v", "error"])
                .args(pre)
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=1280x720:rate=60",
                    "-frames:v",
                    "60",
                ])
                .args(post)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "Intel {name} (10-bit={bit_depth_10}): {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut splitter = VideoFrameSplitter::new(codec);
            let mut frames = splitter.push(&output.stdout);
            frames.extend(splitter.flush_pending());
            assert_eq!(frames.len(), 60, "Intel {name}, 10-bit={bit_depth_10}");
            assert!(is_keyframe_au(codec, &frames[0]), "Intel {name} missing keyframe");
        }
    }

    #[test]
    #[ignore = "requires GPU with Vulkan Video encode"]
    fn live_vulkan_video_all_formats() {
        let (backend, device) =
            crate::media::gpu::resolve_gpu(EncoderBackend::Vulkan, None).unwrap();
        assert_eq!(backend, EncoderBackend::Vulkan);
        let anv = anv_debug_with_video_encode();
        for (codec, bit_depth_10) in [
            (VideoCodecType::KH264, false),
            (VideoCodecType::KH265, false),
            (VideoCodecType::KH265, true),
            (VideoCodecType::KAv1, false),
        ] {
            let cfg = VideoEncoderConfig {
                codec,
                backend,
                bit_depth_10,
                device: device.clone(),
                ..Default::default()
            };
            let (name, pre, post) = build_ffmpeg_encoder_args(&cfg, backend, None);
            let mut cmd = std::process::Command::new("ffmpeg");
            if let Some(ref v) = anv {
                cmd.env("ANV_DEBUG", v);
            }
            let output = cmd
                .args(["-v", "error"])
                .args(pre)
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=1280x720:rate=60",
                    "-frames:v",
                    "60",
                ])
                .args(post)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{name} (10-bit={bit_depth_10}): {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut splitter = VideoFrameSplitter::new(codec);
            let mut frames = splitter.push(&output.stdout);
            frames.extend(splitter.flush_pending());
            assert_eq!(frames.len(), 60, "{name}, 10-bit={bit_depth_10}");
            if codec != VideoCodecType::KAv1 {
                assert!(is_keyframe_au(codec, &frames[0]), "{name} missing keyframe");
            }
        }
    }

    #[test]
    fn desktop_encoder_flushes_each_access_unit() {
        let cfg = VideoEncoderConfig::default();
        for backend in [
            EncoderBackend::Nvenc,
            EncoderBackend::Vaapi,
            EncoderBackend::Qsv,
            EncoderBackend::Software,
        ] {
            let (_, _, post) = build_ffmpeg_encoder_args(&cfg, backend, Some("scale=640:480"));
            assert!(
                post.windows(2).any(|w| w == ["-flush_packets", "1"]),
                "missing -flush_packets for {backend:?}"
            );
        }
    }

    #[test]
    fn flushes_single_hevc_idr_and_p_frame_without_lookahead() {
        let mut s = VideoFrameSplitter::new(VideoCodecType::KH265);
        // Complete single IDR frame: VPS + SPS + PPS + IDR_W_RADL (first_slice=1 -> 0x80)
        let mut idr = Vec::new();
        idr.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C]);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01]);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC0]);
        idr.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x80, 0xAA, 0xBB]);

        assert!(s.push(&idr).is_empty());
        assert!(s.has_pending());
        let flushed = s.flush_pending().expect("IDR AU should flush immediately");
        assert_eq!(&flushed[..], &idr[..]);
        assert!(!s.has_pending());
        assert!(is_keyframe_au(VideoCodecType::KH265, &flushed));

        // Single P-frame: TRAIL_R (nal_type=1 -> 0x02, first_slice=1 -> 0x80)
        let p_frame = [0, 0, 0, 1, 0x02, 0x01, 0x80, 0x11, 0x22];
        assert!(s.push(&p_frame).is_empty());
        assert!(s.has_pending());
        let flushed_p = s.flush_pending().expect("P-frame should flush");
        assert_eq!(&flushed_p[..], &p_frame[..]);
        assert!(!is_keyframe_au(VideoCodecType::KH265, &flushed_p));

        // Orphan VPS+SPS without VCL slice yet must NOT flush prematurely
        let orphan_hdr = [0, 0, 0, 1, 0x40, 0x01, 0x0C, 0, 0, 0, 1, 0x42, 0x01, 0x01];
        assert!(s.push(&orphan_hdr).is_empty());
        assert!(!s.has_pending());
        assert!(s.flush_pending().is_none());
    }

    #[test]
    fn splits_hevc_prefix_sei_as_new_au_and_keeps_suffix_sei_attached() {
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH265);
        let mut stream = Vec::new();
        // Frame 1: PREFIX_SEI (nal_type 39 -> b0 = 0x4E) + IDR slice (nal_type 19 -> 0x26, b2 = 0x80)
        //          + SUFFIX_SEI (nal_type 40 -> b0 = 0x50)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x4E, 0x01, 0x01, 0x11]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x80, 0xAA]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x50, 0x01, 0x02, 0x22]);
        // Frame 2: PREFIX_SEI (nal_type 39 -> 0x4E) + P slice (nal_type 1 -> 0x02, b2 = 0x80)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x4E, 0x01, 0x01, 0x33]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x02, 0x01, 0x80, 0xBB]);
        // Frame 3: PREFIX_SEI (nal_type 39) triggers flush of Frame 2 immediately!
        stream.extend_from_slice(&[0, 0, 0, 1, 0x4E, 0x01, 0x01, 0x44]);

        let aus = s.push(&stream);
        assert_eq!(aus.len(), 2);
        // AU 0 starts with Frame 1 PREFIX_SEI, includes IDR + SUFFIX_SEI, and does NOT include Frame 2 PREFIX_SEI
        assert_eq!(
            &aus[0][..],
            &[
                0, 0, 0, 1, 0x4E, 0x01, 0x01, 0x11, // Frame 1 PREFIX_SEI
                0, 0, 0, 1, 0x26, 0x01, 0x80, 0xAA, // Frame 1 IDR
                0, 0, 0, 1, 0x50, 0x01, 0x02, 0x22, // Frame 1 SUFFIX_SEI
            ]
        );
        // AU 1 starts with Frame 2 PREFIX_SEI + Frame 2 P slice
        assert_eq!(
            &aus[1][..],
            &[
                0, 0, 0, 1, 0x4E, 0x01, 0x01, 0x33, // Frame 2 PREFIX_SEI
                0, 0, 0, 1, 0x02, 0x01, 0x80, 0xBB, // Frame 2 P slice
            ]
        );
    }

    #[test]
    fn splits_h264_sei_as_new_au() {
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH264);
        let mut stream = Vec::new();
        // Frame 1: SPS (0x67) + PPS (0x68) + SEI (nal_type 6 -> 0x06) + IDR (0x65)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x06, 0x05, 0x01]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
        // Frame 2: SEI (0x06) + non-IDR (0x41, first_mb=0 -> 0x9A)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x06, 0x05, 0x02]);
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02]);
        // Frame 3: SEI (0x06) triggers flush of Frame 2
        stream.extend_from_slice(&[0, 0, 0, 1, 0x06, 0x05, 0x03]);

        let aus = s.push(&stream);
        assert_eq!(aus.len(), 2);
        assert!(aus[0].starts_with(&[0, 0, 0, 1, 0x67]));
        assert!(!aus[0].ends_with(&[0x06, 0x05, 0x02]));
        assert_eq!(
            &aus[1][..],
            &[
                0, 0, 0, 1, 0x06, 0x05, 0x02, // Frame 2 SEI
                0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02, // Frame 2 slice
            ]
        );
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264 and libx265"]
    fn ffmpeg_hevc_startup_feedback_preserves_first_pose_and_idr_multislice_tail() {
        for (codec, encoder, params, opts) in [
            (VideoCodecType::KH264, "libx264", "-x264-params", "slices=2:threads=2"),
            (VideoCodecType::KH265, "libx265", "-x265-params", "slices=2:pools=2:log-level=error"),
        ] {
            let mut args = vec!["-f".into(), ffmpeg_output_format(codec).into(), "pipe:1".into()];
            let mut pipe = EncoderPipe::new(codec, Some(&mut args));
            let output = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=2",
                    "-frames:v", "1", "-c:v", encoder, "-preset", "ultrafast", "-tune", "zerolatency",
                    params, opts]).args(&args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let mut out = Vec::new();
            pipe.push(&output.stdout, &mut out).unwrap();
            assert_eq!(out.len(), 1);
            let picture = out.pop().unwrap();
            let mut off = 0;
            let mut slices = Vec::new();
            while let Some((i, n)) = find_start_code(&picture, off) {
                off = i + n;
                let idr = if codec == VideoCodecType::KH264 { picture[off] & 31 == 5 }
                    else { matches!((picture[off] >> 1) & 63, 16..=21) };
                if idr { slices.push((i,n)); }
            }
            assert!(slices.len() >= 2);
            let (start, prefix) = slices[1];
            let second = output.stdout.len() - picture.len() + start;
            for split in [second/2, second, second+prefix, second+prefix+1, second+prefix+2, output.stdout.len()-1] {
                let mut pipe = EncoderPipe::new(codec, Some(&mut vec!["-f".into(), ffmpeg_output_format(codec).into(), "pipe:1".into()]));
                pipe.push(&output.stdout[..split], &mut out).unwrap();
                assert!(out.is_empty());
                pipe.push(&output.stdout[split..], &mut out).unwrap();
                assert_eq!(out.as_slice(), std::slice::from_ref(&picture));
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg with libx264 and libx265"]
    async fn ffmpeg_hevc_startup_feedback_preserves_first_pose_and_idr_on_input_eof() {
        for codec in [VideoCodecType::KH264, VideoCodecType::KH265] {
            let cfg = VideoEncoderConfig {
                width: 320, height: 240, fps: 2, codec,
                backend: EncoderBackend::Software, ..Default::default()
            };
            let (raw, input) = mpsc::channel(2);
            let (encoded, mut output) = mpsc::channel(8);
            let (_kf, keyframes) = mpsc::channel(1);
            let (_stop, stop) = watch::channel(false);
            let (_rate, rate) = watch::channel(cfg.bitrate_kbps);
            spawn_ffmpeg_worker(cfg, "rgb0", input, encoded, keyframes, stop, rate, false);
            tokio::time::timeout(Duration::from_secs(8), async {
                for pose in 1..=3 {
                    raw.send((vec![pose; 320 * 240 * 4], pose)).await.unwrap();
                }
                drop(raw);
                for pose in 1..=3 {
                    let (au, meta) = output.recv().await.unwrap();
                    assert_eq!(meta, Some(pose));
                    if pose == 1 { assert!(is_vr_keyframe_au(codec, &au)); }
                }
                assert!(output.recv().await.is_none());
            }).await.unwrap();
        }
    }

    #[test]
    fn framed_pipe_keeps_both_slices_and_static_tail_across_every_split() {
        for codec in [VideoCodecType::KH264, VideoCodecType::KH265] {
            let slice = if codec == VideoCodecType::KH264 { [0x65, 0x88, 0x21] } else { [0x26, 1, 0x80] };
            let pic = [&[0,0,0,1][..], &slice, &[0,0,1, slice[0], 1, 0x22]].concat();
            let header = format!("0, 1, 1, 1, {}, 0xdeadbeef\n", pic.len());
            let data = [b"#software: test\n".as_slice(), header.as_bytes(), &pic, header.as_bytes(), &pic].concat();
            for split in 0..=data.len() {
                let (_, _, mut args) = build_ffmpeg_encoder_args(&VideoEncoderConfig::default(), EncoderBackend::Software, None);
                let mut reader = EncoderPipe::new(codec, Some(&mut args));
                let mut frames = Vec::new();
                let mut out = Vec::new();
                for chunk in [&data[..split], &[], &data[split..]] {
                    reader.push(chunk, &mut out).unwrap();
                    frames.append(&mut out);
                }
                assert_eq!(frames.len(), 2);
                assert!(frames.iter().all(|f| f.as_ref() == pic));
            }
        }
    }

    #[test]
    fn flush_pending_releases_frame_stuck_behind_a_short_prefix() {
        // A complete access unit followed by a truncated start code: nothing more will ever
        // arrive for it, so the pending frame must not be held back.
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH264);
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]); // IDR slice
        stream.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02]); // P slice
        stream.extend_from_slice(&[0, 0]); // trailing prefix that can never become a NAL
        let out = s.push(&stream);
        // The IDR is emitted as soon as the next slice starts a new unit; only the P slice plus
        // the truncated prefix stay behind.
        assert_eq!(out.len(), 1, "IDR must be delivered immediately");
        assert!(s.has_pending());

        let flushed = s.flush_pending().expect("pending frame is released");
        assert!(
            flushed.windows(6).any(|w| w == [0, 0, 0, 1, 0x41, 0x9A]),
            "flushed unit must carry the P slice"
        );
        assert!(
            flushed.ends_with(&[0, 0]),
            "the unterminated prefix stays attached to no frame"
        );
        assert!(!s.has_pending());
        assert!(s.flush_pending().is_none());
    }

    #[test]
    fn fast_start_code_matches_scalar_reference() {
        fn scalar(buf: &[u8], from: usize) -> Option<(usize, usize)> {
            let mut i = from;
            while i + 3 <= buf.len() {
                if buf[i] == 0 && buf[i + 1] == 0 {
                    if buf[i + 2] == 1 {
                        return Some((i, 3));
                    }
                    if i + 4 <= buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                        return Some((i, 4));
                    }
                }
                i += 1;
            }
            None
        }

        let samples: &[&[u8]] = &[
            &[],
            &[0],
            &[0, 0],
            &[0, 0, 1],
            &[0, 0, 0, 1],
            &[0, 0, 0, 0, 1, 0x65],
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 0, 1, 0xAA],
            &[0x11, 0, 0x22, 0, 0, 0x33, 0, 0, 0, 1, 0x44, 0, 0, 1],
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            &[0x80, 0x81, 0x01, 0xFF, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01],
        ];
        for buf in samples {
            for from in 0..=buf.len() {
                assert_eq!(find_start_code(buf, from), scalar(buf, from));
            }
        }
    }
}

mod keyframe_tests {
    use super::*;

    #[test]
    fn annexb_keyframe_detection() {
        let h264_idr = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x65, 9];
        let h264_p = [0, 0, 0, 1, 0x41, 9, 9];
        assert_eq!(
            annexb_is_keyframe(VideoCodecType::KH264, &h264_idr),
            Some(true)
        );
        assert_eq!(
            annexb_is_keyframe(VideoCodecType::KH264, &h264_p),
            Some(false)
        );
        // H.265: VPS (32) then IDR_W_RADL (19); TRAIL_R (1) is not a keyframe.
        let h265_idr = [0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x26, 1, 7];
        let h265_p = [0, 0, 1, 0x02, 1, 7];
        assert_eq!(
            annexb_is_keyframe(VideoCodecType::KH265, &h265_idr),
            Some(true)
        );
        assert_eq!(
            annexb_is_keyframe(VideoCodecType::KH265, &h265_p),
            Some(false)
        );
        assert_eq!(annexb_is_keyframe(VideoCodecType::KAv1, &h264_idr), None);
        // Parameter sets alone must not pass as a keyframe, and a P-slice early-exits
        // even if later slice payload bytes happen to contain start-code-like patterns.
        let h264_sps_only = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 4];
        let h265_vps_only = [0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 1];
        let h264_p_with_fake = [0, 0, 0, 1, 0x41, 0x9A, 0x00, 0x00, 0x01, 0x65, 0x88];
        let h265_p_with_fake = [0, 0, 0, 1, 0x02, 0x01, 0x80, 0x00, 0x00, 0x01, 0x26, 0x01];
        assert_eq!(annexb_is_keyframe(VideoCodecType::KH264, &h264_sps_only), Some(false));
        assert_eq!(annexb_is_keyframe(VideoCodecType::KH265, &h265_vps_only), Some(false));
        assert!(!is_vr_keyframe_au(VideoCodecType::KH264, &h264_sps_only));
        assert!(!is_vr_keyframe_au(VideoCodecType::KH265, &h265_vps_only));
        assert_eq!(annexb_is_keyframe(VideoCodecType::KH264, &h264_p_with_fake), Some(false));
        assert_eq!(annexb_is_keyframe(VideoCodecType::KH265, &h265_p_with_fake), Some(false));
    }

    #[test]
    fn annexb_splitter_zero_copy_handles_leading_garbage_degenerate_nals_and_trailing_sc() {
        // Multi-NAL IDR with leading garbage and degenerate short NAL between SPS and IDR.
        let mut s = AnnexBAuSplitter::new(VideoCodecType::KH264);
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]); // leading garbage
        stream.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E]); // SPS
        stream.extend_from_slice(&[0, 0, 1, 0x00]); // degenerate 1-byte NAL (dropped)
        stream.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]); // PPS
        stream.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]); // IDR
        stream.extend_from_slice(&[0, 0, 0, 1]); // trailing incomplete start code of next AU

        let aus = s.push(&stream);
        assert!(aus.is_empty(), "IDR awaits next NAL header to know if it starts a new AU");
        assert!(s.has_pending());
        // Flush releases the complete IDR AU and preserves the trailing start code for the next read.
        let idr = s.flush_pending().expect("IDR flushed");
        assert_eq!(
            &idr[..],
            &[
                0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E,
                0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80,
                0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21,
            ]
        );
        assert!(!s.has_pending());

        // Appending the remaining bytes of the next P-slice completes it using the preserved start code.
        let aus2 = s.push(&[0x41, 0x9A, 0x11, 0x22]);
        assert!(aus2.is_empty());
        assert!(s.has_pending());
        let p = s.flush_pending().expect("P-slice flushed");
        assert_eq!(&p[..], &[0, 0, 0, 1, 0x41, 0x9A, 0x11, 0x22]);
        assert!(!s.has_pending());

        // Verify multi-NAL IDR zero-copy slice comes directly from splitter's buffer allocation.
        let mut s2 = AnnexBAuSplitter::new(VideoCodecType::KH265);
        let mut hevc = Vec::new();
        hevc.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C]);
        hevc.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01]);
        hevc.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x80, 0xAA, 0xBB]);
        hevc.extend_from_slice(&[0, 0, 0, 1, 0x02, 0x01, 0x80, 0xCC]);
        let rb = s2.read_buf_mut(hevc.len());
        let base_ptr = rb.as_ptr();
        rb.extend_from_slice(&hevc);
        let mut out = Vec::new();
        s2.drain_into(&mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].as_ptr(), base_ptr, "multi-NAL IDR should be zero-copy from buf");
        assert_eq!(&out[0][..], &hevc[..hevc.len() - 8]);
    }

    #[test]
    fn qsv_ffmpeg_args_reduce_hw_frames_and_enable_h264_low_power() {
        let cfg = VideoEncoderConfig {
            codec: VideoCodecType::KH264,
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        let (enc, _, post) = build_ffmpeg_encoder_args(&cfg, EncoderBackend::Qsv, None);
        assert_eq!(enc, "h264_qsv");
        assert!(post.iter().any(|a| a.contains("extra_hw_frames=16")));
        assert!(!post.iter().any(|a| a.contains("extra_hw_frames=64")));

        let mut args = vec!["-async_depth".to_string(), "1".to_string()];
        apply_qsv_tuning_args("h264_qsv", 1920, 1, true, true, None, &mut args);
        assert_eq!(
            args,
            ["-async_depth", "1", "-low_power", "1", "-low_delay_brc", "1"]
        );

        let mut disabled = vec!["-async_depth".to_string(), "1".to_string()];
        apply_qsv_tuning_args("h264_qsv", 1920, 2, false, true, Some(2), &mut disabled);
        assert_eq!(disabled, ["-async_depth", "2"]);

        let mut hevc = vec!["-async_depth".to_string(), "1".to_string()];
        apply_qsv_tuning_args("hevc_qsv", 1920, 2, true, true, None, &mut hevc);
        assert_eq!(
            hevc,
            ["-async_depth", "1", "-low_power", "1", "-tile_cols", "2"]
        );
    }
}
