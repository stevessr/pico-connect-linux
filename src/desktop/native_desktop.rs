//! Native desktop capture -> packed SHM upload or Vulkan NV12 -> CUDA/NVENC.
//! A dedicated blocking worker owns every FFI object. No raw frames cross a
//! Tokio channel, no encoder child process or Annex-B splitting is needed.
use std::ffi::c_void;
use std::os::fd::{IntoRawFd, BorrowedFd};
use std::sync::{Arc, atomic::{AtomicU8, AtomicU64, Ordering}};
use std::time::{Duration, Instant};
use anyhow::{Result, bail};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use crate::media::bitrate::AdaptiveBitrate;
use crate::media::{dynamic_packet::VideoPacketFormat, encoder::{VideoEncoderConfig, is_desktop_keyframe_au}};
use crate::proto::ps_rpc::video_codec_config::VideoCodecType;
use crate::transport::tcp::PeerSender;
use super::dynamic_resolution::{Pressure, network_pressure};
use super::{capture::package_desktop_au_slice, desktop_adaptation::{DamageTracker, GpuPacing, RefreshGovernor, SurfaceDamage},
    virtual_display::PipeWireSource, vulkan_nv12::{VulkanNv12Context, VulkanNv12Stream, drm_fourcc_to_vk}};

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct PwFrame {
    pub(super) pixels: *const u8, pub(super) len: usize, pub(super) width: u32, pub(super) height: u32,
    pub(super) stride: u32, pub(super) fourcc: u32, pub(super) modifier: u64, pub(super) offset: u32,
    pub(super) fd: i32, pub(super) damage: i32,
    pub(super) num_planes: u32,
    pub(super) plane_fds: [i32; 4],
    pub(super) plane_strides: [u32; 4],
    pub(super) plane_offsets: [u32; 4],
}

impl PwFrame {
    pub(super) fn empty() -> Self {
        Self {
            pixels: std::ptr::null(), len: 0, width: 0, height: 0, stride: 0,
            fourcc: 0, modifier: 0, offset: 0, fd: -1, damage: -1,
            num_planes: 0, plane_fds: [-1; 4], plane_strides: [0; 4], plane_offsets: [0; 4],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DmabufPlaneKey {
    len: u8,
    planes: [(u64, u64, u32); 4],
}

impl DmabufPlaneKey {
    pub(super) fn plane_layout(f: &PwFrame) -> (usize, [i32; 4], [u32; 4], [u32; 4]) {
        if f.num_planes >= 1 {
            let n = (f.num_planes as usize).min(4);
            (n, f.plane_fds, f.plane_strides, f.plane_offsets)
        } else {
            (1, [f.fd, -1, -1, -1], [f.stride, 0, 0, 0], [f.offset, 0, 0, 0])
        }
    }

    pub(super) fn from_frame(f: &PwFrame) -> Result<Self> {
        let (n, fds, _, offsets) = Self::plane_layout(f);
        let mut planes = [(0u64, 0u64, 0u32); 4];
        for (p, entry) in planes.iter_mut().take(n).enumerate() {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fds[p], &mut st) } != 0 {
                bail!("{}", crate::i18n::tr("DMA-BUF fstat failed", "DMA-BUF fstat 调用失败"));
            }
            *entry = (st.st_dev, st.st_ino, offsets[p]);
        }
        Ok(Self { len: n as u8, planes })
    }
}

pub(super) struct DmabufSlotCache<const N: usize> {
    entries: [(DmabufPlaneKey, usize); N],
    len: usize,
}

impl<const N: usize> DmabufSlotCache<N> {
    pub(super) const fn new() -> Self {
        Self {
            entries: [(DmabufPlaneKey { len: 0, planes: [(0, 0, 0); 4] }, 0); N],
            len: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn get(&self, key: DmabufPlaneKey) -> Option<usize> {
        self.entries[..self.len]
            .iter()
            .find_map(|&(k, slot)| (k == key).then_some(slot))
    }

    pub(super) fn insert(&mut self, key: DmabufPlaneKey, slot: usize) {
        for entry in &mut self.entries[..self.len] {
            if entry.1 == slot {
                entry.0 = key;
                return;
            }
        }
        if self.len < N {
            self.entries[self.len] = (key, slot);
            self.len += 1;
        }
    }
}
type PicoNvencBitstreamCb = unsafe extern "C" fn(*const u8, usize, i32, *mut c_void);

unsafe extern "C" {
    fn pico_pw_open(fd: i32, node: u32, fps: u32,
        bgra: *const u64, bgra_count: usize, rgba: *const u64, rgba_count: usize) -> *mut c_void;
    fn pico_pw_next(p: *mut c_void, timeout: i32, frame: *mut PwFrame) -> i32;
    fn pico_pw_release(p: *mut c_void);
    fn pico_pw_input_color(p: *mut c_void) -> u32;
    fn pico_pw_close(p: *mut c_void);
    fn pico_nvenc_open_rgb(uuid: *const u8, width: u32, height: u32, stride: u32,
        fps: u32, codec: u32, kbps: u32, abgr: u32) -> *mut c_void;
    fn pico_nvenc_upload_rgb(p: *mut c_void, pixels: *const u8, len: usize) -> i32;
    fn pico_nvenc_open(uuid: *const u8, fd: i32, alloc: u64, size: u64,
        width: u32, height: u32, pitch: u32, fps: u32, codec: u32, kbps: u32, limited: u32,
        bit_depth_10: u32, quality_tier: u32,
        error: *mut std::ffi::c_char, error_len: usize) -> *mut c_void;
    fn pico_nvenc_ada_convert(p: *mut c_void, pixels: *const u8, len: usize,
        active_w: u32, src_w: u32, src_h: u32, src_pitch: u32, transform: u32,
        is_rgb: u32, invert_y: u32, slot:u32) -> i32;
    fn pico_nvenc_ada_convert_dmabuf(p: *mut c_void, dmabuf_fd: i32, dmabuf_len: usize, offset: u32,
        active_w: u32, src_w: u32, src_h: u32, src_pitch: u32, transform: u32,
        is_rgb: u32, invert_y: u32, slot: u32) -> i32;
    fn pico_nvenc_bitrate(p: *mut c_void, kbps: u32) -> i32;
    fn pico_nvenc_intra_refresh_active(p: *mut c_void) -> i32;
    fn pico_nvenc_temporal_aq_active(p: *mut c_void) -> i32;
    fn pico_nvenc_active_slices(p: *mut c_void) -> u32;
    fn pico_nvenc_io_streams_bound(p: *mut c_void) -> i32;
    fn pico_nvenc_import_slot(p:*mut c_void,fd:i32,allocation:u64,bytes:u64)->i32;
    fn pico_nvenc_import_timeline(p: *mut c_void, slot: u32, fd: i32) -> i32;
    fn pico_nvenc_enable_snapshot(p:*mut c_void)->i32;
    fn pico_nvenc_copy_snapshot(p:*mut c_void)->i32;
    fn pico_nvenc_encode_cb(p: *mut c_void, slot: u32, idr: i32, cb: PicoNvencBitstreamCb, user: *mut c_void) -> i32;
    fn pico_nvenc_encode_cb_timeline(p: *mut c_void, slot: u32, idr: i32, wait_val: u64, signal_val: u64, cb: PicoNvencBitstreamCb, user: *mut c_void) -> i32;
    #[cfg(test)]
    fn pico_nvenc_slot_frame(p:*mut c_void,slot:u32,idr:i32,data:*mut *const u8,len:*mut usize)->i32;
    fn pico_nvenc_close(p: *mut c_void);
}

struct EncodedAuState {
    package: VideoPacketFormat,
    frame_index: u32,
    codec: VideoCodecType,
    pkt: Option<bytes::Bytes>,
    keyframe: bool,
    too_large: bool,
}

unsafe extern "C" fn on_nvenc_bitstream(
    data: *const u8,
    len: usize,
    _nv_idr: i32,
    user: *mut c_void,
) {
    let state = unsafe { &mut *(user.cast::<EncodedAuState>()) };
    if data.is_null() || len == 0 || len > 16 * 1024 * 1024 {
        state.too_large = len > 16 * 1024 * 1024;
        return;
    }
    let au = unsafe { std::slice::from_raw_parts(data, len) };
    state.keyframe = is_desktop_keyframe_au(state.codec, au);
    state.pkt = Some(package_desktop_au_slice(state.package, state.frame_index, au));
}

fn encode_nvenc_slot(
    ptr: *mut c_void,
    slot: u32,
    idr: bool,
    package: VideoPacketFormat,
    frame_index: u32,
    codec: VideoCodecType,
) -> Result<(bytes::Bytes, bool)> {
    encode_nvenc_slot_timeline(ptr, slot, idr, 0, 0, package, frame_index, codec)
}

#[allow(clippy::too_many_arguments)]
fn encode_nvenc_slot_timeline(
    ptr: *mut c_void,
    slot: u32,
    idr: bool,
    wait_val: u64,
    signal_val: u64,
    package: VideoPacketFormat,
    frame_index: u32,
    codec: VideoCodecType,
) -> Result<(bytes::Bytes, bool)> {
    let mut state = EncodedAuState {
        package,
        frame_index,
        codec,
        pkt: None,
        keyframe: false,
        too_large: false,
    };
    let rc = unsafe {
        if wait_val > 0 || signal_val > 0 {
            pico_nvenc_encode_cb_timeline(
                ptr,
                slot,
                i32::from(idr),
                wait_val,
                signal_val,
                on_nvenc_bitstream,
                (&raw mut state).cast(),
            )
        } else {
            pico_nvenc_encode_cb(
                ptr,
                slot,
                i32::from(idr),
                on_nvenc_bitstream,
                (&raw mut state).cast(),
            )
        }
    };
    if rc == 0 || state.too_large {
        bail!("{}", crate::i18n::tr("native NVENC failed to produce a complete access unit", "原生 NVENC 未能生成完整访问单元"));
    }
    let pkt = state.pkt.ok_or_else(|| {
        anyhow::anyhow!("{}", crate::i18n::tr("native NVENC failed to produce a complete access unit", "原生 NVENC 未能生成完整访问单元"))
    })?;
    if idr && !state.keyframe {
        bail!("{}", crate::i18n::tr("NVENC failed forced IDR", "NVENC 未能生成强制 IDR 帧"));
    }
    Ok((pkt, state.keyframe))
}
struct Capture(*mut c_void);
impl Drop for Capture { fn drop(&mut self) { unsafe { pico_pw_close(self.0) } } }
struct Encoder(*mut c_void);
impl Drop for Encoder { fn drop(&mut self) { unsafe { pico_nvenc_close(self.0) } } }

// One job and one completion per active screen. In zero-copy mode the
// reader owns the selected shared surface until completion; the capture
// worker may write only the other surface. Join before releasing GPU memory.
struct EncodeJob {channel:u8,idr:bool,index:u32,fps:u32,conversion_us:Option<u64>,snapshot_us:u64,slot:usize,wait_val:u64,signal_val:u64}
fn conversion_slot(zero_copy:bool,in_flight:bool,encoding_slot:usize,latest_slot:usize)->usize{
    if !zero_copy {0} else if in_flight {1-encoding_slot} else {latest_slot}
}
struct EncodeDone {channel:u8,keyframe:bool,accepted:bool,bytes:u64,elapsed_us:u64,conversion_us:Option<u64>,snapshot_us:u64}
struct Pipeline {
    jobs:Option<std::sync::mpsc::SyncSender<EncodeJob>>,
    done:std::sync::mpsc::Receiver<Result<EncodeDone>>,
    thread:Option<std::thread::JoinHandle<()>>,
}
impl Pipeline {
    fn start(enc:&Encoder,sender:PeerSender,channel:Arc<AtomicU8>,stop:watch::Receiver<bool>,
             package:VideoPacketFormat,codec:VideoCodecType)->Result<Self>{
        let(tx,rx)=std::sync::mpsc::sync_channel::<EncodeJob>(1);
        // At most one pending job, so completion never blocks teardown.
        let(done_tx,done)=std::sync::mpsc::channel();
        let address=enc.0 as usize;
        let thread=std::thread::Builder::new().name("pico-nvenc-reader".into()).spawn(move||{
            crate::thread_sched::configure_realtime_media_thread("nvenc-reader");
            let ptr=address as *mut c_void;
            while let Ok(job)=rx.recv(){
                let start=Instant::now();
                let encoded = encode_nvenc_slot_timeline(ptr, job.slot as u32, job.idr, job.wait_val, job.signal_val, package, job.index, codec);
                let elapsed_us=start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                let result = encoded.map(|(pkt, keyframe)| {
                    let bytes = pkt.len() as u64;
                    sender.record_desktop_encode_us(job.channel, elapsed_us);
                    let accepted = !*stop.borrow() && channel.load(Ordering::Acquire) == job.channel &&
                        sender.try_send_native_desktop_frame(job.channel, pkt, keyframe, job.fps);
                    EncodeDone{channel:job.channel,keyframe,accepted,bytes,elapsed_us,conversion_us:job.conversion_us,snapshot_us:job.snapshot_us}
                });
                if done_tx.send(result).is_err(){break;}
            }
        })?;
        Ok(Self{jobs:Some(tx),done,thread:Some(thread)})
    }
    fn submit(&self,job:EncodeJob)->Result<()>{
        self.jobs.as_ref().ok_or_else(||anyhow::anyhow!("pipeline closed"))?
            .try_send(job).map_err(|_|anyhow::anyhow!("pipeline slot occupied"))
    }
    fn poll(&self)->Result<Option<EncodeDone>>{
        match self.done.try_recv(){
            Ok(r)=>r.map(Some),
            Err(std::sync::mpsc::TryRecvError::Empty)=>Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected)=>bail!("NVENC reader stopped"),
        }
    }
    fn poll_timeout(&self, timeout: Duration) -> Result<Option<EncodeDone>> {
        match self.done.recv_timeout(timeout) {
            Ok(r) => r.map(Some),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => bail!("NVENC reader stopped"),
        }
    }
}
impl Drop for Pipeline {
    fn drop(&mut self){
        drop(self.jobs.take());
        if let Some(thread)=self.thread.take(){let _=thread.join();}
    }
}

pub(super) enum Source { PipeWire(PipeWireSource), Wayland(String) }
enum ActiveCapture { PipeWire(Capture), Wayland(super::native_screencopy::Capture) }
struct Worker {
    source: Source, cfg: VideoEncoderConfig, sender: PeerSender,
    channel: Arc<AtomicU8>, package: VideoPacketFormat, stop: watch::Receiver<bool>,
    force: mpsc::Receiver<()>, frame_index: u32, dma: bool, pad: u32, transform: u32,
}
// Keep periodic IDRs on separate phases of one monotonic clock. A real
// startup or repair IDR may satisfy an approaching slot, never shift it.
struct IdrCadence {
    next: Instant,
    last: Option<Instant>,
}

impl IdrCadence {
    const RETRY: Duration = Duration::from_millis(100);
    const PERIOD: Duration = Duration::from_secs(4);
    const HEALTHY_PERIOD: Duration = Duration::from_secs(10);

    fn new(epoch: Instant, stream: u64, now: Instant) -> Self {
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

    fn completed(&mut self, now: Instant) {
        self.last = Some(now);
        self.advance(now + Self::RETRY);
    }

    fn cooling(&self, now: Instant) -> bool {
        self.last.is_some_and(|last| now.saturating_duration_since(last) < Self::RETRY)
    }

    fn periodic(&self, now: Instant) -> bool {
        now >= self.next
    }

    fn periodic_with_health(&self, now: Instant, healthy: bool) -> bool {
        if !healthy {
            return self.periodic(now);
        }
        self.periodic(now)
            && self
                .last
                .is_none_or(|last| now.saturating_duration_since(last) >= Self::HEALTHY_PERIOD)
    }
}

fn gdr_suppresses_periodic_idr(intra_refresh_active: bool, healthy_link: bool) -> bool {
    intra_refresh_active && healthy_link
}

/// Deterministic desktop NVENC quality tier:
/// `0` = ultra-low-latency speed (P1, single-pass, no AQ) for high-FPS, multi-display,
///       VR-active, benchmark, or >2560x1600 streams.
/// `1` = quality (P2, quarter-res two-pass, Spatial AQ) for single <=60 Hz desktops.
fn nvenc_quality_tier(
    fps: u32,
    width: u32,
    height: u32,
    active_streams: usize,
    vr_active: bool,
    measuring: bool,
) -> u32 {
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

fn wait_convert_and_pump(vk: &VulkanNv12Stream, cap: &mut ActiveCapture) -> Result<()> {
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
struct RecoveryPoll(bool);

impl RecoveryPoll {
    fn arm(&mut self, age: Duration, fps: u32) -> bool {
        self.0 = age >= Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)));
        self.0
    }

    fn take<T>(&mut self, poll: impl FnOnce(i32) -> T) -> Option<T> {
        std::mem::take(&mut self.0).then(|| poll(1))
    }
}

impl ActiveCapture {
    fn next(&mut self, frame: &mut PwFrame, timeout: i32) -> Result<(bool, bool)> {
        match self {
            Self::PipeWire(p) => {
                let rc = unsafe { pico_pw_next(p.0, timeout, frame) };
                if rc < 0 { bail!("native PipeWire stopped or negotiated unsupported buffer"); }
                Ok((rc == 1, false))
            }
            Self::Wayland(w) => Ok((w.next_with_timeout(frame, timeout)?, w.inverted())),
        }
    }

    fn color(&self) -> u32 {
        match self {
            Self::PipeWire(p) => unsafe { pico_pw_input_color(p.0) },
            Self::Wayland(_) => 0,
        }
    }
}

// The desktop bridge registers exactly one packed buffer and retires each
// mapping before reuse. A DMA-BUF is NOT a CUDA opaque FD or a host pointer.
fn rgb_input(frame: &PwFrame, cfg: &VideoEncoderConfig, pad: u32, transform: u32,
             inverted: bool, color: u32, limited: bool) -> Option<bool> {
    use super::gbm::*;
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

fn rgb_device(device: Option<&str>) -> Option<[u8; 16]> {
    if let Some(id) = device {
        return super::nvidia_budget::parse_nvml_uuid(id);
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
struct StartupSample(Option<(PwFrame, bool)>);

impl StartupSample {
    fn upload(&mut self, frame: PwFrame, inverted: bool, retain: bool,
              send: impl FnOnce(&PwFrame) -> bool) -> Result<()> {
        let ok = send(&frame);
        if retain { self.0 = Some((frame, inverted)); }
        anyhow::ensure!(ok, "NVENC RGB upload failed");
        Ok(())
    }

    fn poll_unless_held(&self, poll: impl FnOnce() -> Result<(bool, bool)>) -> Result<(bool, bool)> {
        // The channel may bind after the warm upload. Encode that surface
        // first: a static source need not ever emit another frame.
        if self.0.is_some() { return Ok((false, false)); }
        poll()
    }

    fn release(&mut self, cap: &ActiveCapture) {
        self.0 = None;
        if let ActiveCapture::PipeWire(p) = cap { unsafe { pico_pw_release(p.0) }; }
    }
}

impl Worker {
    fn run(&mut self) -> Result<()> {
        crate::thread_sched::configure_realtime_media_thread("desktop-capture");
        let codec = match self.cfg.codec {
            VideoCodecType::KH264 => 1,
            VideoCodecType::KH265 => 2,
            VideoCodecType::KAv1 => 3,
            _ => bail!("{}", crate::i18n::tr("native desktop supports H.264/HEVC/AV1", "原生桌面仅支持 H.264/HEVC/AV1")),
        };
        if self.cfg.bit_depth_10
            && (!cfg!(desktop_color_shader) || self.cfg.codec != VideoCodecType::KH265)
        {
            bail!("native desktop 10-bit requires compiled color shader and HEVC");
        }
        // Prefer legal-range SDR for 10.x; the old full-range path can be
        // forced for comparison. Baseline SPIR-V only supports full range.
        let requested_limited = match std::env::var("PICO_DESKTOP_COLOR_RANGE").as_deref() {
            Ok("limited") => true,
            Ok("full") => false,
            _ => self.package.legacy_dynamic,
        };
        let input_override = match std::env::var("PICO_DESKTOP_INPUT_COLOR").as_deref() {
            Ok("sdr") => Some(0u32), Ok("pq") => Some(1), Ok("hlg") => Some(2), _ => None,
        };
        let allow_vk = self.cfg.nvenc_vulkan_fallback;
        let prefer_packed_rgb = !allow_vk
            || std::env::var_os("PICO_DESKTOP_RGB").is_some_and(|v| v == "1");
        let dma_ctx = if allow_vk && self.dma {
            Some(VulkanNv12Context::shared_nvidia(self.cfg.device.as_deref())?)
        } else { None };
        let modifiers = dma_ctx.as_ref().map_or((&[][..], &[][..]), |ctx| ctx.dma_modifiers());
        let measuring = self.sender.benchmark_origin.is_some();
        let mut same_gpu_capture = false;
        let mut cap = match &mut self.source {
            Source::PipeWire(pw) => {
                let fd = pw.pw_fd.take().map_or(-1, IntoRawFd::into_raw_fd);
                let (bgra, rgba) = modifiers;
                let cap = Capture(unsafe { pico_pw_open(fd, pw.node_id, self.cfg.fps,
                    bgra.as_ptr(), bgra.len(), rgba.as_ptr(), rgba.len()) });
                if cap.0.is_null() { bail!("{}", crate::i18n::tr("native PipeWire connection failed", "原生 PipeWire 连接失败")); }
                ActiveCapture::PipeWire(cap)
            }
            Source::Wayland(output) => {
                let (bgra, rgba) = modifiers;
                let mut w = super::native_screencopy::Capture::open(output, self.cfg.fps,
                    self.dma && bgra.contains(&0), self.dma && rgba.contains(&0))?;
                if self.dma && !prefer_packed_rgb {
                    let nv_node = crate::media::gpu::encoder_gpus()
                        .into_iter()
                        .find(|g| g.supports(crate::media::encoder::EncoderBackend::Nvenc))
                        .map(|g| std::fs::canonicalize(&g.node).ok())
                        .flatten();
                    let main_node = w.main_device_path().and_then(|p| std::fs::canonicalize(p).ok());
                    if nv_node.is_some() && main_node == nv_node {
                        same_gpu_capture = true;
                        let mut tiled = Vec::new();
                        tiled.extend_from_slice(bgra);
                        tiled.extend_from_slice(rgba);
                        w.set_preferred_modifiers(&tiled);
                        debug!(%output, "same-GPU NVENC screencopy; tiled modifiers enabled");
                    }
                }
                if measuring { w.set_damage(false); }
                if !prefer_packed_rgb { w.enable_ring(); }
                ActiveCapture::Wayland(w)
            }
        };
        // Look at the *negotiated* surface. Never force a compositor readback
        // for RGB when a working DMA-BUF path was negotiated.
        let mut first = StartupSample::default();
        let mut abr = AdaptiveBitrate::desktop(self.cfg.bitrate_kbps);
        if prefer_packed_rgb && requested_limited && self.transform == 0 && self.pad == 0
            && input_override.unwrap_or(0) == 0 {
            let start = Instant::now();
            let mut frame = PwFrame::empty();
            while !*self.stop.borrow() && self.stop.has_changed().is_ok() {
                let (ready, inverted) = cap.next(&mut frame, 10)?;
                if !ready {
                    if start.elapsed() > Duration::from_secs(5) { bail!("desktop capture startup timed out"); }
                    continue;
                }
                let abgr = rgb_input(&frame, &self.cfg, self.pad, self.transform, inverted,
                    cap.color(), requested_limited);
                let pitch = frame.stride;
                first.0 = Some((frame, inverted));
                if let Some(abgr) = abgr
                    && let Some(uuid) = dma_ctx.as_ref().map(|ctx| ctx.device_uuid)
                        .or_else(|| rgb_device(self.cfg.device.as_deref())) {
                    let enc = Encoder(unsafe { pico_nvenc_open_rgb(uuid.as_ptr(), self.cfg.width,
                        self.cfg.height, pitch, self.cfg.fps, codec, abr.current, abgr.into()) });
                    if !enc.0.is_null() {
                        let result = self.stream(&mut cap, &mut first, &mut abr, Some((enc, uuid)), codec,
                            requested_limited, input_override, same_gpu_capture);
                        if result.is_ok() || !allow_vk || *self.stop.borrow() { return result; }
                        warn!(error=?result, "NVENC packed input failed; retrying with Vulkan NV12");
                        // If the startup sample was already returned, re-open the same
                        // output for an unconditional copy, not copy_with_damage.
                        if first.0.is_none() && let Source::Wayland(name) = &self.source {
                            let mut w = super::native_screencopy::Capture::open(
                                name, self.cfg.fps, false, false)?;
                            if measuring { w.set_damage(false); }
                            cap = ActiveCapture::Wayland(w);
                        }
                    } else {
                        debug!(abgr, "NVENC declined packed input on selected GPU");
                    }
                }
                break;
            }
        }
        if *self.stop.borrow() || self.stop.has_changed().is_err() { return Ok(()); }
        if !allow_vk { bail!("native NVENC RGB unavailable; Vulkan conversion disabled"); }
        self.stream(&mut cap, &mut first, &mut abr, None, codec, requested_limited, input_override, same_gpu_capture)
    }

    #[allow(clippy::too_many_arguments)]
    fn stream(&mut self, cap: &mut ActiveCapture, startup: &mut StartupSample, abr: &mut AdaptiveBitrate,
              rgb: Option<(Encoder, [u8;16])>, codec: u32, requested_limited: bool,
              input_override: Option<u32>, same_gpu_capture: bool) -> Result<()> {
        let output = match &self.source { Source::Wayland(name) => name.clone(), Source::PipeWire(pw) => format!("pipewire:{}", pw.node_id) };
        let mut input_color = None;
        let mut first = startup.0.take();
        // Declared before Encoder: the imported allocation must outlive
        // CUDA/NVENC registration. Pipeline is declared after Encoder and joins first.
        let mut secondary_vk:Option<VulkanNv12Stream>=None;
        let mut primary = None;
        let mode = std::env::var("PICO_DESKTOP_PIPELINE").unwrap_or_default();
        let want_pipeline = rgb.is_none() && !matches!(mode.as_str(), "0" | "off" | "serial" | "false");
        let measuring = self.sender.benchmark_origin.is_some();
        let quality_tier = nvenc_quality_tier(
            self.cfg.fps,
            self.cfg.width,
            self.cfg.height,
            super::capture::active_desktop_streams(),
            super::nvidia_budget::vr_active(),
            measuring,
        );
        let (enc, uuid, limited, color_shader) = if let Some((enc, uuid)) = rgb {
            (enc, uuid, true, false)
        } else {
            anyhow::ensure!(self.cfg.nvenc_vulkan_fallback, "Vulkan conversion disabled");
            let ctx = VulkanNv12Context::shared_nvidia(self.cfg.device.as_deref())?;
            let (mut vk, fd) = VulkanNv12Stream::new_with_format(
                ctx.clone(),
                self.cfg.width,
                self.cfg.height,
                self.pad,
                self.cfg.bit_depth_10,
            )?;
            let limited = requested_limited && ctx.color_shader;
            if requested_limited && !limited {
                warn!(%output, "{}", crate::i18n::tr("Limited range requested but baseline shader is active; retaining matched full-range conversion/VUI", "请求了有限范围，但当前使用基础着色器，保留匹配的全范围转换和 VUI"));
            }
            vk.color_flags = if limited { 2 } else { 0 };
            let mut error = [0 as std::ffi::c_char; 512];
            let enc = Encoder(unsafe { pico_nvenc_open(ctx.device_uuid.as_ptr(), fd.into_raw_fd(),
                vk.mem_alloc_size, vk.buf_size, vk.padded_w, vk.dst_h, vk.y_stride,
                self.cfg.fps, codec, abr.current, u32::from(limited),
                u32::from(self.cfg.bit_depth_10), quality_tier,
                error.as_mut_ptr(), error.len()) });
            if enc.0.is_null() {
                std::mem::forget(enc);
                let detail = unsafe { std::ffi::CStr::from_ptr(error.as_ptr()) }.to_string_lossy();
                warn!(detail = %detail, "{}", crate::i18n::tr("native NVENC initialization failed", "原生 NVENC 初始化失败"));
                bail!("{}", crate::i18n::tr("native NVENC initialization failed", "原生 NVENC 初始化失败"));
            }
            // Two independent Vulkan/CUDA/NVENC allocations, no GPU snapshot
            // copy. Overlap conversion + NVENC by default for maximum throughput;
            // "0" / "off" / "serial" restores the synchronous path, and "copy"
            // permits A/B tests.
            if want_pipeline && mode!="copy" && vk.buf_size<=64*1024*1024 {
                match VulkanNv12Stream::new_with_format(
                    ctx.clone(),
                    self.cfg.width,
                    self.cfg.height,
                    self.pad,
                    self.cfg.bit_depth_10,
                ) {
                    Ok((mut second,fd))=>{
                        if second.padded_w==vk.padded_w && second.dst_h==vk.dst_h && second.y_stride==vk.y_stride
                            && unsafe{pico_nvenc_import_slot(enc.0,fd.into_raw_fd(),second.mem_alloc_size,second.buf_size)}!=0 {
                            second.color_flags=vk.color_flags;
                            secondary_vk=Some(second);
                        }else{warn!(%output,"{}", crate::i18n::tr("second external NV12 import failed; trying copied pipeline", "导入第二个外部 NV12 缓冲区失败，尝试拷贝管线"));}
                    }
                    Err(e)=>warn!(%output,err=%e,"{}", crate::i18n::tr("second Vulkan NV12 allocation failed; trying copied pipeline", "分配第二个 Vulkan NV12 缓冲区失败，尝试拷贝管线")),
                }
            }
            primary = Some(vk);
            (enc, ctx.device_uuid, limited, ctx.color_shader)
        };
        self.sender = self.sender.for_desktop_encoder(
            crate::media::encoder::EncoderBackend::Nvenc,
            Some(&super::nvidia_budget::nvml_uuid(uuid)),
        );
        let external_registered=secondary_vk.is_some();
        let gdr_active = unsafe { pico_nvenc_intra_refresh_active(enc.0) != 0 };
        let temporal_aq = unsafe { pico_nvenc_temporal_aq_active(enc.0) != 0 };
        let slices = unsafe { pico_nvenc_active_slices(enc.0) };
        info!(%output, codec = ?self.cfg.codec, intra_refresh = gdr_active, temporal_aq, slices, "native desktop NVENC session initialized");
        let mut timeline_active = false;
        let pipeline=if want_pipeline && (external_registered || unsafe{pico_nvenc_enable_snapshot(enc.0)}!=0) {
            if external_registered
                && primary.as_ref().is_some_and(VulkanNv12Stream::timeline_supported)
            {
                let mut ok = false;
                if let (Some(p0), Some(p1)) = (primary.as_mut(), secondary_vk.as_mut())
                    && let Ok(fd0) = p0.export_timeline()
                    && let Ok(fd1) = p1.export_timeline()
                {
                    let r0 = unsafe { pico_nvenc_import_timeline(enc.0, 0, fd0.into_raw_fd()) } != 0;
                    let r1 = unsafe { pico_nvenc_import_timeline(enc.0, 1, fd1.into_raw_fd()) } != 0;
                    ok = r0 && r1;
                }
                timeline_active = ok;
            }
            match Pipeline::start(&enc,self.sender.clone(),self.channel.clone(),self.stop.clone(),self.package,self.cfg.codec){
                Ok(p)=>{debug!(%output,slots=2,zero_copy=external_registered,timeline=timeline_active,"{}", crate::i18n::tr("native desktop overlapping pipeline", "原生桌面并行流水线"));Some(p)}
                Err(e)=>{warn!(%output,err=%e,"{}", crate::i18n::tr("NVENC reader unavailable; serial fallback", "NVENC 读取器不可用，回退到串行处理"));None}
            }
        }else{None};
        let zero_copy=external_registered && pipeline.is_some();
        let timeline_active = timeline_active && zero_copy;
        let io_streams = unsafe { pico_nvenc_io_streams_bound(enc.0) != 0 };
        if timeline_active {
            info!(%output, io_streams, "NVENC Vulkan<->CUDA timeline sync ready");
        }
        let mut pending_timeline_ready: Option<u64> = None;
        let mut latest_slot=0usize;
        let mut encoding_slot=0usize;
        let mut slot_cached=[false;2];
        let mut in_flight=false;
        let mut snapshot_total_us=0u128;
        let mut overlap_frames=0u64;
        static NVENC_STREAM_SEQ: AtomicU64 = AtomicU64::new(0);
        static NVENC_EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let epoch = *NVENC_EPOCH.get_or_init(Instant::now);
        let stream_seq = NVENC_STREAM_SEQ.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let mut last_encode = started - Duration::from_secs(2);
        let mut cadence = IdrCadence::new(epoch, stream_seq, started);
        let mut last_abr = started;
        let mut damage = DamageTracker::default();
        let mut cached = false;
        // Default-on on Ada SM89 (after C++ self-test) for 8-bit SHM frames.
        // The first frame uses Vulkan to establish external ownership of the exported buffer.
        let mut ada_ptx = !self.cfg.bit_depth_10
            && std::env::var_os("PICO_DESKTOP_CUDA_PTX").is_none_or(|v| v != "0");
        let scale_enabled = std::env::var_os("PICO_DESKTOP_CUDA_SCALE").is_some_and(|v| v == "1");
        let mut ada_logged = false;
        let mut ada_frames = 0u64;
        let mut ada_graph_frames = 0u64;
        let mut ada_scaled_frames = 0u64;
        let mut dirty = false;
        let mut recovery = RecoveryPoll::default();
        let mut need_idr = true;
        let mut idle_stop = self.stop.clone();
        let mut idle_runtime = tokio::runtime::Handle::try_current().ok();
        // A replacement encoder opens at the live rate. Keep the same ABR
        // baseline; only a real subsequent channel rebind resets the rate.
        let mut last_channel = self.channel.load(Ordering::Relaxed);
        let mut format = None;
        let mut imported = [DmabufSlotCache::<8>::new(), DmabufSlotCache::<8>::new()];
        let mut skipped: u64 = 0;
        let mut sent: u64 = 0;
        let mut report_at = started;
        let mut preencode_skipped = 0u64;
        let mut queue_skips = 0u32;
        let mut last_channel_feedback = 0u64;
        let mut last_drop_at: Option<Instant> = None;
        let mut converted = 0u64;
        let mut convert_max_us = 0u128;
        let mut idrs = 0u64;
        let mut rejected = 0u64;
        let mut bytes_sent = 0u64;
        let mut capture_deferred = 0u64;
        let mut partial_frames = 0u64;
        let mut surfaces = SurfaceDamage::default();
        let mut pending_conversion_us: Option<u64> = None;
        let mut last_conversion_start = last_encode;
        let mut pacing_timer = None;
        let mut gpu_deferred = 0u64;
        let mut unbound_deferred = 0u64;
        let mut pacing = GpuPacing::new(self.cfg.fps);
        let mut convert_us = 0u128;
        let mut encoded = 0u64;
        let mut cached_rgb_logged = false;
        let mut encode_us = 0u128;
        let damage_enabled = !measuring && std::env::var_os("PICO_DESKTOP_DAMAGE").is_none_or(|v| v != "0");
        let use_sync_file = std::env::var_os("PICO_DESKTOP_SYNC_FILE").is_none_or(|v| v != "0");
        let dmabuf_ada_env = std::env::var("PICO_NVENC_ADA_DMABUF").ok();
        let abr_enabled = std::env::var_os("PICO_DESKTOP_ABR").is_none_or(|v| v != "0");
        let adaptive_gpu = !measuring && std::env::var_os("PICO_DESKTOP_GPU_ADAPTIVE").is_none_or(|v| v != "0");
        let monitor = super::nvidia_budget::Monitor::for_gpu(uuid);
        let mut shared_cap = self.cfg.fps;
        let mut effective_fps = self.cfg.fps;
        let mut budget_percent = 100;
        let mut budget_checked = started.checked_sub(Duration::from_secs(1)).unwrap_or(started);
        let dynamic_refresh=!measuring && std::env::var_os("PICO_DESKTOP_DYNAMIC_REFRESH").is_none_or(|v|v!="0");
        let (rates, vrr_supported, vrr_enabled, output_refresh_mhz) = match &self.source {
            Source::Wayland(name) => super::niri::Layout::query()
                .ok()
                .map(|l| {
                    let (rates, vrr_sup, vrr_en) = l.refresh_capabilities(name).unwrap_or_default();
                    (rates, vrr_sup, vrr_en, l.output_refresh_mhz(name))
                })
                .unwrap_or_default(),
            Source::PipeWire(_) => (vec![], false, false, None),
        };
        if let ActiveCapture::Wayland(w) = &mut *cap {
            w.set_output_refresh_mhz(output_refresh_mhz);
        }
        let mut refresh=RefreshGovernor::new(self.cfg.fps,&rates);
        debug!(%output,?rates,vrr_supported,vrr_enabled,dynamic_refresh,"{}", crate::i18n::tr("desktop refresh capabilities", "桌面刷新率支持情况"));
        let partial_damage = damage_enabled && std::env::var_os("PICO_DESKTOP_PARTIAL_DAMAGE").is_none_or(|v| v != "0");
        while !*self.stop.borrow() && self.stop.has_changed().is_ok() {
            if (adaptive_gpu || dynamic_refresh) && budget_checked.elapsed() >= Duration::from_millis(250) {
                budget_checked = Instant::now();
                budget_percent=if adaptive_gpu{monitor.as_ref().map_or(100,|m|m.budget_percent())}else{100};
                let gpu_cap=super::nvidia_budget::desktop_fps_cap(self.cfg.fps,budget_percent);
                let ceiling=pacing.fps.min(gpu_cap);
                let ch=self.channel.load(Ordering::Relaxed);
                let pressure = if !dynamic_refresh || ch == 0 {
                    Pressure::Unknown
                } else if self.sender.is_usb() {
                    Pressure::Healthy
                } else {
                    network_pressure(self.sender.video_network_feedback(&[ch]), budget_checked, 18_000)
                };
                let next = if dynamic_refresh {
                    refresh.update(ceiling, pressure == Pressure::Busy, pressure == Pressure::Healthy)
                } else { ceiling };
                shared_cap=next;
                if effective_fps != next {
                    effective_fps = next;
                    if let ActiveCapture::Wayland(w) = &mut *cap { w.set_fps(next); }
                    debug!(%output, fps = next, local_fps = pacing.fps, gpu_cap, ?pressure, budget_percent, "{}", crate::i18n::tr("NVIDIA desktop shared GPU budget", "NVIDIA 桌面共享 GPU 预算"));
                }
            }
            let mut frame = PwFrame::empty();
            // If the previously converted latest frame is waiting for the sender,
            // don't spend GPU bandwidth converting yet another frame. A pending
            // screencopy buffer stays owned by the capture object until consumed.
            let channel_before = self.channel.load(Ordering::Relaxed);
            let pending_before = dirty && !in_flight && channel_before != 0
                && self.sender.desktop_feedback(channel_before, false)
                .is_some_and(|f| f.pending_frames > 0);
            // Warm one frame, then wait for the actual media channel. Avoid
            // hammering the compositor/GPU while negotiation is pending.
            if channel_before == 0 && cached && !in_flight {
                last_channel=0;
                need_idr=true;
                unbound_deferred += 1;
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let pacing_at = Instant::now();
            let pacing_delay = if (adaptive_gpu || dynamic_refresh) && cached && matches!(&cap, ActiveCapture::PipeWire(_)) {
                pacing.capture_delay(pacing_at.saturating_duration_since(last_conversion_start), shared_cap)
            } else { Duration::ZERO };
            let mut completed_done = None;
            let held_back = dirty && (in_flight || pending_before);
            let (ready, inverted) = if dirty && in_flight {
                capture_deferred += 1;
                completed_done = pipeline.as_ref().expect("pipeline active").poll_timeout(Duration::from_millis(5))?;
                if completed_done.is_none() {
                    continue;
                }
                (false, false)
            } else if dirty && pending_before {
                capture_deferred += 1;
                // No free conversion slot is needed until this AU drains.
                self.sender.wait_desktop_drain(channel_before, Duration::from_millis(5));
                (false, false)
            } else if let Some(sample) = recovery.take(|ms| cap.next(&mut frame, ms)) {
                // A timeout leaves the cached conversion and dirty bit intact.
                sample?
            } else if !pacing_delay.is_zero() {
                gpu_deferred += 1;
                let budget = pacing_delay.min(Duration::from_millis(5));
                if in_flight {
                    // Account for a completed job promptly without pulling the
                    // next PipeWire buffer ahead of its pacing deadline.
                    completed_done = pipeline.as_ref().expect("pipeline active").poll_timeout(budget)?;
                    if completed_done.is_none() { continue; }
                } else {
                    pacing_timer.get_or_insert_with(super::frame_timer::FrameTimer::new)
                        .wait_until(pacing_at + budget);
                }
                (false, false)
            } else if let Some((initial, inverted)) = first.take() {
                frame = initial;
                (true, inverted)
            } else {
                // A cached surface can repair the stream immediately. Prefer
                // fresh damage if ready, but don't wait 10 ms for a static desktop.
                let urgent = cached && !in_flight && !cadence.cooling(Instant::now())
                    && (need_idr || !self.force.is_empty() || channel_before != last_channel);
                let timeout = if urgent { 0 } else if in_flight { 1 } else { 10 };
                startup.poll_unless_held(|| cap.next(&mut frame, timeout))?
            };
            if ready {
                let target_slot=conversion_slot(zero_copy,in_flight,encoding_slot,latest_slot);
                let (vk, other_vk) = if target_slot == 1 {
                    (secondary_vk.as_mut(), primary.as_ref())
                } else {
                    (primary.as_mut(), secondary_vk.as_ref())
                };
                let imported=&mut imported[target_slot];
                let detected = cap.color();
                if vk.is_none() && rgb_input(&frame, &self.cfg, self.pad, self.transform, inverted, detected, limited).is_none() {
                    bail!("incompatible RGB surface change");
                }
                let color = input_override.unwrap_or(detected & 3);
                let input_limited = detected & 4 != 0;
                let color_flags = (color << 2) | (u32::from(input_limited) << 4);
                if color > 2 || (color_flags != 0 && !color_shader) {
                    bail!("HDR capture requires supported BT.2020 primaries and the compiled color shader");
                }
                let color_changed = input_color != Some(color_flags);

                if color_changed {
                    input_color = Some(color_flags);
                    debug!(%output, limited, input_limited, input_color = color, detected_color = detected,
                        "{}", crate::i18n::tr("Desktop color pipeline (0=SDR, 1=PQ, 2=HLG)", "桌面色彩管线（0=SDR，1=PQ，2=HLG）"));
                }
                let shape = (frame.width, frame.height, frame.stride, frame.fourcc, frame.modifier, frame.fd >= 0);
                if format.is_some_and(|f| f != shape) { bail!("{}", crate::i18n::tr("native capture format changed", "原生采集格式已变更")); }
                if format.is_none() {
                    info!(%output, path = if frame.fd >= 0 { "DMA-BUF" } else { "SHM" }, modifier = frame.modifier,
                        width = frame.width, height = frame.height, input_stride = frame.stride,
                        active_width = self.cfg.width, coded_width = self.cfg.width + self.pad, coded_height = self.cfg.height,
                        nv12_pitch = vk.as_ref().map_or(0, |v| v.y_stride), transform = self.transform, y_invert = inverted,
                        "{}", crate::i18n::tr("native desktop input negotiated", "原生桌面采集格式协商完成"));
                }
                format = Some(shape);
                let changed = damage.changed(frame.damage);
                if !cached || !damage_enabled || changed || color_changed {
                    let convert_start = Instant::now();
                    last_conversion_start = convert_start;
                    if let Some(vk) = vk {
                        vk.color_flags = (if limited { 2 } else { 0 }) | color_flags;
                        let (fmt, swap) = drm_fourcc_to_vk(frame.fourcc).ok_or_else(|| anyhow::anyhow!("{}", crate::i18n::tr("unsupported RGB format", "不支持的 RGB 格式")))?;
                        if frame.fd >= 0 {
                            let poll_dmabuf_cpu = |fd: i32| -> Result<()> {
                                // Implicit DMA-BUF CPU poll (also required before Ada CPU mmap reads).
                                let mut pollfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                                if unsafe { libc::poll(&mut pollfd, 1, 20) } != 1 ||
                                    pollfd.revents & libc::POLLIN == 0 ||
                                    pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                                    bail!("{}", crate::i18n::tr("DMA-BUF acquire fence not ready", "DMA-BUF 获取同步栅栏未就绪"));
                                }
                                Ok(())
                            };
                            let plane_count = if (1..=4).contains(&frame.num_planes) {
                                frame.num_planes as usize
                            } else {
                                1
                            };
                            let rgb = matches!(frame.fourcc, super::gbm::DRM_FORMAT_XBGR8888 | super::gbm::DRM_FORMAT_ABGR8888);
                            let exact = if self.transform & 1 != 0 {
                                frame.width == vk.dst_h && frame.height == vk.dst_w
                            } else {
                                frame.width == vk.dst_w && frame.height == vk.dst_h
                            };
                            let ada_dmabuf_eligible = plane_count == 1 && frame.modifier == 0
                                && ada_ptx && slot_cached[target_slot] && color_flags == 0
                                && self.transform <= 7 && !swap && (exact || scale_enabled)
                                && vk.dst_w % 4 == 0 && frame.stride % 4 == 0;
                            let prefer_ada_dmabuf = ada_dmabuf_eligible && match dmabuf_ada_env.as_deref() {
                                Some("0") => false,
                                Some("1") => true,
                                _ => !same_gpu_capture,
                            };
                            let vk_dst_w = vk.dst_w;
                            let mut try_ada_dmabuf = |f: &PwFrame| -> Result<bool> {
                                let (dfd, dstride, doff) = if f.num_planes >= 1 {
                                    (f.plane_fds[0], f.plane_strides[0], f.plane_offsets[0])
                                } else {
                                    (f.fd, f.stride, f.offset)
                                };
                                let dlen = (doff as usize)
                                    .saturating_add((dstride as usize).saturating_mul(f.height as usize));
                                let rc = unsafe {
                                    pico_nvenc_ada_convert_dmabuf(
                                        enc.0,
                                        dfd,
                                        dlen,
                                        doff,
                                        vk_dst_w,
                                        f.width,
                                        f.height,
                                        dstride,
                                        self.transform,
                                        u32::from(rgb) | (u32::from(limited) << 1),
                                        u32::from(inverted),
                                        target_slot as u32,
                                    )
                                };
                                if rc < 0 {
                                    bail!("Ada PTX linear DMA-BUF conversion failed rc={rc}");
                                }
                                if rc == 0 {
                                    return Ok(false);
                                }
                                ada_frames += 1;
                                if rc == 2 { ada_graph_frames += 1; }
                                if rc == 3 { ada_scaled_frames += 1; }
                                if !ada_logged {
                                    ada_logged = true;
                                    info!(%output, graph = rc == 2, scaled = rc == 3, transform = self.transform, "Ada SM 8.9 PTX linear DMA-BUF converter active");
                                }
                                pending_timeline_ready = None;
                                Ok(true)
                            };
                            let converted_dmabuf_ada = if prefer_ada_dmabuf {
                                poll_dmabuf_cpu(frame.fd)?;
                                try_ada_dmabuf(&frame)?
                            } else {
                                false
                            };
                            if !converted_dmabuf_ada {
                                let key = DmabufPlaneKey::from_frame(&frame)?;
                                let slot_res = if let Some(slot) = imported.get(key) {
                                    Ok(slot)
                                } else {
                                    if imported.len() >= 8 {
                                        bail!("{}", crate::i18n::tr("PipeWire DMA-BUF pool changed", "PipeWire DMA-BUF 缓冲池已变更"));
                                    }
                                    let (n, fds, strides, offsets) = DmabufPlaneKey::plane_layout(&frame);
                                    let mut raw_planes = [(unsafe { BorrowedFd::borrow_raw(frame.fd) }, 0u32, 0u32); 4];
                                    for p in 0..n {
                                        raw_planes[p] = (unsafe { BorrowedFd::borrow_raw(fds[p]) }, strides[p], offsets[p]);
                                    }
                                    vk.add_dmabuf_slot_planes(&raw_planes[..n], frame.width, frame.height, frame.modifier, fmt)
                                        .inspect(|&slot| imported.insert(key, slot))
                                };
                                let slot = match slot_res {
                                    Ok(s) => Some(s),
                                    Err(e) if ada_dmabuf_eligible => {
                                        poll_dmabuf_cpu(frame.fd)?;
                                        if try_ada_dmabuf(&frame)? {
                                            debug!(%output, err = %e, "Vulkan DMA-BUF import failed; used Ada PTX linear DMA-BUF fallback");
                                            None
                                        } else {
                                            return Err(e);
                                        }
                                    }
                                    Err(e) => return Err(e),
                                };
                                if let Some(slot) = slot {
                                    // Import the acquire sync_file only when submitting to Vulkan so
                                    // Ada CPU mmap paths never leave acquire_sem_armed dangling.
                                    let gpu_synced = use_sync_file && vk.import_dmabuf_sync_fd(frame.fd);
                                    if !gpu_synced {
                                        poll_dmabuf_cpu(frame.fd)?;
                                    }
                                    // Only upright 1:1 DMA-BUFs use buffer damage directly.
                                    let groups = if partial_damage && self.transform == 0 && !inverted
                                        && frame.width == vk.dst_w && frame.height == vk.dst_h
                                        && let ActiveCapture::Wayland(w) = &*cap {
                                        let rect = if color_changed { None } else { w.damage_rect() };
                                        surfaces.plan(target_slot, rect, vk.dst_w, vk.dst_h, vk.padded_w, convert_start)
                                    } else {
                                        surfaces = SurfaceDamage::default();
                                        None
                                    };
                                    if groups.is_some() { partial_frames += 1; }
                                    vk.submit_dmabuf(slot, self.transform, inverted, swap, groups)?;
                                    // PipeWire releases its buffer immediately at the end of this loop
                                    // iteration, so only skip CPU wait when Wayland ring holds the slot.
                                    let async_timeline = timeline_active && matches!(&cap, ActiveCapture::Wayland(_));
                                    if async_timeline {
                                        pending_timeline_ready = Some(vk.last_timeline_value());
                                        if let ActiveCapture::Wayland(w) = &mut *cap
                                            && let Some(delay) = w.next_copy_delay()
                                            && delay.is_zero()
                                        {
                                            if let Some(other) = other_vk {
                                                other.wait_convert()?;
                                            }
                                            w.kick_next_copy()?;
                                        }
                                    } else {
                                        pending_timeline_ready = None;
                                        wait_convert_and_pump(vk, cap)?;
                                    }
                                }
                            }
                        } else {
                            if frame.pixels.is_null() { bail!("{}", crate::i18n::tr("null PipeWire buffer", "PipeWire 缓冲区为空")); }
                            let pixels = unsafe { std::slice::from_raw_parts(frame.pixels, frame.len) };
                            // DMA-BUF stays on its zero-copy Vulkan import path. Use
                            // CUDA handles exact transforms and opt-in bilinear
                            // scaling. Preserve portrait geometry and black bars.
                            let rgb = matches!(frame.fourcc, super::gbm::DRM_FORMAT_XBGR8888 | super::gbm::DRM_FORMAT_ABGR8888);
                            let exact = if self.transform & 1 != 0 {
                                frame.width == vk.dst_h && frame.height == vk.dst_w
                            } else {
                                frame.width == vk.dst_w && frame.height == vk.dst_h
                            };
                            let eligible = ada_ptx && slot_cached[target_slot] && color_flags == 0 && self.transform <= 7 && !swap && (exact || scale_enabled)
                                && vk.dst_w % 4 == 0 && frame.stride % 4 == 0;
                            let converted_by_ada = if eligible {
                                let rc = unsafe { pico_nvenc_ada_convert(enc.0, pixels.as_ptr(), pixels.len(),
                                    vk.dst_w, frame.width, frame.height, frame.stride, self.transform,
                                    u32::from(rgb) | (u32::from(limited) << 1), u32::from(inverted),target_slot as u32) };
                                if rc < 0 { bail!("Ada PTX conversion failed; restart on a fallback capture path"); }
                                if rc == 0 {
                                    ada_ptx = false;
                                    debug!(%output, "{}", crate::i18n::tr("Ada PTX unavailable; retaining Vulkan conversion", "Ada PTX 不可用，继续使用 Vulkan 转换"));
                                    false
                                } else {
                                    ada_frames += 1;
                                    if rc == 2 { ada_graph_frames += 1; }
                                    if rc == 3 { ada_scaled_frames += 1; }
                                    if !ada_logged {
                                        ada_logged = true;
                                        info!(%output, graph = rc == 2, scaled = rc == 3, transform = self.transform, "{}", crate::i18n::tr("Ada SM 8.9 PTX NV12 converter active (GPU self-test passed)", "已启用 Ada SM 8.9 PTX NV12 转换器（GPU 自检通过）"));
                                    }
                                    true
                                }
                            } else { false };
                            if !converted_by_ada {
                                vk.submit_shm(pixels, frame.width, frame.height, frame.stride, fmt, self.transform, inverted, swap)?;
                                if timeline_active {
                                    pending_timeline_ready = Some(vk.last_timeline_value());
                                    if let ActiveCapture::Wayland(w) = &mut *cap
                                        && let Some(delay) = w.next_copy_delay()
                                        && delay.is_zero()
                                    {
                                        if let Some(other) = other_vk {
                                            other.wait_convert()?;
                                        }
                                        w.kick_next_copy()?;
                                    }
                                } else {
                                    pending_timeline_ready = None;
                                    wait_convert_and_pump(vk, cap)?;
                                }
                            } else {
                                pending_timeline_ready = None;
                            }
                        }
                    } else {
                        // NVENC consumes packed RGB; there is still one host-to-device upload.
                        startup.upload(frame, inverted, !cached_rgb_logged && self.cfg.nvenc_vulkan_fallback,
                            |f| unsafe { pico_nvenc_upload_rgb(enc.0, f.pixels, f.len) != 0 })?;
                    }
                    let elapsed = convert_start.elapsed().as_micros();
                    pending_conversion_us = Some(elapsed.min(u128::from(u64::MAX)) as u64);
                    convert_us += elapsed;
                    convert_max_us = convert_max_us.max(elapsed);
                    converted += 1;
                    if in_flight {overlap_frames+=1;}
                    slot_cached[target_slot]=true;
                    latest_slot=target_slot;
                    cached = true;
                    dirty = true;
                } else { skipped += 1; }
                // Only the first packed encode needs a rollback sample.
                if startup.0.is_none() { startup.release(cap); }
            }
            if !cached && started.elapsed() > Duration::from_secs(5) { bail!("{}", crate::i18n::tr("native desktop capture startup timed out", "原生桌面采集启动超时")); }
            if in_flight {
                let done = match completed_done.take() {
                    Some(done) => Some(done),
                    None => pipeline.as_ref().expect("pipeline active").poll()?,
                };
                let Some(done) = done else { continue; };
                in_flight=false;
                encoded+=1;encode_us+=u128::from(done.elapsed_us);
                snapshot_total_us+=u128::from(done.snapshot_us);
                if let Some(us)=done.conversion_us {
                    // Throughput budget is the slower stage plus the serialized snapshot copy.
                    // This is an estimate, not end-to-end frame latency.
                    if adaptive_gpu {let _=pacing.sample(us.max(done.elapsed_us).saturating_add(done.snapshot_us));}
                }
                if done.keyframe {cadence.completed(Instant::now());idrs+=1;}
                last_encode=Instant::now();
                if !done.accepted || self.channel.load(Ordering::Relaxed) != done.channel {
                    need_idr = true;
                }
                if done.accepted {sent+=1;bytes_sent+=done.bytes;}else{rejected+=1;}
                if report_at.elapsed()>=Duration::from_secs(5){
                    debug!(%output,channel=done.channel,slots=2,zero_copy,sent,rejected,converted,encoded,partial_frames,ada_frames,overlap_frames,
                        local_fps=pacing.fps, preencode_skipped, capture_deferred, convert_max_us=convert_max_us as u64,
                        converted_fps=converted as f64/report_at.elapsed().as_secs_f64(),
                        accepted_fps=sent as f64/report_at.elapsed().as_secs_f64(),
                        snapshot_avg_us=(snapshot_total_us/u128::from(encoded.max(1))) as u64,
                        capture_fps=effective_fps,budget_percent,
                        convert_avg_us=(convert_us/u128::from(converted.max(1))) as u64,
                        encode_avg_us=(encode_us/u128::from(encoded.max(1))) as u64,
                        "{}", crate::i18n::tr("native desktop overlapping pipeline statistics", "原生桌面并行流水线统计"));
                    report_at=Instant::now();sent=0;rejected=0;converted=0;encoded=0;
                    convert_us=0;encode_us=0;bytes_sent=0;partial_frames=0;ada_frames=0;
                    snapshot_total_us=0;overlap_frames=0;
                    skipped=0;preencode_skipped=0;capture_deferred=0;idrs=0;convert_max_us=0;
                    gpu_deferred=0;unbound_deferred=0;ada_graph_frames=0;ada_scaled_frames=0;
                }
            }
            let channel = self.channel.load(Ordering::Relaxed);
            if channel != last_channel {
                last_channel = channel;
                need_idr = true;
                let previous_rate = abr.current;
                *abr = AdaptiveBitrate::desktop(self.cfg.bitrate_kbps);
                last_channel_feedback = 0;
                queue_skips = 0;
                // Initial channel binding already uses the requested rate. Avoid
                // a redundant NVENC reconfigure (and possible driver stall).
                if previous_rate != abr.current && unsafe { pico_nvenc_bitrate(enc.0, abr.current) } == 0 {
                    bail!("{}", crate::i18n::tr("NVENC bitrate reset failed", "NVENC 码率重置失败"));
                }
            }
            if self.force.try_recv().is_ok() { need_idr = true; }
            // Check the actual per-channel queue before NVENC creates a reference.
            // Keep the most recent converted image, and let the previous AU drain.
            let abr_tick = channel != 0 && last_abr.elapsed() >= Duration::from_millis(250);
            let feedback = if channel != 0 { self.sender.desktop_feedback(channel, abr_tick) } else { None };
            if let Some(f) = feedback {
                if f.needs_idr || f.dropped > last_channel_feedback {
                    need_idr = true;
                    last_drop_at = Some(Instant::now());
                }
                last_channel_feedback = f.dropped;
            }
            if abr_tick {
                last_abr = Instant::now();
                if let Some(feedback) = feedback {
                    let previous = abr.current;
                    let next = if abr_enabled {
                        abr.update(feedback, queue_skips, last_abr)
                    } else {
                        abr.update_fixed(self.cfg.bitrate_kbps, feedback)
                    };
                    if let Some(next) = next {
                        if unsafe { pico_nvenc_bitrate(enc.0, next) } != 0 {
                            debug!(%output, channel, kbps = next, audio_reserve_kbps = feedback.audio_reserve_kbps, rtt_us = feedback.link.rtt_us, queue_us = feedback.queue_age_us, unsent_bytes = feedback.link.unsent_bytes, "{}", crate::i18n::tr("native desktop Wi-Fi ABR", "原生桌面 Wi-Fi 动态码率调整"));
                        } else { abr.current = previous; }
                    }
                }
                queue_skips = 0;
            }
            if !cached || channel == 0 { continue; }
            if feedback.is_some_and(|f| f.pending_frames > 0) {
                if ready && dirty { preencode_skipped += 1; queue_skips = queue_skips.saturating_add(1); }
                continue;
            }
            // Backpressure cleared *during* the wait: we have not polled
            // capture this iteration. With no in-flight job or queued AU
            // the next pass checks for a newer surface before submitting.
            if held_back && startup.0.is_none()
                && recovery.arm(last_conversion_start.elapsed(), effective_fps)
            {
                continue;
            }
            // Avoid encoding frames that cannot repair a broken reference chain.
            // A forced IDR can use cached NV12 even when the desktop is static.
            let now = Instant::now();
            if need_idr && cadence.cooling(now) {
                if startup.0.is_some() { std::thread::sleep(Duration::from_millis(1)); }
                continue;
            }
            let healthy_link = !measuring
                && last_drop_at.is_none_or(|t| now.saturating_duration_since(t) >= IdrCadence::HEALTHY_PERIOD)
                && (self.sender.is_usb()
                    || feedback.is_some_and(|f| {
                        f.pending_frames == 0 && f.link.rtt_us > 0 && f.link.rtt_us < 15_000
                    }));
            let periodic_idr = !gdr_suppresses_periodic_idr(gdr_active, healthy_link)
                && cadence.periodic_with_health(now, healthy_link);
            let force_idr = need_idr || periodic_idr;
            if !dirty && !force_idr && last_encode.elapsed() < Duration::from_secs(1) {
                if let ActiveCapture::Wayland(w) = &*cap {
                    super::native_screencopy::wait_for_idle(
                        w, &mut idle_runtime, &mut idle_stop, &mut self.force,
                        Duration::from_secs(1).saturating_sub(last_encode.elapsed()),
                        channel, &self.channel, &self.sender, &mut need_idr,
                    );
                }
                continue;
            }
            if let Some(p)=&pipeline {
                // On the external-memory path the latest completed conversion
                // is already registered; hand it directly to the reader.
                let (slot,snapshot_us)=if zero_copy{(latest_slot,0)}else{
                    let start=Instant::now();
                    if unsafe{pico_nvenc_copy_snapshot(enc.0)}==0 {bail!("NVENC snapshot copy failed");}
                    (1,start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64)
                };
                let (wait_val, signal_val) = if timeline_active {
                    let w = pending_timeline_ready.take().unwrap_or(0);
                    (w, if w > 0 { w + 1 } else { 0 })
                } else {
                    (0, 0)
                };
                p.submit(EncodeJob{channel,idr:force_idr,index:self.frame_index,fps:effective_fps,
                    conversion_us:pending_conversion_us.take(),snapshot_us,slot,wait_val,signal_val})?;
                if signal_val > 0 {
                    let slot_vk = if slot == 1 { secondary_vk.as_ref() } else { primary.as_ref() };
                    if let Some(svk) = slot_vk {
                        svk.set_timeline_wait(signal_val);
                    }
                }
                if force_idr { need_idr = false; }
                encoding_slot=slot;
                self.frame_index=self.frame_index.wrapping_add(1);
                dirty=false;in_flight=true;continue;
            }
            let encode_start = Instant::now();
            let (pkt, keyframe) = encode_nvenc_slot(
                enc.0,
                0,
                force_idr,
                self.package,
                self.frame_index,
                self.cfg.codec,
            )?;
            let encode_elapsed = encode_start.elapsed().as_micros();
            if startup.0.is_some() { startup.release(cap); }
            if primary.is_none() && !cached_rgb_logged {
                info!(%output, gpu=%super::nvidia_budget::nvml_uuid(uuid), "NVENC packed RGB active (SHM → CUDA upload, no Vulkan conversion)");
                cached_rgb_logged = true;
            }
            encode_us += encode_elapsed;
            // Sample only when the encoded surface contains a new conversion,
            // including cached frames delayed by transport. Static heartbeat/IDR
            // and wait time are not processing work. Both capture backends adapt.
            if let Some(convert_us) = pending_conversion_us.take()
                && adaptive_gpu
                && let Some(fps) = pacing.sample(convert_us.saturating_add(encode_elapsed.min(u128::from(u64::MAX)) as u64))
            {
                effective_fps = fps.min(shared_cap);
                if let ActiveCapture::Wayland(w) = &mut *cap { w.set_fps(effective_fps); }
                debug!(%output, fps = effective_fps, local_fps = fps, budget_percent, max_fps = self.cfg.fps, "{}", crate::i18n::tr("adaptive desktop GPU pacing", "桌面 GPU 自适应帧率调整"));
            }
            encoded += 1;
            if keyframe { cadence.completed(Instant::now()); idrs += 1; }
            last_encode = Instant::now();
            self.frame_index = self.frame_index.wrapping_add(1);
            let packet_bytes = pkt.len() as u64;
            self.sender.record_desktop_encode_us(channel, encode_elapsed.min(u128::from(u64::MAX)) as u64);
            let accepted = self.sender.try_send_native_desktop_frame(channel, pkt, keyframe, effective_fps);
            need_idr = !accepted;
            dirty = false;
            if accepted { sent += 1; bytes_sent += packet_bytes; } else { rejected += 1; }
            if report_at.elapsed() >= Duration::from_secs(5) {
                debug!(%output, channel, sent, skipped, preencode_skipped, capture_deferred, idrs, rejected,
                    partial_frames, ada_frames, ada_graph_frames, ada_scaled_frames, gpu_deferred, unbound_deferred, capture_fps = effective_fps, local_fps = pacing.fps, budget_percent,
                    converted_fps=converted as f64/report_at.elapsed().as_secs_f64(),
                    accepted_fps=sent as f64/report_at.elapsed().as_secs_f64(),
                    kbps = abr.current, target_kbps = self.cfg.bitrate_kbps,
                    actual_kbps = (bytes_sent * 8) / report_at.elapsed().as_millis().max(1) as u64,
                    convert_max_us = convert_max_us as u64,
                    convert_avg_us = (convert_us / u128::from(converted.max(1))) as u64,
                    encode_avg_us = (encode_us / u128::from(encoded.max(1))) as u64,
                    "{}", crate::i18n::tr("native desktop capture/encode statistics (5s interval)", "原生桌面采集与编码统计（5 秒周期）"));
                report_at = Instant::now();
                sent = 0; skipped = 0; preencode_skipped = 0; converted = 0; convert_us = 0; encoded = 0; encode_us = 0;
                convert_max_us = 0; idrs = 0; rejected = 0; bytes_sent = 0; capture_deferred = 0; partial_frames = 0;
                gpu_deferred = 0; unbound_deferred = 0; ada_frames = 0; ada_graph_frames = 0; ada_scaled_frames = 0;
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_source(source: Source, cfg: VideoEncoderConfig, sender: PeerSender,
    channel: Arc<AtomicU8>, package: VideoPacketFormat, stop: &mut watch::Receiver<bool>,
    keyframe: &mut mpsc::Receiver<()>, index: u32, dma: bool, pad: u32, transform: u32) -> u32 {
    let (force_tx, force) = mpsc::channel(1);
    let mut worker = Worker { source, cfg, sender, channel, package, stop: stop.clone(),
        force, frame_index: index, dma, pad, transform };
    let mut join = tokio::task::spawn_blocking(move || {
        let res = worker.run();
        (worker.frame_index, res)
    });
    loop {
        tokio::select! {
            result = &mut join => {
                return match result {
                    Ok((next, res)) => {
                        if let Err(e) = res { warn!(err = %e, "{}", crate::i18n::tr("native desktop failed; falling back", "原生桌面串流失败；正在切换备用路径")); }
                        next
                    }
                    Err(e) => { warn!(err = %e, "{}", crate::i18n::tr("native desktop worker failed", "原生桌面工作线程失败")); index }
                };
            }
            Some(()) = keyframe.recv() => { let _ = force_tx.try_send(()); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    unsafe extern "C" { fn pico_pw_frame_size() -> usize; }
    #[test]
    fn static_shm_retries_same_sample_after_upload_or_first_encode_failure() {
        let pixels = [7u8; 64 * 32 * 4];
        for (upload_ok, allow_vk) in [(false, true), (true, true), (false, false)] {
            let mut startup = StartupSample::default();
            let frame = PwFrame { pixels: pixels.as_ptr(), len: pixels.len(), width: 64, height: 32,
                stride: 256, fourcc: super::super::gbm::DRM_FORMAT_XRGB8888,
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
        use super::super::gbm::*;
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
        assert_eq!(super::super::backend::primary().output_transform(&name).as_deref(), Some("Normal"));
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
}

#[cfg(test)]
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
        assert_eq!(super::nvenc_quality_tier(60, 1920, 1080, 1, false, false), 1);
        assert_eq!(super::nvenc_quality_tier(60, 2560, 1600, 1, false, false), 1);
        assert_eq!(super::nvenc_quality_tier(61, 1920, 1080, 1, false, false), 0);
        assert_eq!(super::nvenc_quality_tier(165, 2560, 1600, 1, false, false), 0);
        assert_eq!(super::nvenc_quality_tier(60, 1920, 1080, 2, false, false), 0);
        assert_eq!(super::nvenc_quality_tier(60, 1920, 1080, 1, true, false), 0);
        assert_eq!(super::nvenc_quality_tier(60, 1920, 1080, 1, false, true), 0);
        assert_eq!(super::nvenc_quality_tier(60, 3840, 2160, 1, false, false), 0);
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

#[cfg(test)]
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
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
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
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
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
        eprintln!("Ada SM 8.9 PTX linear DMA-BUF: rc={rc} idr_bytes={}", pkt.len());
        Ok(())
    }

    #[test]
    #[ignore = "verifies NVENC Temporal AQ and multi-slice on RTX 4070"]
    fn live_nvenc_temporal_aq_and_multislice() -> Result<()> {
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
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
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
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
        use super::super::gbm::{DRM_FORMAT_XRGB8888, GbmDevice};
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
        let pkg = crate::session::ServerConfig::default().media_package(None);
        let frames = 120u32;
        let t0 = Instant::now();
        for i in 0..frames {
            let slot = (i & 1) as usize;
            let (vk, ds) = if slot == 0 { (&mut vk0, s0) } else { (&mut vk1, s1) };
            vk.submit_dmabuf(ds, 0, false, swap, None)?;
            let wait_val = vk.last_timeline_value();
            let signal_val = wait_val + 1;
            let (_pkt, kf) = encode_nvenc_slot_timeline(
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
        }
        let fps_out = f64::from(frames) / t0.elapsed().as_secs_f64();
        let io_streams = unsafe { pico_nvenc_io_streams_bound(enc.0) != 0 };
        eprintln!("1080p HEVC DMA-BUF timeline zero-wait: {fps_out:.1} FPS (io_streams_bound={io_streams})");
        anyhow::ensure!(fps_out >= 120.0, "timeline path too slow: {fps_out:.1}");
        Ok(())
    }

    #[test]
    #[ignore = "benchmarks native NVIDIA Vulkan+NVENC AV1 and 10-bit HEVC P010 + Tier 1"]
    fn live_nvenc_av1_and_10bit_hevc() -> Result<()> {
        use super::super::gbm::DRM_FORMAT_XRGB8888;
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
            super::super::native_qsv::bench_qsv_stream(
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
}
