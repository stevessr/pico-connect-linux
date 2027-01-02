//! Direct Intel SVT-HEVC backend (`libSvtHevcEnc.so.1` via dlopen).
//! Opt-in only: SVT-HEVC uses ~2.3-3.3 GB RSS and ~96 worker threads per instance.
use crate::{
    media::encoder::VideoEncoderConfig,
    proto::ps_rpc::video_codec_config::VideoCodecType,
};
use anyhow::{Result, ensure};
use std::ffi::{CStr, c_char, c_void};

#[cfg(native_desktop)]
type PicoSvtHevcPktCb = unsafe extern "C" fn(*const u8, usize, i64, *mut c_void);

unsafe extern "C" {
    fn pico_svt_hevc_open(
        w: u32,
        h: u32,
        fps: i32,
        kbps: i32,
        bit_depth_10: i32,
        error: *mut c_char,
    ) -> *mut c_void;
    fn pico_svt_hevc_encode_rgbx(
        ctx: *mut c_void,
        src: *const u8,
        src_w: u32,
        src_h: u32,
        src_stride: u32,
        drm_fourcc: u32,
        idr: i32,
        out_data: *mut *const u8,
        out_pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    #[cfg(native_desktop)]
    fn pico_svt_hevc_encode_rgbx_cb(
        ctx: *mut c_void,
        src: *const u8,
        src_w: u32,
        src_h: u32,
        src_stride: u32,
        drm_fourcc: u32,
        idr: i32,
        cb: PicoSvtHevcPktCb,
        user: *mut c_void,
        error: *mut c_char,
    ) -> i32;
    #[cfg(native_desktop)]
    fn pico_svt_hevc_poll_cb(
        ctx: *mut c_void,
        cb: PicoSvtHevcPktCb,
        user: *mut c_void,
        error: *mut c_char,
    ) -> i32;
    #[cfg(test)]
    fn pico_svt_hevc_rgbx_to_yuv420_8_test(
        mode: i32,
        src: *const u8,
        w: u32,
        h: u32,
        stride: u32,
        fourcc: u32,
        y: *mut u8,
        u: *mut u8,
        v: *mut u8,
    ) -> i32;
    #[cfg(test)]
    fn pico_svt_hevc_rgbx_to_yuv420_10_test(
        mode: i32,
        src: *const u8,
        w: u32,
        h: u32,
        stride: u32,
        fourcc: u32,
        y: *mut u16,
        u: *mut u16,
        v: *mut u16,
    ) -> i32;
    #[cfg(test)]
    fn pico_svt_hevc_flush(
        ctx: *mut c_void,
        out_data: *mut *const u8,
        out_pts: *mut i64,
        error: *mut c_char,
    ) -> i32;
    fn pico_svt_hevc_close(ctx: *mut c_void);
}

pub(crate) struct VrSvtHevc {
    raw: *mut c_void,
    width: u32,
    height: u32,
    gop: u32,
    next_frame: u64,
}

unsafe impl Send for VrSvtHevc {}

impl Drop for VrSvtHevc {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { pico_svt_hevc_close(self.raw) };
        }
    }
}

impl VrSvtHevc {
    pub(crate) fn open(cfg: &VideoEncoderConfig) -> Result<Self> {
        ensure!(
            cfg.codec == VideoCodecType::KH265,
            "Intel SVT-HEVC only supports HEVC"
        );
        let w = cfg.width & !1;
        let h = cfg.height & !1;
        ensure!(w >= 64 && h >= 64, "SVT-HEVC resolution too small: {w}x{h}");
        let fps = cfg.fps.clamp(15, 240);
        let kbps = cfg.bitrate_kbps.max(500);
        let mut error = [0 as c_char; 256];
        let raw = unsafe {
            pico_svt_hevc_open(
                w,
                h,
                fps as i32,
                kbps as i32,
                i32::from(cfg.bit_depth_10),
                error.as_mut_ptr(),
            )
        };
        ensure!(
            !raw.is_null(),
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        tracing::warn!(
            width = w,
            height = h,
            bit_depth = if cfg.bit_depth_10 { 10 } else { 8 },
            "Opened Intel SVT-HEVC encoder (~2.3-3.3 GB RAM / 96 threads per instance)"
        );
        Ok(Self {
            raw,
            width: w,
            height: h,
            gop: cfg.gop.max(1),
            next_frame: 0,
        })
    }

    pub(crate) fn encode_rgbx(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        src_stride: u32,
        drm_fourcc: u32,
        idr: bool,
    ) -> Result<Option<(i64, &[u8])>> {
        let needed = (src_stride as usize).saturating_mul(src_h as usize);
        ensure!(src.len() >= needed, "SVT-HEVC input buffer too small");
        let force_idr = idr || self.next_frame % u64::from(self.gop) == 0;
        self.next_frame += 1;
        let mut error = [0 as c_char; 256];
        let mut data = std::ptr::null();
        let mut pts = -1i64;
        let n = unsafe {
            pico_svt_hevc_encode_rgbx(
                self.raw,
                src.as_ptr(),
                src_w,
                src_h,
                src_stride,
                drm_fourcc,
                i32::from(force_idr),
                &mut data,
                &mut pts,
                error.as_mut_ptr(),
            )
        };
        ensure!(
            n >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        if n == 0 || data.is_null() {
            return Ok(None);
        }
        Ok(Some((pts, unsafe {
            std::slice::from_raw_parts(data, n as usize)
        })))
    }

    /// Encode packed `rgb0` (R, G, B, X) matching SteamVR SHM input.
    pub(crate) fn encode(&mut self, rgb0: &[u8], idr: bool) -> Result<Option<(i64, &[u8])>> {
        self.encode_rgbx(rgb0, self.width, self.height, self.width * 4, 0, idr)
    }

    #[cfg(test)]
    pub(crate) fn flush(&mut self) -> Result<Option<(i64, &[u8])>> {
        let mut error = [0 as c_char; 256];
        let mut data = std::ptr::null();
        let mut pts = -1i64;
        let n = unsafe {
            pico_svt_hevc_flush(self.raw, &mut data, &mut pts, error.as_mut_ptr())
        };
        ensure!(
            n >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        if n == 0 || data.is_null() {
            return Ok(None);
        }
        Ok(Some((pts, unsafe {
            std::slice::from_raw_parts(data, n as usize)
        })))
    }
}

#[cfg(native_desktop)]
pub(super) fn waiting_for_output(err: &anyhow::Error) -> bool {
    err.downcast_ref::<super::native_screencopy::OutputUnavailable>()
        .is_some()
}

#[cfg(native_desktop)]
struct SvtCbState<'a> {
    slab: &'a mut bytes::BytesMut,
    package: crate::media::dynamic_packet::VideoPacketFormat,
    frame_index: &'a mut u32,
    codec: VideoCodecType,
    sender: &'a crate::transport::tcp::PeerSender,
    ch: u8,
    fps: u32,
    awaiting_idr: &'a mut bool,
    started: &'a mut bool,
    last_encode: &'a mut std::time::Instant,
    encode_t0: std::time::Instant,
    too_large: bool,
}

#[cfg(native_desktop)]
unsafe extern "C" fn on_svt_hevc_pkt(
    data: *const u8,
    len: usize,
    _pts: i64,
    user: *mut c_void,
) {
    let st = unsafe { &mut *(user.cast::<SvtCbState<'_>>()) };
    let encode_us = st.encode_t0.elapsed().as_micros().max(1) as u64;
    if data.is_null() || len == 0 || len > 16 * 1024 * 1024 {
        st.too_large = len > 16 * 1024 * 1024;
        return;
    }
    let au = unsafe { std::slice::from_raw_parts(data, len) };
    let is_kf = crate::media::encoder::is_desktop_keyframe_au(st.codec, au);
    st.sender.record_desktop_encode_us(st.ch, encode_us);
    if *st.awaiting_idr && !is_kf {
        return;
    }
    let pkt = super::capture::package_desktop_au_slice_timed_into(
        st.slab,
        st.package,
        *st.frame_index,
        au,
        encode_us,
    );
    *st.awaiting_idr = false;
    let accepted = st.sender.try_send_desktop_frame(st.ch, pkt, is_kf, st.fps);
    *st.frame_index = st.frame_index.wrapping_add(1);
    if accepted {
        *st.started = true;
        *st.last_encode = std::time::Instant::now();
    } else {
        *st.awaiting_idr = true;
    }
}

#[cfg(native_desktop)]
#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    output: &str,
    cfg: &VideoEncoderConfig,
    sender: crate::transport::tcp::PeerSender,
    video_channel: std::sync::Arc<std::sync::atomic::AtomicU8>,
    package_type: crate::media::dynamic_packet::VideoPacketFormat,
    stop: tokio::sync::watch::Receiver<bool>,
    keyframes: &mut tokio::sync::mpsc::Receiver<()>,
    frame_index: &mut u32,
) -> Result<()> {
    use std::sync::atomic::Ordering;
    let _rt_guard = crate::thread_sched::enter_realtime_media_thread("desktop-svt-hevc");
    let mut capture = super::native_screencopy::Capture::open(output, cfg.fps, false, false, cfg.tuning)?;
    capture.enable_ring();
    if sender.benchmark_origin.is_some() || !cfg.tuning.effective_damage_tracking() {
        capture.set_damage(false);
    }
    let mut encoder = VrSvtHevc::open(cfg)?;
    let mut pw = super::native_desktop::PwFrame::empty();
    let mut abr = super::desktop_adaptation::DesktopAbrState::new(cfg.bitrate_kbps);
    let mut started = false;
    let mut awaiting_idr = true;
    let mut last_ch = 0u8;
    let mut last_encode = std::time::Instant::now();
    let heartbeat = std::time::Duration::from_secs(1);
    let mut idle_stop = stop.clone();
    let mut idle_runtime = tokio::runtime::Handle::try_current().ok();
    let mut pkt_slab = bytes::BytesMut::with_capacity(super::capture::DESKTOP_AU_SLAB_BYTES);
    while !*stop.borrow() && stop.has_changed().is_ok() {
        let ch = video_channel.load(Ordering::Acquire);
        if sender.defer_unbound_desktop(ch) {
            if last_ch != 0 {
                last_ch = 0;
                started = false;
                awaiting_idr = true;
            }
            continue;
        }
        if ch != last_ch {
            last_ch = ch;
            awaiting_idr = true;
            abr.reset_channel();
        }
        let mut force_idr = awaiting_idr;
        while keyframes.try_recv().is_ok() {
            force_idr = true;
        }
        let (_, _, congested) = abr.poll(&sender, "svt-hevc", output, ch, &mut force_idr);
        if congested {
            abr.wait_for_writer(&sender, ch);
            continue;
        }
        if started && !force_idr && capture.idle_fd().is_some() {
            let remaining = heartbeat.saturating_sub(last_encode.elapsed());
            if !remaining.is_zero() && idle_runtime.is_some() {
                super::native_screencopy::wait_for_idle(
                    &capture,
                    &mut idle_runtime,
                    &mut idle_stop,
                    keyframes,
                    remaining,
                    ch,
                    &video_channel,
                    &sender,
                    &mut force_idr,
                );
                if *stop.borrow() || stop.has_changed().is_err() {
                    break;
                }
                if video_channel.load(Ordering::Acquire) != ch {
                    continue;
                }
            }
        }
        let got_frame = capture.next_with_timeout(&mut pw, 20)?;
        let mut cb_state = SvtCbState {
            slab: &mut pkt_slab,
            package: package_type,
            frame_index,
            codec: cfg.codec,
            sender: &sender,
            ch,
            fps: cfg.fps,
            awaiting_idr: &mut awaiting_idr,
            started: &mut started,
            last_encode: &mut last_encode,
            encode_t0: std::time::Instant::now(),
            too_large: false,
        };
        let mut error = [0 as c_char; 256];
        let n = if !got_frame {
            unsafe {
                pico_svt_hevc_poll_cb(
                    encoder.raw,
                    on_svt_hevc_pkt,
                    (&raw mut cb_state).cast(),
                    error.as_mut_ptr(),
                )
            }
        } else {
            if capture.next_copy_delay().is_some_and(|d| d.is_zero()) {
                capture.kick_next_copy()?;
            }
            if pw.pixels.is_null() || pw.len == 0 {
                continue;
            }
            let slice = unsafe { std::slice::from_raw_parts(pw.pixels, pw.len) };
            let needed = (pw.stride as usize).saturating_mul(pw.height as usize);
            ensure!(slice.len() >= needed, "SVT-HEVC input buffer too small");
            let idr = force_idr || encoder.next_frame % u64::from(encoder.gop) == 0;
            encoder.next_frame += 1;
            unsafe {
                pico_svt_hevc_encode_rgbx_cb(
                    encoder.raw,
                    slice.as_ptr(),
                    pw.width,
                    pw.height,
                    pw.stride,
                    pw.fourcc,
                    i32::from(idr),
                    on_svt_hevc_pkt,
                    (&raw mut cb_state).cast(),
                    error.as_mut_ptr(),
                )
            }
        };
        ensure!(
            n >= 0,
            "{}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        ensure!(!cb_state.too_large, "SVT-HEVC packet exceeded 16 MiB");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoder::annexb_is_keyframe;

    #[test]
    fn rgbx_to_yuv420_8_simd_matches_scalar() {
        let fourccs = [
            0x34325258u32, // XR24 (BGRX)
            0x34325241u32, // AR24 (BGRA)
            0x34324258u32, // XB24 (RGBX)
            0x34324241u32, // AB24 (RGBA)
            0u32,          // rgb0
        ];
        let widths = [2u32, 6, 14, 18, 30, 34, 62, 66, 78, 1366];
        let height = 8u32;

        let mut modes = vec![3]; // auto always tested
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("ssse3") {
                modes.push(1);
            }
            if is_x86_feature_detected!("avx2") {
                modes.push(2);
            }
        }

        for &fourcc in &fourccs {
            for &w in &widths {
                for pad_bytes in [0u32, 16u32] {
                    let stride = w * 4 + pad_bytes;
                    let total = (stride as usize) * (height as usize);
                    // Test both aligned and +1 unaligned source pointers.
                    for &misalign in &[0usize, 1usize] {
                        let mut backing = vec![0xA5u8; total + 16];
                        let src = &mut backing[misalign..misalign + total];
                        let mut seed = w.wrapping_mul(0x9E37_79B9) ^ fourcc ^ pad_bytes;
                        for y in 0..height {
                            for x in 0..w {
                                let off = (y * stride + x * 4) as usize;
                                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                                // Include extremes (0, 255) and non-zero X byte.
                                if y == 0 && x < 4 {
                                    let val = match x {
                                        0 => 0u8,
                                        1 => 255u8,
                                        2 => 128u8,
                                        _ => 1u8,
                                    };
                                    src[off] = val;
                                    src[off + 1] = 255u8.wrapping_sub(val);
                                    src[off + 2] = val;
                                    src[off + 3] = 0xFE;
                                } else {
                                    src[off] = (seed >> 24) as u8;
                                    src[off + 1] = (seed >> 16) as u8;
                                    src[off + 2] = (seed >> 8) as u8;
                                    src[off + 3] = (seed & 0xFF) as u8 | 1; // non-zero X
                                }
                            }
                        }

                        let y_len = (w as usize) * (height as usize);
                        let uv_len = ((w >> 1) as usize) * ((height >> 1) as usize);
                        let mut ref_y = vec![0x5Au8; y_len];
                        let mut ref_u = vec![0x5Au8; uv_len];
                        let mut ref_v = vec![0x5Au8; uv_len];
                        let rc = unsafe {
                            pico_svt_hevc_rgbx_to_yuv420_8_test(
                                0,
                                src.as_ptr(),
                                w,
                                height,
                                stride,
                                fourcc,
                                ref_y.as_mut_ptr(),
                                ref_u.as_mut_ptr(),
                                ref_v.as_mut_ptr(),
                            )
                        };
                        assert_eq!(rc, 0, "scalar failed for w={w} fourcc={fourcc:#x}");

                        for &mode in &modes {
                            let mut got_y = vec![0xC3u8; y_len];
                            let mut got_u = vec![0xC3u8; uv_len];
                            let mut got_v = vec![0xC3u8; uv_len];
                            let rc = unsafe {
                                pico_svt_hevc_rgbx_to_yuv420_8_test(
                                    mode,
                                    src.as_ptr(),
                                    w,
                                    height,
                                    stride,
                                    fourcc,
                                    got_y.as_mut_ptr(),
                                    got_u.as_mut_ptr(),
                                    got_v.as_mut_ptr(),
                                )
                            };
                            assert_eq!(rc, 0, "mode={mode} failed for w={w} fourcc={fourcc:#x}");
                            assert_eq!(
                                got_y, ref_y,
                                "Y mismatch mode={mode} w={w} pad={pad_bytes} misalign={misalign} fourcc={fourcc:#x}"
                            );
                            assert_eq!(
                                got_u, ref_u,
                                "U mismatch mode={mode} w={w} pad={pad_bytes} misalign={misalign} fourcc={fourcc:#x}"
                            );
                            assert_eq!(
                                got_v, ref_v,
                                "V mismatch mode={mode} w={w} pad={pad_bytes} misalign={misalign} fourcc={fourcc:#x}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn rgbx_to_yuv420_10_simd_matches_scalar() {
        let fourccs = [0x34325258u32, 0x34325241u32, 0x34324258u32, 0x34324241u32, 0u32];
        let widths = [2u32, 6, 14, 18, 30, 34, 62, 78];
        let height = 8u32;
        let mut modes = vec![3];
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("ssse3") {
                modes.push(1);
            }
            if is_x86_feature_detected!("avx2") {
                modes.push(2);
            }
        }
        for &fourcc in &fourccs {
            for &w in &widths {
                for pad_bytes in [0u32, 16u32] {
                    let stride = w * 4 + pad_bytes;
                    let total = (stride as usize) * (height as usize);
                    let mut src = vec![0u8; total];
                    let mut seed = w.wrapping_mul(0x9E37_79B9) ^ fourcc ^ pad_bytes;
                    for y in 0..height {
                        for x in 0..w {
                            let off = (y * stride + x * 4) as usize;
                            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                            src[off] = (seed >> 24) as u8;
                            src[off + 1] = (seed >> 16) as u8;
                            src[off + 2] = (seed >> 8) as u8;
                            src[off + 3] = 0xFE;
                        }
                    }
                    let y_len = (w as usize) * (height as usize);
                    let uv_len = ((w >> 1) as usize) * ((height >> 1) as usize);
                    let mut ref_y = vec![0u16; y_len];
                    let mut ref_u = vec![0u16; uv_len];
                    let mut ref_v = vec![0u16; uv_len];
                    assert_eq!(
                        unsafe {
                            pico_svt_hevc_rgbx_to_yuv420_10_test(
                                0, src.as_ptr(), w, height, stride, fourcc,
                                ref_y.as_mut_ptr(), ref_u.as_mut_ptr(), ref_v.as_mut_ptr(),
                            )
                        },
                        0
                    );
                    for &mode in &modes {
                        let mut got_y = vec![0xFFFFu16; y_len];
                        let mut got_u = vec![0xFFFFu16; uv_len];
                        let mut got_v = vec![0xFFFFu16; uv_len];
                        assert_eq!(
                            unsafe {
                                pico_svt_hevc_rgbx_to_yuv420_10_test(
                                    mode, src.as_ptr(), w, height, stride, fourcc,
                                    got_y.as_mut_ptr(), got_u.as_mut_ptr(), got_v.as_mut_ptr(),
                                )
                            },
                            0
                        );
                        assert_eq!(got_y, ref_y, "10-bit Y mismatch mode={mode} w={w} fourcc={fourcc:#x}");
                        assert_eq!(got_u, ref_u, "10-bit U mismatch mode={mode} w={w} fourcc={fourcc:#x}");
                        assert_eq!(got_v, ref_v, "10-bit V mismatch mode={mode} w={w} fourcc={fourcc:#x}");
                    }
                }
            }
        }
    }

    #[test]
    fn rgbx_to_yuv420_8_simd_all_extremes() {
        // Test every (R, G, B) corner plus sweeping values across 2x2 blocks so
        // top-left chroma sampling (p00 only, NOT 2x2 average) is strictly checked.
        let w = 64u32;
        let h = 64u32;
        let stride = w * 4;
        let mut src = vec![0u8; (stride * h) as usize];
        let vals = [0u8, 1, 127, 128, 254, 255];
        for y in 0..h {
            for x in 0..w {
                let off = (y * stride + x * 4) as usize;
                let idx = ((y * w + x) as usize) % (vals.len() * vals.len() * vals.len());
                src[off] = vals[idx % vals.len()];
                src[off + 1] = vals[(idx / vals.len()) % vals.len()];
                src[off + 2] = vals[(idx / (vals.len() * vals.len())) % vals.len()];
                src[off + 3] = 0x7F; // non-zero X
            }
        }
        let y_len = (w * h) as usize;
        let uv_len = ((w >> 1) * (h >> 1)) as usize;
        let mut ref_y = vec![0u8; y_len];
        let mut ref_u = vec![0u8; uv_len];
        let mut ref_v = vec![0u8; uv_len];
        for fourcc in [0x34325258u32, 0x34324258u32] {
            assert_eq!(
                unsafe {
                    pico_svt_hevc_rgbx_to_yuv420_8_test(
                        0, src.as_ptr(), w, h, stride, fourcc,
                        ref_y.as_mut_ptr(), ref_u.as_mut_ptr(), ref_v.as_mut_ptr(),
                    )
                },
                0
            );
            for mode in [1, 2, 3] {
                #[cfg(target_arch = "x86_64")]
                if (mode == 1 && !is_x86_feature_detected!("ssse3"))
                    || (mode == 2 && !is_x86_feature_detected!("avx2"))
                {
                    continue;
                }
                let mut gy = vec![0u8; y_len];
                let mut gu = vec![0u8; uv_len];
                let mut gv = vec![0u8; uv_len];
                assert_eq!(
                    unsafe {
                        pico_svt_hevc_rgbx_to_yuv420_8_test(
                            mode, src.as_ptr(), w, h, stride, fourcc,
                            gy.as_mut_ptr(), gu.as_mut_ptr(), gv.as_mut_ptr(),
                        )
                    },
                    0
                );
                assert_eq!(gy, ref_y, "extremes Y mismatch mode={mode} fourcc={fourcc:#x}");
                assert_eq!(gu, ref_u, "extremes U mismatch mode={mode} fourcc={fourcc:#x}");
                assert_eq!(gv, ref_v, "extremes V mismatch mode={mode} fourcc={fourcc:#x}");
            }
        }
    }

    #[test]
    #[ignore = "requires libSvtHevcEnc.so.1"]
    fn live_native_svt_hevc_8bit_and_10bit() {
        for bit_depth_10 in [false, true] {
            let cfg = VideoEncoderConfig {
                width: 1280,
                height: 720,
                fps: 60,
                gop: 60,
                bitrate_kbps: 15_000,
                codec: VideoCodecType::KH265,
                bit_depth_10,
                ..Default::default()
            };
            let mut enc = VrSvtHevc::open(&cfg).unwrap();
            let mut buf = vec![0u8; 1280 * 720 * 4];
            let mut packets = Vec::new();
            for i in 0..30u32 {
                for y in (0..720u32).step_by(16) {
                    let v = ((i * 11 + y) & 0xff) as u8;
                    let off = (y as usize) * 1280 * 4;
                    buf[off..off + 1280 * 4].fill(v);
                }
                if let Some((_, au)) = enc.encode(&buf, i == 0).unwrap() {
                    packets.push(au.to_vec());
                }
            }
            while let Some((_, au)) = enc.flush().unwrap() {
                packets.push(au.to_vec());
            }
            assert!(
                packets.len() >= 28,
                "bit_depth_10={bit_depth_10}: only {} packets",
                packets.len()
            );
            assert_eq!(
                annexb_is_keyframe(VideoCodecType::KH265, &packets[0]),
                Some(true),
                "bit_depth_10={bit_depth_10}: first packet not HEVC IDR"
            );
        }
    }
}
