//! Fixed sample data for headless snapshots (`--snap`) and `--demo`; never used with a live server.

use pico_connect_linux::discovery::DiscoveredPeer;
use pico_connect_linux::proto::ps_rpc::pico_connect::{DisplayInfo, Resolution};
use pico_connect_linux::runtime::ConnectedPeerInfo;

use crate::state::{Gui, Page};

type Scene = (&'static str, fn(&mut Gui));

fn p4u(s: &mut Gui) {
    s.page = Page::Desktop;
    if let Some(peer) = &mut s.st.connected_peer {
        peer.hmd_name = "PICO 4 Ultra".into();
        peer.protocol_version = "10.6.6".into();
        peer.hmd_model = pico_connect_linux::headset::HeadsetModel::Pico4Ultra;
    }
    s.vr.eye.active = false;
    s.vr.face.active = false;
    s.cfg.desktop_input_tuning = Some(Default::default());
    s.service_settings = Some(crate::settings::Settings::capture(s));
}

pub const SCENES: &[Scene] = &[
    ("overview", |s| {
        s.page = Page::Overview;
        s.vr.hmd.active = true;
        s.vr.left_controller_pose.active = true;
        s.vr.left_controller_pose.orientation = [-0.08, 0.24, 0.12, 0.96];
        s.vr.right_controller_pose.active = true;
        s.vr.right_controller_pose.orientation = [-0.08, -0.24, -0.12, 0.96];
        s.vr.left_controller.active = true;
        s.vr.right_controller.active = true;
        s.vr.left_controller.battery_active = Some(true);
        s.vr.right_controller.battery_active = Some(true);
    }),
    ("overview-input", |s| {
        s.page = Page::Overview;
        s.vr.left_controller.active = true;
        s.vr.right_controller.active = true;
        s.vr.left_controller.battery_active = Some(true);
        s.vr.right_controller.battery_active = Some(true);
        s.vr.right_controller.state_bitmask = pico_connect_linux::desktop::input::CONTROLLER_BUTTON_MASKS[0];
    }),
    ("waiting", |s| {
        s.st.connected_peer = None;
        s.page = Page::Overview;
    }),
    ("stopped", |s| {
        s.st.connected_peer = None;
        s.st.running = false;
        s.service_settings = None;
        s.page = Page::Overview;
    }),
    ("stream", |s| s.page = Page::Stream),
    ("stream-qsv", |s| {
        s.page = Page::Stream;
        s.stream_tab = crate::pages::stream::StreamTab::Shared;
        s.cfg.encoder_backend = pico_connect_linux::media::encoder::EncoderBackend::Qsv;
        s.cfg.app_version_name = Some("10.6.7".into());
    }),
    ("stream-benchmark", |s| {
        use pico_connect_linux::media::{encoder::EncoderBackend, encoder_probe::{DeviceChoices, EncoderChoice, Format}};
        s.page = Page::Stream;
        s.stream_tab = crate::pages::stream::StreamTab::Shared;
        s.open = Some("encoder-benchmark");
        s.encoder_picker.devices = Some(vec![DeviceChoices {
            desktop_vulkan: None,
            id: Some("intel".into()),
            label: "Intel UHD Graphics · renderD128".into(),
            encoders: [EncoderBackend::Qsv, EncoderBackend::Vaapi].into_iter()
                .map(|backend| EncoderChoice { backend, formats: Format::ALL[..3].to_vec() }).collect(),
        }]);
    }),
    ("p4u", p4u),
    ("p4u-custom", |s| {
        p4u(s);
        s.controller_yaw = [-std::f32::consts::FRAC_PI_2, std::f32::consts::PI];
        s.cfg.desktop_input_tuning.as_mut().unwrap().shared.stick_points =
            vec![[0.22, 0.08], [0.43, 0.33], [0.7, 0.52], [0.86, 0.84]];
        s.service_settings = Some(crate::settings::Settings::capture(s));
    }),
    ("p4u-binding", |s| {
        p4u(s);
        s.open = Some("map-r-a");
        s.binding_draft = vec![29, 42, 30, 272];
    }),
    ("p4u-input", |s| {
        use pico_connect_linux::desktop::input::CONTROLLER_BUTTON_MASKS as MASKS;
        p4u(s);
        s.vr.left_controller.active = true;
        s.vr.left_controller.state_bitmask = MASKS[1] | MASKS[3];
        s.vr.left_controller.joystick_x = -0.94;
        s.vr.left_controller.joystick_y = 0.33;
        s.vr.right_controller.active = true;
        s.vr.right_controller.state_bitmask = MASKS[0] | MASKS[4];
    }),
    ("dpvr", |s| {
        s.cfg.dpvr_mode = true;
        s.cfg.dpvr_clarity_mode = 3;
        s.page = Page::DpVr;
    }),
    ("desktop", |s| s.page = Page::Desktop),
    ("tracking", |s| s.page = Page::Tracking),
    ("steamvr", |s| s.page = Page::SteamVr),
    ("tuning", |s| s.page = Page::Tuning),
    ("logs", |s| s.page = Page::Logs),
    ("toast", |s| s.toast(s.t("显示器列表已刷新", "Display list refreshed").to_owned(), true)),
    ("select", |s| {
        s.page = Page::Tracking;
        s.open = Some("face-mode");
    }),
];

pub fn fill(s: &mut Gui) {
    let st = &mut s.st;
    st.running = true;
    st.listening_port = 56137;
    st.connected_peer = Some(ConnectedPeerInfo {
        session_id: 1,
        hmd_name: "swan".into(),
        protocol_version: "20.6.7.8".into(),
        hmd_model: pico_connect_linux::headset::HeadsetModel::PicoSpacePro,
        protocol: pico_connect_linux::headset::PeerProtocol::Modern,
        mod_clipboard: false,
        mod_pch: false,
        hmd_os: "Android".into(),
        peer_addr: "192.168.1.42:54321".into(),
        is_usb: false,
        lan_link: None,
        desktop_streaming: false,
        vr_streaming: true,
    });
    st.discovered_peers = vec![DiscoveredPeer {
        service_id: "pico_7f3a21".into(),
        addr: "192.168.1.42:54321".parse().unwrap(),
        method: "mDNS",
    }];
    st.steamvr_driver_connected = true;
    st.pch_portal_status = String::new();
    let disp = |id: &str, name: &str, x: f32, w: i32, h: i32, refresh_rate_khz| DisplayInfo {
        display_id: id.into(),
        refresh_rate_khz,
        display_name: name.into(),
        origin_x: x,
        origin_y: 0.0,
        connected: true,
        current_resolution: Some(Resolution {
            width: w as _,
            height: h as _,
            ..Default::default()
        }),
        ..Default::default()
    };
    st.displays = vec![
        disp("DP-2", "DP-2", 0.0, 2560, 1440, 165_000),
        disp("HDMI-A-1", "HDMI-A-1", 2560.0, 1920, 1080, 59_940),
        disp("virtual-1", "Virtual 1", 4480.0, 1920, 1080, 90_000),
    ];
    st.displays_revision = 1;
    st.logs = std::sync::Arc::new([
        "pico-connect-linux 0.2 listening on TCP 56137",
        "mDNS: advertising _pico-connect._tcp",
        "Discovered peer 192.168.1.42:54321 via mDNS",
        "Session 1 established with PICO Space Pro",
        "SteamVR driver connected over IPC",
        "VR stream started: HEVC 3120x3120@90 300 Mbps",
        "Audio routing: default sink -> PICO Headset",
    ]
    .into_iter()
    .map(String::from)
    .collect());

    let vr = &mut s.vr;
    vr.hmd.position = [0.12, 1.64, -0.08];
    vr.ipd = 0.0635;
    vr.hmd_battery_percent = 86;
    vr.clock_offset_us = 420;
    vr.left_controller.trigger = 0.32;
    vr.left_controller.grip = 0.0;
    vr.left_controller.battery_percent = 70;
    vr.left_controller.joystick_x = -0.18;
    vr.right_controller.trigger = 0.0;
    vr.right_controller.grip = 0.9;
    vr.right_controller.battery_percent = 64;
    vr.face.active = true;
    vr.face.weights = (0..52).map(|i| ((i * 37) % 100) as f32 / 140.0).collect();
    vr.eye.active = true;
    vr.eye.left_openness = 0.92;
    vr.eye.right_openness = 0.88;
    vr.eye.left_gaze_2d = [0.58, 0.44];
    vr.eye.right_gaze_2d = [0.62, 0.46];
    vr.hand_tracking_active = false;

    s.steamvr.vrserver_running = true;
    s.steamvr.driver_installed = true;
    s.steamvr.driver_registered = true;
    s.captured = 18342;
    s.cfg.vr_width = 3120;
    s.cfg.vr_height = 3120;
    s.cfg.vr_bitrate_kbps = 300_000;
    s.sync_vr_fields();
    let (d, r) = (s.st.displays.clone(), s.st.displays_revision);
    s.set_displays(d, r);
    s.service_settings = Some(crate::settings::Settings::capture(s));
}
