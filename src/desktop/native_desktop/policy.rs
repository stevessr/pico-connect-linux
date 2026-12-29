//! Active capture dispatch, IDR cadence, NVENC quality tier, recovery polling, and RGB startup checks.
use std::time::{Duration, Instant};
use anyhow::{Result, bail};
use crate::desktop::vulkan_nv12::VulkanNv12Stream;
use crate::media::encoder::{NvencQualityMode, VideoEncoderConfig};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use super::ffi::{
    Capture, PwFrame, pico_pw_input_color, pico_pw_last_damage, pico_pw_next_slot,
    pico_pw_pool_buffers, pico_pw_release_slot,
};

pub(super) enum ActiveCapture {
    PipeWire(Capture),
    Wayland(crate::desktop::native_screencopy::Capture),
}

// Keep periodic IDRs on separate phases of one monotonic clock. A real
// startup or repair IDR may satisfy an approaching slot, never shift it.
pub(super) struct IdrCadence {
    next: Instant,
    last: Option<Instant>,
}

impl IdrCadence {
    const RETRY: Duration = Duration::from_millis(100);
    const PERIOD: Duration = Duration::from_secs(4);
    pub(super) const HEALTHY_PERIOD: Duration = Duration::from_secs(10);

    pub(super) fn new(epoch: Instant, stream: u64, now: Instant) -> Self {
        let mut cadence = Self {
            next: epoch + Duration::from_secs(1 + stream % 4),
            last: None,
        };
        cadence.advance(now);
        cadence
    }

    fn advance(&mut self, now: Instant) {
        if now >= self.next {
            let periods = now.duration_since(self.next).as_secs() / Self::PERIOD.as_secs() + 1;
            self.next += Duration::from_secs(periods * Self::PERIOD.as_secs());
        }
    }

    pub(super) fn completed(&mut self, now: Instant) {
        self.last = Some(now);
        self.advance(now + Self::RETRY);
    }

    pub(super) fn cooling(&self, now: Instant) -> bool {
        self.last.is_some_and(|last| now.saturating_duration_since(last) < Self::RETRY)
    }

    pub(super) fn periodic(&self, now: Instant) -> bool {
        now >= self.next
    }

    pub(super) fn periodic_with_health(&self, now: Instant, healthy: bool) -> bool {
        if !healthy {
            return self.periodic(now);
        }
        self.periodic(now)
            && self
                .last
                .is_none_or(|last| now.saturating_duration_since(last) >= Self::HEALTHY_PERIOD)
    }
}

pub(super) fn gdr_suppresses_periodic_idr(intra_refresh_active: bool, healthy_link: bool) -> bool {
    intra_refresh_active && healthy_link
}

/// Deterministic desktop NVENC quality tier:
/// `0` = ultra-low-latency speed (P1, single-pass, no AQ) for high-FPS, multi-display,
///       VR-active, benchmark, or >2560x1600 streams.
/// `1` = quality (P2, quarter-res two-pass, Spatial AQ) for single <=60 Hz desktops.
pub(super) fn nvenc_quality_tier(
    mode: NvencQualityMode,
    fps: u32,
    width: u32,
    height: u32,
    active_streams: usize,
    vr_active: bool,
    measuring: bool,
) -> u32 {
    match mode {
        NvencQualityMode::Speed => 0,
        NvencQualityMode::Quality => 1,
        NvencQualityMode::Auto => {
            if measuring
                || vr_active
                || fps > 60
                || active_streams > 1
                || u64::from(width) * u64::from(height) > 2560 * 1600
            {
                0
            } else {
                1
            }
        }
    }
}

pub(super) fn wait_convert_and_pump(vk: &VulkanNv12Stream, cap: &mut ActiveCapture) -> Result<()> {
    if let ActiveCapture::Wayland(w) = cap
        && let Some(delay) = w.next_copy_delay()
    {
        if delay.is_zero() {
            w.kick_next_copy()?;
            return vk.wait_convert();
        }
        if !vk.wait_convert_timeout(delay)? {
            w.kick_next_copy()?;
            return vk.wait_convert();
        }
        return Ok(());
    }
    vk.wait_convert()
}

// Only while a *converted*, unencoded surface is waiting. Poll once
// after recovery, bounded well below one 165 Hz refresh. A static source
// keeps its last edit; submitted reference pictures are never displaced.
#[derive(Default)]
pub(super) struct RecoveryPoll(bool);

impl RecoveryPoll {
    pub(super) fn arm(&mut self, age: Duration, fps: u32) -> bool {
        self.0 = age >= Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)));
        self.0
    }

    pub(super) fn take<T>(&mut self, poll: impl FnOnce(i32) -> T) -> Option<T> {
        std::mem::take(&mut self.0).then(|| poll(1))
    }
}

impl ActiveCapture {
    pub(super) fn pool_buffers(&self) -> u32 {
        match self {
            Self::PipeWire(p) => unsafe { pico_pw_pool_buffers(p.0) },
            Self::Wayland(_) => 0,
        }
    }

    pub(super) fn damage_rect(&self) -> Option<crate::desktop::desktop_adaptation::DamageRect> {
        match self {
            Self::PipeWire(p) => {
                let (mut x, mut y, mut w, mut h) = (0u32, 0u32, 0u32, 0u32);
                let ok = unsafe { pico_pw_last_damage(p.0, &mut x, &mut y, &mut w, &mut h) };
                (ok == 1)
                    .then(|| crate::desktop::desktop_adaptation::DamageRect::from_xywh(x, y, w, h))
                    .flatten()
            }
            Self::Wayland(w) => w.damage_rect(),
        }
    }

    pub(super) fn next_slot(
        &mut self,
        frame: &mut PwFrame,
        timeout: i32,
        slot: usize,
    ) -> Result<(bool, bool)> {
        match self {
            Self::PipeWire(p) => {
                let rc = unsafe { pico_pw_next_slot(p.0, timeout, slot as i32, frame) };
                if rc < 0 { bail!("native PipeWire stopped or negotiated unsupported buffer"); }
                Ok((rc == 1, false))
            }
            Self::Wayland(w) => Ok((w.next_with_timeout(frame, timeout)?, w.inverted())),
        }
    }

    pub(super) fn next(&mut self, frame: &mut PwFrame, timeout: i32) -> Result<(bool, bool)> {
        self.next_slot(frame, timeout, 0)
    }

    pub(super) fn release_slot(&self, slot: usize) {
        if let Self::PipeWire(p) = self {
            unsafe { pico_pw_release_slot(p.0, slot as i32) };
        }
    }

    pub(super) fn color(&self) -> u32 {
        match self {
            Self::PipeWire(p) => unsafe { pico_pw_input_color(p.0) },
            Self::Wayland(_) => 0,
        }
    }

    pub(super) fn last_allocation(&self) -> Option<u64> {
        match self {
            Self::PipeWire(_) => None,
            Self::Wayland(w) => w.last_allocation(),
        }
    }
}

// The desktop bridge registers exactly one packed buffer and retires each
// mapping before reuse. A DMA-BUF is NOT a CUDA opaque FD or a host pointer.
pub(super) fn rgb_input(
    frame: &PwFrame,
    cfg: &VideoEncoderConfig,
    pad: u32,
    transform: u32,
    inverted: bool,
    color: u32,
    limited: bool,
) -> Option<bool> {
    use crate::desktop::gbm::*;
    if !cfg!(target_endian = "little") || cfg.bit_depth_10 || !limited ||
        !matches!(cfg.codec, VideoCodecType::KH264 | VideoCodecType::KH265) ||
        pad != 0 || transform != 0 || inverted || color != 0 ||
        !matches!(frame.modifier, DRM_FORMAT_MOD_LINEAR | DRM_FORMAT_MOD_INVALID) ||
        frame.fd >= 0 || frame.pixels.is_null() || frame.width != cfg.width || frame.height != cfg.height ||
        frame.width == 0 || frame.height == 0 || frame.width > 8192 || frame.height > 8192 ||
        (frame.width | frame.height) & 1 != 0 || frame.stride < frame.width * 4 ||
        frame.stride > 65536 || frame.stride % 4 != 0 ||
        frame.len != frame.stride as usize * frame.height as usize {
        return None;
    }
    match frame.fourcc {
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 => Some(false),
        DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888 => Some(true),
        _ => None,
    }
}

pub(super) fn rgb_device(device: Option<&str>) -> Option<[u8; 16]> {
    if let Some(id) = device {
        return crate::desktop::nvidia_budget::parse_nvml_uuid(id);
    }
    // Automatic selection is safe without Vulkan only on one NVIDIA adapter.
    let mut devices = crate::media::gpu::encoder_gpus().into_iter()
        .filter(|g| g.supports(crate::media::encoder::EncoderBackend::Nvenc));
    let gpu = devices.next()?;
    if devices.next().is_some() { return None; }
    crate::media::encoder_probe::cuda_uuid(&gpu.id)
}

// A successful SHM upload does not guarantee a successful first encode.
// Hold at most one startup sample until the first bitstream or fallback.
// A second PipeWire poll would return the buffer before the encoder uses it.
#[derive(Default)]
pub(super) struct StartupSample(pub(super) Option<(PwFrame, bool)>);

impl StartupSample {
    pub(super) fn upload(
        &mut self,
        frame: PwFrame,
        inverted: bool,
        retain: bool,
        send: impl FnOnce(&PwFrame) -> bool,
    ) -> Result<()> {
        let ok = send(&frame);
        if retain { self.0 = Some((frame, inverted)); }
        anyhow::ensure!(ok, "NVENC RGB upload failed");
        Ok(())
    }

    pub(super) fn poll_unless_held(
        &self,
        poll: impl FnOnce() -> Result<(bool, bool)>,
    ) -> Result<(bool, bool)> {
        // The channel may bind after the warm upload. Encode that surface
        // first: a static source need not ever emit another frame.
        if self.0.is_some() { return Ok((false, false)); }
        poll()
    }

    pub(super) fn release(&mut self, cap: &ActiveCapture) {
        self.release_slot(cap, 0);
    }

    pub(super) fn release_slot(&mut self, cap: &ActiveCapture, slot: usize) {
        self.0 = None;
        cap.release_slot(slot);
    }
}
