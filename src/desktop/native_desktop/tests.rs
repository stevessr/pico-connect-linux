use super::*;

mod tests {
    use super::*;
    unsafe extern "C" { fn pico_pw_frame_size() -> usize; }
    #[test]
    fn static_shm_retries_same_sample_after_upload_or_first_encode_failure() {
        let pixels = [7u8; 64 * 32 * 4];
        for (upload_ok, allow_vk) in [(false, true), (true, true), (false, false)] {
            let mut startup = StartupSample::default();
            let frame = PwFrame { pixels: pixels.as_ptr(), len: pixels.len(), width: 64, height: 32,
                stride: 256, fourcc: crate::desktop::gbm::DRM_FORMAT_XRGB8888,
                modifier: 0, offset: 0, fd: -1, damage: 1,
                num_planes: 0, plane_fds: [-1; 4], plane_strides: [0; 4], plane_offsets: [0; 4] };
            let result = startup.upload(frame, false, allow_vk, |_| upload_ok)
                .and_then(|_| -> Result<()> {
                    // Warm upload with channel 0, then bind and re-enter the
                    // capture loop. Polling would relinquish the only sample.
                    assert_eq!(startup.poll_unless_held(|| panic!("returned static PipeWire buffer"))?,
                        (false, false));
                    bail!("injected first encode failure")
                });
            assert!(result.is_err());
            assert_eq!(startup.0.is_some(), allow_vk);
            if allow_vk {
                let (retry, inverted) = startup.0.take().expect("static source emits no second frame");
                assert_eq!((retry.pixels, retry.len, inverted), (pixels.as_ptr(), pixels.len(), false));
                assert_eq!(startup.poll_unless_held(|| Ok((true, false))).unwrap(), (true, false));
            }
        }
    }

    #[test]
    fn rgb_only_for_compatible_shm_surfaces() {
        use crate::desktop::gbm::*;
        let mut cfg = VideoEncoderConfig { width: 64, height: 32, ..Default::default() };
        let pixels = vec![0u8; 64 * 32 * 4];
        let mut frame = PwFrame {
            pixels: pixels.as_ptr(), len: pixels.len(), width: 64, height: 32,
            stride: 256, fourcc: DRM_FORMAT_XRGB8888, modifier: 0, offset: 0, fd: -1, damage: 1,
            num_planes: 0, plane_fds: [-1; 4], plane_strides: [0; 4], plane_offsets: [0; 4],
        };
        let check = |f: &PwFrame, c: &VideoEncoderConfig| rgb_input(f, c, 0, 0, false, 0, true);
        assert_eq!(check(&frame, &cfg), Some(false));
        frame.fourcc = DRM_FORMAT_ABGR8888;
        cfg.codec = VideoCodecType::KH265;
        assert_eq!(check(&frame, &cfg), Some(true));
        for (padding, transform, flip, color, limited) in [
            (16,0,false,0,true), (0,1,false,0,true), (0,0,true,0,true),
            (0,0,false,1,true), (0,0,false,4,true), (0,0,false,0,false),
        ] {
            assert_eq!(rgb_input(&frame, &cfg, padding, transform, flip, color, limited), None);
        }
        frame.fd = 4;
        assert_eq!(check(&frame, &cfg), None);
        frame.fd = -1;
        frame.modifier = 123;
        assert_eq!(check(&frame, &cfg), None);
        frame.modifier = 0;
        frame.len -= 1;
        assert_eq!(check(&frame, &cfg), None);
        frame.len += 1;
        cfg.bit_depth_10 = true;
        assert_eq!(check(&frame, &cfg), None);
        cfg.bit_depth_10 = false;
        cfg.codec = VideoCodecType::KAv1;
        assert_eq!(check(&frame, &cfg), None);
        cfg.codec = VideoCodecType::KH264;
        cfg.width = 62;
        assert_eq!(check(&frame, &cfg), None);
        cfg.width = 64;
        frame.fourcc = u32::from_le_bytes(*b"NV12");
        assert_eq!(check(&frame, &cfg), None);
        assert!(rgb_device(Some("bad-device")).is_none());
    }

    #[test]
    #[ignore = "requires a real niri SDR output, NVIDIA GPU and PICO_RGB_TEST_OUTPUT/WIDTH/HEIGHT"]
    fn live_niri_rgb_without_vulkan_or_external_fallback() {
        // Local counting sink: no network connection and no frame storage.
        let name = std::env::var("PICO_RGB_TEST_OUTPUT").unwrap();
        let cfg = VideoEncoderConfig {
            width: std::env::var("PICO_RGB_TEST_WIDTH").unwrap().parse().unwrap(),
            height: std::env::var("PICO_RGB_TEST_HEIGHT").unwrap().parse().unwrap(),
            device: std::env::var("PICO_RGB_TEST_UUID").ok(),
            backend: crate::media::encoder::EncoderBackend::Nvenc,
            nvenc_vulkan_fallback: false,
            ..Default::default()
        };
        assert_eq!(crate::desktop::backend::primary().output_transform(&name).as_deref(), Some("Normal"));
        let (stop, rx) = watch::channel(false);
        let sink = PeerSender::benchmark_sink((0, 0));
        let mut package = crate::session::ServerConfig::default().media_package(None);
        package.legacy_dynamic = true;
        let mut worker = Worker {
            source: Source::Wayland(name), cfg, sender: sink.clone(),
            channel: Arc::new(AtomicU8::new(1)), package, stop: rx,
            force: mpsc::channel(1).1, frame_index: 0,
            dma: false, pad: 0, transform: 0,
        };
        let timeout = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(6));
            let _ = stop.send(true);
        });
        worker.run().unwrap();
        timeout.join().unwrap();
        assert!(sink.video_counts(1).0 >= 2, "no repeated packed RGB frames");
    }

    #[test]
    fn pipewire_frame_ffi_layout() {
        assert_eq!(std::mem::size_of::<PwFrame>(), unsafe { pico_pw_frame_size() });
    }

    #[test]
    fn wc_memcpy_handles_unaligned_buffers_and_boundary_sizes() {
        let sizes = [0usize, 1, 7, 15, 16, 31, 32, 63, 64, 65, 127, 128, 4099, 65537];
        let src_offsets = [0usize, 1, 7, 15, 16, 31, 32, 63];
        let dst_offsets = [0usize, 1, 13, 31, 33];
        let max_len = sizes.iter().copied().max().unwrap() + 128;
        let mut src_buf = vec![0u8; max_len];
        for (i, b) in src_buf.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(131)).wrapping_add(i >> 3).wrapping_add(17)) as u8;
        }
        let mut dst_buf = vec![0xa5u8; max_len];
        for &size in &sizes {
            for &so in &src_offsets {
                for &doff in &dst_offsets {
                    dst_buf[..doff + size + 16].fill(0xa5);
                    unsafe {
                        pico_nvenc_wc_memcpy(
                            dst_buf.as_mut_ptr().add(doff).cast(),
                            src_buf.as_ptr().add(so).cast(),
                            size,
                        );
                    }
                    assert!(
                        dst_buf[..doff].iter().all(|&b| b == 0xa5),
                        "head clobbered for size={size} so={so} doff={doff}"
                    );
                    assert_eq!(
                        &dst_buf[doff..doff + size],
                        &src_buf[so..so + size],
                        "data mismatch for size={size} so={so} doff={doff}"
                    );
                    assert!(
                        dst_buf[doff + size..doff + size + 16].iter().all(|&b| b == 0xa5),
                        "tail clobbered for size={size} so={so} doff={doff}"
                    );
                }
            }
        }
    }
}

mod slot_tests{
    #[test]
    fn native_idrs_start_immediately_and_keep_distinct_phases_after_recovery() {
        use std::time::{Duration, Instant};
        let epoch = Instant::now();
        let mut streams = (0..4).map(|n| {
            let start = epoch + Duration::from_millis(n * 30);
            let mut s = super::IdrCadence::new(epoch, n, start);
            assert!(!s.cooling(start));
            s.completed(start);
            assert!(s.cooling(start + Duration::from_millis(99)));
            assert!(!s.cooling(start + Duration::from_millis(100)));
            s
        }).collect::<Vec<_>>();
        for sec in 1..=12 {
            let now = epoch + Duration::from_secs(sec);
            for (slot, s) in streams.iter_mut().enumerate() {
                if sec == 5 {
                    // Simultaneous repair, including just before slot zero.
                    s.completed(now - Duration::from_millis(50));
                }
                assert_eq!(s.periodic(now), sec != 5 && slot == (sec as usize - 1) % 4);
                if s.periodic(now) { s.completed(now); }
            }
        }
        // A long pause must not replay missed deadlines.
        let later = epoch + Duration::from_secs(300);
        streams[0].completed(later);
        assert!(!streams[0].periodic(later));
        assert!(streams[0].periodic(later + Duration::from_secs(1)));
    }

    #[test]
    fn nvenc_quality_tier_selects_speed_or_quality() {
        use crate::media::encoder::NvencQualityMode;
        assert_eq!(super::nvenc_quality_tier(NvencQualityMode::Auto, 60, 1920, 1080, 1, false, false), 1);
        assert_eq!(super::nvenc_quality_tier(NvencQualityMode::Auto, 60, 2560, 1600, 1, false, false), 1);
        assert_eq!(super::nvenc_quality_tier(NvencQualityMode::Auto, 61, 1920, 1080, 1, false, false), 0);
        assert_eq!(super::nvenc_quality_tier(NvencQualityMode::Auto, 165, 2560, 1600, 1, false, false), 0);
        assert_eq!(super::nvenc_quality_tier(NvencQualityMode::Auto, 60, 1920, 1080, 2, false, false), 0);
        assert_eq!(super::nvenc_quality_tier(NvencQualityMode::Auto, 60, 1920, 1080, 1, true, false), 0);
        assert_eq!(super::nvenc_quality_tier(NvencQualityMode::Auto, 60, 1920, 1080, 1, false, true), 0);
        assert_eq!(super::nvenc_quality_tier(NvencQualityMode::Auto, 60, 3840, 2160, 1, false, false), 0);
        assert_eq!(super::nvenc_quality_tier(NvencQualityMode::Speed, 60, 1920, 1080, 1, false, false), 0);
        assert_eq!(super::nvenc_quality_tier(NvencQualityMode::Quality, 165, 3840, 2160, 3, true, true), 1);
    }

    #[test]
    fn healthy_link_idr_cadence_relaxes_to_10s_while_keeping_phases() {
        use std::time::{Duration, Instant};
        let epoch = Instant::now();
        let mut s = super::IdrCadence::new(epoch, 0, epoch);
        s.completed(epoch);
        assert!(!s.periodic_with_health(epoch + Duration::from_secs(5), true));
        assert!(s.periodic_with_health(epoch + Duration::from_secs(5), false));
        assert!(!s.periodic_with_health(epoch + Duration::from_secs(9), true));
        assert!(s.periodic_with_health(epoch + Duration::from_secs(13), true));
    }

    #[test]
    fn delayed_165hz_surface_gets_one_refresh_opportunity() {
        use std::time::Duration;
        for (damage, expected) in [(Some(42),42), (None,41)] {
            let mut recovery = super::RecoveryPoll::default();
            let mut surface = 41;
            assert!(!recovery.arm(Duration::from_micros(6060),165));
            assert!(recovery.take(|_| panic!("fresh frame was deferred")).is_none());
            assert!(recovery.arm(Duration::from_micros(6061),165));
            if let Some(Some(newer)) = recovery.take(|ms| { assert_eq!(ms,1); damage }) {
                surface = newer;
            }
            assert_eq!(surface, expected);
            assert!(recovery.take(|_| panic!("static frame starved")).is_none());
            assert!(!recovery.arm(Duration::from_millis(10),60));
        }
    }

    use super::conversion_slot;
    #[test]
    fn never_overwrite_in_flight_external_slot(){
        for active in 0..2{
            for latest in 0..2{
                assert_eq!(conversion_slot(true,true,active,latest),1-active);
                assert_eq!(conversion_slot(true,false,active,latest),latest);
                assert_eq!(conversion_slot(false,true,active,latest),0);
            }
        }
    }
}

mod live_bench_tests {
    use super::*;
    use anyhow::Context;
    use std::os::fd::AsFd;

    fn run_nvenc_case(
        label: &str,
        width: u32,
        height: u32,
        codec_id: u32,
        fps: u32,
        bitrate_kbps: u32,
        use_dmabuf: bool,
        overlapped: bool,
        frames: usize,
    ) -> Result<(f64, u64, u64, u64)> {
        use crate::desktop::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        let ctx = VulkanNv12Context::shared_nvidia(None)?;
        let codec_enum = match codec_id {
            1 => VideoCodecType::KH264,
            2 => VideoCodecType::KH265,
            _ => VideoCodecType::KAv1,
        };
        let pad = if codec_id == 2 { (32 - (width % 32)) % 32 } else { 0 };
        let (mut vk0, fd0) = VulkanNv12Stream::new_with_format(ctx.clone(), width, height, pad, false)?;
        let mut error = [0 as std::ffi::c_char; 512];
        let enc = Encoder(unsafe {
            pico_nvenc_open(
                ctx.device_uuid.as_ptr(),
                fd0.into_raw_fd(),
                vk0.mem_alloc_size,
                vk0.buf_size,
                vk0.padded_w,
                vk0.dst_h,
                vk0.y_stride,
                fps,
                codec_id,
                bitrate_kbps,
                0,
                0,
                0,
                -1,
                -1,
                -1,
                error.as_mut_ptr(),
                error.len(),
            )
        });
        anyhow::ensure!(!enc.0.is_null(), "pico_nvenc_open failed: {:?}", unsafe {
            std::ffi::CStr::from_ptr(error.as_ptr())
        });

        let mut vk1 = if overlapped {
            let (second, fd1) = VulkanNv12Stream::new_with_format(ctx.clone(), width, height, pad, false)?;
            anyhow::ensure!(
                unsafe { pico_nvenc_import_slot(enc.0, fd1.into_raw_fd(), second.mem_alloc_size, second.buf_size) } != 0,
                "pico_nvenc_import_slot failed"
            );
            Some(second)
        } else {
            None
        };

        let (fmt, swap) = drm_fourcc_to_vk(DRM_FORMAT_XRGB8888).context("fmt")?;
        let stride = width * 4;
        let pixels = vec![0x7fu8; (stride * height) as usize];
        let mut dma_gbm = None;
        let mut dma_bos = None;
        let mut dma_slots = [0usize; 2];
        if use_dmabuf {
            let mut gbm_path = None;
            for gpu in crate::media::gpu::encoder_gpus() {
                if gpu.supports(crate::media::encoder::EncoderBackend::Nvenc) {
                    gbm_path = Some(gpu.node);
                    break;
                }
            }
            let node = gbm_path.context("missing NVIDIA render node")?;
            let gbm = GbmDevice::open_path(&node)?;
            let bo = gbm.alloc_linear(width, height, DRM_FORMAT_XRGB8888)?;
            let s0 = vk0.add_dmabuf_slot(
                bo.fd.as_fd(),
                width,
                height,
                bo.stride,
                bo.offset,
                bo.modifier,
                fmt,
            )?;
            dma_slots[0] = s0;
            if let Some(ref mut svk1) = vk1 {
                dma_slots[1] = svk1.add_dmabuf_slot(
                    bo.fd.as_fd(),
                    width,
                    height,
                    bo.stride,
                    bo.offset,
                    bo.modifier,
                    fmt,
                )?;
            }
            dma_gbm = Some(gbm);
            dma_bos = Some(bo);
        }
        let _keep_gbm = dma_gbm;
        let _keep_bo = dma_bos;

        // Warmup 4 frames
        for i in 0..4usize {
            if use_dmabuf {
                vk0.convert_dmabuf(dma_slots[0], 0, false, swap, None)?;
            } else {
                vk0.convert_shm(&pixels, width, height, stride, fmt, 0, false, swap)?;
            }
            let mut ptr = std::ptr::null();
            let mut len = 0usize;
            anyhow::ensure!(
                unsafe { pico_nvenc_slot_frame(enc.0, 0, i32::from(i == 0), &mut ptr, &mut len) } != 0,
                "warmup encode failed"
            );
        }

        if !overlapped {
            let pkg = VideoPacketFormat {
                kind: crate::proto::ps_rpc::package_config::PackageType::KDynamicExtension,
                legacy_dynamic: false,
            };
            let mut times = Vec::with_capacity(frames);
            let start = Instant::now();
            for i in 0..frames {
                let t0 = Instant::now();
                if use_dmabuf {
                    vk0.convert_dmabuf(dma_slots[0], 0, false, swap, None)?;
                } else {
                    vk0.convert_shm(&pixels, width, height, stride, fmt, 0, false, swap)?;
                }
                let idr = i == 0 || i == frames / 2;
                let (pkt, _kf) = encode_nvenc_slot(enc.0, 0, idr, pkg, i as u32 + 1, codec_enum)?;
                std::hint::black_box(pkt);
                times.push(t0.elapsed().as_micros() as u64);
            }
            let total = start.elapsed();
            times.sort_unstable();
            let avg = times.iter().sum::<u64>() / times.len() as u64;
            let p95 = times[times.len() * 95 / 100];
            let max = *times.last().unwrap();
            let achieved = frames as f64 / total.as_secs_f64();
            eprintln!("{label} serial: fps={achieved:.1} avg_us={avg} p95_us={p95} max_us={max}");
            return Ok((achieved, avg, p95, max));
        }

        let (tx, _rx) = mpsc::channel(4);
        let (ctrl, _) = mpsc::channel(1);
        let sender = PeerSender::new(ctrl, tx, "nvenc-bench".into(), false);
        let ch = Arc::new(AtomicU8::new(3));
        let (_quit, stop) = watch::channel(false);
        let pipeline = Pipeline::start(
            &enc,
            sender,
            ch,
            stop,
            VideoPacketFormat {
                kind: crate::proto::ps_rpc::package_config::PackageType::KDynamicExtension,
                legacy_dynamic: false,
            },
            codec_enum,
        )?;
        let mut frame_times = Vec::with_capacity(frames);
        let mut encoding_slot = 0usize;
        let mut latest_slot = 0usize;
        let mut in_flight = false;
        let mut done_count = 0usize;
        let start = Instant::now();
        for i in 0..frames {
            let slot = if in_flight { 1 - encoding_slot } else { latest_slot };
            let vk = if slot == 1 { vk1.as_mut().unwrap() } else { &mut vk0 };
            let t0 = Instant::now();
            if use_dmabuf {
                vk.convert_dmabuf(dma_slots[slot], 0, false, swap, None)?;
            } else {
                vk.convert_shm(&pixels, width, height, stride, fmt, 0, false, swap)?;
            }
            let conv_us = t0.elapsed().as_micros() as u64;
            latest_slot = slot;
            if in_flight {
                while let Some(done) = pipeline.poll_timeout(Duration::from_millis(50))? {
                    frame_times.push(done.elapsed_us);
                    done_count += 1;
                    break;
                }
            }
            pipeline.submit(EncodeJob {
                channel: 3,
                idr: i == 0 || i == frames / 2,
                index: i as u32 + 1,
                fps,
                conversion_us: Some(conv_us),
                snapshot_us: 0,
                slot: latest_slot,
                wait_val: 0,
                signal_val: 0,
            })?;
            encoding_slot = latest_slot;
            in_flight = true;
        }
        if in_flight {
            while let Some(done) = pipeline.poll_timeout(Duration::from_millis(50))? {
                frame_times.push(done.elapsed_us);
                done_count += 1;
                break;
            }
        }
        let total = start.elapsed();
        anyhow::ensure!(done_count == frames);
        frame_times.sort_unstable();
        let avg = frame_times.iter().sum::<u64>() / frame_times.len() as u64;
        let p95 = frame_times[frame_times.len() * 95 / 100];
        let max = *frame_times.last().unwrap();
        let achieved = frames as f64 / total.as_secs_f64();
        eprintln!("{label} overlap2: fps={achieved:.1} enc_avg_us={avg} enc_p95_us={p95} enc_max_us={max}");
        Ok((achieved, avg, p95, max))
    }

    #[test]
    fn gdr_suppresses_periodic_idr_only_when_healthy() {
        assert!(gdr_suppresses_periodic_idr(true, true));
        assert!(!gdr_suppresses_periodic_idr(true, false));
        assert!(!gdr_suppresses_periodic_idr(false, true));
        assert!(!gdr_suppresses_periodic_idr(false, false));
    }

    #[test]
    #[ignore = "verifies Ada SM 8.9 PTX linear DMA-BUF conversion on RTX 4070"]
    fn live_nvenc_ada_ptx_dmabuf_rtx4070() -> Result<()> {
        use crate::desktop::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        use std::os::fd::AsRawFd;
        let ctx = VulkanNv12Context::shared_nvidia(None)?;
        let (width, height, fps) = (1920u32, 1080u32, 60u32);
        let pad = (32 - (width % 32)) % 32;
        let (vk, fd) = VulkanNv12Stream::new_with_format(ctx.clone(), width, height, pad, false)?;
        let mut error = [0 as std::ffi::c_char; 512];
        let enc = Encoder(unsafe {
            pico_nvenc_open(
                ctx.device_uuid.as_ptr(),
                fd.into_raw_fd(),
                vk.mem_alloc_size,
                vk.buf_size,
                vk.padded_w,
                vk.dst_h,
                vk.y_stride,
                fps,
                2,
                20_000,
                0,
                0,
                0,
                -1,
                -1,
                -1,
                error.as_mut_ptr(),
                error.len(),
            )
        });
        anyhow::ensure!(!enc.0.is_null(), "pico_nvenc_open failed");
        // Prefer Intel renderD128 linear DMA-BUF (real hybrid cross-GPU path); fall back to NVIDIA.
        let gbm = GbmDevice::open_path("/dev/dri/renderD128")
            .or_else(|_| GbmDevice::open_path("/dev/dri/renderD129"))?;
        let bo = gbm.alloc_linear(width, height, DRM_FORMAT_XRGB8888)?;
        let dmabuf_len = (bo.offset as usize) + (bo.stride as usize) * (height as usize);
        let rc = unsafe {
            pico_nvenc_ada_convert_dmabuf(
                enc.0,
                bo.fd.as_raw_fd(),
                dmabuf_len,
                bo.offset,
                width,
                width,
                height,
                bo.stride,
                0,
                0,
                0,
                0,
            )
        };
        anyhow::ensure!(rc >= 0, "pico_nvenc_ada_convert_dmabuf fault rc={rc}");
        let pkg = crate::session::ServerConfig::default().media_package(None);
        let (pkt, kf) = encode_nvenc_slot(enc.0, 0, true, pkg, 0, VideoCodecType::KH265)?;
        anyhow::ensure!(kf && !pkt.is_empty(), "expected valid IDR after Ada PTX DMA-BUF convert");
        // Exercise async dual-slot band converter + partial row-band return 4 + encode_cb sync.
        let (vk1, fd1) = VulkanNv12Stream::new_with_format(ctx.clone(), width, height, pad, false)?;
        anyhow::ensure!(
            unsafe { pico_nvenc_import_slot(enc.0, fd1.into_raw_fd(), vk1.mem_alloc_size, vk1.buf_size) } != 0,
            "pico_nvenc_import_slot failed"
        );
        let rc_slot1 = unsafe {
            pico_nvenc_ada_convert_dmabuf_band(
                enc.0,
                bo.fd.as_raw_fd(),
                dmabuf_len,
                bo.offset,
                width,
                width,
                height,
                bo.stride,
                0,
                0,
                0,
                1,
                0,
                0,
            )
        };
        anyhow::ensure!(rc_slot1 > 0, "slot 1 full convert failed rc={rc_slot1}");
        let rc_band = unsafe {
            pico_nvenc_ada_convert_dmabuf_band(
                enc.0,
                bo.fd.as_raw_fd(),
                dmabuf_len,
                bo.offset,
                width,
                width,
                height,
                bo.stride,
                0,
                0,
                0,
                0,
                100,
                228,
            )
        };
        anyhow::ensure!(rc_band == 4, "expected partial row-band rc=4, got {rc_band}");
        let (pkt1, _) = encode_nvenc_slot(enc.0, 1, false, pkg, 1, VideoCodecType::KH265)?;
        let (pkt0, _) = encode_nvenc_slot(enc.0, 0, false, pkg, 2, VideoCodecType::KH265)?;
        anyhow::ensure!(!pkt1.is_empty() && !pkt0.is_empty(), "expected non-empty P frames after dual-slot Ada convert");
        eprintln!(
            "Ada SM 8.9 PTX linear DMA-BUF: rc={rc} slot1={rc_slot1} band={rc_band} idr_bytes={} p1={} p0={}",
            pkt.len(),
            pkt1.len(),
            pkt0.len()
        );
        Ok(())
    }

    #[test]
    #[ignore = "verifies NVENC Temporal AQ and multi-slice on RTX 4070"]
    fn live_nvenc_temporal_aq_and_multislice() -> Result<()> {
        use crate::desktop::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        let ctx = VulkanNv12Context::shared_nvidia(None)?;
        let (width, height, fps) = (1920u32, 1080u32, 60u32);
        let pad = (32 - (width % 32)) % 32;
        let (mut vk, fd) = VulkanNv12Stream::new_with_format(ctx.clone(), width, height, pad, false)?;
        let mut error = [0 as std::ffi::c_char; 512];
        // quality_tier = 1 enables Spatial AQ + Temporal AQ on desktop HEVC.
        let enc = Encoder(unsafe {
            pico_nvenc_open(
                ctx.device_uuid.as_ptr(),
                fd.into_raw_fd(),
                vk.mem_alloc_size,
                vk.buf_size,
                vk.padded_w,
                vk.dst_h,
                vk.y_stride,
                fps,
                2,
                20_000,
                0,
                0,
                1,
                -1,
                -1,
                -1,
                error.as_mut_ptr(),
                error.len(),
            )
        });
        anyhow::ensure!(!enc.0.is_null(), "pico_nvenc_open(tier=1) failed");
        let taq = unsafe { pico_nvenc_temporal_aq_active(enc.0) != 0 };
        let slices = unsafe { pico_nvenc_active_slices(enc.0) };
        let node = crate::media::gpu::encoder_gpus()
            .into_iter()
            .find(|g| g.supports(crate::media::encoder::EncoderBackend::Nvenc))
            .map(|g| g.node)
            .context("missing NVIDIA render node")?;
        let gbm = GbmDevice::open_path(&node)?;
        let bo = gbm.alloc_linear(width, height, DRM_FORMAT_XRGB8888)?;
        let (fmt, swap) = drm_fourcc_to_vk(DRM_FORMAT_XRGB8888).context("fmt")?;
        let ds = vk.add_dmabuf_slot(bo.fd.as_fd(), width, height, bo.stride, bo.offset, bo.modifier, fmt)?;
        vk.convert_dmabuf(ds, 0, false, swap, None)?;
        let pkg = crate::session::ServerConfig::default().media_package(None);
        for i in 0..10u32 {
            let (pkt, kf) = encode_nvenc_slot(enc.0, 0, i == 0, pkg, i, VideoCodecType::KH265)?;
            anyhow::ensure!(!pkt.is_empty(), "empty AU on frame {i}");
            if i == 0 {
                anyhow::ensure!(kf, "frame 0 must be keyframe");
            }
        }
        eprintln!("NVENC Temporal AQ={taq} slices={slices} 1080p HEVC tier=1 OK");
        Ok(())
    }

    #[test]
    #[ignore = "verifies NVENC GDR intra-refresh on RTX 4070"]
    fn live_nvenc_intra_refresh_gdr() -> Result<()> {
        use crate::desktop::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        let ctx = VulkanNv12Context::shared_nvidia(None)?;
        let (width, height, fps) = (1920u32, 1080u32, 60u32);
        let pad = (32 - (width % 32)) % 32;
        let (mut vk, fd) = VulkanNv12Stream::new_with_format(ctx.clone(), width, height, pad, false)?;
        let mut error = [0 as std::ffi::c_char; 512];
        let enc = Encoder(unsafe {
            pico_nvenc_open(
                ctx.device_uuid.as_ptr(),
                fd.into_raw_fd(),
                vk.mem_alloc_size,
                vk.buf_size,
                vk.padded_w,
                vk.dst_h,
                vk.y_stride,
                fps,
                2,
                20_000,
                0,
                0,
                0,
                -1,
                -1,
                -1,
                error.as_mut_ptr(),
                error.len(),
            )
        });
        anyhow::ensure!(!enc.0.is_null(), "pico_nvenc_open failed");
        let active = unsafe { pico_nvenc_intra_refresh_active(enc.0) != 0 };
        anyhow::ensure!(active, "expected NVENC GDR intra-refresh active");
        let node = crate::media::gpu::encoder_gpus()
            .into_iter()
            .find(|g| g.supports(crate::media::encoder::EncoderBackend::Nvenc))
            .map(|g| g.node)
            .context("missing NVIDIA render node")?;
        let gbm = GbmDevice::open_path(&node)?;
        let bo = gbm.alloc_linear(width, height, DRM_FORMAT_XRGB8888)?;
        let (fmt, swap) = drm_fourcc_to_vk(DRM_FORMAT_XRGB8888).context("fmt")?;
        let ds = vk.add_dmabuf_slot(bo.fd.as_fd(), width, height, bo.stride, bo.offset, bo.modifier, fmt)?;
        vk.convert_dmabuf(ds, 0, false, swap, None)?;
        let pkg = crate::session::ServerConfig::default().media_package(None);
        let mut idr_bytes = 0usize;
        let mut p_sizes = Vec::new();
        let mut unexpected_idrs = 0u32;
        let t0 = Instant::now();
        for i in 0..90u32 {
            let (pkt, kf) = encode_nvenc_slot(enc.0, 0, i == 0, pkg, i, VideoCodecType::KH265)?;
            if i == 0 {
                anyhow::ensure!(kf, "frame 0 must be forced IDR");
                idr_bytes = pkt.len();
            } else {
                if kf {
                    unexpected_idrs += 1;
                }
                p_sizes.push(pkt.len());
            }
        }
        let fps_out = 90.0 / t0.elapsed().as_secs_f64();
        p_sizes.sort_unstable();
        let median_p = p_sizes[p_sizes.len() / 2];
        let max_p = *p_sizes.last().unwrap_or(&0);
        eprintln!(
            "NVENC GDR 1080p HEVC: active={active} idr={idr_bytes}B median_p={median_p}B max_p={max_p}B unexpected_idrs={unexpected_idrs} ({fps_out:.1} FPS)"
        );
        anyhow::ensure!(unexpected_idrs == 0, "unexpected periodic IDRs under GDR: {unexpected_idrs}");
        Ok(())
    }

    #[test]
    #[ignore = "verifies zero-CPU-wait Vulkan<->CUDA timeline semaphores on RTX 4070"]
    fn live_nvenc_timeline_zero_wait() -> Result<()> {
        use crate::desktop::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        let ctx = VulkanNv12Context::shared_nvidia(None)?;
        anyhow::ensure!(ctx.timeline_supported, "Vulkan timeline semaphores unsupported");
        let (width, height, fps) = (1920u32, 1080u32, 120u32);
        let pad = (32 - (width % 32)) % 32;
        let (mut vk0, fd0) = VulkanNv12Stream::new_with_format(ctx.clone(), width, height, pad, false)?;
        let (mut vk1, fd1) = VulkanNv12Stream::new_with_format(ctx.clone(), width, height, pad, false)?;
        let mut error = [0 as std::ffi::c_char; 512];
        let enc = Encoder(unsafe {
            pico_nvenc_open(
                ctx.device_uuid.as_ptr(),
                fd0.into_raw_fd(),
                vk0.mem_alloc_size,
                vk0.buf_size,
                vk0.padded_w,
                vk0.dst_h,
                vk0.y_stride,
                fps,
                2,
                20_000,
                0,
                0,
                0,
                -1,
                -1,
                -1,
                error.as_mut_ptr(),
                error.len(),
            )
        });
        anyhow::ensure!(!enc.0.is_null(), "pico_nvenc_open failed");
        anyhow::ensure!(
            unsafe { pico_nvenc_import_slot(enc.0, fd1.into_raw_fd(), vk1.mem_alloc_size, vk1.buf_size) } != 0,
            "import slot 1 failed"
        );
        let tfd0 = vk0.export_timeline()?;
        let tfd1 = vk1.export_timeline()?;
        anyhow::ensure!(
            unsafe { pico_nvenc_import_timeline(enc.0, 0, tfd0.into_raw_fd()) } != 0,
            "import timeline 0 failed"
        );
        anyhow::ensure!(
            unsafe { pico_nvenc_import_timeline(enc.0, 1, tfd1.into_raw_fd()) } != 0,
            "import timeline 1 failed"
        );
        let node = crate::media::gpu::encoder_gpus()
            .into_iter()
            .find(|g| g.supports(crate::media::encoder::EncoderBackend::Nvenc))
            .map(|g| g.node)
            .context("missing NVIDIA render node")?;
        let gbm = GbmDevice::open_path(&node)?;
        let bo = gbm.alloc_linear(width, height, DRM_FORMAT_XRGB8888)?;
        let (fmt, swap) = drm_fourcc_to_vk(DRM_FORMAT_XRGB8888).context("fmt")?;
        let s0 = vk0.add_dmabuf_slot(bo.fd.as_fd(), width, height, bo.stride, bo.offset, bo.modifier, fmt)?;
        let s1 = vk1.add_dmabuf_slot(bo.fd.as_fd(), width, height, bo.stride, bo.offset, bo.modifier, fmt)?;
        let pkg = crate::media::dynamic_packet::VideoPacketFormat {
            kind: crate::proto::ps_rpc::package_config::PackageType::KRaw,
            legacy_dynamic: false,
        };
        let frames = 120u32;
        let mut bitstream = Vec::new();
        let t0 = Instant::now();
        for i in 0..frames {
            let slot = (i & 1) as usize;
            let (vk, ds) = if slot == 0 { (&mut vk0, s0) } else { (&mut vk1, s1) };
            vk.submit_dmabuf(ds, 0, false, swap, None)?;
            let wait_val = vk.last_timeline_value();
            let signal_val = wait_val + 1;
            let (pkt, kf) = encode_nvenc_slot_timeline(
                enc.0,
                slot as u32,
                i == 0,
                wait_val,
                signal_val,
                pkg,
                i,
                VideoCodecType::KH265,
            )?;
            vk.set_timeline_wait(signal_val);
            if i == 0 {
                anyhow::ensure!(kf, "frame 0 must be keyframe");
            }
            bitstream.extend_from_slice(&pkt);
        }
        let fps_out = f64::from(frames) / t0.elapsed().as_secs_f64();
        let io_streams = unsafe { pico_nvenc_io_streams_bound(enc.0) != 0 };
        eprintln!("1080p HEVC DMA-BUF timeline zero-wait: {fps_out:.1} FPS (io_streams_bound={io_streams}, bytes={})", bitstream.len());
        anyhow::ensure!(fps_out >= 120.0, "timeline path too slow: {fps_out:.1}");
        {
            use std::io::Write;
            let mut child = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-f", "hevc", "-i", "pipe:0", "-f", "null", "-"])
                .stdin(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()?;
            child.stdin.take().context("missing ffmpeg stdin")?.write_all(&bitstream)?;
            let out = child.wait_with_output()?;
            anyhow::ensure!(
                out.status.success() && out.stderr.is_empty(),
                "ffmpeg HEVC decode failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "benchmarks native NVIDIA Vulkan+NVENC AV1 and 10-bit HEVC P010 + Tier 1"]
    fn live_nvenc_av1_and_10bit_hevc() -> Result<()> {
        use crate::desktop::gbm::DRM_FORMAT_XRGB8888;
        let ctx = VulkanNv12Context::shared_nvidia(None)?;
        let (fmt, swap) = drm_fourcc_to_vk(DRM_FORMAT_XRGB8888).context("fmt")?;
        let cases = [
            ("1080p AV1 8-bit Tier0", 1920u32, 1080u32, 3u32, VideoCodecType::KAv1, 120u32, false, 0u32),
            ("1080p AV1 8-bit Tier1", 1920u32, 1080u32, 3u32, VideoCodecType::KAv1, 60u32, false, 1u32),
            ("1080p HEVC 10-bit P010 Tier0", 1920u32, 1080u32, 2u32, VideoCodecType::KH265, 120u32, true, 0u32),
            ("1080p HEVC 10-bit P010 Tier1", 1920u32, 1080u32, 2u32, VideoCodecType::KH265, 60u32, true, 1u32),
        ];
        for (label, width, height, codec_id, codec_enum, fps, bit_depth_10, tier) in cases {
            let pad = if codec_id == 2 { (32 - (width % 32)) % 32 } else { 0 };
            let (mut vk, fd) = VulkanNv12Stream::new_with_format(ctx.clone(), width, height, pad, bit_depth_10)?;
            vk.color_flags = if ctx.color_shader { 2 } else { 0 };
            let mut error = [0 as std::ffi::c_char; 512];
            let enc = Encoder(unsafe {
                pico_nvenc_open(
                    ctx.device_uuid.as_ptr(),
                    fd.into_raw_fd(),
                    vk.mem_alloc_size,
                    vk.buf_size,
                    vk.padded_w,
                    vk.dst_h,
                    vk.y_stride,
                    fps,
                    codec_id,
                    20_000,
                    u32::from(ctx.color_shader),
                    u32::from(bit_depth_10),
                    tier,
                    -1,
                    -1,
                    -1,
                    error.as_mut_ptr(),
                    error.len(),
                )
            });
            anyhow::ensure!(!enc.0.is_null(), "{label} pico_nvenc_open failed: {:?}", unsafe {
                std::ffi::CStr::from_ptr(error.as_ptr())
            });
            let pixels = vec![0x60u8; (width * height * 4) as usize];
            let pkg = crate::session::ServerConfig::default().media_package(None);
            let mut got_kf = false;
            let t0 = Instant::now();
            for i in 0..30u32 {
                vk.convert_shm(&pixels, width, height, width * 4, fmt, 0, false, swap)?;
                let (_pkt, kf) = encode_nvenc_slot(enc.0, 0, i == 0, pkg, i, codec_enum)?;
                if i == 0 {
                    got_kf = kf;
                    anyhow::ensure!(kf, "{label}: frame 0 must be recognized as keyframe");
                }
            }
            let elapsed = t0.elapsed();
            let achieved = 30.0 / elapsed.as_secs_f64();
            eprintln!("{label}: ok, keyframe={got_kf}, fps={achieved:.1}");
        }
        Ok(())
    }

    #[test]
    #[ignore = "benchmarks native NVIDIA Vulkan+NVENC desktop throughput directly on local GPU"]
    fn live_nvenc_throughput() -> Result<()> {
        for overlapped in [false, true] {
            for (label, w, h, codec, fps, kbps, dmabuf) in [
                ("1080p h264 dmabuf", 1920, 1080, 1, 120, 20_000, true),
                ("1080p hevc dmabuf", 1920, 1080, 2, 120, 20_000, true),
                ("1728x1080 hevc dmabuf", 1728, 1080, 2, 120, 20_000, true),
                ("1200x1920 hevc dmabuf", 1200, 1920, 2, 60, 20_000, true),
                ("2560x1600 hevc dmabuf", 2560, 1600, 2, 165, 25_000, true),
                ("4k hevc dmabuf", 3840, 2160, 2, 120, 30_000, true),
                ("1080p hevc shm", 1920, 1080, 2, 120, 20_000, false),
            ] {
                run_nvenc_case(label, w, h, codec, fps, kbps, dmabuf, overlapped, 160)?;
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "benchmarks multi-display concurrent NVIDIA NVENC streams"]
    fn live_nvenc_multi_display() -> Result<()> {
        let streams = [
            ("DP-1 1200x1920@60", 1200u32, 1920u32, 2u32, 60u32),
            ("HDMI-A-1 1920x1080@120", 1920, 1080, 2, 120),
            ("HDMI-A-1 2560x1440@120", 2560, 1440, 2, 120),
        ];
        let handles: Vec<_> = streams
            .into_iter()
            .map(|(label, w, h, codec, fps)| {
                std::thread::spawn(move || {
                    run_nvenc_case(label, w, h, codec, fps, 20_000, true, true, 160)
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for res in results {
            let (fps, avg, p95, max) = res?;
            anyhow::ensure!(fps >= 120.0, "concurrent NVENC stream too slow: {fps:.1} fps");
            eprintln!("concurrent summary: fps={fps:.1} avg={avg}us p95={p95}us max={max}us");
        }
        Ok(())
    }

    #[cfg(native_qsv)]
    #[test]
    #[ignore = "benchmarks hybrid 3-display streaming: DP-1 + HDMI-A-1 on NVIDIA NVENC concurrently with eDP-1 on Intel QSV"]
    fn live_hybrid_three_display() -> Result<()> {
        let h_dp1 = std::thread::spawn(|| {
            run_nvenc_case("DP-1 1200x1920@60 NVENC", 1200, 1920, 2, 60, 20_000, true, true, 180)
        });
        let h_hdmi = std::thread::spawn(|| {
            run_nvenc_case("HDMI-A-1 1920x1080@120 NVENC", 1920, 1080, 2, 120, 20_000, true, true, 360)
        });
        let h_edp = std::thread::spawn(|| {
            crate::desktop::native_qsv::bench_qsv_stream(
                "eDP-1 1728x1080@165",
                2560,
                1600,
                1728,
                1080,
                165,
                Duration::from_secs(3),
            )
        });
        let r_dp1 = h_dp1.join().unwrap();
        let r_hdmi = h_hdmi.join().unwrap();
        let r_edp = h_edp.join().unwrap();
        let (fps_dp1, avg_dp1, p95_dp1, max_dp1) = r_dp1?;
        let (fps_hdmi, avg_hdmi, p95_hdmi, max_hdmi) = r_hdmi?;
        let (fps_edp, avg_edp, p95_edp, max_edp) = r_edp?;
        eprintln!(
            "HYBRID 3-DISPLAY SUMMARY:\n  DP-1 (NVENC): {fps_dp1:.1} fps (avg={avg_dp1}us p95={p95_dp1}us max={max_dp1}us)\n  HDMI-A-1 (NVENC): {fps_hdmi:.1} fps (avg={avg_hdmi}us p95={p95_hdmi}us max={max_hdmi}us)\n  eDP-1 (QSV): {fps_edp:.2} fps (avg={avg_edp}us p95={p95_edp}us max={max_edp}us)"
        );
        anyhow::ensure!(fps_dp1 >= 120.0 && fps_hdmi >= 120.0, "NVENC streams slowed below 120 fps");
        anyhow::ensure!(fps_edp >= 160.0, "Intel QSV eDP-1 slowed below 160 fps: {fps_edp:.2}");
        anyhow::ensure!(max_edp <= 25_000, "Intel QSV eDP-1 max latency > 25ms: {max_edp}us");
        Ok(())
    }

    #[test]
    fn dmabuf_slot_cache_looks_up_replaces_and_caps() {
        let key = |ino: u64, off: u32| DmabufPlaneKey {
            len: 1,
            planes: [(7, ino, off), (0, 0, 0), (0, 0, 0), (0, 0, 0)],
        };
        let mut cache = DmabufSlotCache::<2>::new();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.get(key(1, 0)), None);

        cache.insert(key(1, 0), 0);
        cache.insert(key(2, 0), 1);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(key(1, 0)), Some(0));
        assert_eq!(cache.get(key(2, 0)), Some(1));
        assert_eq!(cache.get(key(1, 64)), None);

        // Replacing slot 0 keeps slot 1 cached.
        cache.insert(key(3, 0), 0);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(key(1, 0)), None);
        assert_eq!(cache.get(key(3, 0)), Some(0));
        assert_eq!(cache.get(key(2, 0)), Some(1));

        // Beyond capacity N, a brand new slot index is ignored.
        cache.insert(key(4, 0), 2);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(key(4, 0)), None);
    }

    #[test]
    #[ignore = "verifies and benchmarks NVENC intra_refresh, quality_tier, and cuda_sched tuning matrix on RTX 4070m"]
    fn live_nvenc_tuning_matrix() -> Result<()> {
        use crate::desktop::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
        use std::io::Write;
        use std::process::{Command, Stdio};

        let ctx = VulkanNv12Context::shared_nvidia(None)?;
        let (width, height, fps) = (1920u32, 1080u32, 60u32);
        let pad = (32 - (width % 32)) % 32;
        let node = crate::media::gpu::encoder_gpus()
            .into_iter()
            .find(|g| g.supports(crate::media::encoder::EncoderBackend::Nvenc))
            .map(|g| g.node)
            .context("missing NVIDIA render node")?;
        let gbm = GbmDevice::open_path(&node)?;
        let bo = gbm.alloc_linear(width, height, DRM_FORMAT_XRGB8888)?;
        let (fmt, swap) = drm_fourcc_to_vk(DRM_FORMAT_XRGB8888).context("fmt")?;
        let pkg = crate::media::dynamic_packet::VideoPacketFormat {
            kind: crate::proto::ps_rpc::package_config::PackageType::KRaw,
            legacy_dynamic: false,
        };

        for (label, quality_tier, cuda_sched, intra_refresh, expect_gdr, expect_taq) in [
            ("tier0+blocking+gdr", 0u32, 4i32, 1i32, true, false),
            ("tier0+blocking+no-gdr", 0u32, 4i32, 0i32, false, false),
            ("tier1+blocking+gdr", 1u32, 4i32, 1i32, true, true),
            ("tier0+auto+gdr", 0u32, 0i32, 1i32, true, false),
        ] {
            let (mut vk, fd) = VulkanNv12Stream::new_with_format(ctx.clone(), width, height, pad, false)?;
            let mut error = [0 as std::ffi::c_char; 512];
            let enc = Encoder(unsafe {
                pico_nvenc_open(
                    ctx.device_uuid.as_ptr(),
                    fd.into_raw_fd(),
                    vk.mem_alloc_size,
                    vk.buf_size,
                    vk.padded_w,
                    vk.dst_h,
                    vk.y_stride,
                    fps,
                    2,
                    20_000,
                    0,
                    0,
                    quality_tier,
                    cuda_sched,
                    1,
                    intra_refresh,
                    error.as_mut_ptr(),
                    error.len(),
                )
            });
            anyhow::ensure!(
                !enc.0.is_null(),
                "{label} pico_nvenc_open failed: {:?}",
                unsafe { std::ffi::CStr::from_ptr(error.as_ptr()) }
            );
            let ir = unsafe { pico_nvenc_intra_refresh_active(enc.0) != 0 };
            let taq = unsafe { pico_nvenc_temporal_aq_active(enc.0) != 0 };
            if std::env::var_os("PICO_INTRA_REFRESH").is_none() {
                anyhow::ensure!(ir == expect_gdr, "{label}: intra_refresh={ir}, expected {expect_gdr}");
            }
            if std::env::var_os("PICO_DESKTOP_NVENC_TEMPORAL_AQ").is_none() {
                anyhow::ensure!(taq == expect_taq, "{label}: temporal_aq={taq}, expected {expect_taq}");
            }
            let ds = vk.add_dmabuf_slot(bo.fd.as_fd(), width, height, bo.stride, bo.offset, bo.modifier, fmt)?;
            vk.convert_dmabuf(ds, 0, false, swap, None)?;
            // Warmup frame outside timing window.
            let (warm, kf) = encode_nvenc_slot(enc.0, 0, true, pkg, 0, VideoCodecType::KH265)?;
            anyhow::ensure!(kf && !warm.is_empty(), "{label}: warmup failed");
            let mut bitstream = warm.to_vec();
            let frames = 60u32;
            let t0 = Instant::now();
            for i in 1..=frames {
                let (pkt, _) = encode_nvenc_slot(enc.0, 0, false, pkg, i, VideoCodecType::KH265)?;
                anyhow::ensure!(!pkt.is_empty(), "{label}: empty AU at frame {i}");
                if i < 16 {
                    bitstream.extend_from_slice(&pkt);
                }
            }
            let elapsed = t0.elapsed();
            let fps_out = f64::from(frames) / elapsed.as_secs_f64();
            eprintln!(
                "NVENC {label}: {fps_out:.1} FPS (avg {:.0} us) gdr={ir} taq={taq}",
                elapsed.as_secs_f64() * 1_000_000.0 / f64::from(frames)
            );
            let mut child = Command::new("ffmpeg")
                .args(["-v", "error", "-f", "hevc", "-i", "pipe:0", "-f", "null", "-"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            child.stdin.take().context("missing ffmpeg stdin")?.write_all(&bitstream)?;
            let out = child.wait_with_output()?;
            anyhow::ensure!(
                out.status.success() && out.stderr.is_empty(),
                "{label}: ffmpeg decode failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(())
    }
}
