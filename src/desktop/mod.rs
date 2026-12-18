pub mod budget;
pub mod benchmark;
pub mod capture;
pub mod gst_pipeline;
pub mod backend;
pub mod cursor;
pub mod display;
pub(crate) mod dynamic_resolution;
pub mod evdev_pch;
pub mod input;
pub mod keyboard;
pub mod niri_pch;
pub mod pch_portal;
pub mod virtual_display;
mod niri;
mod pointer;
#[cfg_attr(not(native_desktop), allow(dead_code))]
pub mod nvidia_budget;

#[cfg(native_desktop)]
mod native_desktop;
#[cfg(native_desktop)]
pub(crate) mod vulkan_nv12;
#[cfg(all(feature = "vulkan-video", native_desktop))]
mod vulkan_video;
#[cfg(all(feature = "vulkan-video", not(native_desktop)))]
compile_error!("vulkan-video requires the native Linux desktop capture build");
#[cfg(native_desktop)]
mod gbm;
#[cfg(any(native_desktop, test))]
mod desktop_adaptation;

#[cfg(native_desktop)]
mod native_screencopy;

#[cfg(native_qsv)]
mod native_qsv;
#[cfg(native_qsv)]
pub(crate) use native_qsv::VrQsv;
