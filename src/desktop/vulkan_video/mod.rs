//! Strictly opt-in NVIDIA Vulkan Video. No codec SDK or child encoder.
mod annex;
mod worker;
use super::{
    capture::{native_transform, package_desktop_au_slice},
    native_desktop::PwFrame,
    native_screencopy::Capture,
    vulkan_nv12::{VulkanNv12Context, VulkanNv12Stream, drm_fourcc_to_vk},
};
use crate::{
    media::{
        dynamic_packet::VideoPacketFormat,
        encoder::{CaptureSource, EncoderBackend, VideoEncoderConfig},
    },
    proto::ps_rpc::video_codec_config::VideoCodecType,
    transport::tcp::PeerSender,
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, OsString, c_char, c_void},
    os::fd::BorrowedFd,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

#[repr(C)]
pub(super) struct Handles {
    pub instance: *mut c_void,
    pub phys: *mut c_void,
    pub device: *mut c_void,
    pub compute_family: u32,
    pub encode_family: u32,
    pub buffer: u64,
    pub pitch: u32,
}

unsafe extern "C" {
    fn pico_video_open(
        handles: Handles,
        w: u32,
        h: u32,
        fps: u32,
        kbps: u32,
        error: *mut c_char,
    ) -> *mut c_void;
    fn pico_video_frame(
        encoder: *mut c_void,
        idr: bool,
        data: *mut *const u8,
        error: *mut c_char,
    ) -> usize;
    fn pico_video_close(encoder: *mut c_void);
}

fn selected(uuid: &str, cfg: &VideoEncoderConfig, source: CaptureSource) -> Result<[u8; 16]> {
    ensure!(
        matches!(source, CaptureSource::Auto | CaptureSource::Screencopy),
        "Vulkan Video requires Wayland screencopy"
    );
    ensure!(
        matches!(cfg.backend, EncoderBackend::Auto | EncoderBackend::Nvenc),
        "conflicting GPU backend"
    );
    ensure!(
        cfg.codec == VideoCodecType::KH264 && !cfg.bit_depth_10,
        "Vulkan Video requires H.264 SDR 8-bit"
    );
    ensure!(
        (1..=crate::refresh_rate::MAX_DESKTOP_FPS).contains(&cfg.fps) && cfg.gop == cfg.fps,
        "Vulkan Video requires a one-second GOP at the negotiated desktop rate"
    );
    let id = super::nvidia_budget::parse_nvml_uuid(uuid).context("invalid NVIDIA GPU UUID")?;
    ensure!(
        cfg.device
            .as_ref()
            .is_none_or(|d| d.eq_ignore_ascii_case(uuid)),
        "configured encoder device does not match PICO_VULKAN_VIDEO"
    );
    Ok(id)
}

// One worker owns both queues. Close the C++ session before dropping the
// stream: the latter owns the borrowed NV12 buffer and Vulkan device.
struct Encoder {
    raw: *mut c_void,
    stream: VulkanNv12Stream,
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { pico_video_close(self.raw) }
    }
}

impl Encoder {
    fn new(ctx: Arc<VulkanNv12Context>, cfg: &VideoEncoderConfig, pad: u32) -> Result<Self> {
        ensure!(ctx.color_shader, "BT.709 shader not built");
        let (mut stream, _unused_export) = VulkanNv12Stream::new(ctx, cfg.width, cfg.height, pad)?;
        stream.color_flags = 2;
        let mut error = [0; 256];
        let raw = unsafe {
            pico_video_open(
                stream.video_handles(),
                stream.padded_w,
                cfg.height,
                cfg.fps,
                cfg.bitrate_kbps,
                error.as_mut_ptr(),
            )
        };
        ensure!(
            !raw.is_null(),
            "Vulkan Video init: {}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        Ok(Self { raw, stream })
    }

    fn frame(&mut self, force: bool) -> Result<(&[u8], bool)> {
        let mut error = [0; 256];
        let mut data = std::ptr::null();
        let len = unsafe { pico_video_frame(self.raw, force, &mut data, error.as_mut_ptr()) };
        ensure!(
            !data.is_null() && (1..=16 * 1024 * 1024).contains(&len),
            "Vulkan Video output ({len}): {}",
            unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy()
        );
        // Access unit storage belongs to this encoder until its next mutable call.
        let au = unsafe { std::slice::from_raw_parts(data, len) };
        Ok((
            au,
            annex::validate(au, force, self.stream.padded_w, self.stream.dst_h)?,
        ))
    }
}

// The capture and its bounded DMA-BUF import cache live on the encoder thread.
fn screencopy(
    ctx: &VulkanNv12Context,
    output: &str,
    fps: u32,
) -> Result<impl FnMut(&mut VulkanNv12Stream) -> Result<bool> + use<>> {
    let transform = super::backend::primary()
        .output_transform(output)
        .as_deref()
        .and_then(native_transform)
        .context("unknown output transform")?;
    let (bgra, rgba) = ctx.dma_modifiers();
    let dma = std::env::var_os("PICO_NATIVE_DMABUF").is_none_or(|v| v != "0");
    let mut capture = Capture::open(
        output,
        fps,
        dma && bgra.contains(&0),
        dma && rgba.contains(&0),
    )?;
    let mut slots = std::collections::HashMap::new();
    Ok(move |stream: &mut VulkanNv12Stream| {
        let mut f: PwFrame = unsafe { std::mem::zeroed() };
        if capture.next_with_timeout(&mut f, 10)? {
            let (fmt, swap) = drm_fourcc_to_vk(f.fourcc).context("unsupported screen format")?;
            if f.fd >= 0 {
                let mut poll = libc::pollfd {
                    fd: f.fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                ensure!(
                    unsafe { libc::poll(&mut poll, 1, 20) } == 1 && poll.revents == libc::POLLIN,
                    "DMA-BUF not ready"
                );
                let mut stat: libc::stat = unsafe { std::mem::zeroed() };
                ensure!(
                    unsafe { libc::fstat(f.fd, &mut stat) } == 0,
                    "DMA-BUF fstat failed"
                );
                let key = (
                    stat.st_dev,
                    stat.st_ino,
                    f.offset,
                    f.width,
                    f.height,
                    f.stride,
                    f.modifier,
                    f.fourcc,
                );
                let slot = if let Some(&slot) = slots.get(&key) {
                    slot
                } else {
                    ensure!(slots.len() < 8, "DMA-BUF pool changed");
                    let fd = unsafe { BorrowedFd::borrow_raw(f.fd) };
                    let slot = stream.add_dmabuf_slot(
                        fd, f.width, f.height, f.stride, f.offset, f.modifier, fmt,
                    )?;
                    slots.insert(key, slot);
                    slot
                };
                stream.convert_dmabuf(slot, transform, capture.inverted(), swap, None)?;
            } else {
                ensure!(!f.pixels.is_null(), "missing screencopy pixels");
                let pixels = unsafe { std::slice::from_raw_parts(f.pixels, f.len) };
                stream.convert_shm(
                    pixels,
                    f.width,
                    f.height,
                    f.stride,
                    fmt,
                    transform,
                    capture.inverted(),
                    swap,
                )?;
            }
            Ok(true)
        } else {
            Ok(false)
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    uuid: OsString,
    output: Option<String>,
    cfg: VideoEncoderConfig,
    source: CaptureSource,
    pad: u32,
    sender: PeerSender,
    channel: Arc<AtomicU8>,
    format: VideoPacketFormat,
    mut stop: watch::Receiver<bool>,
    mut keys: mpsc::Receiver<()>,
) -> Result<()> {
    let uuid = uuid.to_str().context("non-UTF8 GPU UUID")?;
    let id = selected(uuid, &cfg, source)?;
    let output = output.context("no screencopy target")?;
    let sender = sender.for_vulkan_video(uuid);
    let fps = cfg.fps;
    let name = output.clone();
    // The driver worker receives no sender, socket or session references.
    // Only the session task can commit a completed access unit to the wire.
    let mut worker = worker::Worker::start(move || {
        let ctx = VulkanNv12Context::exclusive_video(id)?;
        let mut encoder = Encoder::new(ctx.clone(), &cfg, pad)?;
        let mut capture = screencopy(&ctx, &name, fps)?;
        let mut cached = false;
        let mut dirty = false;
        let mut last = Instant::now() - Duration::from_secs(1);
        Ok(move |(admit, force): (bool, bool)| {
            if capture(&mut encoder.stream)? {
                cached = true;
                dirty = true;
            }
            if !admit
                || !cached
                || (!dirty
                    && last.elapsed() < Duration::from_millis(if force { 100 } else { 1000 }))
            {
                return Ok(None);
            }
            let (au, key) = encoder.frame(force)?;
            dirty = false;
            last = Instant::now();
            Ok(Some((au.to_vec(), key)))
        })
    })?;
    let mut index = sender.desktop_start_index();
    let mut previous = 0;
    let mut force = true;
    let mut logged = false;
    let mut deadline = Duration::from_secs(8);
    loop {
        let ch = channel.load(Ordering::Acquire);
        force |= previous != ch;
        previous = ch;
        while keys.try_recv().is_ok() {
            force = true;
        }
        let mut admit = ch != 0;
        if admit && let Some(link) = sender.video_network_feedback(&[ch]) {
            force |= link.needs_idr;
            admit = link.pending_frames == 0;
        }
        let Some(response) = worker.step((admit, force), &mut stop, deadline).await? else {
            return Ok(());
        };
        deadline = Duration::from_secs(3);
        let Some((au, key)) = response else {
            continue;
        };
        let packet = package_desktop_au_slice(format, index, &au);
        if *stop.borrow() || stop.has_changed().is_err() {
            return Ok(());
        }
        if channel.load(Ordering::Acquire) != ch {
            force = true;
            continue;
        }
        force = !sender.try_send_vulkan_frame(ch, packet, key, fps)?;
        if !logged && !force {
            tracing::info!(%uuid,%output,bytes=au.len(),"Vulkan Video H.264 first AU queued");
            logged = true;
        }
        index = index.wrapping_add(1);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> VideoEncoderConfig {
        VideoEncoderConfig {
            codec: VideoCodecType::KH264,
            backend: EncoderBackend::Auto,
            width: 640,
            height: 358,
            fps: 60,
            bitrate_kbps: 4000,
            ..Default::default()
        }
    }

    #[test]
    fn strict_selection() {
        let uuid = "GPU-11112222-3333-4444-aaaa-bbbbccccdddd";
        let mut cfg = config();
        let check = |cfg: &VideoEncoderConfig| selected(uuid, cfg, CaptureSource::Auto);
        assert!(check(&cfg).is_ok());
        assert!(selected("0", &cfg, CaptureSource::Auto).is_err());
        assert!(selected(uuid, &cfg, CaptureSource::PipeWire).is_err());
        cfg.device = Some("/dev/dri/renderD128".into());
        assert!(check(&cfg).is_err());
        cfg.device = None;
        cfg.bit_depth_10 = true;
        assert!(check(&cfg).is_err());
        cfg.bit_depth_10 = false;
        cfg.codec = VideoCodecType::KH265;
        assert!(check(&cfg).is_err());
    }

    #[test]
    fn negotiated_gop_must_match_the_encoder_rate() {
        let uuid = "GPU-11112222-3333-4444-aaaa-bbbbccccdddd";
        let mut cfg = config();
        for fps in [60, 90, 120, 165, 240, 0, 241] {
            cfg.fps = fps;
            cfg.gop = fps;
            assert_eq!(
                selected(uuid, &cfg, CaptureSource::Auto).is_ok(),
                (1..=240).contains(&fps)
            );
            cfg.gop += 1;
            assert!(selected(uuid, &cfg, CaptureSource::Auto).is_err());
        }
    }

    #[test]
    fn never_select_first_gpu_for_an_unknown_uuid() {
        assert!(VulkanNv12Context::exclusive_video([0; 16]).is_err());
    }

    #[test]
    #[ignore = "requires NVIDIA Vulkan Video H.264 and PICO_VULKAN_VIDEO=GPU-UUID"]
    fn real_encode() -> Result<()> {
        let cfg = config();
        let id = selected(
            &std::env::var("PICO_VULKAN_VIDEO")?,
            &cfg,
            CaptureSource::Auto,
        )?;
        let ctx = VulkanNv12Context::exclusive_video(id)?;
        let mut encoder = Encoder::new(ctx.clone(), &cfg, 0)?;
        let mut screen = std::env::var("PICO_VK_TEST_SCREEN")
            .ok()
            .map(|output| screencopy(&ctx, &output, cfg.fps))
            .transpose()?;
        let (fmt, swap) = drm_fourcc_to_vk(super::super::gbm::DRM_FORMAT_XRGB8888).unwrap();
        let mut pixels = vec![0; (cfg.width * cfg.height * 4) as usize];
        let mut result = Vec::new();
        for i in 0..64 {
            if let Some(grab) = &mut screen {
                let start = Instant::now();
                while !grab(&mut encoder.stream)? {
                    ensure!(
                        start.elapsed() < Duration::from_secs(3),
                        "no screencopy frame; play a video on the test screen"
                    );
                }
            } else {
                // XRGB8888 is B,G,R,X in memory on little-endian Linux.
                let bars = [
                    [0, 0, 255, 255],
                    [0, 255, 0, 255],
                    [255, 0, 0, 255],
                    [i * 3, i * 3, i * 3, 255],
                ];
                for (j, pixel) in pixels.chunks_exact_mut(4).enumerate() {
                    pixel.copy_from_slice(&bars[(j % 640) / 160]);
                }
                encoder.stream.convert_shm(
                    &pixels,
                    cfg.width,
                    cfg.height,
                    cfg.width * 4,
                    fmt,
                    0,
                    false,
                    swap,
                )?;
            }
            let (au, idr) = encoder.frame(i == 62)?;
            assert_eq!(idr, matches!(i, 0 | 60 | 62));
            result.extend_from_slice(au);
        }
        if let Some(path) = std::env::var_os("PICO_VK_TEST_OUTPUT") {
            use std::io::Write;
            std::fs::File::create_new(path)?.write_all(&result)?;
        }
        Ok(())
    }
}
