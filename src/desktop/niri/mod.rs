//! niri IPC backend. Keep compositor-logical geometry separate from PICO's
//! primary-relative pixel layout. Never use Xwayland output names on niri.

mod ipc;
mod layout;
mod outputs;
mod watch;

pub(super) use layout::Layout;
pub(super) use outputs::{
    cast_outputs, find_available_virtual_output, list_virtual_outputs, set_output_resolution,
    set_virtual_output_enabled, virtual_output_summaries,
};
pub(crate) use watch::spawn_output_watch_rx;

pub(super) fn active() -> bool {
    std::env::var_os("NIRI_SOCKET").is_some_and(|s| !s.is_empty())
        || std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|s| s.split(':').any(|d| d.eq_ignore_ascii_case("niri")))
}

pub(super) fn compositor_version() -> anyhow::Result<String> {
    let socket = std::env::var_os("NIRI_SOCKET").ok_or_else(|| anyhow::anyhow!("missing NIRI_SOCKET"))?;
    let reply = ipc::ipc_request_via_socket(&socket, b"\"Version\"\n")?;
    let value: serde_json::Value = serde_json::from_slice(&reply)?;
    value["Ok"]["Version"].as_str().map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("missing niri IPC version"))
}
