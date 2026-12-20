//! PICO Connect control panel (Rune).

mod actions;
mod demo;
mod pages;
mod settings;
mod state;
mod tray;
mod ui;

use std::time::Duration;

use rune::{AppSpec, Cx, El, KeyEvent, ScrollSpec, Tx, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit, SegmentedControl};

use state::{Gui, Lang, Page};
use ui::{
    I_DESKTOP, I_DP, I_FACE, I_LOGS, I_MARK, I_OVERVIEW, I_POWER, I_STREAM, I_VR, dot, icon_el,
    tone_color,
};

fn page_icon(p: Page) -> &'static rune::Icon {
    match p {
        Page::Overview => &I_OVERVIEW,
        Page::Stream => &I_STREAM,
        Page::DpVr => &I_DP,
        Page::Desktop => &I_DESKTOP,
        Page::Tracking => &I_FACE,
        Page::SteamVr => &I_VR,
        Page::Logs => &I_LOGS,
    }
}

fn sidebar(s: &Gui, k: &Kit) -> El {
    let (status, tone) = pages::overview::status_line(s);
    let brand = row()
        .gap(10.0)
        .center_y()
        .px(6.0)
        .child(
            row()
                .size(30.0, 30.0)
                .radius(9.0)
                .center()
                .linear_gradient(
                    135.0,
                    [(0.0, k.c.bg_accent), (1.0, k.c.bg_accent.alpha(0.7))],
                )
                .child(icon_el(&I_MARK, 18.0, rune::Color::WHITE)),
        )
        .child(
            rune::col()
                .gap(2.0)
                .child(
                    text("PICO Connect")
                        .font(rune::tok::TextStyle::new(14.0, 640.0))
                        .color(k.c.text_strong),
                )
                .child(
                    row()
                        .gap(6.0)
                        .center_y()
                        .child(dot(tone_color(k, tone), 6.0))
                        .child(text(status).font(k.ty.small).color(k.c.text_muted)),
                ),
        );

    let nav = rune::col().w_full().gap(2.0).children(
        Page::ALL
            .iter()
            .filter(|p| p.applies_to(s.features()))
            .map(|&p| {
                let sel = s.page == p;
                let ink = if sel { k.c.text_strong } else { k.c.text_muted };
                row()
                    .w_full()
                    .h(34.0)
                    .px(10.0)
                    .gap(10.0)
                    .center_y()
                    .radius(8.0)
                    .fill(if sel {
                        k.c.layer_03
                    } else {
                        rune::Color::TRANSPARENT
                    })
                    .hover_fill(if sel { k.c.layer_03 } else { k.c.hover })
                    .child(icon_el(
                        page_icon(p),
                        16.0,
                        if sel { k.c.icon_accent } else { k.c.icon_muted },
                    ))
                    .child(
                        text(p.label(s.lang))
                            .font(if sel { k.ty.ui_medium } else { k.ty.ui })
                            .color(ink),
                    )
                    .on_press(move |s: &mut Gui| {
                        s.page = p;
                        s.open = None;
                    })
                    .key(format!("nav-{p:?}"))
            }),
    );

    let running = s.running();
    let service = Button::new(if running {
        s.t("停止服务", "Stop service")
    } else {
        s.t("启动服务", "Start service")
    })
    .variant(if running {
        ButtonVariant::Outline
    } else {
        ButtonVariant::Submit
    })
    .icon(&I_POWER)
    .on_press(|s: &mut Gui| {
        if s.running() {
            s.stop_service()
        } else {
            s.start_service()
        }
    })
    .build(k)
    .w_full()
    .key("service");
    let lang = SegmentedControl::new(
        &["中文", "English"],
        Some(if s.lang == Lang::Zh { 0 } else { 1 }),
    )
    .width(Some(204.0))
    .on_pick(|s: &mut Gui, i, _: &mut Tx| {
        s.lang = if i == 0 { Lang::Zh } else { Lang::En };
        if let Some(tray) = &s.tray {
            tray.set_menu(tray::menu(s.lang));
        }
    })
    .build(k)
    .key("lang");
    let tray_controls = s.tray.as_ref().map(|tray| {
        let hint = if tray.host_shown() == Some(true) {
            s.t("关窗后保留在托盘", "Closing keeps the app in the tray")
        } else {
            s.t("托盘不可用，关窗即退出", "No tray; closing exits")
        };
        col()
            .w_full()
            .items_center()
            .child(text(hint).font(k.ty.small).color(k.c.text_muted))
            .child(
                Button::new(s.t("退出 PICO Connect", "Quit PICO Connect"))
                    .variant(ButtonVariant::Ghost)
                    .on_press_tx(|_: &mut Gui, tx: &mut Tx| tx.quit())
                    .build(k)
                    .w_full()
                    .key("quit"),
            )
    });

    rune::col()
        .w(228.0)
        .h_full()
        .fill(k.c.bg_deep)
        .border_sides([0.0, 1.0, 0.0, 0.0], k.c.border_weak)
        .px(12.0)
        .pt(22.0)
        .pb(14.0)
        .gap(6.0)
        .child(brand)
        .child(rune::el().h(18.0))
        .child(nav)
        .child(spacer())
        .child(
            rune::col()
                .w_full()
                .gap(10.0)
                .child(service)
                .children(tray_controls)
                .child(lang),
        )
}

fn toast(s: &Gui, k: &Kit) -> Option<El> {
    let t = s.toast.as_ref()?;
    let c = if t.ok {
        k.c.success.icon
    } else {
        k.c.danger.icon
    };
    Some(
        row()
            .pin(None, None, Some(24.0), Some(24.0))
            .max_w(460.0)
            .gap(10.0)
            .center_y()
            .px(14.0)
            .py(11.0)
            .radius(10.0)
            .fill(k.c.bg_inverse)
            .shadow(8.0, 24.0, rune::Color::BLACK.alpha(0.25))
            .child(dot(c, 8.0))
            .child(text(t.msg.clone()).font(k.ty.ui).color(k.c.text_inverse))
            .key("toast"),
    )
}

fn view(s: &Gui, cx: &mut Cx<Gui>) -> El {
    let k = ui::kit(cx.system_dark());
    let mut layer = Vec::new();
    // A page that does not apply to the connected headset falls back to the overview.
    let page_shown = if s.page.applies_to(s.features()) {
        s.page
    } else {
        Page::Overview
    };
    let body = match page_shown {
        Page::Overview => pages::overview::view(s, k),
        Page::Stream => pages::stream::view(s, k, &mut layer),
        Page::DpVr => pages::dpvr::view(s, k),
        Page::Desktop => pages::desktop::view(s, k),
        Page::Tracking => pages::tracking::view(s, k, &mut layer),
        Page::SteamVr => pages::steamvr::view(s, k),
        Page::Logs => pages::logs::view(s, k),
    };
    let main = if s.page == Page::Logs {
        col().grow(1.0).h_full().min_w(0.0).child(body)
    } else {
        col()
            .grow(1.0)
            .h_full()
            .min_w(0.0)
            .scroll(ScrollSpec::default())
            .child(col().w_full().items_center().child(body))
            .key(format!("page-{:?}", s.page))
    };
    let shell = row()
        .w_full()
        .h_full()
        .fill(k.c.bg_base)
        .child(sidebar(s, k))
        .child(main);
    layer.extend(toast(s, k));
    rune_kit::root(shell, layer)
}

fn poll(s: &mut Gui, t: f64, tx: &mut Tx) -> bool {
    s.tick(t);
    tx.wake_after(Duration::from_millis(100));
    true
}

fn on_key(s: &mut Gui, ev: &KeyEvent, _: &mut Tx) -> bool {
    pages::desktop::on_key(s, ev)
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
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("PICO Connect", (1120.0, 760.0), init, view)
    };
    tray::run(rune::App::new(spec).on_quit(on_quit));
}
