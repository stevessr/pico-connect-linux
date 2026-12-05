//! PICO Connect Linux Control Panel GUI (`pico-connect-gui`).
//!
//! Bilingual (Chinese / English) `eframe` + `egui` control panel styled after `flydigi-gui`.
//! All runtime & tracing logs are strictly in English; UI language can be toggled live in the sidebar.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Frame, Layout,
    Margin, Pos2, ProgressBar, RichText, ScrollArea, Sense, Stroke, Vec2,
};
use tokio::runtime::Runtime;
use uuid::Uuid;

use pico_connect_linux::desktop::display::apply_os_display_layout;
use pico_connect_linux::desktop::pch_portal::{PchEdge, PchPortalHandle};
use pico_connect_linux::media::encoder::{CaptureSource, EncoderBackend};
use pico_connect_linux::proto::ps_rpc::package_config::PackageType;
use pico_connect_linux::proto::ps_rpc::pico_connect::{
    DisplayInfo, InputDeviceEvent, InputDeviceType,
};
use pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType;
use pico_connect_linux::proto::ps_rpc::{SideType, Vector};
use pico_connect_linux::runtime::{
    RuntimeHandle, RuntimeState, TrackingControlCmd, start_server_runtime,
};
use pico_connect_linux::session::ServerConfig;
use pico_connect_linux::vr::face_tracking::{
    FaceTrackingMode, PICO_BLENDSHAPE_NAMES, VrcftOutputMode,
};
use pico_connect_linux::vr::session::{VrFrameSource, VrTrackingHub};
use pico_connect_linux::vr::steamvr_install::{
    SteamVrStatus, inspect_steamvr_status, install_and_register_steamvr, launch_steamvr,
    unregister_steamvr, write_driver_full_config,
};

const BG_APP: Color32 = Color32::from_rgb(17, 20, 27);
const BG_SIDEBAR: Color32 = Color32::from_rgb(22, 26, 35);
const BG_CARD: Color32 = Color32::from_rgb(27, 32, 43);
const BORDER_CARD: Color32 = Color32::from_rgb(45, 53, 70);
const ACCENT: Color32 = Color32::from_rgb(45, 212, 191);
const ACCENT_BLUE: Color32 = Color32::from_rgb(56, 189, 248);
const STATUS_OK: Color32 = Color32::from_rgb(34, 197, 94);
const STATUS_WARN: Color32 = Color32::from_rgb(245, 158, 11);
const STATUS_ERR: Color32 = Color32::from_rgb(239, 68, 68);
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Zh,
    En,
}

impl Lang {
    fn detect_default() -> Self {
        let lang = std::env::var("LANG").unwrap_or_default().to_lowercase();
        if lang.starts_with("zh") {
            Self::Zh
        } else {
            Self::En
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Device,
    Streaming,
    PchLayout,
    FaceEye,
    SteamVr,
}

enum GuiAsyncEvent {
    SteamVrStatus(SteamVrStatus),
    Displays(Vec<DisplayInfo>),
    Toast(String, bool),
}

struct PicoGuiApp {
    rt: Runtime,
    lang: Lang,
    cfg: ServerConfig,
    bind_port: u16,
    enable_usb: bool,
    osc_target_input: String,
    manual_ip_input: String,
    displays_edit: Vec<DisplayInfo>,
    displays_rev: u64,
    pch_edge: PchEdge,
    pch_portal: Option<PchPortalHandle>,
    pch_pad_active: bool,
    pch_last_pos: Option<Pos2>,

    vr_hub: Arc<VrTrackingHub>,
    status: Arc<RwLock<RuntimeState>>,
    handle: Option<RuntimeHandle>,

    tab: NavTab,
    steamvr_status: SteamVrStatus,
    steamvr_poll_inflight: bool,
    last_steamvr_poll: Instant,
    ui_tx: std_mpsc::Sender<GuiAsyncEvent>,
    ui_rx: std_mpsc::Receiver<GuiAsyncEvent>,
    toast_msg: Option<(String, bool, Instant)>,
}

impl PicoGuiApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_cjk_fonts(&cc.egui_ctx);
        apply_dark_theme(&cc.egui_ctx);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("create tokio runtime");

        let cfg = ServerConfig::default();
        let osc_target_input = cfg.osc_target.to_string();
        let vr_hub = {
            let _guard = rt.enter();
            VrTrackingHub::new()
        };
        let status = Arc::new(RwLock::new(RuntimeState::default()));
        let (displays_edit, displays_rev) = {
            let st = status.read().unwrap();
            (st.displays.clone(), st.displays_revision)
        };
        let (ui_tx, ui_rx) = std_mpsc::channel();

        let mut app = Self {
            rt,
            lang: Lang::detect_default(),
            cfg,
            bind_port: 56137,
            enable_usb: true,
            osc_target_input,
            manual_ip_input: "192.168.1.100:54321".to_string(),
            displays_edit,
            displays_rev,
            pch_edge: PchEdge::All,
            pch_portal: None,
            pch_pad_active: false,
            pch_last_pos: None,
            vr_hub,
            status,
            handle: None,
            tab: NavTab::Device,
            steamvr_status: SteamVrStatus::default(),
            steamvr_poll_inflight: false,
            last_steamvr_poll: Instant::now() - Duration::from_secs(10),
            ui_tx,
            ui_rx,
            toast_msg: None,
        };
        app.poll_steamvr_status_async();
        app.start_service();
        app
    }

    fn poll_steamvr_status_async(&mut self) {
        if self.steamvr_poll_inflight {
            return;
        }
        self.steamvr_poll_inflight = true;
        self.last_steamvr_poll = Instant::now();
        let tx = self.ui_tx.clone();
        self.rt.spawn_blocking(move || {
            let st = inspect_steamvr_status();
            let _ = tx.send(GuiAsyncEvent::SteamVrStatus(st));
        });
    }

    #[inline]
    fn t(&self, zh: &'static str, en: &'static str) -> &'static str {
        match self.lang {
            Lang::Zh => zh,
            Lang::En => en,
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>, ok: bool) {
        self.toast_msg = Some((msg.into(), ok, Instant::now()));
    }

    fn start_service(&mut self) {
        if self.handle.is_some() {
            return;
        }
        self.cfg.service_id = format!("xre_{}", &Uuid::new_v4().to_string()[..8]);

        let ipc_path = std::env::var("XDG_RUNTIME_DIR")
            .map(|d| PathBuf::from(d).join("pico-connect-vr.sock"))
            .unwrap_or_else(|_| PathBuf::from("/tmp/pico-connect-vr.sock"));

        let cfg = self.cfg.clone();
        let port = self.bind_port;
        let usb = self.enable_usb;
        let hub = Arc::clone(&self.vr_hub);
        let st = Arc::clone(&self.status);

        let res = self.rt.block_on(async move {
            start_server_runtime(cfg, port, usb, Some(ipc_path), true, hub, st).await
        });
        match res {
            Ok(h) => {
                self.handle = Some(h);
                let msg = self.t("PICO Connect Linux 服务已启动", "PICO Connect Linux service started");
                self.set_toast(msg, true);
            }
            Err(e) => {
                let prefix = self.t("启动服务失败", "Failed to start service");
                self.set_toast(format!("{prefix}: {e}"), false);
            }
        }
    }

    fn stop_service(&mut self) {
        if let Some(p) = self.pch_portal.take() {
            p.stop();
        }
        self.pch_pad_active = false;
        self.pch_last_pos = None;
        if let Some(h) = self.handle.take() {
            let _guard = self.rt.enter();
            h.stop();
            let msg = self.t("服务已停止", "Service stopped");
            self.set_toast(msg, true);
        }
    }

    fn restart_service(&mut self) {
        self.stop_service();
        self.start_service();
    }

    fn push_config_live(&self) {
        if let Some(h) = &self.handle {
            h.send_tracking_cmd(TrackingControlCmd::PushConfigJson(
                self.cfg.default_config_json(),
            ));
        }
    }

    fn push_tracking_live(&self) {
        if let Some(h) = &self.handle {
            h.send_tracking_cmd(TrackingControlCmd::SetFaceTracking {
                enable: self.cfg.enable_face_tracking,
                mode: self.cfg.face_tracking_mode,
            });
            h.send_tracking_cmd(TrackingControlCmd::SetEyeTracking {
                enable: self.cfg.enable_eye_tracking,
            });
            h.send_tracking_cmd(TrackingControlCmd::SetHandTracking {
                enable: self.cfg.enable_hand_tracking,
            });
            self.push_config_live();
        }
    }

    fn render_sidebar(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(220.0)
            .frame(
                Frame::new()
                    .fill(BG_SIDEBAR)
                    .inner_margin(Margin::symmetric(14, 16)),
            )
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("PICO Connect")
                                .size(19.0)
                                .strong()
                                .color(ACCENT),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let sw_label = match self.lang {
                                Lang::Zh => "EN",
                                Lang::En => "中文",
                            };
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(sw_label).size(11.0).color(ACCENT_BLUE),
                                    )
                                    .fill(Color32::from_rgb(30, 41, 59))
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .on_hover_text("Switch UI Language / 切换界面语言")
                                .clicked()
                            {
                                self.lang = match self.lang {
                                    Lang::Zh => Lang::En,
                                    Lang::En => Lang::Zh,
                                };
                            }
                        });
                    });
                    ui.label(
                        RichText::new(tr(lang, "Linux 串流控制面板 v0.2", "Linux Control Panel v0.2"))
                            .size(11.5)
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(14.0);

                    let st = self.status.read().unwrap().clone();
                    let (dot_color, label) = if st.connected_peer.is_some() {
                        (STATUS_OK, tr(lang, "头显已连接", "HMD Connected"))
                    } else if st.running {
                        (ACCENT_BLUE, tr(lang, "等待头显发现/连接", "Waiting for HMD"))
                    } else {
                        (STATUS_ERR, tr(lang, "服务未运行", "Service Stopped"))
                    };
                    pill_badge(ui, label, dot_color);
                    ui.add_space(16.0);

                    nav_button(ui, &mut self.tab, NavTab::Device, tr(lang, "设备与连接", "Device & Link"));
                    ui.add_space(4.0);
                    nav_button(ui, &mut self.tab, NavTab::Streaming, tr(lang, "串流与画质设置", "Streaming & Quality"));
                    ui.add_space(4.0);
                    nav_button(ui, &mut self.tab, NavTab::PchLayout, tr(lang, "键鼠联动与多屏", "PCH & Displays"));
                    ui.add_space(4.0);
                    nav_button(ui, &mut self.tab, NavTab::FaceEye, tr(lang, "面捕与眼追", "Face & Eye (VRCFT)"));
                    ui.add_space(4.0);
                    nav_button(ui, &mut self.tab, NavTab::SteamVr, tr(lang, "SteamVR 与日志", "SteamVR & Logs"));
                });

                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    ui.add_space(4.0);
                    let running = self.handle.is_some();
                    let btn_txt = if running {
                        tr(lang, "停止服务", "Stop Service")
                    } else {
                        tr(lang, "启动服务", "Start Service")
                    };
                    let btn_fill = if running {
                        Color32::from_rgb(127, 29, 29)
                    } else {
                        Color32::from_rgb(15, 118, 110)
                    };
                    if ui
                        .add_sized(
                            [ui.available_width(), 34.0],
                            egui::Button::new(RichText::new(btn_txt).strong().color(Color32::WHITE))
                                .fill(btn_fill)
                                .corner_radius(CornerRadius::same(8)),
                        )
                        .clicked()
                    {
                        if running {
                            self.stop_service();
                        } else {
                            self.start_service();
                        }
                    }
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(tr(
                            lang,
                            "免登录 · 局域网/USB 直连",
                            "No Login · Local LAN/USB",
                        ))
                        .size(11.0)
                        .color(TEXT_MUTED),
                    );
                });
            });
    }

    fn render_device_tab(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let st = self.status.read().unwrap().clone();
        let vr = self.vr_hub.snapshot();

        ui.heading(RichText::new(tr(lang, "设备与连接", "Device & Connection")).size(20.0).strong());
        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(tr(lang, "连接状态", "Connection Status")).size(15.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if st.running {
                        pill_badge(
                            ui,
                            &format!("TCP :{} | UDP/mDNS", st.listening_port),
                            STATUS_OK,
                        );
                    } else {
                        pill_badge(ui, tr(lang, "服务已停止", "Stopped"), STATUS_ERR);
                    }
                });
            });
            ui.separator();
            ui.add_space(4.0);

            if let Some(peer) = &st.connected_peer {
                egui::Grid::new("hmd_info_grid")
                    .num_columns(4)
                    .spacing([20.0, 8.0])
                    .show(ui, |ui| {
                        kv(ui, tr(lang, "头显名称", "Headset"), &peer.hmd_name);
                        kv(
                            ui,
                            tr(lang, "连接方式", "Transport"),
                            if peer.is_usb {
                                tr(lang, "USB 数据线", "USB Cable")
                            } else {
                                "Wi-Fi / LAN TCP"
                            },
                        );
                        ui.end_row();
                        kv(ui, tr(lang, "对端地址", "Peer Addr"), &peer.peer_addr);
                        kv(ui, tr(lang, "头显电量", "Battery"), &format!("{}%", vr.hmd_battery_percent));
                        ui.end_row();
                        kv(
                            ui,
                            tr(lang, "时钟偏移", "Clock Offset"),
                            &format!("{:.2} ms", vr.clock_offset_us as f64 / 1000.0),
                        );
                        kv(
                            ui,
                            tr(lang, "当前模式", "Mode"),
                            match (peer.desktop_streaming, peer.vr_streaming) {
                                (true, true) => tr(lang, "桌面 + VR 串流中", "Desktop + VR Active"),
                                (true, false) => tr(lang, "桌面串流中", "Desktop Streaming"),
                                (false, true) => tr(lang, "VR 串流中", "VR Streaming"),
                                (false, false) => tr(lang, "已连接 (待机)", "Connected (Idle)"),
                            },
                        );
                        ui.end_row();
                    });
            } else {
                ui.label(
                    RichText::new(tr(
                        lang,
                        "尚未连接 PICO 头显。请在头显内打开「PICO 互联」，或插入 USB 数据线。",
                        "No PICO headset connected. Open PICO Connect on the headset or plug in a USB cable.",
                    ))
                    .color(TEXT_MUTED),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(tr(
                        lang,
                        "提示：无需登录 PICO 账号；只需确保头显端未勾选「仅允许同一账号连接」。",
                        "Tip: No PICO account login required — keep 'Private Access (same account only)' disabled on the headset.",
                    ))
                    .size(12.0)
                    .color(ACCENT),
                );
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.label(RichText::new(tr(lang, "局域网发现与手动连接", "LAN Discovery & Manual Connect")).size(15.0).strong());
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(tr(lang, "手动连接 (IP:Port):", "Manual Connect (IP:Port):"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.manual_ip_input)
                        .desired_width(210.0),
                );
                if ui.button(tr(lang, "立即连接", "Connect")).clicked() {
                    match self.manual_ip_input.trim().parse::<SocketAddr>() {
                        Ok(addr) => {
                            if let Some(h) = &self.handle {
                                h.connect_peer(addr);
                                let msg = if lang == Lang::Zh {
                                    format!("正在连接 {addr}...")
                                } else {
                                    format!("Connecting to {addr}...")
                                };
                                self.set_toast(msg, true);
                            } else {
                                self.set_toast(tr(lang, "请先启动服务", "Start the service first"), false);
                            }
                        }
                        Err(e) => {
                            let prefix = tr(lang, "地址格式无效", "Invalid address");
                            self.set_toast(format!("{prefix}: {e}"), false);
                        }
                    }
                }
            });

            if !st.discovered_peers.is_empty() {
                ui.add_space(8.0);
                ui.label(RichText::new(tr(lang, "已发现的设备:", "Discovered Devices:")).color(TEXT_MUTED));
                for peer in &st.discovered_peers {
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "• {} ({}) [{}]",
                            peer.addr, peer.service_id, peer.method
                        ));
                        if ui.small_button(tr(lang, "连接", "Connect")).clicked() {
                            if let Some(h) = &self.handle {
                                h.connect_peer(peer.addr);
                            }
                        }
                    });
                }
            }
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.label(RichText::new(tr(lang, "实时 6DoF 位姿与手柄遥测", "Live 6DoF Pose & Controller Telemetry")).size(15.0).strong());
            ui.separator();
            egui::Grid::new("pose_grid")
                .num_columns(3)
                .spacing([18.0, 6.0])
                .show(ui, |ui| {
                    ui.label(RichText::new(tr(lang, "HMD 头显", "HMD")).strong());
                    ui.label(format!(
                        "Pos: [{:.2}, {:.2}, {:.2}] m",
                        vr.hmd.position[0], vr.hmd.position[1], vr.hmd.position[2]
                    ));
                    ui.label(format!(
                        "Rot: [{:.2}, {:.2}, {:.2}, {:.2}] | IPD {:.1}mm",
                        vr.hmd.orientation[0],
                        vr.hmd.orientation[1],
                        vr.hmd.orientation[2],
                        vr.hmd.orientation[3],
                        vr.ipd * 1000.0
                    ));
                    ui.end_row();

                    ui.label(RichText::new(tr(lang, "左手柄", "Left Ctrl")).strong());
                    ui.label(format!(
                        "Trigger {:.0}% | Grip {:.0}%",
                        vr.left_controller.trigger * 100.0,
                        vr.left_controller.grip * 100.0
                    ));
                    ui.label(format!(
                        "Joy ({:.2}, {:.2}) | Mask 0x{:04X} | {}%",
                        vr.left_controller.joystick_x,
                        vr.left_controller.joystick_y,
                        vr.left_controller.state_bitmask,
                        vr.left_controller.battery_percent
                    ));
                    ui.end_row();

                    ui.label(RichText::new(tr(lang, "右手柄", "Right Ctrl")).strong());
                    ui.label(format!(
                        "Trigger {:.0}% | Grip {:.0}%",
                        vr.right_controller.trigger * 100.0,
                        vr.right_controller.grip * 100.0
                    ));
                    ui.label(format!(
                        "Joy ({:.2}, {:.2}) | Mask 0x{:04X} | {}%",
                        vr.right_controller.joystick_x,
                        vr.right_controller.joystick_y,
                        vr.right_controller.state_bitmask,
                        vr.right_controller.battery_percent
                    ));
                    ui.end_row();
                });
        });
    }

    fn render_streaming_tab(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        ui.heading(RichText::new(tr(lang, "串流与画质设置", "Streaming & Quality Settings")).size(20.0).strong());
        ui.add_space(8.0);

        card_frame().show(ui, |ui| {
            ui.label(RichText::new(tr(lang, "基础与编码器", "Host & Encoder")).size(15.0).strong());
            ui.separator();
            egui::Grid::new("stream_base_grid")
                .num_columns(2)
                .spacing([18.0, 10.0])
                .show(ui, |ui| {
                    ui.label(tr(lang, "主机名称:", "Host Name:"));
                    ui.text_edit_singleline(&mut self.cfg.device_name);
                    ui.end_row();

                    ui.label(tr(lang, "对外广播系统类型:", "Advertised OS Type:"));
                    egui::ComboBox::from_id_salt("os_type_cb")
                        .selected_text(&self.cfg.device_os_type)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.cfg.device_os_type,
                                "Windows".to_string(),
                                tr(lang, "Windows (解锁桌面 + SteamVR 双模式)", "Windows (Desktop + SteamVR)"),
                            );
                            ui.selectable_value(
                                &mut self.cfg.device_os_type,
                                "macOS".to_string(),
                                tr(lang, "macOS (仅桌面模式)", "macOS (Desktop Only)"),
                            );
                        });
                    ui.end_row();

                    ui.label(tr(lang, "TCP 端口 (0=自动):", "TCP Port (0=Auto):"));
                    ui.add(egui::DragValue::new(&mut self.bind_port).range(0..=65535));
                    ui.end_row();

                    ui.label(tr(lang, "USB 有线自动监听:", "USB Auto-Watch:"));
                    ui.checkbox(
                        &mut self.enable_usb,
                        tr(lang, "启用 PICO USB Bulk 传输", "Enable PICO USB Bulk transport"),
                    );
                    ui.end_row();

                    ui.label(tr(lang, "视频编码格式:", "Video Codec:"));
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("codec_cb")
                            .selected_text(match self.cfg.codec {
                                VideoCodecType::KH265 => tr(lang, "H.265 / HEVC (最高 600M)", "H.265 / HEVC (up to 600M)"),
                                VideoCodecType::KAv1 => tr(lang, "AV1 (最高 600M)", "AV1 (up to 600M)"),
                                _ => tr(lang, "H.264 / AVC (最高 1000M)", "H.264 / AVC (up to 1000M)"),
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.cfg.codec,
                                    VideoCodecType::KH264,
                                    tr(lang, "H.264 / AVC (最高 1000 Mbps)", "H.264 / AVC (max 1000 Mbps)"),
                                );
                                ui.selectable_value(
                                    &mut self.cfg.codec,
                                    VideoCodecType::KH265,
                                    tr(lang, "H.265 / HEVC (最高 600 Mbps, 支持 10-bit)", "H.265 / HEVC (max 600 Mbps, 10-bit)"),
                                );
                                ui.selectable_value(
                                    &mut self.cfg.codec,
                                    VideoCodecType::KAv1,
                                    tr(lang, "AV1 (最高 600 Mbps, RTX 40 / PICO Space Pro)", "AV1 (max 600 Mbps, RTX 40 / PICO Space Pro)"),
                                );
                            });
                        let max_br = self.cfg.max_vr_bitrate_kbps();
                        if self.cfg.vr_bitrate_kbps > max_br {
                            self.cfg.vr_bitrate_kbps = max_br;
                        }
                        ui.add_enabled(
                            self.cfg.codec == VideoCodecType::KH265,
                            egui::Checkbox::new(&mut self.cfg.bit_depth_10, "10-bit (HEVC)"),
                        );
                    });
                    ui.end_row();

                    ui.label(tr(lang, "硬件编码后端:", "Encoder Backend:"));
                    egui::ComboBox::from_id_salt("enc_cb")
                        .selected_text(format!("{:?}", self.cfg.encoder_backend))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.cfg.encoder_backend,
                                EncoderBackend::Auto,
                                tr(lang, "Auto (自动优先 NVENC / VA-API)", "Auto (Prefer NVENC / VA-API)"),
                            );
                            ui.selectable_value(&mut self.cfg.encoder_backend, EncoderBackend::Nvenc, "NVIDIA NVENC");
                            ui.selectable_value(&mut self.cfg.encoder_backend, EncoderBackend::Vaapi, "VA-API (AMD / Intel)");
                            ui.selectable_value(
                                &mut self.cfg.encoder_backend,
                                EncoderBackend::Software,
                                tr(lang, "CPU 软编 (libx264/x265)", "Software CPU (libx264/x265)"),
                            );
                        });
                    ui.end_row();

                    ui.label(tr(lang, "媒体封装协议:", "Packet Format:"));
                    egui::ComboBox::from_id_salt("pkg_cb")
                        .selected_text(match self.cfg.package_type {
                            PackageType::KDynamicExtension => "DynamicExtension (TLV)",
                            PackageType::KDynamic => "Dynamic (60B Header)",
                            _ => "Raw Annex-B",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.cfg.package_type,
                                PackageType::KDynamicExtension,
                                tr(lang, "DynamicExtension (TLV, 支持眼追注视点)", "DynamicExtension (TLV, GazePoint2D)"),
                            );
                            ui.selectable_value(
                                &mut self.cfg.package_type,
                                PackageType::KDynamic,
                                tr(lang, "Dynamic (60B 经典头)", "Dynamic (Classic 60B Header)"),
                            );
                            ui.selectable_value(&mut self.cfg.package_type, PackageType::KRaw, "Raw Annex-B");
                        });
                    ui.end_row();
                });
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.label(RichText::new(tr(lang, "桌面串流 & VR 分辨率/码率", "Desktop & VR Resolution / Bitrate")).size(15.0).strong());
            ui.separator();
            egui::Grid::new("stream_vr_grid")
                .num_columns(2)
                .spacing([18.0, 10.0])
                .show(ui, |ui| {
                    ui.label(tr(lang, "桌面采集源:", "Desktop Capture:"));
                    egui::ComboBox::from_id_salt("cap_cb")
                        .selected_text(format!("{:?}", self.cfg.capture_source))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.cfg.capture_source, CaptureSource::Auto, "Auto");
                            ui.selectable_value(&mut self.cfg.capture_source, CaptureSource::X11, "X11 (x11grab)");
                            ui.selectable_value(&mut self.cfg.capture_source, CaptureSource::Screencopy, "Wayland screencopy (wf-recorder)");
                            ui.selectable_value(&mut self.cfg.capture_source, CaptureSource::PipeWire, "PipeWire / Wayland");
                            ui.selectable_value(
                                &mut self.cfg.capture_source,
                                CaptureSource::TestPattern,
                                tr(lang, "内置测试画面", "Test Pattern"),
                            );
                        });
                    ui.end_row();

                    ui.label(tr(lang, "桌面帧率 / 码率:", "Desktop FPS / Bitrate:"));
                    ui.horizontal(|ui| {
                        ui.add(egui::Slider::new(&mut self.cfg.desktop_fps, 30..=120).suffix(" fps"));
                        ui.add(
                            egui::Slider::new(&mut self.cfg.desktop_bitrate_kbps, 5_000..=100_000)
                                .suffix(" kbps"),
                        );
                    });
                    ui.end_row();

                    ui.label(tr(lang, "VR 单眼分辨率 (官方档位/自定义):", "VR Per-Eye Resolution (Presets / Custom):"));
                    ui.vertical(|ui| {
                        let mut vr_res_changed = false;
                        ui.horizontal_wrapped(|ui| {
                            for (preset, label, w, h) in [
                                ("smooth", "Smooth 1728²", 1728, 1728),
                                ("sd", "SD 1920²", 1920, 1920),
                                ("hd", "HD 2208²", 2208, 2208),
                                ("ultra", "Ultra 2592²", 2592, 2592),
                                ("uhd", "UHD 3120²", 3120, 3120),
                                ("uhdplus", "UHD+ 3480²", 3480, 3480),
                                ("legend", "Legend 4320²", 4320, 4320),
                                ("legendplus", "Legend+ 5184²", 5184, 5184),
                                ("legendplus", "DP Max 5600×5176", 5600, 5176),
                            ] {
                                let selected = self.cfg.vr_width == w && self.cfg.vr_height == h;
                                if ui.selectable_label(selected, label).clicked() {
                                    self.cfg.vr_width = w;
                                    self.cfg.vr_height = h;
                                    self.cfg.vr_resolution_preset = preset.to_string();
                                    vr_res_changed = true;
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(tr(lang, "自定义单眼:", "Custom Per-Eye:")).size(11.5).color(TEXT_MUTED));
                            vr_res_changed |= ui
                                .add(egui::DragValue::new(&mut self.cfg.vr_width).range(320..=8192).speed(16).suffix(" W"))
                                .changed();
                            ui.label("×");
                            vr_res_changed |= ui
                                .add(egui::DragValue::new(&mut self.cfg.vr_height).range(320..=8192).speed(16).suffix(" H"))
                                .changed();
                        });
                        if vr_res_changed {
                            self.cfg.vr_width = self.cfg.vr_width.clamp(320, 8192) & !1;
                            self.cfg.vr_height = self.cfg.vr_height.clamp(320, 8192) & !1;
                            if let Some(h) = &self.handle {
                                h.update_vr_config(&self.cfg);
                            } else {
                                let (ew, eh) = self.cfg.effective_vr_resolution();
                                let eff_fps = self.cfg.effective_vr_fps();
                                let dm = self.cfg.effective_dp_mode();
                                self.vr_hub.set_render_resolution(ew, eh);
                                let _ = write_driver_full_config(ew, eh, eff_fps, dm, self.cfg.dpvr_rotation);
                            }
                        }
                    });
                    ui.end_row();

                    ui.label(tr(lang, "VR 刷新率:", "VR Refresh Rate:"));
                    ui.horizontal(|ui| {
                        for fps in [72u32, 90, 120] {
                            if ui
                                .selectable_label(self.cfg.vr_fps == fps, format!("{fps} Hz"))
                                .clicked()
                            {
                                self.cfg.vr_fps = fps;
                                if let Some(h) = &self.handle {
                                    h.update_vr_config(&self.cfg);
                                } else {
                                    let (ew, eh) = self.cfg.effective_vr_resolution();
                                    let eff_fps = self.cfg.effective_vr_fps();
                                    let dm = self.cfg.effective_dp_mode();
                                    self.vr_hub.set_refresh_rate(eff_fps as f32);
                                    let _ = write_driver_full_config(ew, eh, eff_fps, dm, self.cfg.dpvr_rotation);
                                }
                            }
                        }
                    });
                    ui.end_row();

                    let max_vr_mbps = self.cfg.max_vr_bitrate_kbps() / 1000;
                    let mut vr_mbps = (self.cfg.vr_bitrate_kbps / 1000).clamp(20, max_vr_mbps);
                    ui.label(if lang == Lang::Zh {
                        format!("VR 总码率 (上限 {max_vr_mbps}M):")
                    } else {
                        format!("VR Bitrate (max {max_vr_mbps}M):")
                    });
                    ui.vertical(|ui| {
                        if ui
                            .add(egui::Slider::new(&mut vr_mbps, 20..=max_vr_mbps).suffix(" Mbps"))
                            .changed()
                        {
                            self.cfg.vr_bitrate_kbps = vr_mbps * 1000;
                        }
                        ui.horizontal_wrapped(|ui| {
                            for m in [100u32, 150, 300, 500, 600, 800, 1000] {
                                if m <= max_vr_mbps {
                                    if ui.selectable_label(vr_mbps == m, format!("{m}M")).clicked() {
                                        self.cfg.vr_bitrate_kbps = m * 1000;
                                    }
                                }
                            }
                        });
                    });
                    ui.end_row();

                    ui.label(tr(lang, "VR 画面来源:", "VR Frame Source:"));
                    egui::ComboBox::from_id_salt("vr_src_cb")
                        .selected_text(match self.cfg.vr_frame_source {
                            VrFrameSource::Auto => tr(lang, "Auto (SteamVR Direct-Mode 优先)", "Auto (SteamVR Direct-Mode first)"),
                            VrFrameSource::SteamVrOnly => tr(lang, "仅 SteamVR 采集帧", "SteamVR Capture Only"),
                            VrFrameSource::TestScene => tr(lang, "内置 6DoF 3D 测试场景", "Built-in 6DoF Test Scene"),
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.cfg.vr_frame_source,
                                VrFrameSource::Auto,
                                tr(lang, "Auto (SteamVR 优先)", "Auto (SteamVR first)"),
                            );
                            ui.selectable_value(
                                &mut self.cfg.vr_frame_source,
                                VrFrameSource::SteamVrOnly,
                                tr(lang, "仅 SteamVR 采集帧", "SteamVR Only"),
                            );
                            ui.selectable_value(
                                &mut self.cfg.vr_frame_source,
                                VrFrameSource::TestScene,
                                tr(lang, "内置 6DoF 3D 测试场景", "Built-in 6DoF Test Scene"),
                            );
                        });
                    ui.end_row();
                });
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(tr(
                        lang,
                        "DP-VR 无损直连模式 (DisplayPort 1.4 + DSC)",
                        "DP-VR Lossless Direct Mode (DisplayPort 1.4 + DSC)",
                    ))
                    .size(15.0)
                    .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    pill_badge(
                        ui,
                        if self.cfg.dpvr_mode {
                            tr(lang, "DP 直出已启用 (5176×2804@90Hz)", "DP Direct Enabled (5176×2804@90Hz)")
                        } else {
                            tr(lang, "串流模式", "Streaming Mode")
                        },
                        if self.cfg.dpvr_mode { STATUS_OK } else { TEXT_MUTED },
                    );
                });
            });
            ui.separator();
            let mut dp_changed = false;
            dp_changed |= ui
                .checkbox(
                    &mut self.cfg.dpvr_mode,
                    tr(
                        lang,
                        "启用 DP-VR 直连（关闭视频编码通道，经 Vulkan DRM Lease 直出 5176×2804@90Hz + 4行帧内元数据）",
                        "Enable DP-VR Direct Mode (zero video encoding; Vulkan DRM Lease 5176×2804@90Hz + 4-row metadata)",
                    ),
                )
                .changed();

            ui.add_enabled_ui(self.cfg.dpvr_mode, |ui| {
                egui::Grid::new("dpvr_grid")
                    .num_columns(2)
                    .spacing([18.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(tr(lang, "DP 清晰度档位 (官方3档):", "DP Clarity Tier (3 Official Modes):"));
                        ui.horizontal_wrapped(|ui| {
                            for (mode, label) in [
                                (1u32, tr(lang, "超清 2800×2588 (1:1 线性)", "Ultra 2800×2588 (1:1 Linear)")),
                                (2u32, tr(lang, "极清+ 4200×3882 (固定 AADT)", "UHD+ 4200×3882 (Fixed AADT)")),
                                (3u32, tr(lang, "传奇+ 5600×5176 (眼追 ET-AADT)", "Legend+ 5600×5176 (Eye-Tracked AADT)")),
                            ] {
                                if ui
                                    .selectable_label(self.cfg.dpvr_clarity_mode == mode, label)
                                    .clicked()
                                {
                                    self.cfg.dpvr_clarity_mode = mode;
                                    dp_changed = true;
                                }
                            }
                        });
                        ui.end_row();

                        ui.label(tr(lang, "单眼面板旋转校准:", "Eye Panel Rotation Calibration:"));
                        ui.horizontal_wrapped(|ui| {
                            for (rot, label) in [
                                (0u32, tr(lang, "90° 顺时针 (默认)", "90° CW (Default)")),
                                (1u32, tr(lang, "90° 逆时针", "90° CCW")),
                                (2u32, tr(lang, "0° 不旋转", "0° None")),
                                (3u32, "180°"),
                            ] {
                                if ui
                                    .selectable_label(self.cfg.dpvr_rotation == rot, label)
                                    .clicked()
                                {
                                    self.cfg.dpvr_rotation = rot;
                                    dp_changed = true;
                                }
                            }
                        });
                        ui.end_row();
                    });
            });
            if dp_changed {
                if let Some(h) = &self.handle {
                    h.update_vr_config(&self.cfg);
                } else {
                    let (ew, eh) = self.cfg.effective_vr_resolution();
                    let eff_fps = self.cfg.effective_vr_fps();
                    let dm = self.cfg.effective_dp_mode();
                    self.vr_hub.set_render_resolution(ew, eh);
                    self.vr_hub.set_refresh_rate(eff_fps as f32);
                    self.vr_hub.set_dp_mode(dm, self.cfg.dpvr_rotation);
                    let _ = write_driver_full_config(ew, eh, eff_fps, dm, self.cfg.dpvr_rotation);
                }
                self.push_config_live();
            }
            ui.label(
                RichText::new(tr(
                    lang,
                    "需显卡与线材支持 DP 1.4 + DSC，USB 2.0/3.0 仅跑 6DoF/音频；支持 Wayland DRM Lease (KWin 6) 与 Vulkan VK_KHR_display。",
                    "Requires DP 1.4 + DSC; USB 2.0/3.0 carries tracking + audio only. Uses Wayland wp_drm_lease_v1 (KWin 6) or Vulkan VK_KHR_display.",
                ))
                .size(11.0)
                .color(TEXT_MUTED),
            );
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.label(
                RichText::new(tr(
                    lang,
                    "补帧、超分、锐化与色彩增强 (支持实时热生效)",
                    "Interpolation (SSW/ASW), Super Resolution, Sharpening & Color (Live Hot-Apply)",
                ))
                .size(15.0)
                .strong(),
            );
            ui.separator();

            let mut live_cfg_changed = false;
            ui.horizontal_wrapped(|ui| {
                if ui
                    .checkbox(
                        &mut self.cfg.asw_enabled,
                        tr(lang, "补帧开关 (SSW / ASW 半帧率插帧)", "Frame Interpolation (SSW / ASW)"),
                    )
                    .changed()
                {
                    if let Some(h) = &self.handle {
                        h.send_tracking_cmd(TrackingControlCmd::SetHalfFrameRate(
                            self.cfg.asw_enabled,
                        ));
                    }
                    live_cfg_changed = true;
                }
                live_cfg_changed |= ui
                    .checkbox(
                        &mut self.cfg.super_resolution,
                        tr(lang, "超分辨率 (Super Resolution)", "Super Resolution"),
                    )
                    .changed();
                live_cfg_changed |= ui
                    .checkbox(
                        &mut self.cfg.auto_bitrate,
                        tr(lang, "动态码率 (Auto Bitrate)", "Auto Bitrate"),
                    )
                    .changed();
                live_cfg_changed |= ui
                    .checkbox(
                        &mut self.cfg.frame_buffer,
                        tr(lang, "帧缓冲 (抗抖动)", "Frame Buffer"),
                    )
                    .changed();
                live_cfg_changed |= ui
                    .checkbox(
                        &mut self.cfg.performance_panel,
                        tr(lang, "头显性能面板", "HMD Performance Panel"),
                    )
                    .changed();
            });

            ui.add_space(6.0);
            egui::Grid::new("quality_tuning_grid")
                .num_columns(2)
                .spacing([18.0, 8.0])
                .show(ui, |ui| {
                    ui.label(tr(lang, "VR 锐化 (官方默认 75%):", "VR Sharpening (default 75%):"));
                    live_cfg_changed |= ui
                        .add(egui::Slider::new(&mut self.cfg.sharpen_rate, 0..=100).suffix("%"))
                        .changed();
                    ui.end_row();

                    ui.label(tr(lang, "桌面锐化:", "Desktop Sharpening:"));
                    live_cfg_changed |= ui
                        .add(egui::Slider::new(&mut self.cfg.desktop_sharpen_rate, 0..=100).suffix("%"))
                        .changed();
                    ui.end_row();

                    ui.label(tr(lang, "画面 Gamma:", "Gamma:"));
                    live_cfg_changed |= ui
                        .add(egui::Slider::new(&mut self.cfg.gamma, 0.5..=1.5).step_by(0.05))
                        .changed();
                    ui.end_row();

                    ui.label(tr(lang, "色彩模式:", "Color Mode:"));
                    egui::ComboBox::from_id_salt("color_mode_cb")
                        .selected_text(&self.cfg.color_mode)
                        .show_ui(ui, |ui| {
                            for (val, zh, en) in [
                                ("default", "default (默认)", "default"),
                                ("vivid", "vivid (鲜艳)", "vivid"),
                                ("bright", "bright (明亮)", "bright"),
                                ("natural", "natural (自然)", "natural"),
                            ] {
                                live_cfg_changed |= ui
                                    .selectable_value(&mut self.cfg.color_mode, val.to_string(), tr(lang, zh, en))
                                    .changed();
                            }
                        });
                    ui.end_row();
                });

            if live_cfg_changed {
                self.push_config_live();
            }

            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button(
                        RichText::new(tr(lang, "实时下发画质配置", "Push Live Config"))
                            .strong()
                            .color(ACCENT_BLUE),
                    )
                    .clicked()
                {
                    self.push_config_live();
                    self.set_toast(
                        tr(lang, "已通过 ChangeConfigEvent 实时同步画质参数到头显", "Pushed live ChangeConfigEvent to HMD"),
                        true,
                    );
                }
                if ui
                    .button(
                        RichText::new(tr(lang, "应用并重启服务", "Apply & Restart Service"))
                            .strong()
                            .color(ACCENT),
                    )
                    .clicked()
                {
                    self.restart_service();
                }
                ui.label(
                    RichText::new(tr(
                        lang,
                        "分辨率/编码器/码率需重启生效；超分/锐化/补帧/色彩可实时热生效",
                        "Resolution/codec/bitrate require restart; SR/sharpening/ASW/color apply live.",
                    ))
                    .size(11.5)
                    .color(TEXT_MUTED),
                );
            });
        });
    }

    fn render_pch_layout_tab(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let st = self.status.read().unwrap().clone();
        if st.displays_revision != self.displays_rev {
            self.displays_edit = st.displays.clone();
            self.displays_rev = st.displays_revision;
        }

        ui.heading(
            RichText::new(tr(
                lang,
                "键鼠跨屏联动 (PCH)、多屏双向同步与虚拟显示器",
                "Seamless PCH Mouse/Keyboard, Bidirectional Display Sync & Virtual Display",
            ))
            .size(19.0)
            .strong(),
        );
        ui.add_space(8.0);

        // Card 0: Native Wayland / KDE Seamless Edge-Crossing Mouse & Keyboard Capture
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(tr(
                        lang,
                        "Wayland / KDE 桌面边缘跨屏（移动物理鼠标直接进入头显！）",
                        "Wayland / KDE Screen-Edge Crossing (Slide physical mouse directly into HMD!)",
                    ))
                    .size(15.0)
                    .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    pill_badge(
                        ui,
                        if st.pch_active {
                            tr(lang, "● 光标已在头显内", "● Cursor in HMD")
                        } else if self.pch_portal.is_some() {
                            tr(lang, "● 边缘跨屏已就绪", "● Edge Barrier Armed")
                        } else {
                            tr(lang, "○ 未启用", "○ Inactive")
                        },
                        if st.pch_active {
                            STATUS_OK
                        } else if self.pch_portal.is_some() {
                            ACCENT_BLUE
                        } else {
                            TEXT_MUTED
                        },
                    );
                });
            });
            ui.label(
                RichText::new(tr(
                    lang,
                    "基于 KDE Plasma 原生 org.freedesktop.portal.InputCapture v2 + EIS：鼠标滑出所选桌面边缘即无缝切入 PICO 头显并转发全键盘+鼠标；移回 PC 屏幕窗口或按 Ctrl+Alt+Esc 返回桌面。",
                    "Uses native org.freedesktop.portal.InputCapture v2 + EIS: slide past the chosen monitor edge to control the HMD with mouse & keyboard; move back onto a PC window or press Ctrl+Alt+Esc to return.",
                ))
                .size(11.5)
                .color(TEXT_MUTED),
            );
            ui.separator();

            ui.horizontal_wrapped(|ui| {
                ui.label(tr(lang, "跨屏触发边缘:", "Trigger Edge:"));
                let edge_lbl = |e: PchEdge| match lang {
                    Lang::Zh => e.label_zh(),
                    Lang::En => e.label_en(),
                };
                egui::ComboBox::from_id_salt("pch_edge_cb")
                    .selected_text(edge_lbl(self.pch_edge))
                    .show_ui(ui, |ui| {
                        for e in [PchEdge::All, PchEdge::Right, PchEdge::Left, PchEdge::Top, PchEdge::Bottom] {
                            ui.selectable_value(&mut self.pch_edge, e, edge_lbl(e));
                        }
                    });

                if self.pch_portal.is_none() {
                    if ui
                        .button(
                            RichText::new(tr(lang, "启用边缘跨屏捕获", "Enable Edge Capture"))
                                .strong()
                                .color(ACCENT),
                        )
                        .clicked()
                    {
                        if let Some(h) = &self.handle {
                            let _guard = self.rt.enter();
                            self.pch_portal = Some(h.start_pch_edge_barrier(self.pch_edge));
                            self.set_toast(
                                tr(lang, "已请求 KDE InputCapture 边缘跨屏权限", "Requested InputCapture portal permission"),
                                true,
                            );
                        } else {
                            self.set_toast(tr(lang, "请先启动服务", "Start the service first"), false);
                        }
                    }
                } else {
                    if ui
                        .button(
                            RichText::new(tr(lang, "停止边缘跨屏", "Stop Edge Capture"))
                                .color(STATUS_ERR),
                        )
                        .clicked()
                    {
                        if let Some(p) = self.pch_portal.take() {
                            p.stop();
                        }
                        self.set_toast(tr(lang, "已停止边缘跨屏捕获", "Edge input capture stopped"), true);
                    }
                    if ui
                        .button(tr(lang, "释放头显光标回桌面", "Release Cursor to Desktop"))
                        .clicked()
                    {
                        if let Some(p) = &self.pch_portal {
                            p.release_cursor();
                        }
                    }
                }
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!("Status: {}", st.pch_portal_status))
                    .size(12.0)
                    .color(ACCENT_BLUE),
            );
        });

        ui.add_space(10.0);

        // Audio routing while streaming (desktop + VR)
        card_frame().show(ui, |ui| {
            ui.label(RichText::new(tr(lang, "串流音频", "Streaming Audio")).strong());
            ui.horizontal_wrapped(|ui| {
                let mut changed = ui
                    .checkbox(
                        &mut self.cfg.audio_keep_pc_output,
                        tr(
                            lang,
                            "串流时电脑扬声器也播放（默认只在头显播放）",
                            "Also play on PC speakers while streaming (default: headset only)",
                        ),
                    )
                    .changed();
                changed |= ui
                    .checkbox(
                        &mut self.cfg.audio_keep_pc_mic,
                        tr(
                            lang,
                            "串流时保留电脑默认麦克风（默认切换到头显麦克风）",
                            "Keep PC default microphone while streaming (default: headset microphone)",
                        ),
                    )
                    .changed();
                if changed {
                    if let Some(h) = &self.handle {
                        h.send_tracking_cmd(TrackingControlCmd::SetAudioRouting {
                            keep_pc_output: self.cfg.audio_keep_pc_output,
                            keep_pc_mic: self.cfg.audio_keep_pc_mic,
                        });
                    }
                }
            });
            ui.label(
                RichText::new(tr(
                    lang,
                    "下次开始串流时生效。头显设备显示为 “PICO Headset” / “PICO Headset Microphone”。",
                    "Applies when the next stream starts. Devices appear as \"PICO Headset\" / \"PICO Headset Microphone\".",
                ))
                .size(12.0)
                .color(TEXT_MUTED),
            );
        });

        ui.add_space(10.0);

        // Card 1: Bidirectional Display Layout + Native KDE Virtual Display
        card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .checkbox(
                        &mut self.cfg.pch_enabled,
                        tr(lang, "启用 PCH 跨屏协议 (autoKmReverseControl)", "Enable PCH Protocol (autoKmReverseControl)"),
                    )
                    .changed()
                {
                    if let Some(h) = &self.handle {
                        h.send_tracking_cmd(TrackingControlCmd::SetPchEnabled(
                            self.cfg.pch_enabled,
                        ));
                    }
                    self.push_config_live();
                }
                if ui
                    .checkbox(
                        &mut self.cfg.sync_layout_to_os,
                        tr(
                            lang,
                            "双向同步修改 niri/KDE/X11 真实桌面布局 (niri msg / kscreen-doctor / xrandr)",
                            "Bidirectional OS desktop layout sync (niri msg / kscreen-doctor/xrandr)",
                        ),
                    )
                    .changed()
                {
                    if let Some(h) = &self.handle {
                        h.send_tracking_cmd(TrackingControlCmd::SetSyncLayoutToOs(
                            self.cfg.sync_layout_to_os,
                        ));
                    }
                }
            });
            ui.separator();

            // Visual layout preview canvas of PC monitors + PICO HMD virtual zone
            let (rect, _) = ui.allocate_exact_size(
                Vec2::new(ui.available_width().min(660.0), 145.0),
                Sense::hover(),
            );
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, CornerRadius::same(8), BG_APP);
            painter.rect_stroke(
                rect,
                CornerRadius::same(8),
                Stroke::new(1.0_f32, BORDER_CARD),
                egui::StrokeKind::Inside,
            );

            let mut min_x = 0.0f32;
            let mut min_y = 0.0f32;
            let mut max_x = 1920.0f32;
            let mut max_y = 1080.0f32;
            for d in &self.displays_edit {
                let (w, h) = d
                    .current_resolution
                    .as_ref()
                    .map(|r| (r.width, r.height))
                    .unwrap_or((1920.0, 1080.0));
                min_x = min_x.min(d.origin_x);
                min_y = min_y.min(d.origin_y);
                max_x = max_x.max(d.origin_x + w);
                max_y = max_y.max(d.origin_y + h);
            }
            let hmd_x = max_x + 120.0;
            let hmd_w = 1600.0f32;
            let hmd_h = 1080.0f32;
            let span_x = (hmd_x + hmd_w - min_x).max(1.0);
            let span_y = (max_y.max(hmd_h) - min_y).max(1.0);
            let scale = ((rect.width() - 32.0) / span_x).min((rect.height() - 28.0) / span_y);
            let ox = rect.left() + 16.0;
            let oy = rect.top() + 14.0;

            for d in &self.displays_edit {
                let (w, h) = d
                    .current_resolution
                    .as_ref()
                    .map(|r| (r.width, r.height))
                    .unwrap_or((1920.0, 1080.0));
                let r = egui::Rect::from_min_size(
                    Pos2::new(
                        ox + (d.origin_x - min_x) * scale,
                        oy + (d.origin_y - min_y) * scale,
                    ),
                    Vec2::new((w * scale).max(24.0), (h * scale).max(18.0)),
                );
                let is_virt = d.display_id.starts_with("virtual-");
                painter.rect_filled(
                    r,
                    CornerRadius::same(4),
                    if is_virt {
                        Color32::from_rgb(49, 46, 129)
                    } else {
                        Color32::from_rgb(33, 46, 66)
                    },
                );
                painter.rect_stroke(
                    r,
                    CornerRadius::same(4),
                    Stroke::new(1.0_f32, ACCENT_BLUE),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    r.center(),
                    egui::Align2::CENTER_CENTER,
                    &d.display_name,
                    egui::FontId::proportional(11.0),
                    Color32::WHITE,
                );
            }

            let hmd_rect = egui::Rect::from_min_size(
                Pos2::new(ox + (hmd_x - min_x) * scale, oy),
                Vec2::new((hmd_w * scale).max(40.0), (hmd_h * scale).max(24.0)),
            );
            painter.rect_filled(
                hmd_rect,
                CornerRadius::same(6),
                Color32::from_rgba_unmultiplied(45, 212, 191, 40),
            );
            painter.rect_stroke(
                hmd_rect,
                CornerRadius::same(6),
                Stroke::new(1.0_f32, ACCENT),
                egui::StrokeKind::Inside,
            );
            painter.text(
                hmd_rect.center(),
                egui::Align2::CENTER_CENTER,
                tr(lang, "PICO 头显空间\n(PCH 联动目标)", "PICO HMD Space\n(PCH Target)"),
                egui::FontId::proportional(11.0),
                ACCENT,
            );

            ui.add_space(8.0);
            egui::Grid::new("disp_layout_grid")
                .num_columns(4)
                .spacing([14.0, 6.0])
                .show(ui, |ui| {
                    ui.label(RichText::new(tr(lang, "显示器", "Display")).strong());
                    ui.label(RichText::new(tr(lang, "分辨率", "Resolution")).strong());
                    ui.label(RichText::new("Origin X").strong());
                    ui.label(RichText::new("Origin Y").strong());
                    ui.end_row();
                    for d in &mut self.displays_edit {
                        let (w, h) = d
                            .current_resolution
                            .as_ref()
                            .map(|r| (r.width as u32, r.height as u32))
                            .unwrap_or((1920, 1080));
                        ui.label(format!("{} ({})", d.display_name, d.display_id));
                        ui.label(format!("{w}x{h}"));
                        ui.add(egui::DragValue::new(&mut d.origin_x).speed(10.0));
                        ui.add(egui::DragValue::new(&mut d.origin_y).speed(10.0));
                        ui.end_row();
                    }
                });

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button(tr(lang, "重新检测显示器 (niri / kscreen-doctor)", "Rescan Displays"))
                    .clicked()
                {
                    let tx = self.ui_tx.clone();
                    let mgr = self.handle.as_ref().map(|h| h.vdisp_mgr.clone());
                    let msg = tr(lang, "已刷新 Linux 显示器列表", "Refreshed Linux display list")
                        .to_string();
                    self.rt.spawn(async move {
                        let mut displays = tokio::task::spawn_blocking(
                            pico_connect_linux::desktop::display::detect_displays,
                        )
                        .await
                        .unwrap_or_default();
                        if let Some(m) = mgr {
                            for (vinfo, _) in m.list_virtual_displays().await {
                                if !displays.iter().any(|d| d.display_id == vinfo.display_id) {
                                    displays.push(vinfo);
                                }
                            }
                        }
                        let _ = tx.send(GuiAsyncEvent::Displays(displays));
                        let _ = tx.send(GuiAsyncEvent::Toast(msg, true));
                    });
                }
                if ui
                    .button(
                        RichText::new(tr(lang, "同步显示器编排至头显", "Sync Layout to HMD"))
                            .strong()
                            .color(ACCENT),
                    )
                    .clicked()
                {
                    if let Some(h) = &self.handle {
                        h.send_tracking_cmd(TrackingControlCmd::UpdateDisplayLayout(
                            self.displays_edit.clone(),
                        ));
                        self.set_toast(
                            tr(lang, "已发送显示器布局与 PCH 窗口映射", "Sent UpdateDisplayLayoutEvent + PCHWindowMapEvent"),
                            true,
                        );
                    }
                }
                if ui
                    .button(tr(lang, "立即应用坐标到 KDE/X11 桌面", "Apply to KDE/X11 Desktop"))
                    .clicked()
                {
                    let displays = self.displays_edit.clone();
                    let tx = self.ui_tx.clone();
                    self.rt.spawn_blocking(move || match apply_os_display_layout(&displays) {
                        Ok(msg) => {
                            let _ = tx.send(GuiAsyncEvent::Toast(msg, true));
                        }
                        Err(e) => {
                            let _ = tx.send(GuiAsyncEvent::Toast(format!("{e}"), false));
                        }
                    });
                }
                if ui
                    .button(
                        RichText::new(tr(lang, "+ 创建 KDE 虚拟显示器", "+ Create Virtual Display"))
                            .strong()
                            .color(ACCENT_BLUE),
                    )
                    .clicked()
                {
                    if let Some(h) = &self.handle {
                        let mgr = h.vdisp_mgr.clone();
                        let st_arc = Arc::clone(&self.status);
                        let cmd_tx = h.tracking_cmd_tx.clone();
                        self.rt.spawn(async move {
                            if let Ok(mut g) = st_arc.write() {
                                g.portal_dialog_active = true;
                            }
                            let _ = cmd_tx.send(TrackingControlCmd::ReleasePchCapture {
                                cursor_pos: None,
                            });
                            let create_res = mgr.create_virtual_display(1920, 1080, 60).await;
                            if let Ok(mut g) = st_arc.write() {
                                g.portal_dialog_active = false;
                            }
                            match create_res {
                                Ok((info, node_id)) => {
                                    let updated = {
                                        let mut g = st_arc.write().unwrap();
                                        g.displays.push(info.clone());
                                        g.displays_revision = g.displays_revision.wrapping_add(1);
                                        g.push_log(format!(
                                            "Created virtual display {} (PipeWire node={:?})",
                                            info.display_name, node_id
                                        ));
                                        g.displays.clone()
                                    };
                                    let _ = cmd_tx
                                        .send(TrackingControlCmd::UpdateDisplayLayout(updated));
                                }
                                Err(e) => {
                                    if let Ok(mut g) = st_arc.write() {
                                        g.push_log(format!("Failed to create virtual display: {e}"));
                                    }
                                }
                            }
                        });
                        self.set_toast(
                            tr(lang, "正在通过 KDE ScreenCast Portal 创建虚拟显示器...", "Creating virtual display via ScreenCast portal..."),
                            true,
                        );
                    }
                }
            });

            let virt_ids: Vec<(String, String)> = self
                .displays_edit
                .iter()
                .filter(|d| d.display_id.starts_with("virtual-"))
                .map(|d| (d.display_id.clone(), d.display_name.clone()))
                .collect();
            if !virt_ids.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(tr(lang, "活跃虚拟显示器:", "Active Virtual Displays:")).color(TEXT_MUTED));
                    for (vid, vname) in virt_ids {
                        let lbl = if lang == Lang::Zh {
                            format!("关闭 {vname}")
                        } else {
                            format!("Close {vname}")
                        };
                        if ui.small_button(lbl).clicked() {
                            if let Some(h) = &self.handle {
                                let mgr = h.vdisp_mgr.clone();
                                let st_arc = Arc::clone(&self.status);
                                let cmd_tx = h.tracking_cmd_tx.clone();
                                self.rt.spawn(async move {
                                    mgr.close_virtual_display(&vid).await;
                                    let updated = {
                                        let mut g = st_arc.write().unwrap();
                                        g.displays.retain(|d| d.display_id != vid);
                                        g.displays_revision = g.displays_revision.wrapping_add(1);
                                        g.push_log(format!("Closed virtual display {vid}"));
                                        g.displays.clone()
                                    };
                                    let _ = cmd_tx
                                        .send(TrackingControlCmd::UpdateDisplayLayout(updated));
                                });
                            }
                        }
                    }
                });
            }
        });

        ui.add_space(10.0);

        // Card 2: Interactive Fallback Control Pad
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(tr(
                        lang,
                        "备用交互操控区 (无需 Portal 即可直接测试头显鼠标)",
                        "Fallback Interactive Control Pad (Direct HMD Mouse Test)",
                    ))
                    .size(14.5)
                    .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let btn_label = if self.pch_pad_active {
                        tr(lang, "释放操控区 (Esc)", "Release Pad (Esc)")
                    } else {
                        tr(lang, "切入操控区", "Activate Pad")
                    };
                    if ui.button(btn_label).clicked() {
                        self.pch_pad_active = !self.pch_pad_active;
                        self.pch_last_pos = None;
                        if let Some(h) = &self.handle {
                            h.send_tracking_cmd(TrackingControlCmd::SetPchActive {
                                active: self.pch_pad_active,
                                show_cursor: self.pch_pad_active,
                            });
                        }
                    }
                });
            });
            ui.separator();

            let (pad_rect, resp) = ui.allocate_exact_size(
                Vec2::new(ui.available_width().min(660.0), 120.0),
                Sense::click_and_drag(),
            );
            let painter = ui.painter_at(pad_rect);
            let border = if self.pch_pad_active { ACCENT } else { BORDER_CARD };
            painter.rect_filled(pad_rect, CornerRadius::same(10), BG_APP);
            painter.rect_stroke(
                pad_rect,
                CornerRadius::same(10),
                Stroke::new(1.0_f32, border),
                egui::StrokeKind::Inside,
            );
            painter.text(
                pad_rect.center(),
                egui::Align2::CENTER_CENTER,
                if self.pch_pad_active {
                    tr(
                        lang,
                        "已接管头显光标 — 在此区域移动/点击/滚轮即可操作头显 (Esc 退出)",
                        "HMD Cursor Active — Move / Click / Scroll here (Esc to release)",
                    )
                } else {
                    tr(
                        lang,
                        "点击此处直接将鼠标切入头显（或使用上方 KDE 边缘跨屏）",
                        "Click here to send mouse to HMD (or use KDE Edge Crossing above)",
                    )
                },
                egui::FontId::proportional(12.5),
                if self.pch_pad_active { ACCENT } else { TEXT_MUTED },
            );

            if resp.clicked() && !self.pch_pad_active {
                self.pch_pad_active = true;
                self.pch_last_pos = resp.interact_pointer_pos();
                if let Some(h) = &self.handle {
                    h.send_tracking_cmd(TrackingControlCmd::SetPchActive {
                        active: true,
                        show_cursor: true,
                    });
                }
            }

            if self.pch_pad_active {
                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    self.pch_pad_active = false;
                    self.pch_last_pos = None;
                    if let Some(h) = &self.handle {
                        h.send_tracking_cmd(TrackingControlCmd::SetPchActive {
                            active: false,
                            show_cursor: false,
                        });
                    }
                } else if let Some(h) = &self.handle {
                    if let Some(pos) = resp.hover_pos() {
                        let (dx, dy) = self
                            .pch_last_pos
                            .map(|p| (pos.x - p.x, pos.y - p.y))
                            .unwrap_or((0.0, 0.0));
                        self.pch_last_pos = Some(pos);
                        if dx.abs() > 0.2 || dy.abs() > 0.2 {
                            h.send_pch_input(InputDeviceEvent {
                                r#type: InputDeviceType::KInputDeviceMouse as i32,
                                keycode: 100,
                                down: false,
                                relative: Some(Vector { x: dx, y: dy, z: 0.0 }),
                                absolute: None,
                            });
                        }
                    }

                    if resp.hovered() {
                        ui.input(|i| {
                            for (btn, code) in [
                                (egui::PointerButton::Primary, 0i32),
                                (egui::PointerButton::Secondary, 1i32),
                                (egui::PointerButton::Middle, 2i32),
                            ] {
                                if i.pointer.button_pressed(btn) {
                                    h.send_pch_input(InputDeviceEvent {
                                        r#type: InputDeviceType::KInputDeviceMouse as i32,
                                        keycode: code,
                                        down: true,
                                        relative: None,
                                        absolute: None,
                                    });
                                }
                                if i.pointer.button_released(btn) {
                                    h.send_pch_input(InputDeviceEvent {
                                        r#type: InputDeviceType::KInputDeviceMouse as i32,
                                        keycode: code,
                                        down: false,
                                        relative: None,
                                        absolute: None,
                                    });
                                }
                            }
                            if i.raw_scroll_delta.y.abs() > 0.5 {
                                h.send_pch_input(InputDeviceEvent {
                                    r#type: InputDeviceType::KInputDeviceMouse as i32,
                                    keycode: 101,
                                    down: false,
                                    relative: Some(Vector {
                                        x: 0.0,
                                        y: i.raw_scroll_delta.y / 15.0,
                                        z: 0.0,
                                    }),
                                    absolute: None,
                                });
                            }
                        });
                    }
                }
            }
        });
    }

    fn render_face_eye_tab(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let vr = self.vr_hub.snapshot();

        ui.heading(
            RichText::new(tr(
                lang,
                "面捕、眼追与内置 VRCFaceTracking (VRCFT)",
                "Face Tracking, Eye Tracking & Built-in VRCFaceTracking (VRCFT)",
            ))
            .size(19.0)
            .strong(),
        );
        ui.add_space(8.0);

        card_frame().show(ui, |ui| {
            ui.label(
                RichText::new(tr(
                    lang,
                    "PICO 头显面捕/眼追协议开关 (实时下发)",
                    "PICO Headset Tracking Controls (Live RPC)",
                ))
                .size(15.0)
                .strong(),
            );
            ui.separator();

            let mut changed = false;
            ui.horizontal_wrapped(|ui| {
                changed |= ui
                    .checkbox(
                        &mut self.cfg.enable_face_tracking,
                        tr(lang, "启用面部追踪 (Face Tracking)", "Enable Face Tracking"),
                    )
                    .changed();
                ui.add_space(10.0);
                ui.label(tr(lang, "面捕模式:", "Face Mode:"));
                egui::ComboBox::from_id_salt("ft_mode_cb")
                    .selected_text(match self.cfg.face_tracking_mode {
                        FaceTrackingMode::FaceOnly => tr(lang, "Mode 1: 52 红外表情 (FT_only)", "Mode 1: 52 IR Face (FT_only)"),
                        FaceTrackingMode::HybridFaceAndLips => tr(lang, "Mode 2: 72 混合面捕+唇动 (推荐)", "Mode 2: 72 Hybrid Face+Lips (Recommended)"),
                        FaceTrackingMode::FaceAndLips => tr(lang, "Mode 4: 面捕 + 唇动 (无眼动位)", "Mode 4: Face + Lips (no eye bit)"),
                        FaceTrackingMode::LipsOnly => tr(lang, "Mode 8: 20 音频唇动", "Mode 8: 20 Audio Lips"),
                        FaceTrackingMode::Disabled => tr(lang, "已关闭", "Disabled"),
                    })
                    .show_ui(ui, |ui| {
                        changed |= ui
                            .selectable_value(
                                &mut self.cfg.face_tracking_mode,
                                FaceTrackingMode::HybridFaceAndLips,
                                tr(lang, "Mode 2: 72 混合面捕+唇动 (推荐)", "Mode 2: 72 Hybrid Face+Lips (Recommended)"),
                            )
                            .changed();
                        changed |= ui
                            .selectable_value(
                                &mut self.cfg.face_tracking_mode,
                                FaceTrackingMode::FaceOnly,
                                tr(lang, "Mode 1: 52 红外表情 (PICO Space Pro / 4 Pro)", "Mode 1: 52 IR Face (PICO Space Pro / 4 Pro)"),
                            )
                            .changed();
                        changed |= ui
                            .selectable_value(
                                &mut self.cfg.face_tracking_mode,
                                FaceTrackingMode::FaceAndLips,
                                tr(lang, "Mode 4: 面捕 + 唇动 (无眼动位)", "Mode 4: Face + Lips (no eye bit)"),
                            )
                            .changed();
                        changed |= ui
                            .selectable_value(
                                &mut self.cfg.face_tracking_mode,
                                FaceTrackingMode::LipsOnly,
                                tr(lang, "Mode 8: 20 音频唇动", "Mode 8: 20 Audio Lips"),
                            )
                            .changed();
                    });
            });

            ui.horizontal_wrapped(|ui| {
                changed |= ui
                    .checkbox(
                        &mut self.cfg.enable_eye_tracking,
                        tr(lang, "启用眼动追踪 (Eye Tracking + 2D 注视点)", "Enable Eye Tracking + 2D Gaze"),
                    )
                    .changed();
                ui.add_space(12.0);
                changed |= ui
                    .checkbox(
                        &mut self.cfg.enable_hand_tracking,
                        tr(lang, "启用裸手追踪 (Hand Tracking)", "Enable Hand Tracking"),
                    )
                    .changed();
            });

            if changed {
                self.push_tracking_live();
            }

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(tr(lang, "VRCFT 输出协议:", "VRCFT Output Protocol:"));
                let mut mode_changed = false;
                egui::ComboBox::from_id_salt("vrcft_out_mode_cb")
                    .selected_text(match self.cfg.vrcft_output_mode {
                        VrcftOutputMode::VrcftStandalone => tr(
                            lang,
                            "内置 VRCFT 直出 (UE v2 + OSCQuery，免装 VRCFT!)",
                            "Built-in VRCFT Standalone (UE v2 + OSCQuery, No VRCFT needed!)",
                        ),
                        VrcftOutputMode::ExternalVrcftUdp => tr(
                            lang,
                            "外部 VRCFT PICO UDP 桥接 (127.0.0.1:29763)",
                            "External VRCFT PICO UDP Bridge (127.0.0.1:29763)",
                        ),
                        VrcftOutputMode::Dual => tr(
                            lang,
                            "双模式同发 (内置直出 + 外部 VRCFT)",
                            "Dual Output (Standalone OSC + External VRCFT UDP)",
                        ),
                    })
                    .show_ui(ui, |ui| {
                        mode_changed |= ui
                            .selectable_value(
                                &mut self.cfg.vrcft_output_mode,
                                VrcftOutputMode::VrcftStandalone,
                                tr(
                                    lang,
                                    "内置 VRCFT 协议直出 (Unified Expressions v2 + OSCQuery，免装 VRCFT!)",
                                    "Built-in VRCFT Standalone (Unified Expressions v2 + OSCQuery)",
                                ),
                            )
                            .changed();
                        mode_changed |= ui
                            .selectable_value(
                                &mut self.cfg.vrcft_output_mode,
                                VrcftOutputMode::ExternalVrcftUdp,
                                tr(
                                    lang,
                                    "外部 VRCFT PICO UDP 桥接 (UDP 127.0.0.1:29763)",
                                    "External VRCFT PICO UDP Bridge (127.0.0.1:29763)",
                                ),
                            )
                            .changed();
                        mode_changed |= ui
                            .selectable_value(
                                &mut self.cfg.vrcft_output_mode,
                                VrcftOutputMode::Dual,
                                tr(
                                    lang,
                                    "双模式同发 (同时直出 VRChat OSC + 外部 VRCFT)",
                                    "Dual Output (VRChat OSC + External VRCFT UDP)",
                                ),
                            )
                            .changed();
                    });
                if mode_changed {
                    self.vr_hub.set_vrcft_mode(self.cfg.vrcft_output_mode);
                    self.set_toast(
                        tr(lang, "已切换 VRCFT 输出协议模式", "Updated VRCFT output protocol mode"),
                        true,
                    );
                }
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let osc_toggled = ui
                    .checkbox(
                        &mut self.cfg.osc_enabled,
                        tr(lang, "启用 VRChat OSC / VRCFT 输出", "Enable VRChat OSC / VRCFT Output"),
                    )
                    .changed();
                ui.label(tr(lang, "OSC 目标:", "OSC Target:"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.osc_target_input)
                        .desired_width(150.0),
                );
                if ui.button(tr(lang, "应用 OSC", "Apply OSC")).clicked() || osc_toggled {
                    match self.osc_target_input.trim().parse::<SocketAddr>() {
                        Ok(addr) => {
                            self.cfg.osc_target = addr;
                            self.vr_hub.set_osc_config(self.cfg.osc_enabled, addr);
                            self.set_toast(format!("OSC -> {addr}"), true);
                        }
                        Err(e) => self.set_toast(format!("Invalid OSC address: {e}"), false),
                    }
                }
            });
        });

        ui.add_space(10.0);

        ui.columns(2, |cols| {
            card_frame().show(&mut cols[0], |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tr(lang, "实时面部 Blendshapes (52 通道)", "Live Facial Blendshapes (52ch)"))
                            .size(14.5)
                            .strong(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        pill_badge(
                            ui,
                            if vr.face.active {
                                tr(lang, "数据活跃", "Active")
                            } else {
                                tr(lang, "等待数据", "Waiting")
                            },
                            if vr.face.active { STATUS_OK } else { TEXT_MUTED },
                        );
                    });
                });
                ui.separator();
                let key_indices = [7usize, 28, 38, 19, 21, 10, 34, 43, 51, 3, 1, 5];
                for idx in key_indices {
                    let name = PICO_BLENDSHAPE_NAMES[idx];
                    let val = vr.face.weight(idx);
                    ui.horizontal(|ui| {
                        ui.add_sized([130.0, 16.0], egui::Label::new(RichText::new(name).size(12.0)));
                        ui.add(
                            ProgressBar::new(val)
                                .desired_height(12.0)
                                .fill(ACCENT)
                                .text(format!("{:.0}%", val * 100.0)),
                        );
                    });
                }
            });

            card_frame().show(&mut cols[1], |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tr(lang, "实时眼动追踪与注视点", "Live Eye Tracking & 2D Gaze"))
                            .size(14.5)
                            .strong(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        pill_badge(
                            ui,
                            if vr.eye.active {
                                tr(lang, "眼追活跃", "Active")
                            } else {
                                tr(lang, "等待数据", "Waiting")
                            },
                            if vr.eye.active { STATUS_OK } else { TEXT_MUTED },
                        );
                    });
                });
                ui.separator();

                ui.horizontal(|ui| {
                    ui.label(tr(lang, "左眼睁开:", "Left Open:"));
                    ui.add(
                        ProgressBar::new(vr.eye.left_openness)
                            .desired_height(12.0)
                            .fill(ACCENT_BLUE)
                            .text(format!("{:.0}%", vr.eye.left_openness * 100.0)),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label(tr(lang, "右眼睁开:", "Right Open:"));
                    ui.add(
                        ProgressBar::new(vr.eye.right_openness)
                            .desired_height(12.0)
                            .fill(ACCENT_BLUE)
                            .text(format!("{:.0}%", vr.eye.right_openness * 100.0)),
                    );
                });
                ui.add_space(6.0);
                ui.label(format!(
                    "2D Gaze: L({:.2}, {:.2}) | R({:.2}, {:.2})",
                    vr.eye.left_gaze_2d[0],
                    vr.eye.left_gaze_2d[1],
                    vr.eye.right_gaze_2d[0],
                    vr.eye.right_gaze_2d[1]
                ));
                ui.add_space(8.0);

                let (rect, _) = ui.allocate_exact_size(Vec2::new(180.0, 140.0), Sense::hover());
                let painter = ui.painter_at(rect);
                painter.rect_filled(rect, CornerRadius::same(8), BG_APP);
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(8),
                    Stroke::new(1.0_f32, BORDER_CARD),
                    egui::StrokeKind::Inside,
                );
                let center = rect.center();
                painter.line_segment(
                    [Pos2::new(rect.left(), center.y), Pos2::new(rect.right(), center.y)],
                    Stroke::new(1.0_f32, Color32::from_rgb(40, 48, 64)),
                );
                painter.line_segment(
                    [Pos2::new(center.x, rect.top()), Pos2::new(center.x, rect.bottom())],
                    Stroke::new(1.0_f32, Color32::from_rgb(40, 48, 64)),
                );
                let gx = (0.5 * (vr.eye.left_gaze_2d[0] + vr.eye.right_gaze_2d[0])).clamp(0.0, 1.0);
                let gy = (0.5 * (vr.eye.left_gaze_2d[1] + vr.eye.right_gaze_2d[1])).clamp(0.0, 1.0);
                let dot = Pos2::new(
                    rect.left() + gx * rect.width(),
                    rect.top() + gy * rect.height(),
                );
                painter.circle_filled(dot, 7.0, ACCENT);
            });
        });

        ui.add_space(10.0);

        // Live Hand Tracking Passthrough card (OpenVR 31-bone skeleton + Space Pro gesture fallback)
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(tr(
                        lang,
                        "手部追踪透传 (SteamVR 31 骨骼 + Space Pro 无手柄手势交互)",
                        "Hand Tracking Passthrough (SteamVR 31-Bone Skeleton + Space Pro Gestures)",
                    ))
                    .size(14.5)
                    .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    pill_badge(
                        ui,
                        if vr.hand_tracking_active {
                            tr(lang, "手追活跃", "Hands Active")
                        } else {
                            tr(lang, "等待手追数据", "Waiting for Hands")
                        },
                        if vr.hand_tracking_active {
                            STATUS_OK
                        } else {
                            TEXT_MUTED
                        },
                    );
                });
            });
            ui.label(
                RichText::new(tr(
                    lang,
                    "无物理手柄时自动启用裸手控制：食指捏合=Trigger | 握拳/中指捏合=Grip | 无名指捏合=A/X | 小指捏合=菜单/仪表盘",
                    "Controller-less fallback: Index pinch=Trigger | Grasp/Middle pinch=Grip | Ring pinch=A/X | Little pinch=Menu/Dashboard",
                ))
                .size(11.5)
                .color(TEXT_MUTED),
            );
            ui.separator();

            ui.columns(2, |hcols| {
                for (col_idx, (title_zh, title_en, hand)) in [
                    ("左手 (Left Hand)", "Left Hand", &vr.left_hand),
                    ("右手 (Right Hand)", "Right Hand", &vr.right_hand),
                ]
                .into_iter()
                .enumerate()
                {
                    let ui = &mut hcols[col_idx];
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(tr(lang, title_zh, title_en)).strong());
                        ui.label(
                            RichText::new(format!(
                                "  {}/26 joints | {}",
                                hand.valid_joint_count(),
                                if hand.active { "Tracked" } else { "Idle" }
                            ))
                            .size(11.5)
                            .color(if hand.active { ACCENT } else { TEXT_MUTED }),
                        );
                    });
                    for (lbl, val) in [
                        ("Index Pinch (Trigger)", hand.pinch_index.max(hand.click_strength)),
                        ("Grasp / Mid (Grip)", hand.grasp_value.max(hand.pinch_middle)),
                        ("Ring Pinch (A/X)", hand.pinch_ring),
                        ("Little Pinch (Menu)", hand.pinch_little),
                    ] {
                        ui.horizontal(|ui| {
                            ui.add_sized([132.0, 15.0], egui::Label::new(RichText::new(lbl).size(11.5)));
                            ui.add(
                                ProgressBar::new(val.clamp(0.0, 1.0))
                                    .desired_height(11.0)
                                    .fill(ACCENT_BLUE)
                                    .text(format!("{:.0}%", val * 100.0)),
                            );
                        });
                    }
                }
            });
        });
    }

    fn render_steamvr_tab(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        if self.last_steamvr_poll.elapsed() > Duration::from_secs(2) {
            self.poll_steamvr_status_async();
        }
        let st = self.status.read().unwrap().clone();
        let captured = self.vr_hub.steamvr_frames_captured.load(Ordering::Relaxed);

        ui.heading(RichText::new(tr(lang, "SteamVR 集成与运行日志", "SteamVR Integration & Logs")).size(20.0).strong());
        ui.add_space(8.0);

        card_frame().show(ui, |ui| {
            ui.label(
                RichText::new(tr(
                    lang,
                    "SteamVR Linux Direct-Mode 原生采集状态",
                    "SteamVR Linux Native Direct-Mode Capture Status",
                ))
                .size(15.0)
                .strong(),
            );
            ui.label(
                RichText::new(tr(
                    lang,
                    "基于 OpenVR IVRDriverDirectModeComponent_009 + IVRIPCResourceManagerClient_003 (零 Vulkan Layer 注入，兼容 NixOS 沙箱与 NVIDIA RTX)",
                    "Built on OpenVR IVRDriverDirectModeComponent_009 + IVRIPCResourceManagerClient_003 (zero Vulkan layer injection; NixOS sandbox & NVIDIA RTX ready)",
                ))
                .size(11.5)
                .color(TEXT_MUTED),
            );
            ui.separator();

            ui.horizontal_wrapped(|ui| {
                status_chip(ui, "vrserver", self.steamvr_status.vrserver_running);
                status_chip(
                    ui,
                    tr(lang, "驱动已安装", "Driver Installed"),
                    self.steamvr_status.driver_installed,
                );
                status_chip(
                    ui,
                    tr(lang, "openvrpaths 已注册", "Registered"),
                    self.steamvr_status.driver_registered,
                );
                status_chip(
                    ui,
                    tr(lang, "驱动 Socket 已连", "Driver Socket"),
                    st.steamvr_driver_connected,
                );
                status_chip(
                    ui,
                    &if lang == Lang::Zh {
                        format!("已采集 {captured} 帧")
                    } else {
                        format!("Captured {captured} frames")
                    },
                    captured > 0,
                );
                if self.steamvr_status.vk_layer_installed {
                    status_chip(ui, tr(lang, "旧版 VK Layer", "Fallback VK Layer"), true);
                }
            });

            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button(tr(
                        lang,
                        "安装并注册 SteamVR 驱动 (Direct Mode 推荐)",
                        "Install & Register SteamVR Driver (Direct Mode)",
                    ))
                    .clicked()
                {
                    let (ew, eh) = self.cfg.effective_vr_resolution();
                    let eff_fps = self.cfg.effective_vr_fps();
                    let dm = self.cfg.effective_dp_mode();
                    let _ = write_driver_full_config(ew, eh, eff_fps, dm, self.cfg.dpvr_rotation);
                    match install_and_register_steamvr(false) {
                        Ok(msg) => {
                            self.poll_steamvr_status_async();
                            self.set_toast(msg, true);
                        }
                        Err(e) => self.set_toast(format!("{e}"), false),
                    }
                }
                if ui
                    .button(tr(lang, "安装 + 旧版 Vulkan Layer", "Install + Legacy Vulkan Layer"))
                    .clicked()
                {
                    let (ew, eh) = self.cfg.effective_vr_resolution();
                    let eff_fps = self.cfg.effective_vr_fps();
                    let dm = self.cfg.effective_dp_mode();
                    let _ = write_driver_full_config(ew, eh, eff_fps, dm, self.cfg.dpvr_rotation);
                    match install_and_register_steamvr(true) {
                        Ok(msg) => {
                            self.poll_steamvr_status_async();
                            self.set_toast(msg, true);
                        }
                        Err(e) => self.set_toast(format!("{e}"), false),
                    }
                }
                if ui
                    .button(tr(lang, "取消注册驱动", "Unregister Driver"))
                    .clicked()
                {
                    match unregister_steamvr() {
                        Ok(msg) => {
                            self.poll_steamvr_status_async();
                            self.set_toast(msg, true);
                        }
                        Err(e) => self.set_toast(format!("{e}"), false),
                    }
                }
                if ui.button(tr(lang, "启动 SteamVR", "Launch SteamVR")).clicked() {
                    match launch_steamvr() {
                        Ok(()) => self.set_toast(tr(lang, "已触发启动 SteamVR", "Launched SteamVR"), true),
                        Err(e) => self.set_toast(format!("{e}"), false),
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .button(tr(lang, "测试左手柄震动", "Test Left Haptic"))
                    .clicked()
                {
                    if let Some(h) = &self.handle {
                        h.trigger_test_haptic(SideType::KSideLeft as i32, 0.7, 0.25);
                        self.set_toast(tr(lang, "已发送左手柄震动事件", "Sent left controller haptic pulse"), true);
                    }
                }
                if ui
                    .button(tr(lang, "测试右手柄震动", "Test Right Haptic"))
                    .clicked()
                {
                    if let Some(h) = &self.handle {
                        h.trigger_test_haptic(SideType::KSideRight as i32, 0.7, 0.25);
                        self.set_toast(tr(lang, "已发送右手柄震动事件", "Sent right controller haptic pulse"), true);
                    }
                }
            });
        });

        ui.add_space(10.0);

        card_frame().show(ui, |ui| {
            ui.label(
                RichText::new(tr(lang, "实时运行日志 (English)", "Live Runtime Logs"))
                    .size(14.5)
                    .strong(),
            );
            ui.separator();
            ScrollArea::vertical()
                .max_height(240.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    if st.logs.is_empty() {
                        ui.label(RichText::new("No logs yet").color(TEXT_MUTED));
                    } else {
                        for line in &st.logs {
                            ui.label(
                                RichText::new(line)
                                    .monospace()
                                    .size(12.0)
                                    .color(Color32::from_rgb(203, 213, 225)),
                            );
                        }
                    }
                });
        });
    }
}

impl eframe::App for PicoGuiApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_service();
        self.vr_hub.shutdown();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Drain background task results without ever blocking the UI thread
        while let Ok(ev) = self.ui_rx.try_recv() {
            match ev {
                GuiAsyncEvent::SteamVrStatus(st) => {
                    self.steamvr_status = st;
                    self.steamvr_poll_inflight = false;
                }
                GuiAsyncEvent::Displays(displays) => {
                    self.displays_edit = displays.clone();
                    if let Ok(mut g) = self.status.write() {
                        g.displays = displays;
                        g.displays_revision = g.displays_revision.wrapping_add(1);
                        self.displays_rev = g.displays_revision;
                    }
                }
                GuiAsyncEvent::Toast(msg, ok) => {
                    self.set_toast(msg, ok);
                }
            }
        }

        // Auto-clear portal handle if user denied permission or portal thread exited
        if self.pch_portal.as_ref().is_some_and(|p| !p.is_alive()) {
            self.pch_portal = None;
        }

        // Release fallback control pad automatically when navigating away from PCH tab
        if self.tab != NavTab::PchLayout && self.pch_pad_active {
            self.pch_pad_active = false;
            self.pch_last_pos = None;
            if let Some(h) = &self.handle {
                h.send_tracking_cmd(TrackingControlCmd::SetPchActive {
                    active: false,
                    show_cursor: false,
                });
            }
        }

        self.render_sidebar(ctx);

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG_APP)
                    .inner_margin(Margin::symmetric(20, 16)),
            )
            .show(ctx, |ui| {
                if let Some((msg, ok, ts)) = &self.toast_msg {
                    if ts.elapsed() < Duration::from_secs(4) {
                        let fill = if *ok {
                            Color32::from_rgb(20, 62, 52)
                        } else {
                            Color32::from_rgb(90, 26, 26)
                        };
                        Frame::new()
                            .fill(fill)
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.label(RichText::new(msg).color(Color32::WHITE));
                            });
                        ui.add_space(8.0);
                    } else {
                        self.toast_msg = None;
                    }
                }

                ScrollArea::vertical().show(ui, |ui| match self.tab {
                    NavTab::Device => self.render_device_tab(ui),
                    NavTab::Streaming => self.render_streaming_tab(ui),
                    NavTab::PchLayout => self.render_pch_layout_tab(ui),
                    NavTab::FaceEye => self.render_face_eye_tab(ui),
                    NavTab::SteamVr => self.render_steamvr_tab(ui),
                });
            });

        ctx.request_repaint_after(Duration::from_millis(50));
    }
}

#[inline]
fn tr(lang: Lang, zh: &'static str, en: &'static str) -> &'static str {
    match lang {
        Lang::Zh => zh,
        Lang::En => en,
    }
}

fn card_frame() -> Frame {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_CARD))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(14))
}

fn nav_button(ui: &mut egui::Ui, current: &mut NavTab, target: NavTab, label: &str) {
    let active = *current == target;
    let fill = if active {
        Color32::from_rgb(33, 52, 66)
    } else {
        Color32::TRANSPARENT
    };
    let text_color = if active { ACCENT } else { Color32::from_rgb(203, 213, 225) };
    if ui
        .add_sized(
            [ui.available_width(), 36.0],
            egui::Button::new(RichText::new(label).size(14.0).color(text_color))
                .fill(fill)
                .corner_radius(CornerRadius::same(8)),
        )
        .clicked()
    {
        *current = target;
    }
}

fn pill_badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    Frame::new()
        .fill(Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 32))
        .stroke(Stroke::new(1.0_f32, color))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.5).strong().color(color));
        });
}

fn status_chip(ui: &mut egui::Ui, label: &str, ok: bool) {
    let color = if ok { STATUS_OK } else { STATUS_WARN };
    let prefix = if ok { "● " } else { "○ " };
    pill_badge(ui, &format!("{prefix}{label}"), color);
}

fn kv(ui: &mut egui::Ui, key: &str, val: &str) {
    ui.label(RichText::new(key).color(TEXT_MUTED));
    ui.label(RichText::new(val).strong());
}

fn apply_dark_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_APP;
    visuals.panel_fill = BG_APP;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.selection.bg_fill = Color32::from_rgb(20, 83, 77);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    ctx.set_visuals(visuals);
}

/// Find and load a TrueType/TTC CJK font on Linux/NixOS (skipping CFF2 OpenType fonts).
fn install_cjk_fonts(ctx: &egui::Context) {
    let mut candidates: Vec<PathBuf> = Vec::new();
    // 1. Highest priority: bundled/configured TrueType CJK font (set by Nix package wrapper)
    if let Ok(env_font) = std::env::var("PICO_CONNECT_CJK_FONT") {
        let p = PathBuf::from(env_font.trim());
        if p.exists() {
            candidates.push(p);
        }
    }
    // 2. Fallback: system fontconfig lookup + common TrueType CJK locations
    if let Ok(out) = Command::new("fc-list")
        .args([":lang=zh", "-f", "%{file}\n"])
        .output()
    {
        if out.status.success() {
            let mut fc_fonts: Vec<PathBuf> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|l| PathBuf::from(l.trim()))
                .filter(|p| p.exists())
                .collect();
            fc_fonts.sort_by_key(|p| {
                let s = p.to_string_lossy().to_lowercase();
                if s.contains("wqy") || s.contains("microhei") {
                    0
                } else if s.contains("sarasa") || s.contains("droidsansfallback") {
                    1
                } else if s.ends_with(".ttf") {
                    2
                } else {
                    3
                }
            });
            candidates.extend(fc_fonts);
        }
    }
    for fallback in [
        "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
    ] {
        let p = PathBuf::from(fallback);
        if p.exists() {
            candidates.push(p);
        }
    }

    for path in candidates {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if bytes.len() < 12 {
            continue;
        }
        let is_ttf = &bytes[..4] == b"\x00\x01\x00\x00";
        let is_ttc = &bytes[..4] == b"ttcf";
        if !is_ttf && !is_ttc {
            continue;
        }
        if is_ttc && bytes.len() > 20 {
            let off0 = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
            if off0 + 4 <= bytes.len() && &bytes[off0..off0 + 4] == b"OTTO" {
                continue;
            }
        }
        let mut fonts = FontDefinitions::default();
        fonts
            .font_data
            .insert("cjk".to_owned(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .push("cjk".to_owned());
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .push("cjk".to_owned());
        ctx.set_fonts(fonts);
        return;
    }
}

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "pico_connect_linux=info".into()),
        )
        .init();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PICO Connect Linux")
            .with_inner_size([1060.0, 720.0])
            .with_min_inner_size([860.0, 580.0]),
        ..Default::default()
    };

    eframe::run_native(
        "PICO Connect Linux",
        options,
        Box::new(|cc| Ok(Box::new(PicoGuiApp::new(cc)))),
    )
}
