//! Everything the GUI does to the server: start/stop, live config pushes, displays, input, SteamVR.

mod controls;
mod displays;
mod lifecycle;
mod steamvr;
mod tick;

use pico_connect_linux::runtime::TrackingControlCmd;

use crate::state::Gui;

pub use lifecycle::Completion;

/// What changed in the VR render settings, so the right hub setters run without a server.
#[derive(Clone, Copy)]
pub enum VrChange {
    Resolution,
    RefreshRate,
    DpMode,
}

impl Gui {
    fn send(&self, cmd: TrackingControlCmd) {
        if let Some(h) = &self.core.handle {
            h.send_tracking_cmd(cmd);
        }
    }

    /// Explicit actions need a useful answer even when no command can be sent.
    fn headset_ready(&mut self) -> bool {
        let message = if !self.running() {
            self.t("服务未启动，请先启动服务", "Start the service first.")
        } else if self.st.connected_peer.is_none() {
            self.t(
                "尚未连接头显，请先在头显中连接此电脑",
                "Connect to this PC from the headset first.",
            )
        } else if self.demo {
            self.t(
                "演示模式不会向头显发送请求",
                "Demo mode does not send requests to a headset.",
            )
        } else {
            return true;
        };
        self.toast(message.to_owned(), false);
        false
    }
}
