pub mod budget;
pub mod benchmark;
pub mod capture;
pub mod gst_pipeline;
pub mod backend;
pub mod cursor;
pub mod display;
pub(crate) mod dynamic_resolution;
pub mod evdev_pch;
pub mod hdr;
mod hyprland;
pub mod input;
pub mod keyboard;
pub mod kms_hdr;
pub mod kms_src;
pub mod kms_wire;
pub mod niri_pch;
pub mod pch_portal;
pub mod virtual_display;
pub(crate) mod niri;
mod pointer;
mod wayfire;
mod x11_pointer;
#[cfg_attr(not(native_desktop), allow(dead_code))]
pub mod nvidia_budget;

#[cfg(native_desktop)]
mod native_desktop;
#[cfg(native_desktop)]
pub(crate) mod vulkan_nv12;
#[cfg(native_desktop)]
mod gbm;
#[cfg(any(native_desktop, test))]
mod desktop_adaptation;

#[cfg(native_desktop)]
mod native_screencopy;
#[cfg(native_desktop)]
pub(crate) mod frame_timer;

#[cfg(native_qsv)]
mod native_qsv;
#[cfg(native_qsv)]
pub(crate) use native_qsv::VrQsv;

#[cfg(native_vpl)]
mod native_vpl;
#[cfg(native_vpl)]
pub(crate) use native_vpl::VrVpl;

#[cfg(native_vaapi)]
mod native_vaapi;

#[cfg(native_vulkan_video)]
mod native_vulkan_video;

#[cfg(native_svt_hevc)]
mod native_svt_hevc;
#[cfg(native_svt_hevc)]
pub(crate) use native_svt_hevc::VrSvtHevc;
