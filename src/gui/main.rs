//! PICO Connect control panel (Rune).

mod actions;
mod demo;
mod feedback;
mod pages;
mod search;
mod settings;
mod state;
mod tray;
mod ui;

use std::time::Duration;

use rune::{AppSpec, Cx, El, KeyEvent, ScrollSpec, Tx, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit, SegmentedControl};

use state::{Gui, Lang, Page};
use ui::{
    I_DESKTOP, I_DP, I_FACE, I_LOGS, I_MARK, I_OVERVIEW, I_STREAM, I_TUNING, I_VR, dot, icon_el,
    tone_color,
};


mod shell;
#[cfg(test)]
mod tests;
use shell::*;

fn poll_interval_ms(s: &Gui) -> u64 {
    if !s.window_visible {
        return 1000;
    }
    let live_preview = s.page == Page::Overview
        && s.st.connected_peer.is_some()
        && (s.vr.left_controller_pose.active || s.vr.right_controller_pose.active
            || s.vr.left_controller.active || s.vr.right_controller.active);
    if live_preview {
        let streaming = s
            .st
            .connected_peer
            .as_ref()
            .is_some_and(|p| p.vr_streaming || p.desktop_streaming)
            || s.st
                .connected_peers
                .values()
                .any(|p| p.vr_streaming || p.desktop_streaming);
        return if s.core.handle.is_some() && streaming {
            100
        } else {
            33
        };
    }
    // Discovery/status still uses a bounded poll. Keep the normal cadence for
    // all connected sessions, calibration, lifecycle operations and UI timers.
    if !s.demo && s.st.connected_peer.is_none() && s.st.connected_peers.is_empty()
        && !s.core.service_busy && s.pending_start.is_none() && s.toast.is_none()
        && s.settings_dirty_since.is_none() && s.flick_calibration.is_none()
        && s.measure_press.is_none() && s.steam_restart_armed_at.is_none() {
        500
    } else {
        100
    }
}

fn setup_gui(s: &mut Gui, waker: rune::Waker) {
    s.core.tx.setup(waker);
}

fn on_visibility(s: &mut Gui, visible: bool, _tx: &mut Tx) {
    let became_visible = visible && !s.window_visible;
    s.window_visible = visible;
    if became_visible {
        s.sync_page_live_state();
    }
}

fn poll(s: &mut Gui, t: f64, tx: &mut Tx) -> bool {
    let visible = tx.window_visible();
    let became_visible = visible && !s.window_visible;
    s.window_visible = visible;
    if became_visible {
        s.sync_page_live_state();
    }
    let dirty = s.tick(t) || became_visible;
    tx.wake_after(Duration::from_millis(poll_interval_ms(s)));
    dirty
}

fn on_key(s: &mut Gui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.pad_active {
        return pages::desktop::on_key(s, ev);
    }
    if s.confirm.is_some() || s.finder.open || s.open.is_some() || ev.mods.shift || ev.mods.alt {
        return false;
    }
    if s.page == Page::Logs && ev.is_command('f') {
        tx.focus("log-filter", true);
        return true;
    }
    if ev.is_command('k') {
        search::open(s);
        return true;
    }
    page_shortcut(s, ev, tx)
}

fn page_shortcut(s: &mut Gui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let rune::Key::Command(n @ '1'..='8') = ev.key else {
        return false;
    };
    if ev.mods.shift || ev.mods.alt {
        return false;
    }
    // Keep the other shortcuts stable when DP-VR is hidden.
    let page = Page::ALL[n as usize - '1' as usize];
    if !s.page_visible(page) {
        return false;
    }
    s.finder = Default::default();
    navigate(s, page, tx);
    true
}

fn on_quit(s: &mut Gui, _: &mut Tx) {
    s.shutdown();
}

fn init() -> Gui {
    // Headless tools and the demo must never start the server.
    let demo = rune::is_headless() || std::env::args().any(|a| a == "--snap" || a == "--demo");
    let mut gui = Gui::new(demo);
    if demo {
        demo::fill(&mut gui);
    } else {
        if let Some(saved) = settings::Settings::load() {
            saved.apply(&mut gui);
        }
        gui.saved_settings = Some(settings::Settings::capture(&gui));
        gui.apply_hand_gestures();
        gui.poll_steamvr();
        gui.start_service();
    }
    gui
}

/// Copies `pico_connect_linux::vr` tracing events into the SteamVR page's "PICO VR" log.
struct VrLogLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for VrLogLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let m = event.metadata();
        // The session module also handles desktop streaming; keep its warnings and the lines
        // about VR (stream start/stop, eye-channel binding, DP-VR config).
        let session = m.target() == "pico_connect_linux::session";
        if !m.target().starts_with("pico_connect_linux::vr") && !session {
            return;
        }
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                use std::fmt::Write;
                if f.name() == "message" {
                    let _ = write!(self.0, "{v:?} ");
                } else {
                    let _ = write!(self.0, "{}={v:?} ", f.name());
                }
            }
        }
        let mut fields = Fields(format!("{} {}: ", m.level(), m.target()));
        event.record(&mut fields);
        if session
            && *m.level() > tracing::Level::WARN
            && !["VR", "eye", "dpvr", "dp_mode"]
                .iter()
                .any(|k| fields.0.contains(k))
        {
            return;
        }
        pico_connect_linux::vr::steamvr_logs::record_pico_vr_log(&fields.0);
    }
}

fn main() {
    pico_connect_linux::desktop::gst_pipeline::run_if_requested();
    use tracing_subscriber::prelude::*;
    pico_connect_linux::vr::steamvr_logs::enable_gui_capture();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("pico_connect_linux=info")),
        )
        .with(tracing_subscriber::fmt::layer())
        .with(VrLogLayer)
        .init();
    rune::set_app_id("pico-connect-gui");
    let spec = AppSpec {
        min_size: Some((900.0, 600.0)),
        scenes: demo::SCENES,
        setup: Some(setup_gui),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("PICO Connect", (1120.0, 760.0), init, view)
    };
    tray::run(
        rune::App::new(spec)
            .on_visibility(on_visibility)
            .on_quit(on_quit),
    );
}

