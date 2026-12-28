//! Direct Intel SVT-HEVC backend (`libSvtHevcEnc.so.1` via dlopen).
//! Opt-in only: SVT-HEVC uses ~2.3-3.3 GB RSS and ~96 worker threads per instance.
use crate::{
    media::encoder::VideoEncoderConfig,
    proto::ps_rpc::video_codec_config::VideoCodecType,
};
use anyhow::{Result, ensure};
use std::ffi::{CStr, c_char, c_void};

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
    let mut capture = super::native_screencopy::Capture::open(output, cfg.fps, false, false)?;
    if sender.benchmark_origin.is_some() {
        capture.set_damage(false);
    }
    let mut encoder = VrSvtHevc::open(cfg)?;
    let mut pw = super::native_desktop::PwFrame::empty();
    let mut awaiting_idr = true;
    let mut last_ch = 0u8;
    let mut pkt_slab = bytes::BytesMut::with_capacity(super::capture::DESKTOP_AU_SLAB_BYTES);
    while !*stop.borrow() && stop.has_changed().is_ok() {
        let mut force_idr = false;
        while keyframes.try_recv().is_ok() {
            force_idr = true;
        }
        if !capture.next_with_timeout(&mut pw, 20)? {
            continue;
        }
        if pw.pixels.is_null() || pw.len == 0 {
            continue;
        }
        let slice = unsafe { std::slice::from_raw_parts(pw.pixels, pw.len) };
        let Some((_, au)) =
            encoder.encode_rgbx(slice, pw.width, pw.height, pw.stride, pw.fourcc, force_idr)?
        else {
            continue;
        };
        let ch = video_channel.load(Ordering::Relaxed);
        if ch == 0 {
            continue;
        }
        if ch != last_ch {
            last_ch = ch;
            awaiting_idr = true;
        }
        let is_kf = crate::media::encoder::is_desktop_keyframe_au(cfg.codec, au);
        if awaiting_idr && !is_kf {
            continue;
        }
        awaiting_idr = false;
        let pkt = super::capture::package_desktop_au_slice_into(
            &mut pkt_slab,
            package_type,
            *frame_index,
            au,
        );
        let accepted = sender.try_send_desktop_frame(ch, pkt, is_kf, cfg.fps);
        *frame_index = frame_index.wrapping_add(1);
        if !accepted {
            awaiting_idr = true;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoder::annexb_is_keyframe;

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
