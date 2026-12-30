mod clipboard;
mod clipboard_image;
mod clipboard_wayland;
mod clipboard_x11;
pub mod defaults;
pub mod desktop;
pub mod discovery;
mod gnome_clipboard;
pub mod headset;
pub mod i18n;
pub mod media;
pub mod proto;
pub mod refresh_rate;
pub mod rpc;
pub mod runtime;
pub mod session;
pub mod thread_sched;
pub mod transport;
pub mod vr;

/// Apply process-wide runtime tuning defaults (`PICO_*` env vars always retain priority).
pub fn apply_runtime_tuning(tuning: crate::media::encoder::PerformanceTuning) {
    thread_sched::set_pin_pcores(tuning.pin_pcores);
    thread_sched::set_rt_priority(tuning.rt_priority);
    #[cfg(native_desktop)]
    desktop::frame_timer::set_precise_wait(tuning.precise_frame_wait);
    transport::tcp::set_desktop_low_buffer(tuning.desktop_low_buffer);
    transport::tcp::set_tcp_busy_poll_us(tuning.tcp_busy_poll.as_us());
}
