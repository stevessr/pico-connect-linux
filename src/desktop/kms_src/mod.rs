//! `picokmssrc`: a GStreamer GL source with the HDR desktop of one physical monitor.
//!
//! Each frame it asks `pico-kms-fd` (the only privileged part, `src/bin/pico-kms-fd.rs`) for
//! the DMA-BUFs the monitor is scanning out, imports them as EGL images and draws one pass into
//! a 10-bit RGB texture at the stream's size: the primary plane (PQ / BT.2020 signal, FP16 or
//! 10-bit), the hardware cursor blended the way the display blends it, and the headset mapping
//! from `crate::desktop::hdr` with the live `min-nits` / `max-nits`. With `sdr` (the default output) the
//! result is sRGB / BT.709 for an ordinary SDR stream, else it stays a PQ / BT.2020 signal for
//! HDR10. CUDA converts it for NVENC.
//!
//! Runs inside the `--gst-pipeline` helper process, which registers it.

mod gl;
mod gl_api;
mod helper;
mod imp;
#[cfg(test)]
mod tests;

use std::sync::LazyLock;

use gst::glib;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_base as gst_base;
use gstreamer_gl as gst_gl;

pub const ELEMENT: &str = "picokmssrc";

pub(super) static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        ELEMENT,
        gst::DebugColorFlags::empty(),
        Some("HDR desktop from the KMS scanout buffer"),
    )
});

/// Register `picokmssrc` in this process.
pub fn register() -> Result<(), glib::BoolError> {
    gst::Element::register(None, ELEMENT, gst::Rank::NONE, KmsSrc::static_type())
}

glib::wrapper! {
    pub struct KmsSrc(ObjectSubclass<imp::KmsSrc>)
        @extends gst_gl::GLBaseSrc, gst_base::PushSrc, gst_base::BaseSrc, gst::Element, gst::Object;
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RenderSettings {
    pub(super) map: bool,
    pub(super) sdr: bool,
    pub(super) min_nits: f32,
    pub(super) max_nits: f32,
}

#[derive(Debug, Clone)]
pub(super) struct Settings {
    pub(super) connector: String,
    pub(super) helper: String,
    pub(super) map: bool,
    pub(super) sdr: bool,
    pub(super) min_nits: f32,
    pub(super) max_nits: f32,
}

impl Settings {
    #[inline]
    pub(super) fn render(&self) -> RenderSettings {
        RenderSettings {
            map: self.map,
            sdr: self.sdr,
            min_nits: self.min_nits,
            max_nits: self.max_nits,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        let d = crate::desktop::hdr::DesktopHdr::default();
        Self {
            connector: String::new(),
            helper: "pico-kms-fd".into(),
            map: true,
            sdr: !d.hdr10,
            min_nits: d.min_nits,
            max_nits: d.max_nits,
        }
    }
}
