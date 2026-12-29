use super::{Encoder, VrVpl};
use crate::{
    desktop::native_screencopy::QsvFrame,
    media::encoder::{EncoderBackend, VideoEncoderConfig, is_desktop_keyframe_au},
    proto::ps_rpc::video_codec_config::VideoCodecType,
};
use std::{os::fd::AsRawFd, time::Instant};

#[test]
fn slot_tokens_respect_async_depth_and_invariants() {
    use super::pipeline::SlotTokens;

    // async_depth == 0 clamps to 1.
    let mut t0 = SlotTokens::new(0);
    assert_eq!(t0.capacity(), 1);
    assert_eq!(t0.in_flight(), 0);
    assert!(t0.has_free());
    assert_eq!(t0.acquire(), Some(0));
    assert!(!t0.has_free());
    assert_eq!(t0.in_flight(), 1);
    assert_eq!(t0.acquire(), None);
    t0.release(0);
    assert_eq!(t0.in_flight(), 0);
    assert!(t0.has_free());

    // async_depth == 2 (and >2 clamps to 2) rotates [0, 1] without overlap.
    let mut t2 = SlotTokens::new(4);
    assert_eq!(t2.capacity(), 2);
    let s0 = t2.acquire().unwrap();
    let s1 = t2.acquire().unwrap();
    assert_ne!(s0, s1);
    assert_eq!((s0, s1), (0, 1));
    assert_eq!(t2.in_flight(), 2);
    assert_eq!(t2.acquire(), None);

    // Returning slot 0 frees it while slot 1 stays in flight.
    t2.release(s0);
    assert_eq!(t2.in_flight(), 1);
    assert!(t2.has_free());
    let s0_again = t2.acquire().unwrap();
    assert_eq!(s0_again, s0);
    assert_eq!(t2.in_flight(), 2);

    t2.release(s1);
    t2.release(s0_again);
    assert_eq!(t2.in_flight(), 0);
}

#[test]
fn choose_vpl_slot_skips_protected_slot() {
    use super::pipeline::choose_vpl_slot;
    use super::VPL_SLOTS;

    let mut next = 0usize;
    assert_eq!(choose_vpl_slot(&mut next, Some(0)), 1);
    assert_eq!(choose_vpl_slot(&mut next, Some(2)), 3);
    assert_eq!(choose_vpl_slot(&mut next, None), 0);
    assert_eq!(choose_vpl_slot(&mut next, Some(1)), 2);
    // Wraps cleanly around VPL_SLOTS without selecting protected slot.
    next = VPL_SLOTS - 1;
    assert_eq!(choose_vpl_slot(&mut next, Some(VPL_SLOTS - 1)), 0);
}

#[test]
fn bitrate_gate_debounces_only_after_reinit_fallback() {
    use super::pipeline::VplBitrateGate;
    use std::time::Duration;

    let t0 = Instant::now();
    let mut gate = VplBitrateGate::new(20_000);
    // Live Reset path: every change applies immediately.
    assert!(gate.should_apply(21_000, t0));
    gate.record_applied(21_000, false, t0);
    assert!(gate.should_apply(21_500, t0 + Duration::from_millis(250)));

    // Once Close+Init fallback triggers, debounce requires >=25% delta AND >=2.5s cooldown.
    gate.record_applied(20_000, true, t0);
    // Small delta after cooldown -> blocked.
    assert!(!gate.should_apply(24_000, t0 + Duration::from_secs(5)));
    // Large delta before cooldown -> blocked.
    assert!(!gate.should_apply(14_000, t0 + Duration::from_millis(2499)));
    // Large delta at cooldown -> allowed.
    assert!(gate.should_apply(15_000, t0 + Duration::from_millis(2500)));
    assert!(gate.should_apply(25_000, t0 + Duration::from_millis(2500)));
    gate.record_applied(25_000, true, t0 + Duration::from_millis(2500));
    assert!(!gate.should_apply(10_000, t0 + Duration::from_millis(3000)));
}

#[test]
#[ignore = "requires an Intel GPU with oneVPL runtime (libvpl.so.2)"]
fn live_native_vpl_vr_dmabuf_stereo() {
    use super::super::gbm::{DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_LINEAR, GbmDevice};

    let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Vpl, None).unwrap();
    let node = device.as_deref().unwrap();
    let cfg = VideoEncoderConfig {
        backend: EncoderBackend::Vpl,
        device: device.clone(),
        codec: VideoCodecType::KH265,
        width: 1472,
        height: 1472,
        fps: 90,
        bitrate_kbps: 30_000,
        ..Default::default()
    };
    let gbm = GbmDevice::open_path(node).unwrap();
    let bos = [0, 1].map(|_| gbm.alloc_linear(2944, 1472, DRM_FORMAT_ABGR8888).unwrap());
    let mut eyes = [0, 1].map(|_| VrVpl::open(&cfg).unwrap());
    for (eye, encoder) in eyes.iter_mut().enumerate() {
        let crop = if eye == 0 {
            (0, 0, 1472, 1472)
        } else {
            (1472, 0, 1472, 1472)
        };
        for (slot, bo) in bos.iter().enumerate() {
            encoder
                .bind_dmabuf_slot(
                    slot,
                    bo.fd.as_raw_fd(),
                    2944,
                    1472,
                    bo.stride,
                    DRM_FORMAT_ABGR8888,
                    DRM_FORMAT_MOD_LINEAR,
                    crop,
                )
                .unwrap();
        }
    }
    let mut next = [0; 2];
    let mut vpp_releases = 0usize;
    for i in 0..16 {
        if i == 8 {
            for encoder in &mut eyes {
                encoder.set_bitrate(15_000).unwrap();
            }
        }
        let slot = i & 1;
        let idr = i == 0 || i == 4 || i == 8;
        for (eye, encoder) in eyes.iter_mut().enumerate() {
            if let Some((pts, au)) = encoder
                .encode_dmabuf_slot(slot, idr, || vpp_releases += 1)
                .unwrap()
            {
                assert_eq!(pts, next[eye]);
                if pts == 0 || pts == 4 || pts == 8 {
                    assert!(crate::media::encoder::is_vr_keyframe_au(cfg.codec, au));
                }
                next[eye] += 1;
            }
        }
    }
    assert_eq!(vpp_releases, 32);
    assert!(next.iter().all(|n| *n >= 14), "unexpected buffering: {next:?}");
}

#[test]
#[ignore = "requires an Intel GPU with oneVPL runtime (libvpl.so.2)"]
fn live_native_vpl_vr_shm_stereo() {
    let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Vpl, None).unwrap();
    let cfg = VideoEncoderConfig {
        backend: EncoderBackend::Vpl,
        device,
        codec: VideoCodecType::KH264,
        width: 1472,
        height: 1472,
        fps: 90,
        bitrate_kbps: 30_000,
        ..Default::default()
    };
    let mut eyes = [0, 1].map(|_| VrVpl::open(&cfg).unwrap());
    let mut next = [0; 2];
    for i in 0..16 {
        if i == 8 {
            for encoder in &mut eyes {
                encoder.set_bitrate(15_000).unwrap();
            }
        }
        let rgb = vec![(i * 15) as u8; 1472 * 1472 * 4];
        let idr = i == 0 || i == 4 || i == 8;
        for (eye, encoder) in eyes.iter_mut().enumerate() {
            if let Some((pts, au)) = encoder.encode(&rgb, idr).unwrap() {
                assert_eq!(pts, next[eye]);
                if pts == 0 || pts == 4 || pts == 8 {
                    assert!(crate::media::encoder::is_vr_keyframe_au(cfg.codec, au));
                }
                next[eye] += 1;
            }
        }
    }
    assert!(next.iter().all(|n| *n >= 14), "unexpected buffering: {next:?}");
}

#[test]
#[ignore = "requires Intel oneVPL /dev/dri/renderD128 and verifies stacked NV12 DMA-BUF + sync_file"]
fn live_native_vpl_vr_dmabuf_nv12_and_sync_file() {
    use super::super::gbm::{DRM_FORMAT_ABGR8888, GbmDevice};
    let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Vpl, None).unwrap();
    let node = device.as_deref().unwrap();
    let cfg = VideoEncoderConfig {
        backend: EncoderBackend::Vpl,
        device: device.clone(),
        codec: VideoCodecType::KH265,
        width: 1472,
        height: 1472,
        fps: 90,
        bitrate_kbps: 30_000,
        ..Default::default()
    };
    let gbm = GbmDevice::open_path(node).unwrap();
    let eye_w = 1472u32;
    let eye_h = 1472u32;
    let pitch = eye_w.next_multiple_of(128);
    // Allocate a linear GBM buffer large enough for stacked stereo NV12 (pitch * eye_h * 3).
    let alloc_h = (pitch * eye_h * 3).div_ceil(eye_w * 4).max(eye_h);
    let bos = [0, 1].map(|_| gbm.alloc_linear(eye_w, alloc_h, DRM_FORMAT_ABGR8888).unwrap());
    let total_size = bos[0].stride * alloc_h;
    assert!(total_size >= pitch * eye_h * 3);
    let mut eyes = [0, 1].map(|_| VrVpl::open(&cfg).unwrap());
    for (eye, encoder) in eyes.iter_mut().enumerate() {
        let eye_offset = if eye == 0 { 0 } else { pitch * eye_h * 3 / 2 };
        for (slot, bo) in bos.iter().enumerate() {
            encoder
                .bind_dmabuf_nv12_slot(
                    slot,
                    bo.fd.as_raw_fd(),
                    eye_w,
                    eye_h,
                    pitch,
                    eye_offset,
                    total_size,
                )
                .unwrap();
        }
    }
    let t0 = Instant::now();
    let mut emitted = [0u32; 2];
    for i in 0..12 {
        let slot = i & 1;
        for (eye, encoder) in eyes.iter_mut().enumerate() {
            if let Some((_pts, au)) = encoder.encode_dmabuf_slot(slot, i == 0, || {}).unwrap() {
                if emitted[eye] == 0 {
                    assert!(crate::media::encoder::is_vr_keyframe_au(cfg.codec, au));
                }
                emitted[eye] += 1;
            }
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();
    eprintln!(
        "oneVPL VR NV12 DMA-BUF: direct_nv12_used={} intra_refresh={} emitted={emitted:?} ({:.1} stereo FPS)",
        eyes[0].direct_nv12_used(),
        eyes[0].intra_refresh_active(),
        f64::from(emitted[0].min(emitted[1])) / elapsed
    );
    assert!(emitted.iter().all(|&n| n >= 10), "unexpected buffering: {emitted:?}");
}

#[test]
#[ignore = "requires an Intel GPU with oneVPL runtime (libvpl.so.2)"]
fn live_native_vpl_desktop_async_pipeline() {
    use super::super::gbm::{DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_LINEAR, GbmDevice};

    let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Vpl, None).unwrap();
    let node = device.as_deref().unwrap();
    let gbm = GbmDevice::open_path(node).unwrap();
    let bos = [0, 1].map(|_| gbm.alloc_linear(1920, 1080, DRM_FORMAT_ABGR8888).unwrap());
    let vcs = crate::media::gpu::intel_vcs_engines(node);

    for codec in [VideoCodecType::KH265, VideoCodecType::KH264] {
        let cfg = VideoEncoderConfig {
            backend: EncoderBackend::Vpl,
            device: device.clone(),
            codec,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 25_000,
            ..Default::default()
        };
        let tile_cols = if codec == VideoCodecType::KH265 && vcs >= 2 {
            2
        } else {
            0
        };
        let mut enc = Encoder::open_at_rate(&cfg, 0, 0, true, tile_cols, 25_000, 2).unwrap();
        let mut last_pts = -1i64;
        let mut count = 0usize;
        for i in 0..20usize {
            let slot = i & 1;
            enc.sync_slot(slot).unwrap();
            let frame = QsvFrame {
                slot,
                allocation: (slot + 1) as u64,
                fd: std::os::fd::AsFd::as_fd(&bos[slot].fd),
                width: 1920,
                height: 1080,
                stride: bos[slot].stride,
                fourcc: DRM_FORMAT_ABGR8888,
                modifier: DRM_FORMAT_MOD_LINEAR,
            };
            if enc.inflight() >= 2
                && let Some((pts, au)) = enc.collect().unwrap()
            {
                assert!(pts > last_pts);
                if pts == 0 {
                    assert!(is_desktop_keyframe_au(codec, au));
                }
                last_pts = pts;
                count += 1;
            }
            let queued = enc.submit(Some(&frame), i == 0).unwrap();
            assert!(
                queued || i == 0,
                "{codec:?} i={i} returned MORE_DATA unexpectedly"
            );
        }
        while enc.inflight() > 0 {
            if let Some((pts, au)) = enc.collect().unwrap() {
                assert!(pts > last_pts);
                if pts == 0 {
                    assert!(is_desktop_keyframe_au(codec, au));
                }
                last_pts = pts;
                count += 1;
            }
        }
        eprintln!(
            "oneVPL desktop {codec:?}: intra_refresh={} emitted={count}/20",
            enc.intra_refresh_active()
        );
        assert!(
            count >= 19,
            "{codec:?} async pipeline unexpected buffering: {count}/20"
        );
    }
}

#[test]
#[ignore = "benchmarks Intel oneVPL async_depth and intra_refresh tuning toggles"]
fn live_native_vpl_tuning_toggles() {
    use super::super::gbm::{DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_LINEAR, GbmDevice};

    let (_, device) = crate::media::gpu::resolve_gpu(EncoderBackend::Vpl, None).unwrap();
    let node = device.as_deref().unwrap();
    let gbm = GbmDevice::open_path(node).unwrap();
    let bos = [0, 1].map(|_| gbm.alloc_linear(1920, 1080, DRM_FORMAT_ABGR8888).unwrap());
    let vcs = crate::media::gpu::intel_vcs_engines(node);
    let tile_cols = if vcs >= 2 { 2 } else { 0 };

    for (label, async_depth, intra_refresh) in [
        ("depth1+gdr", 1u32, true),
        ("depth2+gdr", 2u32, true),
        ("depth2+no-gdr", 2u32, false),
    ] {
        let mut cfg = VideoEncoderConfig {
            backend: EncoderBackend::Vpl,
            device: device.clone(),
            codec: VideoCodecType::KH265,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 25_000,
            ..Default::default()
        };
        cfg.tuning.intra_refresh = intra_refresh;
        let mut enc =
            Encoder::open_at_rate(&cfg, 0, 0, true, tile_cols, 25_000, async_depth).unwrap();
        let active_ir = enc.intra_refresh_active();
        if std::env::var_os("PICO_INTRA_REFRESH").is_none() {
            assert_eq!(active_ir, intra_refresh, "{label}: intra_refresh mismatch");
        }
        let t0 = Instant::now();
        let mut count = 0usize;
        for i in 0..30usize {
            let slot = i & 1;
            enc.sync_slot(slot).unwrap();
            let frame = QsvFrame {
                slot,
                allocation: (slot + 1) as u64,
                fd: std::os::fd::AsFd::as_fd(&bos[slot].fd),
                width: 1920,
                height: 1080,
                stride: bos[slot].stride,
                fourcc: DRM_FORMAT_ABGR8888,
                modifier: DRM_FORMAT_MOD_LINEAR,
            };
            if enc.inflight() >= async_depth as usize
                && let Some((pts, au)) = enc.collect().unwrap()
            {
                if pts == 0 {
                    assert!(is_desktop_keyframe_au(cfg.codec, au));
                }
                count += 1;
            }
            let _ = enc.submit(Some(&frame), i == 0).unwrap();
        }
        while enc.inflight() > 0 {
            if let Some((pts, au)) = enc.collect().unwrap() {
                if pts == 0 {
                    assert!(is_desktop_keyframe_au(cfg.codec, au));
                }
                count += 1;
            }
        }
        let elapsed = t0.elapsed();
        let fps = count as f64 / elapsed.as_secs_f64();
        eprintln!(
            "oneVPL {label}: {count}/30 frames ({fps:.1} FPS, avg {:.2} ms) intra_refresh={active_ir}",
            elapsed.as_secs_f64() * 1000.0 / count.max(1) as f64
        );
        assert!(count >= 29, "{label}: unexpected buffering {count}/30");
    }
}
