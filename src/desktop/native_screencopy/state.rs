use std::{collections::HashMap, ffi::c_void, os::fd::AsRawFd};

use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    globals::GlobalListContents,
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self as frame, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use super::super::{
    desktop_adaptation::DamageRect,
    gbm::{self, GbmBo},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ShmSpec {
    pub(super) format: wl_shm::Format,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) stride: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DmaSpec {
    pub(super) fourcc: u32,
    pub(super) width: u32,
    pub(super) height: u32,
}
#[derive(Debug, thiserror::Error)]
#[error("named Wayland output missing or inactive")]
pub(in crate::desktop) struct OutputUnavailable;

#[derive(Default)]
pub(super) struct State {
    pub(super) ext: super::ext::Constraints,
    pub(super) ext_frames: [Option<(u64, super::ext::FrameState)>; 4],
    pub(super) transforms: HashMap<wl_output::WlOutput, wl_output::Transform>,
    pub(super) outputs: HashMap<String, wl_output::WlOutput>,
    pub(super) shm: Option<ShmSpec>,
    pub(super) dma: Option<DmaSpec>,
    pub(super) enumerated: bool,
    pub(super) ready: bool,
    pub(super) failed: bool,
    pub(super) inverted: bool,
    pub(super) created: Option<wl_buffer::WlBuffer>,
    pub(super) create_failed: bool,
    pub(super) main_device: Option<u64>,
    format_table: Vec<(u32, u64)>,
    tranche_device: Option<u64>,
    tranche_formats: Vec<(u32, u64)>,
    pub(super) main_modifiers: HashMap<u32, Vec<u64>>,
    pub(super) damage_rect: Option<DamageRect>,
    pub(super) invalid_damage: bool,
}
impl State {
    pub(super) fn insert_ext_frame(&mut self, id: u64) {
        for slot in &mut self.ext_frames {
            if slot.is_none() {
                *slot = Some((id, super::ext::FrameState::default()));
                return;
            }
        }
        debug_assert!(false, "ext_frames overflow");
    }

    pub(super) fn ext_frame(&self, id: u64) -> Option<&super::ext::FrameState> {
        self.ext_frames
            .iter()
            .filter_map(|e| e.as_ref())
            .find_map(|(k, v)| (*k == id).then_some(v))
    }

    pub(super) fn ext_frame_mut(&mut self, id: u64) -> Option<&mut super::ext::FrameState> {
        self.ext_frames
            .iter_mut()
            .filter_map(|e| e.as_mut())
            .find_map(|(k, v)| (*k == id).then_some(v))
    }

    pub(super) fn take_ext_frame(&mut self, id: u64) -> Option<super::ext::FrameState> {
        for slot in &mut self.ext_frames {
            if slot.as_ref().is_some_and(|(k, _)| *k == id) {
                return slot.take().map(|(_, v)| v);
            }
        }
        None
    }

    pub(super) fn mark_ext_session_stopped(&mut self, id: u64) {
        if let Some(st) = self.ext_frame_mut(id)
            && !st.ready
        {
            st.failed = true;
        }
    }
}
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event,
        _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(s: &mut Self, output: &wl_output::WlOutput, event: wl_output::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_output::Event::Name { name } => { s.outputs.insert(name, output.clone()); }
            wl_output::Event::Geometry { transform: WEnum::Value(t), .. } => {
                s.transforms.insert(output.clone(), t);
            }
            _ => {}
        }
    }
}
impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(s: &mut Self, _: &ZwlrScreencopyFrameV1, e: frame::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            frame::Event::Buffer { format: WEnum::Value(format), width, height, stride } =>
                s.shm = Some(ShmSpec { format, width, height, stride }),
            frame::Event::LinuxDmabuf { format, width, height } =>
                s.dma = Some(DmaSpec { fourcc: format, width, height }),
            frame::Event::BufferDone => s.enumerated = true,
            frame::Event::Flags { flags: WEnum::Value(flags) } => s.inverted = flags.contains(frame::Flags::YInvert),
            frame::Event::Damage { x, y, width, height } => {
                match DamageRect::from_xywh(x, y, width, height) {
                    Some(r) => s.damage_rect = Some(s.damage_rect.map_or(r, |old| old.union(r))),
                    None => s.invalid_damage = true,
                }
            }
            frame::Event::Ready { .. } => s.ready = true,
            frame::Event::Failed => s.failed = true,
            _ => {}
        }
    }
}
impl Dispatch<ZwpLinuxBufferParamsV1, ()> for State {
    fn event(s: &mut Self, _: &ZwpLinuxBufferParamsV1, e: zwp_linux_buffer_params_v1::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => s.created = Some(buffer),
            zwp_linux_buffer_params_v1::Event::Failed => s.create_failed = true,
            _ => {}
        }
    }
    wayland_client::event_created_child!(State, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (wl_buffer::WlBuffer, ())
    ]);
}
impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(s: &mut Self, _: &ZwpLinuxDmabufFeedbackV1, e: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } => {
                if let Ok(bytes) = <[u8; std::mem::size_of::<libc::dev_t>()]>::try_from(device.as_slice()) {
                    s.main_device = Some(libc::dev_t::from_ne_bytes(bytes) as u64);
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::FormatTable { fd, size } => {
                s.format_table.clear();
                let len = size as usize;
                if len >= 16 && len <= 4 * 1024 * 1024 && len % 16 == 0 {
                    let ptr = unsafe {
                        libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, fd.as_raw_fd(), 0)
                    };
                    if ptr != libc::MAP_FAILED {
                        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) };
                        for chunk in bytes.chunks_exact(16) {
                            let fourcc = u32::from_ne_bytes(chunk[0..4].try_into().unwrap());
                            let modifier = u64::from_ne_bytes(chunk[8..16].try_into().unwrap());
                            s.format_table.push((fourcc, modifier));
                        }
                        unsafe { libc::munmap(ptr, len) };
                    }
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheTargetDevice { device } => {
                s.tranche_device = <[u8; std::mem::size_of::<libc::dev_t>()]>::try_from(device.as_slice())
                    .ok()
                    .map(|b| libc::dev_t::from_ne_bytes(b) as u64);
                s.tranche_formats.clear();
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats { indices } => {
                for chunk in indices.chunks_exact(2) {
                    let idx = u16::from_ne_bytes([chunk[0], chunk[1]]) as usize;
                    if let Some(&entry) = s.format_table.get(idx) {
                        s.tranche_formats.push(entry);
                    }
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheDone => {
                if s.tranche_device == s.main_device || s.tranche_device.is_none() {
                    for (fourcc, modifier) in s.tranche_formats.drain(..) {
                        let list = s.main_modifiers.entry(fourcc).or_default();
                        if !list.contains(&modifier) && list.len() < 64 {
                            list.push(modifier);
                        }
                    }
                } else {
                    s.tranche_formats.clear();
                }
            }
            _ => {}
        }
    }
}
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore ZwpLinuxDmabufV1);
delegate_noop!(State: ignore ZwlrScreencopyManagerV1);

pub(super) struct Shm {
    pub(super) ptr: *mut c_void,
    pub(super) len: usize,
    pub(super) spec: ShmSpec,
    pub(super) buffer: wl_buffer::WlBuffer,
}
impl Drop for Shm {
    fn drop(&mut self) {
        self.buffer.destroy();
        unsafe { libc::munmap(self.ptr, self.len); }
    }
}
#[cfg(native_qsv)]
pub(in crate::desktop) struct QsvFrame<'a> {
    pub slot: usize,
    pub allocation: u64,
    pub fd: std::os::fd::BorrowedFd<'a>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub fourcc: u32,
    pub modifier: u64,
}

pub(super) struct Dma {
    pub(super) buffer: wl_buffer::WlBuffer,
    pub(super) bo: GbmBo,
    pub(super) spec: DmaSpec,
    #[cfg(native_qsv)]
    pub(super) allocation: u64,
}
impl Drop for Dma { fn drop(&mut self) { self.buffer.destroy(); } }
pub(super) enum Buffer { Shm(Shm), Dma(Dma) }
impl Buffer {
    pub(super) fn wl(&self) -> &wl_buffer::WlBuffer {
        match self { Self::Shm(b) => &b.buffer, Self::Dma(b) => &b.buffer }
    }
}
pub(super) fn fourcc(format: wl_shm::Format) -> Option<u32> {
    match format {
        wl_shm::Format::Xrgb8888 => Some(gbm::DRM_FORMAT_XRGB8888),
        wl_shm::Format::Argb8888 => Some(gbm::DRM_FORMAT_ARGB8888),
        wl_shm::Format::Xbgr8888 => Some(gbm::DRM_FORMAT_XBGR8888),
        wl_shm::Format::Abgr8888 => Some(gbm::DRM_FORMAT_ABGR8888),
        _ => None,
    }
}
pub(super) fn valid_size(w: u32, h: u32, stride: u32) -> Option<usize> {
    if w == 0 || h == 0 || w > 8192 || h > 8192 || stride < w * 4 || stride % 4 != 0 { return None; }
    let len = u64::from(stride) * u64::from(h);
    (len <= 512 * 1024 * 1024).then_some(len as usize)
}
