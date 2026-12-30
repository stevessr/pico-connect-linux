//! GUI state: configuration being edited, live runtime snapshots and transient UI state.

use std::sync::mpsc;
use std::sync::{Arc, RwLock};

use pico_connect_linux::media::audio::{DeviceAction, DeviceStatus};
use rune::TextEdit;
use rune_kit::NumberFieldState;

use pico_connect_linux::proto::ps_rpc::pico_connect::DisplayInfo;
use pico_connect_linux::runtime::{RuntimeHandle, RuntimeState};
use pico_connect_linux::session::ServerConfig;
use pico_connect_linux::vr::session::{VrTrackingHub, VrTrackingState};
use pico_connect_linux::vr::steamvr_install::SteamVrStatus;

pub const DEFAULT_PORT: u16 = 56137;
pub const TOAST_SECS: f64 = 4.0;
pub const STEAMVR_POLL_SECS: f64 = 2.0;
/// How often the Streaming page re-checks whether the HDR desktop can work (helper granted,
/// monitors in HDR mode).
pub const HDR_POLL_SECS: f64 = 5.0;

/// What `kms_hdr::check_support` found.
pub type HdrSupport = Result<
    Vec<pico_connect_linux::desktop::kms_hdr::HdrOutput>,
    pico_connect_linux::desktop::kms_hdr::HdrBlocked,
>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Zh,
    En,
}

impl Lang {
    pub fn detect() -> Self {
        Self::from_env(|key| std::env::var(key).ok())
    }

    pub fn from_env<F>(get_var: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Some(val) = get_var(key) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return if trimmed.to_ascii_lowercase().starts_with("zh") {
                        Lang::Zh
                    } else {
                        Lang::En
                    };
                }
            }
        }
        Lang::En
    }

    pub fn to_locale(self) -> pico_connect_linux::i18n::Locale {
        match self {
            Lang::Zh => pico_connect_linux::i18n::Locale::ZhCn,
            Lang::En => pico_connect_linux::i18n::Locale::En,
        }
    }

    pub fn sync_locale(self) {
        pico_connect_linux::i18n::Locale::set_current(self.to_locale());
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Overview,
    Stream,
    DpVr,
    Desktop,
    Tracking,
    SteamVr,
    Tuning,
    Logs,
}

impl Page {
    pub const ALL: [Page; 8] = [
        Page::Overview,
        Page::Stream,
        Page::DpVr,
        Page::Desktop,
        Page::Tracking,
        Page::SteamVr,
        Page::Tuning,
        Page::Logs,
    ];

    pub fn label(self, lang: Lang) -> &'static str {
        let (zh, en) = match self {
            Page::Overview => ("概览", "Overview"),
            Page::Stream => ("串流", "Streaming"),
            Page::DpVr => ("DP-VR", "DP-VR"),
            Page::Desktop => ("桌面与键鼠", "Desktop & Input"),
            Page::Tracking => ("追踪", "Tracking"),
            Page::SteamVr => ("SteamVR", "SteamVR"),
            Page::Tuning => ("调优", "Tuning"),
            Page::Logs => ("日志", "Logs"),
        };
        if lang == Lang::Zh { zh } else { en }
    }
}

/// Results from background work, drained on the UI thread every frame.
pub enum Event {
    Service(crate::actions::Completion),
    AudioDevices(anyhow::Result<DeviceStatus>),
    EncoderSpeed(Option<pico_connect_linux::desktop::benchmark::Report>),
    Encoders(Vec<pico_connect_linux::media::encoder_probe::DeviceChoices>),
    SteamVr(SteamVrStatus),
    SteamVrLogs(Vec<pico_connect_linux::vr::steamvr_logs::SteamVrLogSource>),
    Displays(Vec<DisplayInfo>),
    NiriVirtuals(Vec<(String, Option<(u32, u32, i32, i32, i32)>)>),
    Toast(String, bool),
    /// A SteamVR / Steam restart finished: message, success.
    SteamRestarted(String, bool),
    HdrSupport(HdrSupport),
}

/// Worker completions wake Rune's poll immediately; the periodic snapshot
/// tick is still needed for service status/poses updated outside this queue.
#[derive(Clone)]
pub struct EventSender {
    tx: mpsc::Sender<Event>,
    waker: Arc<RwLock<Option<rune::Waker>>>,
}

impl EventSender {
    fn new(tx: mpsc::Sender<Event>) -> Self {
        Self { tx, waker: Arc::new(RwLock::new(None)) }
    }

    pub fn setup(&self, waker: rune::Waker) {
        if let Ok(mut slot) = self.waker.write() { *slot = Some(waker.clone()); }
        // A service completion may have been queued before AppSpec::setup.
        waker();
    }

    pub fn send(&self, event: Event) -> Result<(), mpsc::SendError<Event>> {
        self.tx.send(event)?;
        let wake = self.waker.read().ok().and_then(|slot| slot.clone());
        if let Some(wake) = wake { wake(); }
        Ok(())
    }
}

pub struct Toast {
    pub msg: String,
    pub ok: bool,
    pub at: f64,
}

/// Owns the tokio runtime and the server instance the GUI controls.
pub struct Core {
    pub rt: tokio::runtime::Runtime,
    pub hub: Arc<VrTrackingHub>,
    pub status: Arc<RwLock<RuntimeState>>,
    pub handle: Option<RuntimeHandle>,
    pub service_busy: bool,
    pub generation: u64,
    pub tx: EventSender,
    pub rx: mpsc::Receiver<Event>,
}

pub struct Gui {
    pub core: Core,
    /// Headless snapshot or demo scene: the view shows fixed data and no service runs.
    pub demo: bool,
    pub tray: Option<rune::Tray>,
    /// False while closed to the tray or hidden/occluded; `poll()` skips snapshot work then.
    pub window_visible: bool,
    pub lang: Lang,
    pub page: Page,
    pub stream_tab: crate::pages::stream::StreamTab,
    /// Disambiguates short sections that all clamp to the end of a page.
    pub last_jump: Option<&'static str>,
    pub finder: crate::search::Finder,
    pub logs: crate::pages::logs::LogView,
    pub confirm: Option<crate::feedback::Action>,
    pub stick_side: usize,
    pub measure_press: Option<(std::time::Instant, Option<rune::Key>)>,
    pub flick_calibration: Option<pico_connect_linux::desktop::input::FlickCalibration>,
    pub service_settings: Option<crate::settings::Settings>,
    pub pending_start: Option<u64>,

    pub binding_draft: Vec<u16>,
    pub controller_yaw: [f32; 2],
    /// Key of the open dropdown or binding picker.
    pub open: Option<&'static str>,
    pub bitrate_submenu: Option<u32>,
    /// Specific dynamic dropdown key when `open == Some("display-encoder")`.
    pub open_display: Option<String>,
    pub now: f64,
    pub toast: Option<Toast>,

    pub cfg: ServerConfig,
    pub encoder_picker: crate::pages::encoder_picker::Picker,
    pub bind_port: u16,
    pub enable_usb: bool,
    pub host_name: TextEdit,
    pub osc_target: TextEdit,
    pub port_field: NumberFieldState,
    pub vr_w_field: NumberFieldState,
    pub vr_h_field: NumberFieldState,
    pub bitrate_edit: Option<crate::pages::stream::Bitrate>,
    pub desktop_bitrate_field: NumberFieldState,
    pub wifi_vr_bitrate_field: NumberFieldState,

    pub displays_edit: Vec<DisplayInfo>,
    pub niri_virtuals: Vec<(String, Option<(u32, u32, i32, i32, i32)>)>,
    pub niri_virtuals_inflight: bool,
    pub last_niri_virtuals_poll: f64,
    pub resize_target: Option<String>,
    pub virtual_options_open: bool,
    pub virtual_width: u32,
    pub virtual_height: u32,
    pub virtual_fps: u32,
    pub displays_rev: u64,
    pub origin_fields: Vec<(NumberFieldState, NumberFieldState)>,

    /// Whether the running server has an edge-crossing barrier armed.
    pub edge_armed: bool,
    pub pad_active: bool,
    pub pad_last: (f32, f32),

    pub st: RuntimeState,
    pub st_rev: u64,
    pub vr: VrTrackingState,
    pub vr_rev: u64,
    pub vr_checked_at: f64,
    pub encoder_gpus: Vec<pico_connect_linux::media::gpu::EncoderGpu>,
    pub display_gpus: std::collections::HashMap<String, Option<pico_connect_linux::media::gpu::EncoderGpu>>,
    pub captured: u64,
    pub captured_checked_at: f64,
    pub steamvr: SteamVrStatus,
    pub steamvr_logs: Vec<pico_connect_linux::vr::steamvr_logs::SteamVrLogSource>,
    /// Index into `steamvr_logs` of the log shown on the SteamVR page.
    pub steamvr_log_source: usize,
    pub steamvr_inflight: bool,
    /// A refresh was requested while a poll was running: poll again once it finishes.
    pub steamvr_repoll: bool,
    /// A SteamVR or Steam restart is running.
    pub steam_restarting: bool,
    /// When "Restart Steam" was pressed once; a second press within a few seconds confirms.
    pub steam_restart_armed_at: Option<f64>,
    pub last_steamvr_poll: f64,
    pub audio_status: Option<DeviceStatus>,
    pub audio_pending: Option<DeviceAction>,
    pub audio_error: Option<String>,
    pub audio_checked_at: f64,
    /// Whether the HDR desktop can work here; `None` until the first check finished.
    pub hdr_support: Option<HdrSupport>,
    pub hdr_inflight: bool,
    pub last_hdr_poll: f64,

    /// Settings as last written to disk, and when the current ones started to differ.
    pub saved_settings: Option<crate::settings::Settings>,
    pub settings_dirty_since: Option<f64>,
    pub last_settings_check: f64,
}

impl Gui {
    pub fn new(demo: bool) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let hub = {
            // Entering the runtime also starts OSCQuery discovery, even without a server.
            let _g = (!demo).then(|| rt.enter());
            VrTrackingHub::new()
        };
        let (tx, rx) = mpsc::channel();
        let cfg = ServerConfig::default();
        let status = Arc::new(RwLock::new(RuntimeState::default()));
        let st = status.read().map(|g| g.clone()).unwrap_or_default();
        let st_rev = 0;
        let mut gui = Gui {
            core: Core {
                rt,
                hub,
                status,
                handle: None,
                service_busy: false,
                generation: 0,
                tx: EventSender::new(tx),
                rx,
            },
            demo,
            tray: None,
            window_visible: true,
            lang: Lang::detect(),
            page: Page::Overview,
            stream_tab: crate::pages::stream::StreamTab::Vr,
            last_jump: None,
            finder: Default::default(),
            logs: Default::default(),
            confirm: None,
            stick_side: 0,
            measure_press: None,
            flick_calibration: None,
            service_settings: None,
            pending_start: None,
            binding_draft: Vec::new(),
            controller_yaw: [0.0; 2],
            open: None,
            bitrate_submenu: None,
            open_display: None,
            now: 0.0,
            toast: None,
            host_name: TextEdit::new(cfg.device_name.clone()),
            osc_target: TextEdit::new(cfg.osc_target.to_string()),
            port_field: NumberFieldState::new(Some(DEFAULT_PORT as f64)),
            vr_w_field: NumberFieldState::new(Some(cfg.vr_width as f64)),
            vr_h_field: NumberFieldState::new(Some(cfg.vr_height as f64)),
            bitrate_edit: None,
            desktop_bitrate_field: NumberFieldState::new(Some(cfg.desktop_bitrate_kbps as f64 / 1000.0)),
            wifi_vr_bitrate_field: NumberFieldState::new(Some(cfg.wireless_vr_initial_kbps() as f64 / 1000.0)),
            cfg,
            encoder_picker: Default::default(),
            bind_port: DEFAULT_PORT,
            enable_usb: true,
            displays_edit: Vec::new(),
            niri_virtuals: Vec::new(),
            niri_virtuals_inflight: false,
            last_niri_virtuals_poll: -10.0,
            resize_target: None,
            virtual_options_open: false,
            virtual_width: 1920,
            virtual_height: 1080,
            virtual_fps: pico_connect_linux::desktop::virtual_display::DEFAULT_VIRTUAL_DISPLAY_FPS,
            displays_rev: 0,
            origin_fields: Vec::new(),
            edge_armed: false,
            pad_active: false,
            pad_last: (0.0, 0.0),
            st,
            st_rev,
            vr: VrTrackingState::default(),
            vr_rev: 0,
            vr_checked_at: -1.0,
            encoder_gpus: Vec::new(),
            display_gpus: std::collections::HashMap::new(),
            captured: 0,
            captured_checked_at: -1.0,
            steamvr: SteamVrStatus::default(),
            steamvr_logs: Vec::new(),
            steamvr_log_source: 0,
            steamvr_inflight: false,
            audio_status: None,
            audio_pending: None,
            audio_error: None,
            audio_checked_at: -5.0,
            steamvr_repoll: false,
            steam_restarting: false,
            steam_restart_armed_at: None,
            last_steamvr_poll: -10.0,
            hdr_support: None,
            hdr_inflight: false,
            last_hdr_poll: -10.0,
            saved_settings: None,
            settings_dirty_since: None,
            last_settings_check: -1.0,
        };
        if !demo {
            gui.lang.sync_locale();
        }
        gui.set_displays(gui.st.displays.clone(), gui.st.displays_revision);
        gui
    }

    pub fn t<'a>(&self, zh: &'a str, en: &'a str) -> &'a str {
        if self.lang == Lang::Zh { zh } else { en }
    }

    pub fn peer_name(&self) -> Option<&str> {
        self.st.connected_peer.as_ref().map(|p| p.hmd_name.as_str())
    }

    pub fn effective_protocol_version(&self) -> &str {
        let base = self.cfg.reported_app_version(self.peer_name());
        // Mirror ServerConfig::reported_app_version_for_service: explicit overrides, forced modes,
        // and model-pinned 10.6.6 (PICO 4 Ultra) stay authoritative; otherwise follow the peer.
        if self.cfg.app_version_name.is_some()
            || self.cfg.protocol != pico_connect_linux::headset::ProtocolMode::Auto
            || base != pico_connect_linux::session::DEFAULT_APP_VERSION
        {
            return base;
        }
        self.st
            .connected_peer
            .as_ref()
            .map(|p| p.protocol_version.as_str())
            .unwrap_or(base)
    }

    pub fn effective_protocol_profile(&self) -> pico_connect_linux::session::ProtocolProfile {
        pico_connect_linux::session::ProtocolProfile::from_version(self.effective_protocol_version())
    }

    pub fn modern_protocol(&self) -> bool {
        self.effective_protocol_profile().modern()
    }

    pub fn supports_clipboard(&self) -> bool {
        self.modern_protocol()
            || self
                .st
                .connected_peer
                .as_ref()
                .is_some_and(|p| p.mod_clipboard)
    }

    pub fn supports_pch(&self) -> bool {
        self.modern_protocol()
            || self
                .st
                .connected_peer
                .as_ref()
                .is_some_and(|p| p.mod_pch)
    }

    pub fn page_visible(&self, page: Page) -> bool {
        page != Page::DpVr || self.modern_protocol()
    }

    pub fn visible_pages(&self) -> impl Iterator<Item = Page> + '_ {
        Page::ALL.into_iter().filter(|&page| self.page_visible(page))
    }

    pub fn sync_page_live_state(&mut self) {
        if self.demo || !self.window_visible {
            return;
        }
        match self.page {
            Page::SteamVr => {
                self.captured = self
                    .core
                    .hub
                    .steamvr_frames_captured
                    .load(std::sync::atomic::Ordering::Relaxed);
                self.captured_checked_at = self.now;
            }
            Page::Overview | Page::Tracking | Page::Desktop => {
                self.vr = self.core.hub.snapshot();
                self.vr_rev = self.core.hub.revision();
                self.vr_checked_at = self.now;
            }
            _ => {}
        }
    }

    pub fn set_page(&mut self, page: Page) {
        let changed = self.page != page;
        if changed {
            self.measure_press = None;
        }
        self.page = page;
        self.last_jump = None;
        self.open = None;
        if changed {
            self.sync_page_live_state();
        }
    }

    pub fn ensure_visible_page(&mut self) {
        if !self.page_visible(self.page) {
            self.set_page(Page::Stream);
        }
    }

    pub fn select_protocol_version(&mut self, id: &str) {
        use pico_connect_linux::headset::ProtocolMode;
        match id {
            "auto" => {
                self.cfg.app_version_name = None;
                self.cfg.protocol = ProtocolMode::Auto;
            }
            "10.6.6" | "10.6.7" => {
                self.cfg.app_version_name = Some(id.to_owned());
                self.cfg.protocol = ProtocolMode::Connect10;
            }
            "20.6.7.8" => {
                self.cfg.app_version_name = Some(id.to_owned());
                self.cfg.protocol = ProtocolMode::Modern;
            }
            _ => return,
        }
        self.ensure_visible_page();
        self.sync_fields();
        let msg = self.t("协议版本已选择，应用并重启服务后生效", "Protocol selected; apply and restart the service").to_owned();
        self.toast(msg, true);
    }

    pub fn running(&self) -> bool {
        self.core.handle.is_some() || (self.demo && self.st.running)
    }

    pub fn toast(&mut self, msg: impl Into<String>, ok: bool) {
        self.toast = Some(Toast {
            msg: msg.into(),
            ok,
            at: self.now,
        });
    }

    /// Replace the editable display list (and the origin fields that edit it).
    pub fn set_displays(&mut self, displays: Vec<DisplayInfo>, rev: u64) {
        self.origin_fields = displays
            .iter()
            .map(|d| {
                (
                    NumberFieldState::new(Some(d.origin_x as f64)),
                    NumberFieldState::new(Some(d.origin_y as f64)),
                )
            })
            .collect();
        self.encoder_gpus = pico_connect_linux::media::gpu::encoder_gpus();
        self.display_gpus = displays
            .iter()
            .filter(|d| {
                d.display_type
                    == pico_connect_linux::proto::ps_rpc::pico_connect::DisplayType::KDisplayTypePhysical
                        as i32
            })
            .map(|d| {
                let name = d.display_name.clone();
                let gpu = pico_connect_linux::media::gpu::display_gpu(&name);
                (name, gpu)
            })
            .collect();
        self.displays_edit = displays;
        self.displays_rev = rev;
    }

    pub fn sync_vr_fields(&mut self) {
        self.vr_w_field.set_value(Some(self.cfg.vr_width as f64));
        self.vr_h_field.set_value(Some(self.cfg.vr_height as f64));
    }

    pub fn sync_bitrate_fields(&mut self) {
        self.desktop_bitrate_field.set_value(Some(self.cfg.desktop_bitrate_kbps as f64 / 1000.0));
        self.wifi_vr_bitrate_field.set_value(Some(self.cfg.wireless_vr_initial_kbps() as f64 / 1000.0));
    }

    /// Refresh every text and number field from `cfg` (after loading settings).
    pub fn sync_fields(&mut self) {
        self.sync_vr_fields();
        self.sync_bitrate_fields();
        self.host_name = TextEdit::new(self.cfg.device_name.clone());
        self.osc_target = TextEdit::new(self.cfg.osc_target.to_string());
        self.port_field.set_value(Some(self.bind_port as f64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn lang_from_env_respects_posix_precedence() {
        let env = HashMap::from([
            ("LC_ALL", "C"),
            ("LC_MESSAGES", "zh_CN.UTF-8"),
            ("LANG", "zh_CN.UTF-8"),
        ]);
        assert_eq!(
            Lang::from_env(|k| env.get(k).map(|v| (*v).to_string())),
            Lang::En
        );

        let env = HashMap::from([
            ("LC_ALL", ""),
            ("LC_MESSAGES", "zh_CN.UTF-8"),
            ("LANG", "en_US.UTF-8"),
        ]);
        assert_eq!(
            Lang::from_env(|k| env.get(k).map(|v| (*v).to_string())),
            Lang::Zh
        );

        let env = HashMap::from([("LANG", "zh_TW.UTF-8")]);
        assert_eq!(
            Lang::from_env(|k| env.get(k).map(|v| (*v).to_string())),
            Lang::Zh
        );
    }
}

#[cfg(test)]
mod event_wake_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn event_sender_wakes_worker_completions_and_already_queued_results() {
        let (raw_tx, rx) = mpsc::channel();
        let tx = EventSender::new(raw_tx);
        let worker = tx.clone();
        assert!(worker.send(Event::Toast("early".into(), true)).is_ok());
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        tx.setup(Arc::new(move || { c.fetch_add(1, Ordering::Relaxed); }));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(matches!(rx.try_recv(), Ok(Event::Toast(s, true)) if s == "early"));
        std::thread::spawn(move || assert!(worker.send(Event::Toast("worker".into(), true)).is_ok())).join().unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(matches!(rx.try_recv(), Ok(Event::Toast(s, true)) if s == "worker"));
        drop(rx);
        assert!(tx.send(Event::Toast("closed".into(), false)).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }
}
