//! GUI state: configuration being edited, live runtime snapshots and transient UI state.

use pico_connect_linux::headset::Features;
use std::sync::mpsc;
use std::sync::{Arc, RwLock};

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
        let lang = std::env::var("LANG").unwrap_or_default().to_lowercase();
        if lang.starts_with("zh") {
            Lang::Zh
        } else {
            Lang::En
        }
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
    Logs,
}

impl Page {
    /// Whether this page applies to the connected headset: only headsets with a DisplayPort
    /// input on the 20 protocol (PICO Space Pro) have DP-VR.
    pub fn applies_to(self, f: Features) -> bool {
        self != Page::DpVr || f.dpvr
    }

    pub const ALL: [Page; 7] = [
        Page::Overview,
        Page::Stream,
        Page::DpVr,
        Page::Desktop,
        Page::Tracking,
        Page::SteamVr,
        Page::Logs,
    ];

    pub fn label(self, lang: Lang) -> &'static str {
        let (zh, en) = match self {
            Page::Overview => ("概览", "Overview"),
            Page::Stream => ("串流", "Streaming"),
            Page::DpVr => ("DP-VR", "DP-VR"),
            Page::Desktop => ("桌面与键鼠", "Desktop & Input"),
            Page::Tracking => ("面部与眼动", "Face & Eyes"),
            Page::SteamVr => ("SteamVR", "SteamVR"),
            Page::Logs => ("日志", "Logs"),
        };
        if lang == Lang::Zh { zh } else { en }
    }
}

/// Results from background work, drained on the UI thread every frame.
pub enum Event {
    SteamVr(SteamVrStatus),
    SteamVrLogs(Vec<pico_connect_linux::vr::steamvr_logs::SteamVrLogSource>),
    Displays(Vec<DisplayInfo>),
    Toast(String, bool),
    /// A SteamVR / Steam restart finished: message, success.
    SteamRestarted(String, bool),
    HdrSupport(HdrSupport),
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
    pub tx: mpsc::Sender<Event>,
    pub rx: mpsc::Receiver<Event>,
}

pub struct Gui {
    pub core: Core,
    /// Headless snapshot or demo scene: the view shows fixed data and no service runs.
    pub demo: bool,
    pub tray: Option<rune::Tray>,
    pub lang: Lang,
    pub page: Page,
    /// Key of the open dropdown, if any.
    pub open: Option<&'static str>,
    pub now: f64,
    pub toast: Option<Toast>,

    pub cfg: ServerConfig,
    pub bind_port: u16,
    pub enable_usb: bool,
    pub host_name: TextEdit,
    pub osc_target: TextEdit,
    pub port_field: NumberFieldState,
    pub vr_w_field: NumberFieldState,
    pub vr_h_field: NumberFieldState,

    pub displays_edit: Vec<DisplayInfo>,
    pub displays_rev: u64,
    pub origin_fields: Vec<(NumberFieldState, NumberFieldState)>,

    /// Whether the running server has an edge-crossing barrier armed.
    pub edge_armed: bool,
    pub pad_active: bool,
    pub pad_last: (f32, f32),

    pub st: RuntimeState,
    pub vr: VrTrackingState,
    pub captured: u64,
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
    /// Whether the HDR desktop can work here; `None` until the first check finished.
    pub hdr_support: Option<HdrSupport>,
    pub hdr_inflight: bool,
    pub last_hdr_poll: f64,

    /// Settings as last written to disk, and when the current ones started to differ.
    pub saved_settings: Option<crate::settings::Settings>,
    pub settings_dirty_since: Option<f64>,
}

impl Gui {
    /// What the connected headset can use; everything while none is connected, so settings
    /// for other headsets stay reachable.
    pub fn features(&self) -> Features {
        self.st
            .connected_peer
            .as_ref()
            .map_or(Features::ALL, |p| Features::of(p.hmd_model, p.protocol))
    }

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
        let mut gui = Gui {
            core: Core {
                rt,
                hub,
                status,
                handle: None,
                tx,
                rx,
            },
            demo,
            tray: None,
            lang: Lang::detect(),
            page: Page::Overview,
            open: None,
            now: 0.0,
            toast: None,
            host_name: TextEdit::new(cfg.device_name.clone()),
            osc_target: TextEdit::new(cfg.osc_target.to_string()),
            port_field: NumberFieldState::new(Some(DEFAULT_PORT as f64)),
            vr_w_field: NumberFieldState::new(Some(cfg.vr_width as f64)),
            vr_h_field: NumberFieldState::new(Some(cfg.vr_height as f64)),
            cfg,
            bind_port: DEFAULT_PORT,
            enable_usb: true,
            displays_edit: Vec::new(),
            displays_rev: 0,
            origin_fields: Vec::new(),
            edge_armed: false,
            pad_active: false,
            pad_last: (0.0, 0.0),
            st,
            vr: VrTrackingState::default(),
            captured: 0,
            steamvr: SteamVrStatus::default(),
            steamvr_logs: Vec::new(),
            steamvr_log_source: 0,
            steamvr_inflight: false,
            steamvr_repoll: false,
            steam_restarting: false,
            steam_restart_armed_at: None,
            last_steamvr_poll: -10.0,
            hdr_support: None,
            hdr_inflight: false,
            last_hdr_poll: -10.0,
            saved_settings: None,
            settings_dirty_since: None,
        };
        gui.set_displays(gui.st.displays.clone(), gui.st.displays_revision);
        gui
    }

    pub fn t<'a>(&self, zh: &'a str, en: &'a str) -> &'a str {
        if self.lang == Lang::Zh { zh } else { en }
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
        self.displays_edit = displays;
        self.displays_rev = rev;
    }

    pub fn sync_vr_fields(&mut self) {
        self.vr_w_field.set_value(Some(self.cfg.vr_width as f64));
        self.vr_h_field.set_value(Some(self.cfg.vr_height as f64));
    }

    /// Refresh every text and number field from `cfg` (after loading settings).
    pub fn sync_fields(&mut self) {
        self.sync_vr_fields();
        self.host_name = TextEdit::new(self.cfg.device_name.clone());
        self.osc_target = TextEdit::new(self.cfg.osc_target.to_string());
        self.port_field.set_value(Some(self.bind_port as f64));
    }
}
