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
    I_DESKTOP, I_DP, I_FACE, I_LOGS, I_MARK, I_OVERVIEW, I_STREAM, I_VR, dot, icon_el, tone_color,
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

// Keep all seven links on the longest pages visible at the minimum window size.
const COMPACT_HEIGHT: f32 = 750.0;
const SECTION_INSET: f32 = 16.0;
// The scroll spring approaches its target over several frames.
const SCROLL_TOLERANCE: f32 = 4.0;

fn section_index(s: &Gui, k: &Kit, cx: &Cx<Gui>, sections: &[(&'static str, &'static str)]) -> El {
    let indent = if s.page == Page::Stream { 41.0 } else { 25.0 };
    let viewport = format!("page-{:?}", s.page);
    let height = cx.window_size().1;
    let compact = height < COMPACT_HEIGHT;
    let max_y = (cx.layout_size("page-content").map_or(0.0, |r| r[1]) - height).max(0.0);
    let at_end = max_y > 0.0
        && cx.window_layout_with("page-content", move |r| {
            r[1] + r[3] <= height + SCROLL_TOLERANCE
        }) == Some(true);
    // Layout coordinates don't change as the page scrolls. The window-space
    // predicate only invalidates the view as a heading crosses the top inset.
    let mut selected = 0;
    let mut offsets = Vec::with_capacity(sections.len());
    for (i, &(key, _)) in sections.iter().enumerate() {
        let y = if i == 0 {
            0.0
        } else {
            cx.layout_with(key, |r| r[1]).unwrap_or(0.0) - SECTION_INSET
        };
        offsets.push(y.max(0.0).min(max_y));
        if cx.window_layout_with(key, |r| r[1] <= SECTION_INSET + SCROLL_TOLERANCE) == Some(true) {
            selected = i;
        }
    }
    if at_end || max_y == 0.0 {
        selected = sections
            .iter()
            .enumerate()
            .position(|(i, &(key, _))| Some(key) == s.last_jump && offsets[i] == max_y)
            .unwrap_or(if at_end { sections.len() - 1 } else { 0 });
    }
    col()
        .w_full()
        .children(sections.iter().enumerate().map(|(i, &(key, label))| {
            let active = i == selected;
            let viewport = viewport.clone();
            let y = offsets[i];
            let link = row()
                .w_full()
                .h(if compact { 21.0 } else { 26.0 })
                .center_y()
                .gap(8.0)
                .pl(indent)
                .radius(6.0)
                .hover_fill(k.c.hover)
                .child(rune::el().size(3.0, 14.0).radius(1.5).fill(if active {
                    k.c.bg_accent
                } else {
                    rune::Color::TRANSPARENT
                }))
                .child(
                    text(label)
                        .font(if active { k.ty.ui_medium } else { k.ty.ui })
                        .color(if active {
                            k.c.text_accent
                        } else {
                            k.c.text_muted
                        }),
                )
                .on_press_tx(move |s: &mut Gui, tx| {
                    s.open = None;
                    s.last_jump = Some(key);
                    tx.scroll_to(&viewport, 0.0, y);
                })
                .focusable(true)
                .press_on_return()
                .label(label)
                .key(format!("jump-{key}"));
            if active {
                link.current(rune::Current::Location)
            } else {
                link
            }
        }))
        .key(format!("index-{:?}", s.page))
}

fn sidebar(
    s: &Gui,
    k: &Kit,
    layer: &mut Vec<El>,
    cx: &Cx<Gui>,
    sections: &[(&'static str, &'static str)],
) -> El {
    let compact = cx.window_size().1 < COMPACT_HEIGHT;
    let (status, tone) = pages::overview::status_line(s);
    let short = cx.window_size().1 < 650.0;
    let mut brand = row()
        .w_full()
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

    let search = if short {
        brand = brand.child(spacer()).child(search::button(s, k, true));
        rune::el().h(2.0)
    } else {
        search::button(s, k, false)
    };
    let nav = rune::col()
        .w_full()
        .gap(if compact { 1.0 } else { 2.0 })
        .children(s.visible_pages().map(|p| {
            let sel = s.page == p;
            let ink = if sel { k.c.text_strong } else { k.c.text_muted };
            let link = row()
                .w_full()
                .h(if compact { 27.0 } else { 34.0 })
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
                .on_press_tx(move |s: &mut Gui, tx| navigate(s, p, tx))
                .focusable(true)
                .press_on_return()
                .label(p.label(s.lang))
                .key(format!("nav-{p:?}"));
            if sel && p == Page::Stream {
                let children = pages::stream::StreamTab::ALL.into_iter().map(|tab| {
                    let active = tab == s.stream_tab;
                    let label = tab.label(s);
                    let child = row()
                        .w_full()
                        .h(if short { 22.0 } else if compact { 25.0 } else { 29.0 })
                        .px(25.0)
                        .gap(8.0)
                        .center_y()
                        .radius(6.0)
                        .hover_fill(k.c.hover)
                        .child(rune::el().size(3.0, 14.0).radius(1.5).fill(
                            if active { k.c.bg_accent } else { k.c.border_weak },
                        ))
                        .child(text(label)
                            .font(if active { k.ty.ui_medium } else { k.ty.ui })
                            .color(if active { k.c.text_accent } else { k.c.text_muted }))
                        .on_press_tx(move |s: &mut Gui, tx| {
                            s.stream_tab = tab;
                            navigate(s, Page::Stream, tx);
                        })
                        .focusable(true)
                        .press_on_return()
                        .label(label)
                        .key(format!("nav-Stream-{tab:?}"));
                    if active {
                        col().w_full()
                            .child(child.current(rune::Current::Page))
                            .child(section_index(s, k, cx, sections))
                    } else {
                        child
                    }
                });
                col().w_full().child(link).children(children)
            } else if sel && sections.len() > 1 {
                col().w_full()
                    .child(link.current(rune::Current::Page))
                    .child(section_index(s, k, cx, sections))
            } else if sel {
                link.current(rune::Current::Page)
            } else {
                link
            }
        }));

    let service = feedback::service_buttons(s, k);
    let lang = SegmentedControl::new(
        &["中文", "English"],
        Some(if s.lang == Lang::Zh { 0 } else { 1 }),
    )
    .width(Some(204.0))
    .on_pick(|s: &mut Gui, i, _: &mut Tx| {
        s.lang = if i == 0 { Lang::Zh } else { Lang::En };
        s.lang.sync_locale();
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
        .pt(if compact { 14.0 } else { 22.0 })
        .pb(14.0)
        .gap(6.0)
        .child(brand)
        .child(search)
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(nav)
                .key("sidebar-nav"),
        )
        .child(
            rune::col()
                .w_full()
                .gap(if compact { 8.0 } else { 10.0 })
                .child(pages::protocol::selector(s, k, layer))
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
            .child(
                text(t.msg.clone())
                    .font(k.ty.ui)
                    .color(k.c.text_inverse)
                    .max_w(380.0)
                    .wrap()
                    .role(if t.ok { "status" } else { "alert" }),
            )
            .child(
                row()
                    .size(20.0, 20.0)
                    .center()
                    .radius(5.0)
                    .hover_fill(k.c.text_inverse.alpha(0.12))
                    .child(text("×").font(k.ty.body_medium).color(k.c.text_inverse))
                    .label(s.t("关闭提示", "Dismiss message"))
                    .on_press(|s: &mut Gui| s.toast = None)
                    .key("dismiss-toast"),
            )
            .key("toast"),
    )
}

fn navigate(s: &mut Gui, page: Page, tx: &mut Tx) {
    if s.page == page && page != Page::Logs {
        tx.scroll_to(format!("page-{page:?}"), 0.0, 0.0);
    }
    s.set_page(page);
}

fn page_content(s: &Gui, k: &Kit, page: Page, layer: &mut Vec<El>) -> ui::PageContent {
    match page {
        Page::Overview => pages::overview::view(s, k),
        Page::Stream => pages::stream::view(s, k, layer),
        Page::DpVr => pages::dpvr::view(s, k),
        Page::Desktop => pages::desktop::view(s, k, layer),
        Page::Tracking => pages::tracking::view(s, k, layer),
        Page::SteamVr => pages::steamvr::view(s, k),
        Page::Logs => ui::PageContent {
            body: pages::logs::view(s, k),
            sections: vec![],
        },
    }
}

fn view(s: &Gui, cx: &mut Cx<Gui>) -> El {
    let k = ui::kit(cx.system_dark());
    let mut layer = Vec::new();
    let ui::PageContent { body, sections } = page_content(s, k, s.page, &mut layer);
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
        .child(sidebar(s, k, &mut layer, cx, &sections))
        .child(main);
    if !s.finder.open && s.confirm.is_none() {
        layer.extend(toast(s, k));
    }
    search::dialog(s, k, &mut layer);
    feedback::dialog(s, k, &mut layer);
    rune_kit::root(shell, layer)
}

fn poll_interval_ms(s: &Gui) -> u64 {
    let live_preview = s.page == Page::Overview
        && s.st.connected_peer.is_some()
        && (s.vr.left_controller_pose.active || s.vr.right_controller_pose.active
            || s.vr.left_controller.active || s.vr.right_controller.active);
    if live_preview { return 33; }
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

fn poll(s: &mut Gui, t: f64, tx: &mut Tx) -> bool {
    let dirty = s.tick(t);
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
    let rune::Key::Command(n @ '1'..='7') = ev.key else {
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
    tray::run(rune::App::new(spec).on_quit(on_quit));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn ui_idle_poll_reduces_only_disconnected_quiet_status_rate() {
        let mut s = Gui::new(true);
        assert_eq!(poll_interval_ms(&s), 100);
        s.demo = false;
        assert_eq!(poll_interval_ms(&s), 500);
        s.settings_dirty_since = Some(0.0);
        assert_eq!(poll_interval_ms(&s), 100);
        s.settings_dirty_since = None;
        s.core.service_busy = true;
        assert_eq!(poll_interval_ms(&s), 100);
        s.core.service_busy = false;
        s.toast("warning", false);
        assert_eq!(poll_interval_ms(&s), 100);
        s.toast = None;
        demo::fill(&mut s);
        assert!(s.st.connected_peer.is_some());
        s.page = Page::Overview;
        s.vr.left_controller_pose.active = true;
        assert_eq!(poll_interval_ms(&s), 33);
        s.page = Page::Desktop;
        assert_eq!(poll_interval_ms(&s), 100);
    }

    fn scene(name: &str) -> Runtime<Gui> {
        let mut gui = Gui::new(true);
        demo::fill(&mut gui);
        let &(_, setup) = demo::SCENES.iter().find(|(id, _)| *id == name).unwrap();
        setup(&mut gui);
        gui.lang = Lang::En;
        let mut rt = Runtime::new(gui, view, (900.0, 600.0), Env::new(true, 1.0));
        // Inspect the final scroll position, not a frame partway through a glide.
        rt.set_system_reduced_motion(true);
        rt
    }

    fn settle(rt: &mut Runtime<Gui>) {
        rt.settle_all();
        rt.frame(1.0 / 60.0);
    }

    fn element(rt: &Runtime<Gui>, key: &str) -> rune::ElementInfo {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
            .unwrap_or_else(|| panic!("missing {key}"))
    }

    fn press(rt: &mut Runtime<Gui>, key: rune::Key) {
        rt.key(KeyEvent {
            key,
            mods: Default::default(),
        });
        settle(rt);
    }

    #[test]
    fn selecting_10_6_hides_dpvr_and_leaves_its_settings_intact() {
        use pico_connect_linux::session::DEFAULT_APP_VERSION;

        let mut rt = scene("dpvr");
        settle(&mut rt);
        for version in ["10.6.6", "10.6.7"] {
            assert!(rt.find("nav-DpVr").is_some());
            rt.click("jump-dp-panel");
            settle(&mut rt);
            rt.click("global-protocol-version-trigger");
            settle(&mut rt);
            rt.click(&format!("global-protocol-version-option-{version}"));
            settle(&mut rt);
            assert_eq!(rt.state.cfg.app_version_name.as_deref(), Some(version));
            assert!(rt.find("nav-DpVr").is_none());
            assert_eq!(rt.state.page, Page::Stream);
            assert!(rt.state.last_jump.is_none());
            assert!(rt.state.cfg.dpvr_mode);

            rt.click("global-protocol-version-trigger");
            settle(&mut rt);
            rt.click(&format!(
                "global-protocol-version-option-{DEFAULT_APP_VERSION}"
            ));
            settle(&mut rt);
            assert!(rt.find("nav-DpVr").is_some());
            rt.click("nav-DpVr");
            settle(&mut rt);
            assert_eq!(rt.state.page, Page::DpVr);
        }
    }

    #[test]
    fn auto_detected_10_6_hides_dpvr_from_navigation_and_search() {
        use rune::Key;
        let mut rt = scene("dpvr");
        settle(&mut rt);
        rt.click("find-settings");
        settle(&mut rt);
        press(&mut rt, Key::Text("DP-VR".into()));
        assert!(rt.find("find-result-0").is_some());
        rt.update(|s, _| {
            s.st.connected_peer.as_mut().unwrap().hmd_name = "PICO 4 Ultra".into();
            s.tick(1.0);
        });
        settle(&mut rt);
        assert_eq!(rt.state.page, Page::Stream);
        assert!(rt.find("nav-DpVr").is_none());
        assert!(rt.find("find-empty").is_some());
        press(&mut rt, Key::Command('3'));
        assert!(rt.state.finder.open);
        assert_eq!(rt.state.page, Page::Stream);
    }

    #[test]
    fn finder_accepts_typing_immediately_and_jumps_to_a_control_on_another_page() {
        use rune::Key;
        let mut rt = scene("overview");
        settle(&mut rt);
        rt.click("find-settings");
        settle(&mut rt);
        press(&mut rt, Key::Text("光标".into()));
        assert!(rt.find("find-result-0").is_some());
        assert!(rt.find("find-result-1").is_none());
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.page, Page::Desktop);
        assert_eq!(rt.state.last_jump, Some("desktop-mouse"));
        let r = rt.presented("cursor-policy").unwrap().0;
        assert!(r[1] >= 0.0 && r[1] + r[3] < 600.0, "{r:?}");
        assert!(!rt.state.finder.open);
    }

    #[test]
    fn finder_filters_by_capability_and_supports_escape_and_arrow_keys() {
        use rune::Key;
        let mut rt = scene("p4u");
        settle(&mut rt);
        rt.click("find-settings");
        settle(&mut rt);
        press(&mut rt, Key::Text("edge crossing".into()));
        assert!(rt.find("find-empty").is_some());
        press(&mut rt, Key::Enter);
        assert!(rt.state.finder.open);
        press(&mut rt, Key::Escape);
        assert!(!rt.state.finder.open);
        assert_eq!(rt.state.page, Page::Desktop);
        rt.click("find-settings");
        settle(&mut rt);
        press(&mut rt, Key::Text("BITRATE".into()));
        // Wrap to desktop bitrate, then move back to adaptive VR bitrate.
        press(&mut rt, Key::Up);
        press(&mut rt, Key::Up);
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.page, Page::Stream);
        assert_eq!(rt.state.last_jump, Some("stream-picture"));
        let r = rt.presented("adaptive-bitrate").unwrap().0;
        assert!(r[1] >= 0.0 && r[1] + r[3] < 600.0, "{r:?}");
        rt.click("find-settings");
        settle(&mut rt);
        press(&mut rt, Key::Command('7'));
        assert_eq!(rt.state.page, Page::Logs);
        assert!(!rt.state.finder.open);
    }

    #[test]
    fn overview_reports_the_active_encoder_not_an_installed_gpu_sensor() {
        use pico_connect_linux::{
            desktop::nvidia_budget::GpuSample,
            media::{encoder::EncoderBackend, gpu::DesktopEncoderDevice},
            runtime::DesktopEncoderStatus,
        };
        let mut rt = scene("overview");
        rt.state.st.connected_peers.values_mut().for_each(|p| p.vr_streaming = false);
        rt.state.st.host_gpu_telemetry = Some(GpuSample {
            sampled_at: std::time::Instant::now(), name: "Unrelated NVIDIA adapter".into(),
            gpu_percent: Some(10), memory_controller_percent: None, encoder_percent: Some(0),
            temperature_c: None, power_mw: None, vram_percent: None, desktop_budget_percent: 100,
        });
        rt.state.st.host_desktop_encoders = vec![DesktopEncoderStatus {
            output: "eDP-1".into(),
            device: DesktopEncoderDevice {
                backend: EncoderBackend::Qsv, pci_id: None, label: Some("Intel · renderD128".into()),
            },
        }];
        settle(&mut rt);
        let elements = rt.elements();
        assert!(elements.iter().any(|e| e.text.as_deref() == Some("Intel · renderD128 · Intel QSV")));
        assert!(!elements.iter().any(|e| e.text.as_deref() == Some("Unrelated NVIDIA adapter")));
    }

    #[test]
    fn overview_shows_nvml_sensor_for_nvidia_vulkan_video() {
        use pico_connect_linux::{
            desktop::nvidia_budget::GpuSample,
            media::{encoder::EncoderBackend, gpu::DesktopEncoderDevice},
            runtime::DesktopEncoderStatus,
        };
        let mut rt = scene("overview");
        rt.state.st.connected_peers.values_mut().for_each(|p| p.vr_streaming = false);
        rt.state.st.host_gpu_telemetry = Some(GpuSample {
            sampled_at: std::time::Instant::now(),
            name: "NVIDIA GeForce RTX 4070 Laptop GPU".into(),
            gpu_percent: Some(42),
            memory_controller_percent: Some(12),
            encoder_percent: Some(67),
            temperature_c: Some(65),
            power_mw: Some(45_000),
            vram_percent: Some(25),
            desktop_budget_percent: 100,
        });
        rt.state.st.host_desktop_encoders = vec![DesktopEncoderStatus {
            output: "DP-1".into(),
            device: DesktopEncoderDevice {
                backend: EncoderBackend::Vulkan,
                pci_id: None,
                label: Some("NVIDIA GeForce RTX 4070 Laptop GPU".into()),
            },
        }];
        settle(&mut rt);
        let elements = rt.elements();
        assert!(elements.iter().any(|e| e.text.as_deref() == Some("NVIDIA GeForce RTX 4070 Laptop GPU · Vulkan Video")));
        assert!(elements.iter().any(|e| e.text.as_deref() == Some("NVIDIA GeForce RTX 4070 Laptop GPU")));
        assert!(elements.iter().any(|e| e.text.as_deref() == Some("67%")));
    }

    #[test]
    fn overview_tracks_each_hand_independently_and_reverts_to_fixed_view() {
        let mut rt = scene("overview");
        settle(&mut rt);
        rt.click("jump-overview-tracking");
        settle(&mut rt);
        for side in ["left", "right"] {
            let card = element(&rt, &format!("live-controller-{side}")).rect;
            let model = element(&rt, &format!("live-model-{side}")).rect;
            assert!(model[0] >= card[0] && model[0] + model[2] <= card[0] + card[2]);
            assert!(model[1] >= 0. && model[1] + model[3] <= 600.);
        }
        rt.state.vr.left_controller_pose.active = false;
        settle(&mut rt);
        assert!(rt.find("live-model-left").is_none());
        assert!(rt.find("fixed-model-left").is_some());
        assert!(rt.find("live-model-right").is_some());
        rt.state.vr.right_controller_pose.orientation = [f32::NAN; 4];
        settle(&mut rt);
        assert!(rt.find("live-model-right").is_none());
        assert!(rt.find("fixed-model-right").is_some());
        rt.state.vr.right_controller_pose.orientation = [0., 0., 0., 2.];
        settle(&mut rt);
        assert!(rt.find("live-model-right").is_some());
        rt.state.st.connected_peer = None;
        settle(&mut rt);
        assert!(rt.find("live-model-right").is_none());
        assert!(rt.find("fixed-model-right").is_some());
    }

    #[test]
    fn controller_rotation_reveals_trigger_and_keyboard_maps_it() {
        let mut rt = scene("p4u-input");
        settle(&mut rt);
        rt.click("jump-desktop-input");
        settle(&mut rt);
        let [x, y, w, h] = rt.presented("model-0").unwrap().0;
        let (x, y) = (x + w * 0.25, y + h * 0.65);
        rt.pointer_down(x, y);
        rt.pointer_move(x + 174.0, y);
        rt.pointer_up(x + 174.0, y);
        settle(&mut rt);
        assert!(rt.find("hit-map-l-x").is_none());
        assert!(rt.find("hit-map-r-a").is_some());
        rt.click("hit-map-l-trigger");
        settle(&mut rt);
        rt.click("map-l-trigger-option-30");
        settle(&mut rt);
        assert!(rt.state.open.is_some());
        rt.click("binding-confirm");
        settle(&mut rt);
        assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().left_buttons[3], 30);
        assert!(rt.state.open.is_none());
    }

    #[test]
    fn curve_clicks_insert_drag_delete_and_reset_knots() {
        let mut rt = scene("p4u-input");
        settle(&mut rt);
        rt.click("jump-desktop-stick");
        settle(&mut rt);
        let [x, y, w, h] = rt.presented("stick-plot").unwrap().0;
        let click = |rt: &mut Runtime<Gui>, u: f32, v: f32| {
            rt.pointer_down(x + u*w, y + v*h);
            rt.pointer_up(x + u*w, y + v*h);
            settle(rt);
        };
        let points = |rt: &Runtime<Gui>| rt.state.cfg.desktop_input_tuning.as_ref().unwrap().shared.stick_points.clone();
        click(&mut rt, 0.1, 0.4);
        assert!(points(&rt).is_empty());
        click(&mut rt, 0.8, 0.25);
        click(&mut rt, 0.4, 0.8);
        let p = points(&rt);
        assert_eq!(p.len(), 2);
        assert!((p[0][0] - 0.25).abs() < 0.01 && (p[1][0] - 0.75).abs() < 0.01);
        rt.pointer_down(x+0.8*w, y+0.25*h);
        rt.pointer_move(x+0.7*w, y+0.5*h);
        rt.pointer_up(x+0.7*w, y+0.5*h);
        settle(&mut rt);
        assert!((points(&rt)[1][1]-0.5).abs()<0.01);
        click(&mut rt, 0.4, 0.8);
        click(&mut rt, 0.4, 0.8);
        assert_eq!(points(&rt).len(), 1);
        rt.click("curve-reset");
        assert!(points(&rt).is_empty());
    }

    #[test]
    fn dragging_plot_updates_only_the_exponent() {
        let mut rt = scene("p4u-input");
        settle(&mut rt);
        rt.click("jump-desktop-stick");
        settle(&mut rt);
        let [x, y, w, h] = rt.presented("stick-plot").unwrap().0;
        let mut expected = rt.state.cfg.desktop_input_tuning.clone().unwrap();
        let x = x + w * (1.0 + expected.shared.stick_deadzone as f32) / 2.0;
        rt.pointer_down(x, y + h * 0.6);
        rt.pointer_move(x, y + h * 0.75);
        rt.pointer_up(x, y + h * 0.75);
        settle(&mut rt);
        expected.shared.stick_curve = 2.0;
        assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref(), Some(&expected));
    }

    #[test]
    fn virtual_display_section_has_its_own_jump_and_compact_controls() {
        let mut rt = scene("p4u");
        settle(&mut rt);
        rt.click("jump-desktop-virtual");
        settle(&mut rt);
        let panel = element(&rt, "desktop-virtual").rect;
        assert!((panel[1] - SECTION_INSET).abs() < 2.0, "{panel:?}");
        for key in ["virtual-preset-1920-1080", "new-virtual-display", "p4u-vdisp-max-trigger"] {
            let rect = element(&rt, key).rect;
            assert!(rect[1] >= panel[1] && rect[1] + rect[3] <= panel[1] + panel[3], "{key}");
        }
        assert!(rt.find("virtual-width").is_none());
        if pico_connect_linux::desktop::backend::primary().name() == "niri" {
            rt.click("virtual-options");
            settle(&mut rt);
            assert!(rt.find("virtual-width").is_some());
            assert!(rt.find("virtual-height").is_some());
            rt.click("virtual-options");
            settle(&mut rt);
            assert!(rt.find("virtual-width").is_none());
        }
    }

    #[test]
    fn display_rates_are_per_output_and_keep_fractional_hertz() {
        let mut rt = scene("p4u");
        settle(&mut rt);
        for label in ["DP-2   2560×1440 · 165 Hz", "HDMI-A-1   1920×1080 · 59.94 Hz", "virtual-1   1920×1080 · 90 Hz"] {
            assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some(label)), "{label}");
        }
    }

    #[test]
    fn qsv_legacy_format_is_static_and_preserves_modern_preference() {
        let mut rt = scene("stream-qsv");
        rt.state.cfg.qsv_color.p010 = true;
        rt.state.cfg.codec = pico_connect_linux::proto::ps_rpc::video_codec_config::VideoCodecType::KH265;
        settle(&mut rt);
        for version in ["10.6.6", "10.6.7", "20.6.7.8"] {
            rt.click("global-protocol-version-trigger");
            settle(&mut rt);
            rt.click(&format!("global-protocol-version-option-{version}"));
            settle(&mut rt);
            assert!(rt.state.cfg.qsv_color.p010);
            let format: Vec<_> = rt.elements().into_iter()
                .filter(|e| !e.exiting && e.path.contains("/qsv-format/")).collect();
            if version.starts_with("10.") {
                assert!(format.iter().any(|e| e.text.as_deref() == Some("NV12")));
                assert!(!format.iter().any(|e| e.focusable || e.text.as_deref() == Some("P010 · 10 bit")));
            } else {
                assert!(format.iter().any(|e| e.text.as_deref() == Some("P010 · 10 bit")));
                let [x, y, w, h] = rt.presented("qsv-format").unwrap().0;
                rt.pointer_down(x + w - 135.0, y + h / 2.0);
                rt.pointer_up(x + w - 135.0, y + h / 2.0);
                settle(&mut rt);
                assert!(!rt.state.cfg.qsv_color.p010);
            }
        }
    }

    #[test]
    fn qsv_color_follows_encoder_picker_and_not_desktop_capture() {
        use pico_connect_linux::media::encoder::EncoderBackend;
        let mut rt = scene("stream-qsv");
        settle(&mut rt);
        let mut bottom = 0.0;
        for key in ["encoder-picker-trigger", "qsv-matrix", "qsv-matrix-preview", "qsv-range", "qsv-format"] {
            let rect = rt.presented(key).unwrap().0;
            assert!(rect[1] >= bottom - 0.5, "{key}");
            bottom = rect[1] + rect[3];
        }
        let [x, y, w, h] = rt.presented("qsv-matrix").unwrap().0;
        let (x, y) = (x + w - 46.0, y + h / 2.0);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle(&mut rt);
        assert!(rt.state.cfg.qsv_color.bt601);
        assert!(rt.elements().iter().any(|e| e.text.as_deref().is_some_and(|v| v.starts_with("BT.601 gives"))));
        rt.state.cfg.qsv_color.full_range = true;
        rt.state.cfg.encoder_backend = EncoderBackend::Nvenc;
        settle(&mut rt);
        assert!(rt.find("qsv-matrix").is_none());
        rt.state.cfg.encoder_backend = EncoderBackend::Auto;
        settle(&mut rt);
        assert!(rt.find("qsv-range").is_some());
        assert!(rt.state.cfg.qsv_color.full_range);
        rt.click("nav-Stream-Desktop");
        settle(&mut rt);
        assert!(rt.find("stream-desktop").is_some());
        assert!(rt.find("qsv-format").is_none());
    }

    #[test]
    fn desktop_budget_display_override_follows_connector_and_round_trips() {
        let mut rt = scene("stream");
        settle(&mut rt);
        rt.click("nav-Stream-Desktop");
        settle(&mut rt);
        rt.click("jump-stream-desktop-budget");
        settle(&mut rt);
        rt.click("desktop-budget-follow");
        settle(&mut rt);
        assert!(rt.state.cfg.desktop_budget.follow_vr);
        assert!(rt.find("desktop-budget-cap").is_none());
        rt.click("override-output:DP-2");
        settle(&mut rt);
        let [x, y, w, h] = rt.presented("target-output:DP-2").unwrap().0;
        rt.pointer_down(x + w * 0.3, y + h / 2.);
        rt.pointer_move(x + w * 0.5, y + h / 2.);
        rt.pointer_up(x + w * 0.5, y + h / 2.);
        settle(&mut rt);
        let selected = rt.state.cfg.desktop_budget.clone();
        assert_ne!(selected.targets["output:DP-2"], rt.state.cfg.desktop_bitrate_kbps);
        assert_eq!(selected.targets.len(), 1);
        let saved = serde_json::to_vec(&settings::Settings::capture(&rt.state)).unwrap();
        rt.state.displays_edit.reverse();
        settle(&mut rt);
        rt.click("override-output:DP-2");
        settle(&mut rt);
        assert!(rt.state.cfg.desktop_budget.targets.is_empty());
        serde_json::from_slice::<settings::Settings>(&saved).unwrap().apply(&mut rt.state);
        assert_eq!(rt.state.cfg.desktop_budget, selected);
        assert!(rt.state.pending_groups().contains(&"Desktop streaming"));
    }

    #[test]
    fn streaming_sidebar_expands_and_finder_switches_tabs() {
        use rune::Key;
        let mut rt = scene("stream");
        settle(&mut rt);
        assert!(rt.find("stream-tabs").is_none());
        assert!(rt.find("nav-Stream-Shared").is_some());
        rt.click("nav-Overview");
        settle(&mut rt);
        assert!(rt.find("nav-Stream-Vr").is_none());
        rt.click("nav-Stream");
        settle(&mut rt);
        assert!(rt.find("stream-vr").is_some());
        assert!(rt.find("stream-desktop").is_none());
        assert!(rt.find("stream-encoding").is_none());

        for (index, section) in [(1, "stream-desktop"), (2, "stream-host"), (0, "stream-vr")] {
            let tab = pages::stream::StreamTab::ALL[index];
            rt.click(&format!("nav-Stream-{tab:?}"));
            settle(&mut rt);
            assert!(rt.find(section).is_some(), "{section}");
            let parent = rt.presented(&format!("nav-Stream-{tab:?}")).unwrap().0;
            let directory = rt.presented("index-Stream").unwrap().0;
            let next = ["nav-Stream-Desktop", "nav-Stream-Shared", "nav-DpVr"][index];
            let sibling = rt.presented(next).unwrap().0;
            assert!(directory[1] >= parent[1] + parent[3] - 0.5);
            assert!(directory[1] + directory[3] <= sibling[1] + 0.5);
            assert!(rt.find(&format!("jump-{section}")).is_some());
            assert_eq!(rt.find("stream-picture").is_some(), index == 0);
            assert_eq!(rt.find("stream-desktop-picture").is_some(), index == 1);
            assert_eq!(rt.find("stream-audio").is_some(), index == 2);
        }

        for (query, section) in [
            ("desktop sharpening", "stream-desktop-picture"),
            ("nvenc", "stream-encoding"),
            ("adaptive bitrate", "stream-picture"),
        ] {
            rt.click("find-settings");
            settle(&mut rt);
            press(&mut rt, Key::Text(query.into()));
            press(&mut rt, Key::Enter);
            assert_eq!(rt.state.last_jump, Some(section));
            assert!(rt.find(section).is_some());
        }
    }

    #[test]
    fn benchmark_navigation_does_not_change_encoder() {
        let mut rt = scene("stream-benchmark");
        let saved = settings::Settings::capture(&rt.state);
        settle(&mut rt);
        assert!(rt.find("bench-table").is_some());
        assert!(rt.find("bench-list").is_some());
        assert!(rt.find("bench-run-1").is_some());
        assert!(rt.find("bench-all").is_some());
        assert!(rt.find("bench-stop").is_none());
        let texts: Vec<_> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        for expected in [
            "Hardware / Pipeline",
            "H.264 (AVC)",
            "HEVC",
            "HEVC 10-bit",
            "Current routes",
            "Intel QSV · VDENC",
            "Intel QSV · Standard",
            "VA-API",
        ] {
            assert!(texts.iter().any(|t| t == expected), "missing {expected}");
        }
        rt.click("bench-back");
        settle(&mut rt);
        rt.click("encoder-benchmark");
        settle(&mut rt);
        assert!(rt.find("bench-list").is_some());
        press(&mut rt, rune::Key::Escape);
        assert!(rt.state.open.is_none());
        assert!(settings::Settings::capture(&rt.state) == saved);
    }

    #[test]
    fn nvenc_vulkan_fallback_is_persisted_and_requests_restart() {
        let mut rt = scene("stream");
        settle(&mut rt);
        rt.click("nav-Stream-Shared");
        settle(&mut rt);
        assert!(rt.state.cfg.nvenc_vulkan_fallback);
        rt.click("nvenc-vulkan-fallback");
        settle(&mut rt);
        assert!(!rt.state.cfg.nvenc_vulkan_fallback);
        assert_eq!(rt.state.pending_groups(), ["Encoding & packets"]);
        let saved = settings::Settings::capture(&rt.state);
        rt.state.cfg.nvenc_vulkan_fallback = true;
        saved.apply(&mut rt.state);
        assert!(!rt.state.cfg.nvenc_vulkan_fallback);
    }

    #[test]
    fn qsv_low_power_is_persisted_and_requests_restart() {
        use pico_connect_linux::media::encoder::EncoderBackend;
        let mut rt = scene("stream-qsv");
        rt.state.service_settings = Some(settings::Settings::capture(&rt.state));
        settle(&mut rt);
        assert!(rt.state.cfg.qsv_low_power);
        assert!(rt.state.pending_groups().is_empty());
        rt.click("qsv-low-power");
        settle(&mut rt);
        assert!(!rt.state.cfg.qsv_low_power);
        assert_eq!(rt.state.pending_groups(), ["Encoding & packets"]);
        let saved = settings::Settings::capture(&rt.state);
        rt.state.cfg.qsv_low_power = true;
        saved.apply(&mut rt.state);
        assert!(!rt.state.cfg.qsv_low_power);
        rt.state.cfg.encoder_backend = EncoderBackend::Nvenc;
        settle(&mut rt);
        assert!(rt.find("qsv-low-power").is_none());
    }

    #[test]
    fn encoder_picker_only_offers_tested_formats_and_preserves_auto() {
        use pico_connect_linux::media::encoder::EncoderBackend;
        use pico_connect_linux::media::encoder_probe::{DeviceChoices, EncoderChoice, Format};
        let mut rt = scene("stream");
        rt.state.encoder_picker.devices = Some(vec![DeviceChoices {
            desktop_vulkan: None,
            id: Some("intel".into()),
            label: "Intel UHD".into(),
            encoders: vec![EncoderChoice {
                backend: EncoderBackend::Qsv,
                formats: vec![Format::ALL[0]],
            }],
        }]);
        settle(&mut rt);
        rt.click("nav-Stream-Shared");
        settle(&mut rt);
        rt.click("encoder-picker-trigger");
        settle(&mut rt);
        assert!(rt.find("desktop-vulkan-intel").is_none());
        assert!(rt.find("encode-intel-Qsv-1").is_none());
        assert!(rt.find("encode-intel-Qsv-3").is_none());
        assert!(rt.find("encode-intel-Vaapi-0").is_none());
        assert!(rt.find("encode-default-Auto-0").is_some());
        rt.click("encode-intel-Qsv-0");
        settle(&mut rt);
        assert!(rt.state.open.is_none());
        assert_eq!(rt.state.cfg.encoder_backend, EncoderBackend::Qsv);
        assert_eq!(rt.state.cfg.encoder_gpu.as_deref(), Some("intel"));
        assert_eq!(rt.state.cfg.codec, Format::ALL[0].codec);
        assert_eq!(rt.state.pending_groups(), ["Encoding & packets"]);
        let saved = settings::Settings::capture(&rt.state);
        rt.click("encoder-picker-trigger");
        settle(&mut rt);
        press(&mut rt, rune::Key::Escape);
        assert!(settings::Settings::capture(&rt.state) == saved);
        rt.click("encoder-picker-trigger");
        settle(&mut rt);
        rt.click("encode-default-Auto-0");
        settle(&mut rt);
        assert_eq!(rt.state.cfg.encoder_backend, EncoderBackend::Auto);
        assert!(rt.state.cfg.encoder_gpu.is_none());
        saved.apply(&mut rt.state);
        assert_eq!(rt.state.cfg.encoder_gpu, saved.encoder_gpu);
        assert_eq!(rt.state.cfg.encoder_backend, EncoderBackend::Qsv);
    }

    #[test]
    fn encoder_picker_filters_headset_limits_and_keeps_full_rows_in_bounds() {
        use pico_connect_linux::media::encoder::EncoderBackend;
        use pico_connect_linux::media::encoder_probe::{DeviceChoices, EncoderChoice, Format};
        let mut rt = scene("stream");
        rt.state.lang = Lang::Zh;
        rt.state.cfg.app_version_name = Some(pico_connect_linux::session::DEFAULT_APP_VERSION.into());
        rt.state.encoder_picker.devices = Some(vec![DeviceChoices {
            desktop_vulkan: Some(true),
            id: Some("gpu".into()),
            label: "GeForce RTX 4070 Max-Q / Mobile · NVIDIA · renderD129 · 01:00.0".into(),
            encoders: vec![EncoderChoice {
                backend: EncoderBackend::Nvenc,
                formats: Format::ALL.to_vec(),
            }],
        }]);
        settle(&mut rt);
        rt.click("nav-Stream-Shared");
        settle(&mut rt);
        rt.click("encoder-picker-trigger");
        settle(&mut rt);
        for lang in [Lang::Zh, Lang::En] {
            for width in [480., 900.] {
                rt.update(|s, _| s.lang = lang);
                rt.set_viewport((width, 600.), 1.);
                settle(&mut rt);
                let card = rt.presented("encoder-device-gpu").unwrap().0;
                let caption = rt.presented("desktop-vulkan-gpu").unwrap().0;
                let button = rt.presented("encode-gpu-Nvenc-0").unwrap().0;
                assert!(caption[0] >= card[0] + 12.);
                assert!(caption[0] + caption[2] <= card[0] + card[2] - 12.);
                assert!(caption[1] >= button[1] + button[3] + 8.);
                assert!(caption[3] > 0. && caption[1] + caption[3] <= card[1] + card[3] - 8.);
            }
        }
        let list = rt.presented("encoder-list").unwrap().0;
        assert!(list[2] > 600.0 && list[3] > 240.0, "{list:?}");
        for index in [0, 1, 3] {
            let r = rt.presented(&format!("encode-gpu-Nvenc-{index}")).unwrap().0;
            assert!(r[0] >= list[0] && r[0] + r[2] <= list[0] + list[2], "{r:?}");
        }
        assert!(rt.find("encode-gpu-Nvenc-2").is_none());
        rt.update(|s, _| {
            s.cfg.app_version_name = Some("10.6.6".into());
            s.st.connected_peer.as_mut().unwrap().hmd_name = "PICO 4".into();
        });
        settle(&mut rt);
        assert!(rt.find("encode-default-Auto-3").is_none());
        assert!(rt.find("encode-gpu-Nvenc-3").is_none());
        rt.click("encode-gpu-Nvenc-1");
        assert!(!rt.state.cfg.bit_depth_10);
        assert_eq!(rt.state.cfg.encoder_backend, EncoderBackend::Nvenc);
        settle(&mut rt);
        assert!(rt.find("hevc-10bit-switch").is_none());
        rt.update(|s, _| s.cfg.app_version_name = None);
        settle(&mut rt);
        rt.click("hevc-10bit-switch");
        assert!(rt.state.cfg.bit_depth_10);
    }

    #[test]
    fn bitrate_readout_edits_in_place_and_preserves_slider_and_limits() {
        use rune::Key;
        for (tab, key, initial, limit) in [
            ("Desktop", "desk-br", 100_000, 1_000_000),
            ("Vr", "p4u-wifi-cap", 135_000, 335_000),
        ] {
            let mut rt = scene("stream");
            rt.state.cfg.app_version_name = Some("10.6.7".to_owned());
            rt.state.cfg.vr_bitrate_kbps = 335_000;
            rt.state.cfg.desktop_bitrate_kbps = 100_000;
            rt.state.cfg.p4u_tcp_max_bitrate_kbps = 135_000;
            let current = |s: &Gui| if tab == "Vr" { s.cfg.p4u_tcp_max_bitrate_kbps } else { s.cfg.desktop_bitrate_kbps };
            let value = format!("{key}-value");
            let number = format!("{key}-number");
            settle(&mut rt);
            rt.click(&format!("nav-Stream-{tab}"));
            settle(&mut rt);
            rt.click(&format!("jump-stream-{}", tab.to_lowercase()));
            settle(&mut rt);
            assert_eq!(current(&rt.state), initial);
            assert!(rt.find(&number).is_none());
            assert_eq!(rt.elements().iter().filter(|e| e.text.as_deref() == Some(&format!("{} Mbps", initial / 1000))).count(), 1);
            let slot = element(&rt, &value).rect;
            rt.click(&value);
            settle(&mut rt);
            assert!(rt.find(&value).is_none());
            assert_eq!(element(&rt, &number).rect[2], slot[2]);
            assert!(rt.elements().iter().any(|e| e.focused && e.role == "spinbutton"));
            press(&mut rt, Key::Text("123.456".into()));
            press(&mut rt, Key::Enter);
            assert_eq!(current(&rt.state), 123_456);
            assert!(rt.find(&number).is_none());

            assert!(element(&rt, &value).focused);
            press(&mut rt, Key::Enter);
            assert!(rt.find(&number).is_some());
            press(&mut rt, Key::Text("70".into()));
            press(&mut rt, Key::Escape);
            assert_eq!(current(&rt.state), 123_456);
            assert!(rt.find(&number).is_none());

            rt.click(&value);
            settle(&mut rt);
            press(&mut rt, Key::Text("1100".into()));
            rt.update(|_, tx| tx.blur());
            settle(&mut rt);
            assert_eq!(current(&rt.state), limit);
            assert!(rt.find(&number).is_none());

            let [x, y, w, h] = element(&rt, key).rect;
            rt.pointer_down(x + w / 2., y + h / 2.);
            rt.pointer_move(x + w / 3., y + h / 2.);
            rt.pointer_up(x + w / 3., y + h / 2.);
            settle(&mut rt);
            let dragged = current(&rt.state);
            assert!(dragged > 20_000 && dragged < limit);
            assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some(&format!("{} Mbps", dragged / 1000))));
        }
    }

    #[test]
    fn wifi_bitrate_at_stereo_floor_has_one_non_drifting_value() {
        let mut rt = scene("stream");
        rt.state.cfg.app_version_name = Some("10.6.7".into());
        rt.state.cfg.vr_bitrate_kbps = 20_000;
        rt.state.clamp_bitrate();
        settle(&mut rt);
        rt.click("jump-stream-vr");
        settle(&mut rt);
        assert!(rt.find("p4u-wifi-cap").is_none());
        rt.click("p4u-wifi-cap-value");
        settle(&mut rt);
        press(&mut rt, rune::Key::Text("55".into()));
        press(&mut rt, rune::Key::Enter);
        assert_eq!(rt.state.cfg.p4u_tcp_max_bitrate_kbps, 20_000);
        assert!(rt.find("p4u-wifi-cap-number").is_none());
        assert!(rt.find("p4u-wifi-cap-value").is_some());
    }

    #[test]
    fn audio_device_manager_shows_contextual_controls() {
        use pico_connect_linux::media::audio::DeviceStatus;
        let mut rt = scene("stream");
        rt.state.stream_tab = pages::stream::StreamTab::Shared;
        for (speaker, mic, label) in [(false, false, "Not installed"), (true, false, "Speaker only"), (true, true, "Installed")] {
            rt.state.audio_status = Some(DeviceStatus { speaker, mic, automatic: true, busy: false });
            settle(&mut rt);
            rt.click("jump-stream-audio");
            settle(&mut rt);
            assert!(rt.find("audio-install").is_some() && rt.find("audio-uninstall").is_some());
            assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some(label)), "{label}");
            assert!(rt.find("audio-auto").is_some());
        }
    }

    #[test]
    fn stereo_dropdown_accepts_nonpreset_and_changes_limit() {
        let mut rt = scene("stream");
        rt.state.cfg.vr_bitrate_kbps = 335_000;
        settle(&mut rt);
        rt.click("jump-stream-vr");
        settle(&mut rt);
        let rect = rt.elements().into_iter()
            .find(|e| e.label.as_deref().is_some_and(|hint| hint.contains("1200 Mbps is experimental")))
            .expect("stereo limit help marker").rect;
        rt.pointer_move(rect[0] + 6.0, rect[1] + 6.0);
        for _ in 0..20 { rt.frame(1.0 / 60.0); }
        assert!(rt.help_tooltip().is_some_and(|(text, _)| text.contains("1200 Mbps")));
        rt.click("vr-bitrate-trigger");
        settle(&mut rt);
        assert!(rt.elements().iter().any(|e| e.text.as_deref() == Some("335 Mbps")));
        assert_eq!(rt.state.cfg.vr_bitrate_kbps, 335_000);
        assert!(rt.find("vr-bitrate-option-335").is_none());
        rt.click("vr-bitrate-option-500");
        assert_eq!(rt.state.cfg.vr_bitrate_kbps, 500_000);
    }

    #[test]
    fn stereo_dropdown_opens_tens_to_the_right_without_committing_the_base() {
        let mut rt = scene("stream");
        rt.state.cfg.vr_bitrate_kbps = 1_100_000;
        rt.state.cfg.p4u_tcp_max_bitrate_kbps = 1_050_000;
        settle(&mut rt);
        rt.click("jump-stream-vr");
        settle(&mut rt);
        rt.click("vr-bitrate-trigger");
        settle(&mut rt);
        assert!(rt.find("vr-bitrate-variant-trigger").is_none());
        assert!(rt.find("vr-bitrate-option-970").is_none());
        let [x, y, w, h] = element(&rt, "vr-bitrate-option-900").rect;
        rt.pointer_move(x + w * 0.5, y + h * 0.5);
        for _ in 0..20 { rt.frame(1.0 / 60.0); }
        settle(&mut rt);
        let child = element(&rt, "vr-bitrate-option-970").rect;
        assert!(child[0] >= x + w - 1.0, "base {x} + {w}, child {child:?}");
        assert_eq!(rt.state.cfg.vr_bitrate_kbps, 1_100_000);
        assert_eq!(rt.state.cfg.p4u_tcp_max_bitrate_kbps, 1_050_000);
        rt.pointer_move(child[0] + 12.0, child[1] + child[3] * 0.5);
        for _ in 0..20 { rt.frame(1.0 / 60.0); }
        assert_eq!(rt.state.cfg.p4u_tcp_max_bitrate_kbps, 1_050_000);
        rt.click("vr-bitrate-option-970");
        settle(&mut rt);
        assert_eq!(rt.state.cfg.vr_bitrate_kbps, 970_000);
        assert_eq!(rt.state.cfg.p4u_tcp_max_bitrate_kbps, 970_000);
        assert!(rt.state.open.is_none());
        assert!(rt.find("vr-bitrate-variant-trigger").is_none());
    }

    #[test]
    fn stereo_dropdown_keyboard_can_commit_base_or_step() {
        let mut rt = scene("stream");
        rt.state.lang = Lang::Zh;
        settle(&mut rt);
        rt.click("jump-stream-vr");
        settle(&mut rt);
        for target in [1_000_000, 1_010_000] {
            let old = rt.state.cfg.vr_bitrate_kbps;
            rt.click("vr-bitrate-trigger");
            settle(&mut rt);
            rt.update(|_, tx| tx.focus("vr-bitrate-option-1000", true));
            settle(&mut rt);
            press(&mut rt, rune::Key::Right);
            assert!(rt.find("vr-bitrate-option-1090").is_some());
            assert!(rt.find("vr-bitrate-option-990").is_none());
            assert_eq!(rt.state.cfg.vr_bitrate_kbps, old);
            press(&mut rt, rune::Key::Left);
            assert!(rt.find("vr-bitrate-option-1090").is_none());
            press(&mut rt, rune::Key::Right);
            press(&mut rt, rune::Key::Home);
            assert!(element(&rt, "vr-bitrate-base-1000").focused);
            if target == 1_010_000 {
                press(&mut rt, rune::Key::Down);
            }
            press(&mut rt, rune::Key::Enter);
            assert_eq!(rt.state.cfg.vr_bitrate_kbps, target);
            assert!(rt.state.open.is_none());
        }
    }

    #[test]
    fn extended_keys_fit_and_reopen_as_a_controller_chord() {
        let mut rt = scene("p4u-input");
        rt.state.cfg.desktop_input_tuning = None;
        settle(&mut rt);
        rt.click("jump-desktop-input");
        settle(&mut rt);
        rt.click("hit-map-r-a");
        settle(&mut rt);
        let footer = rt.presented("binding-confirm").unwrap().0;
        for code in (183..=194).chain([
            165, 164, 163, 166, 113, 114, 115, 248, 224, 225, 244, 245, 227, 228, 229, 230,
            0x24b, 0x24c, 0x24d, 0x212, 152, 142, 140, 217,
        ]) {
            let key = format!("map-r-a-option-{code}");
            let [x, y, w, h] = rt.presented(&key).unwrap().0;
            assert!(x >= 0. && x + w <= 900. && y > 0. && y + h <= footer[1], "{key}");
        }
        for code in [183, 194, 29, 164, 0x24d] {
            rt.click(&format!("map-r-a-option-{code}"));
            settle(&mut rt);
        }
        rt.click("binding-confirm");
        settle(&mut rt);
        rt.click("hit-map-r-a");
        settle(&mut rt);
        assert_eq!(rt.state.binding_draft, [29, 183, 194, 164, 0x24d]);
    }

    #[test]
    fn stick_flick_measure_and_cancel_from_stick_panel() {
        let mut rt = scene("p4u-input");
        rt.state.cfg.desktop_input_tuning.as_mut().unwrap().stick_flick = [true, false];
        settle(&mut rt);
        rt.click("jump-desktop-stick");
        settle(&mut rt);
        rt.click("measure-left");
        settle(&mut rt);
        assert_eq!(rt.state.flick_calibration.as_ref().unwrap().side, 0);
        rt.click("measure-left");
        settle(&mut rt);
        assert!(rt.state.flick_calibration.is_none());
        assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().stick_flick_limits_ms, [220, 280]);
        for (stage, key) in ["flick-out-ms", "flick-back-ms"].into_iter().enumerate() {
            let limits = |rt: &Runtime<Gui>| rt.state.cfg.desktop_input_tuning.as_ref().unwrap().stick_flick_limits_ms;
            let before = limits(&rt);
            let [x, y, w, h] = rt.presented(key).unwrap().0;
            rt.pointer_down(x + w * 0.35, y + h * 0.5);
            rt.pointer_move(x + w * 0.55, y + h * 0.5);
            rt.pointer_up(x + w * 0.55, y + h * 0.5);
            settle(&mut rt);
            assert_ne!(limits(&rt)[stage], before[stage]);
            assert_eq!(limits(&rt)[1-stage], before[1-stage]);
        }
        rt.click("legacy-flick-axes");
        assert!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().stick_flick_legacy_axes);
    }

    #[test]
    fn stick_flick_editor_keeps_click_and_directions_independent() {
        use pico_connect_linux::desktop::input::STICK_FIRST;
        let mut rt = scene("p4u-input");
        rt.state.cfg.desktop_input_tuning = None;
        settle(&mut rt);
        rt.click("jump-desktop-input");
        settle(&mut rt);
        rt.wheel(480., 350., -420.);
        settle(&mut rt);
        rt.click("map-l-flick");
        settle(&mut rt);
        assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().stick_flick, [true, false]);
        assert!(rt.find("map-r-stick-up-trigger").is_none());
        for (key, code) in [("map-l-stick-up", 30), ("map-l-stick", 28)] {
            rt.click(&format!("{key}-trigger"));
            settle(&mut rt);
            if key == "map-l-stick-up" {
                assert_eq!(rt.state.binding_draft, [103]);
                rt.click("binding-clear");
                settle(&mut rt);
            }
            rt.click(&format!("{key}-option-{code}"));
            settle(&mut rt);
            rt.click("binding-confirm");
            settle(&mut rt);
        }
        let tuning = rt.state.cfg.desktop_input_tuning.as_ref().unwrap();
        assert_eq!(tuning.binding(0, STICK_FIRST), [30]);
        assert_eq!(tuning.binding(0, 2), [28]);
        assert_eq!(tuning.binding(1, STICK_FIRST), [103]);
    }

    #[test]
    fn chord_picker_only_applies_on_confirmation() {
        let mut rt = scene("p4u-input");
        rt.state.cfg.desktop_input_tuning = None;
        settle(&mut rt);
        rt.click("jump-desktop-input");
        settle(&mut rt);
        rt.click("hit-map-r-a");
        settle(&mut rt);
        rt.click("map-r-a-option-96");
        settle(&mut rt);
        rt.click("binding-cancel");
        settle(&mut rt);
        assert!(rt.state.cfg.desktop_input_tuning.is_none());
        rt.click("hit-map-r-a");
        settle(&mut rt);
        for code in [274, 46, 29, 42, 42] {
            rt.click(&format!("map-r-a-option-{code}"));
            settle(&mut rt);
        }
        assert_eq!(rt.state.binding_draft, [29, 46, 274]);
        assert!(rt.state.cfg.desktop_input_tuning.is_none());
        rt.click("binding-confirm");
        settle(&mut rt);
        let t = rt.state.cfg.desktop_input_tuning.as_ref().unwrap();
        assert_eq!(t.binding(1, 0), [29, 46, 274]);
        rt.click("hit-map-r-a");
        settle(&mut rt);
        assert_eq!(rt.state.binding_draft, [29, 46, 274]);
        rt.click("map-r-a-option-0");
        settle(&mut rt);
        assert_eq!(rt.state.binding_draft, [0]);
        press(&mut rt, rune::Key::Escape);
        assert!(rt.state.open.is_none());
        assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().binding(1, 0), [29, 46, 274]);
    }

    #[test]
    fn controller_diagram_opens_the_correct_binding_without_editing_other_buttons() {
        let mut rt = scene("p4u-input");
        settle(&mut rt);
        rt.click("jump-desktop-input");
        settle(&mut rt);
        let original = rt.state.cfg.desktop_input_tuning.clone().unwrap();
        assert!(rt.find("hit-map-r-menu").is_none());
        rt.click("hit-map-r-a");
        settle(&mut rt);
        assert_eq!(rt.state.open, Some("map-r-a"));
        assert!(rt.state.pending_groups().is_empty());
        let r = rt.presented("map-r-a-trigger").unwrap().0;
        assert!(r[1] >= 0.0 && r[1] + r[3] < 600.0);
        rt.click("map-r-a-option-273");
        settle(&mut rt);
        assert!(rt.state.open.is_some());
        rt.click("binding-confirm");
        settle(&mut rt);
        let mut expected = original;
        expected.right_buttons[0] = 273;
        assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref(), Some(&expected));
        assert!(rt.state.pending_groups().is_empty());
    }

    #[test]
    fn pending_changes_ignore_live_settings_and_survive_autosave_but_not_revert() {
        let mut rt = scene("stream");
        let s = &mut rt.state;
        s.cfg.cursor_policy = Some(pico_connect_linux::desktop::input::CursorPolicy::Always);
        s.cfg.auto_bitrate = !s.cfg.auto_bitrate;
        s.cfg.desktop_touch = !s.cfg.desktop_touch;
        s.cfg.desktop_input_tuning.get_or_insert_with(Default::default).stick_flick_limits_ms = [300, 400];
        s.cfg.back_button_key = Some(42);
        assert!(s.pending_groups().is_empty());
        let port = s.bind_port;
        s.bind_port = 0;
        s.cfg.bit_depth_10 = !s.cfg.bit_depth_10;
        s.saved_settings = Some(settings::Settings::capture(s));
        assert_eq!(s.pending_groups(), ["Host & network", "Encoding & packets"]);
        s.bind_port = port;
        s.cfg.bit_depth_10 = !s.cfg.bit_depth_10;
        assert!(s.pending_groups().is_empty());
    }

    #[test]
    fn coexisting_services_render_as_two_endpoints() {
        let mut rt = scene("overview");
        let mut peer = rt.state.st.discovered_peers[0].clone();
        peer.addr.set_port(42929);
        peer.method = "mdns";
        rt.state.st.wifi_links.insert(peer.addr);
        rt.state.st.add_discovered_peer(peer);
        settle(&mut rt);
        assert!(rt.find("peer-192.168.1.42:54321").is_some());
        assert!(rt.find("peer-192.168.1.42:42929").is_some());
    }

    #[test]
    fn service_actions_and_profile_replacement_require_explicit_confirmation() {
        let mut rt = scene("stream");
        settle(&mut rt);
        let before = settings::Settings::capture(&rt.state);
        rt.click("load-profile");
        settle(&mut rt);
        assert!(element(&rt, "confirm-cancel").focused);
        press(&mut rt, rune::Key::Enter);
        assert!(rt.state.confirm.is_none());
        assert!(settings::Settings::capture(&rt.state) == before);
        rt.click("service");
        settle(&mut rt);
        assert!(rt.state.running());
        press(&mut rt, rune::Key::Escape);
        assert!(rt.state.confirm.is_none());
        assert!(rt.state.st.connected_peer.is_some());
        rt.click("load-profile");
        settle(&mut rt);
        rt.click("confirm-action");
        settle(&mut rt);
        assert!(!rt.state.pending_groups().is_empty());
        rt.click("restart");
        settle(&mut rt);
        assert!(rt.find("pending-groups").is_some());
        assert!(rt.state.st.connected_peer.is_some());
        rt.click("confirm-action");
        settle(&mut rt);
        assert!(rt.state.running() && rt.state.core.handle.is_none());
        assert!(rt.state.st.connected_peer.is_none());
        assert!(rt.state.pending_groups().is_empty());
    }

    #[test]
    fn restart_cancel_button_prevents_a_delayed_service_start() {
        let mut rt = scene("stream");
        rt.state.core.service_busy = true;
        settle(&mut rt);
        rt.click("restart");
        settle(&mut rt);
        rt.click("confirm-action");
        settle(&mut rt);
        assert!(rt.find("restart").is_none() && rt.find("service").is_none());
        assert!(!rt.state.running());
        rt.click("cancel-start");
        rt.state.core.service_busy = false;
        rt.state.tick(1.0);
        settle(&mut rt);
        assert!(rt.find("service").is_some() && !rt.state.running());
        assert!(rt.state.pending_start.is_none());
    }

    #[test]
    fn offline_requests_explain_what_is_missing_and_do_not_claim_success() {
        let mut rt = scene("waiting");
        settle(&mut rt);
        rt.click("nav-Stream");
        settle(&mut rt);
        rt.click("push-picture");
        settle(&mut rt);
        let toast = rt.state.toast.as_ref().unwrap();
        assert!(!toast.ok && toast.msg.contains("headset"));
        rt.click("dismiss-toast");
        assert!(rt.state.toast.is_none());
        rt.state.stop_service();
        rt.state.test_haptic(false);
        let toast = rt.state.toast.as_ref().unwrap();
        assert!(!toast.ok && toast.msg.contains("service"));
    }

    #[test]
    fn log_filter_freezes_a_snapshot_and_copies_only_matches() {
        let mut rt = scene("logs");
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        settle(&mut rt);
        rt.update(|s, tx| {
            assert!(on_key(
                s,
                &KeyEvent {
                    key: rune::Key::Command('f'),
                    mods: Default::default()
                },
                tx
            ));
        });
        settle(&mut rt);
        press(&mut rt, rune::Key::Text("vR".into()));
        assert_eq!(element(&rt, "log-count").text.as_deref(), Some("2 / 7"));
        rt.click("log-pause");
        std::sync::Arc::make_mut(&mut rt.state.st.logs).push_back("VR: subsequent line".to_owned());
        settle(&mut rt);
        rt.click("log-copy");
        settle(&mut rt);
        let contents = clipboard.text().unwrap();
        assert_eq!(contents.lines().count(), 2);
        assert!(contents.lines().all(|l| l.contains("VR")));
        assert!(rt.state.toast.as_ref().is_some_and(|t| t.ok));
        rt.click("log-pause");
        settle(&mut rt);
        assert_eq!(element(&rt, "log-count").text.as_deref(), Some("3 / 8"));
        clipboard.fail_writes(Some("test failure"));
        rt.click("log-copy");
        settle(&mut rt);
        assert!(rt.state.toast.as_ref().is_some_and(|t| !t.ok));
        rt.click("log-filter");
        press(&mut rt, rune::Key::Text("no-such-message".into()));
        assert!(rt.find("log-empty").is_some());
    }

    #[test]
    fn compact_pages_expose_labeled_fields_and_keep_actions_inside_the_window() {
        let mut rt = scene("desktop");
        for page in Page::ALL {
            rt.state.page = page;
            settle(&mut rt);
            for e in rt
                .elements()
                .into_iter()
                .filter(|e| e.focusable && !e.exiting)
            {
                if matches!(
                    e.role,
                    "switch" | "combobox" | "slider" | "textbox" | "spinbutton"
                ) {
                    assert!(e.label.is_some_and(|l| !l.is_empty()), "{}", e.path);
                }
                assert!(
                    e.rect[0] >= 0.0 && e.rect[0] + e.rect[2] <= 900.5,
                    "{}: {:?}",
                    e.path,
                    e.rect
                );
            }
        }
    }

    #[test]
    fn p4u_controller_jump_aligns_cards_and_keeps_bindings_independent() {
        let mut rt = scene("p4u-input");
        rt.state.cfg.desktop_input_tuning = None;
        settle(&mut rt);
        assert!(rt.find("jump-desktop-edge").is_none());
        assert!(rt.find("jump-desktop-stick").is_none());
        rt.click("jump-desktop-input");
        settle(&mut rt);
        let input = rt.presented("desktop-input").unwrap().0;
        assert!((input[1] - 16.0).abs() < 2.0, "{input:?}");
        let left = rt.presented("controller-left").unwrap().0;
        let right = rt.presented("controller-right").unwrap().0;
        assert_eq!(left[1..], right[1..]);
        assert!(left[0] + left[2] < right[0] && right[0] + right[2] <= 900.0);
        rt.click("map-l-trigger-trigger");
        assert_eq!(rt.state.open, Some("map-l-trigger"));
        rt.click("map-l-trigger-option-272");
        settle(&mut rt);
        assert!(rt.state.open.is_some());
        rt.click("binding-confirm");
        settle(&mut rt);
        let tuning = rt.state.cfg.desktop_input_tuning.as_ref().unwrap();
        assert_eq!(tuning.left_buttons[3], 272);
        assert_eq!(
            tuning.right_buttons[3],
            pico_connect_linux::desktop::input::BUTTON_NATIVE
        );
        assert!(rt.find("jump-desktop-stick").is_some());
        assert!(rt.find("map-r-menu-trigger").is_some());
        rt.click("nav-Desktop");
        settle(&mut rt);
        assert!(rt.presented("page-content").unwrap().0[1].abs() < 1.0);
        assert!(rt.state.last_jump.is_none());
    }

    #[test]
    fn split_stick_controls_edit_only_selected_hand() {
        let mut rt = scene("p4u-input");
        settle(&mut rt);
        rt.click("jump-desktop-stick");
        settle(&mut rt);
        assert!(rt.find("stick-side").is_none());
        rt.click("share-response");
        settle(&mut rt);
        let [x,y,w,h] = rt.presented("stick-side").unwrap().0;
        rt.pointer_down(x+w*0.75, y+h/2.);
        rt.pointer_up(x+w*0.75, y+h/2.);
        settle(&mut rt);
        assert_eq!(rt.state.stick_side, 1);
        let [x,y,w,h] = rt.presented("stick-plot").unwrap().0;
        rt.pointer_down(x+w*0.6, y+h*0.4);
        rt.pointer_up(x+w*0.6, y+h*0.4);
        settle(&mut rt);
        let t = rt.state.cfg.desktop_input_tuning.as_ref().unwrap();
        assert_eq!(t.profile(0), &t.shared);
        assert_ne!(t.profile(1), &t.shared);
    }

    #[test]
    fn measure_press_updates_mouse_and_cancels_outside() {
        let mut rt = scene("desktop");
        rt.state.cfg.desktop_input_tuning = None;
        settle(&mut rt);
        rt.click("jump-desktop-mouse");
        settle(&mut rt);
        let [x, y, w, h] = rt.presented("measure-press").unwrap().0;
        for cancel in [true, false] {
            rt.pointer_down(x+w/2., y+h/2.);
            rt.frame(1.0/60.0);
            assert!(rt.state.measure_press.is_some(), "cancel={cancel} rect={x},{y},{w},{h}");
            rt.state.measure_press.as_mut().unwrap().0 -= std::time::Duration::from_millis(612);
            if cancel { rt.pointer_move(x-10., y); }
            rt.pointer_up(x+w/2., y+h/2.);
            settle(&mut rt);
            assert!(rt.state.measure_press.is_none());
            assert_eq!(rt.state.cfg.desktop_input_tuning.is_none(), cancel);
        }
        assert!((612..=800).contains(&rt.state.cfg.desktop_input_tuning.as_ref().unwrap().long_press_ms));
    }

    #[test]
    fn measure_press_owns_one_source_and_cancels_on_focus_loss() {
        use rune::Key;
        let mut rt = scene("desktop");
        rt.state.cfg.desktop_input_tuning = None;
        settle(&mut rt);
        rt.click("jump-desktop-mouse");
        settle(&mut rt);
        let [x, y, w, h] = rt.presented("measure-press").unwrap().0;
        let (x, y) = (x + w/2., y + h/2.);
        let key = |key| KeyEvent { key, mods: Default::default() };
        rt.pointer_down(x, y);
        settle(&mut rt);
        rt.key(key(Key::Enter));
        settle(&mut rt);
        rt.key_up(key(Key::Enter));
        settle(&mut rt);
        assert!(matches!(rt.state.measure_press, Some((_, None))));
        rt.state.measure_press.as_mut().unwrap().0 -= std::time::Duration::from_millis(330);
        rt.window_focus(false);
        settle(&mut rt);
        assert!(rt.state.measure_press.is_none());
        rt.window_focus(true);
        rt.pointer_up(x, y);
        settle(&mut rt);
        rt.update(|_, tx| tx.focus("measure-press", true));
        settle(&mut rt);
        rt.key(key(Key::Enter));
        settle(&mut rt);
        let started = rt.state.measure_press.clone().unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.repeat_key(key(Key::Escape));
        settle(&mut rt);
        assert_eq!(rt.state.measure_press.as_ref(), Some(&started));
        rt.key(key(Key::Escape));
        rt.repeat_key(key(Key::Enter));
        settle(&mut rt);
        assert!(rt.state.measure_press.is_none());
        rt.key_up(key(Key::Enter));
        settle(&mut rt);
        assert!(rt.state.cfg.desktop_input_tuning.is_none());
        let space = Key::Text(" ".into());
        rt.key(key(space.clone()));
        settle(&mut rt);
        rt.state.measure_press.as_mut().unwrap().0 -= std::time::Duration::from_millis(2300);
        rt.key_up(key(space));
        settle(&mut rt);
        assert_eq!(rt.state.cfg.desktop_input_tuning.as_ref().unwrap().long_press_ms, 2000);
        rt.key(key(Key::Enter));
        settle(&mut rt);
        assert!(rt.state.measure_press.is_some());
        rt.state.set_page(Page::Overview);
        assert!(rt.state.measure_press.is_none());
    }

    #[test]
    fn cursor_policy_is_independent_of_bindings_and_survives_settings_reload() {
        use pico_connect_linux::desktop::input::CursorPolicy;

        let mut rt = scene("p4u");
        rt.state.cfg.desktop_input_tuning = None;
        rt.state.cfg.cursor_policy = Some(CursorPolicy::OnInput);
        settle(&mut rt);
        rt.click("jump-desktop-mouse");
        settle(&mut rt);
        rt.click("cursor-policy/segment0");
        assert_eq!(rt.state.cfg.cursor_policy, Some(CursorPolicy::Always));
        let saved = settings::Settings::capture(&rt.state);
        rt.click("cursor-policy/segment1");
        assert_eq!(rt.state.cfg.cursor_policy, Some(CursorPolicy::OnInput));
        assert!(rt.state.cfg.desktop_input_tuning.is_none());
        saved.apply(&mut rt.state);
        assert_eq!(rt.state.cfg.cursor_policy, Some(CursorPolicy::Always));
        assert!(rt.state.cfg.desktop_input_tuning.is_none());
    }

    #[test]
    fn compact_index_reaches_last_section_and_changes_with_page() {
        let mut rt = scene("tracking");
        for height in [COMPACT_HEIGHT, 730.0, 650.0, 600.0] {
            rt.set_viewport((900.0, height), 1.0);
            settle(&mut rt);
            let index = rt.presented("index-Tracking").unwrap().0;
            let link = rt.presented("jump-tracking-body").unwrap().0;
            assert!(
                link[1] + link[3] <= index[1] + index[3],
                "{height}: {index:?} {link:?}"
            );
        }
        rt.click("jump-tracking-body");
        settle(&mut rt);
        assert!(rt.presented("tracking-body").unwrap().0[1] < 600.0);
        rt.click("nav-Stream");
        settle(&mut rt);
        assert!(rt.find("jump-tracking-body").is_none());
        rt.click("jump-stream-picture");
        settle(&mut rt);
        // Picture is now the last VR section; scrolling stops at the page bottom.
        let picture = rt.presented("stream-picture").unwrap().0;
        let expected = SECTION_INSET.max(600.0 - 40.0 - picture[3]);
        assert!((picture[1] - expected).abs() < 2.0, "{picture:?}");
        rt.click("nav-Logs");
        settle(&mut rt);
        assert!(rt.find("jump-stream-picture").is_none());
        assert!(rt.find("index-Logs").is_none());
    }

    #[test]
    fn nearest_routing_and_per_display_vr_overrides_update_config_and_persist() {
        use pico_connect_linux::media::encoder::EncoderBackend;
        use pico_connect_linux::media::encoder_probe::{DeviceChoices, EncoderChoice, Format};
        use pico_connect_linux::media::gpu::EncoderRouting;
        use pico_connect_linux::proto::ps_rpc::pico_connect::DisplayType;

        let mut rt = scene("stream-qsv");
        rt.state.encoder_picker.devices = Some(vec![
            DeviceChoices {
                desktop_vulkan: Some(true),
                id: Some("0000:01:00.0".into()),
                label: "NVIDIA RTX 4070".into(),
                encoders: vec![EncoderChoice {
                    backend: EncoderBackend::Nvenc,
                    formats: vec![Format::ALL[1]],
                }],
            },
            DeviceChoices {
                desktop_vulkan: None,
                id: Some("0000:00:02.0".into()),
                label: "Intel UHD".into(),
                encoders: vec![EncoderChoice {
                    backend: EncoderBackend::Qsv,
                    formats: vec![Format::ALL[1]],
                }],
            },
        ]);
        let mut d = rt.state.st.displays.clone();
        for display in &mut d {
            if display.display_name.starts_with("DP-2") {
                display.display_type = DisplayType::KDisplayTypePhysical as i32;
            }
        }
        let r = rt.state.st.displays_revision;
        rt.state.set_displays(d, r);

        // Non-Auto specific GPUs (NVENC, VA-API, Software) hide both QSV and multi-GPU routing.
        for backend in [
            EncoderBackend::Nvenc,
            EncoderBackend::Vaapi,
            EncoderBackend::Software,
        ] {
            rt.state.cfg.encoder_backend = backend;
            rt.state.cfg.encoder_gpu = None;
            settle(&mut rt);
            assert!(rt.find("qsv-matrix").is_none(), "{backend:?} should hide qsv-matrix");
            assert!(rt.find("encoder-routing").is_none(), "{backend:?} should hide encoder-routing");
            assert!(rt.find("vr-encoder-trigger").is_none(), "{backend:?} should hide vr-encoder");
            assert!(
                rt.find("display-encoder-DP-2-trigger").is_none(),
                "{backend:?} should hide display-encoder-DP-2"
            );
        }

        // Intel QSV shows QSV options while still hiding multi-GPU routing controls.
        rt.state.cfg.encoder_backend = EncoderBackend::Qsv;
        rt.state.cfg.encoder_gpu = Some("0000:00:02.0".into());
        settle(&mut rt);
        assert!(rt.find("qsv-matrix").is_some());
        assert!(rt.find("encoder-routing").is_none());
        assert!(rt.find("vr-encoder-trigger").is_none());
        assert!(rt.find("display-encoder-DP-2-trigger").is_none());

        // Switching to Auto shows both QSV options and multi-GPU routing controls.
        rt.state.cfg.encoder_backend = EncoderBackend::Auto;
        rt.state.cfg.encoder_gpu = None;
        settle(&mut rt);
        assert!(rt.find("qsv-matrix").is_some());
        assert!(rt.find("encoder-routing").is_some());
        assert!(rt.find("vr-encoder-trigger").is_some());
        assert!(rt.find("display-encoder-DP-2-trigger").is_some());

        // Switching to Nearest GPU persists and marks pending restart.
        // (The scene sets app_version_name after the base capture, so Protocol stays pending as well.)
        rt.update(|_, tx| tx.scroll_center("encoder-routing/segment1"));
        settle(&mut rt);
        rt.click("encoder-routing/segment1");
        settle(&mut rt);
        assert_eq!(rt.state.cfg.encoder_routing, EncoderRouting::Nearest);
        assert!(rt.find("qsv-matrix").is_some());
        assert_eq!(rt.state.pending_groups(), ["Protocol", "Encoding & packets"]);

        // Select an independent VR GPU override (reveal the row; it sits below the fold).
        rt.update(|_, tx| tx.scroll_center("vr-encoder-trigger"));
        settle(&mut rt);
        rt.click("vr-encoder-trigger");
        settle(&mut rt);
        rt.click("vr-encoder-option-nvenc:0000:01:00.0");
        settle(&mut rt);
        assert_eq!(
            rt.state.cfg.vr_encoder.as_ref().map(|e| (e.backend, e.gpu.as_deref())),
            Some((EncoderBackend::Nvenc, Some("0000:01:00.0")))
        );

        // Select a per-display override for a physical display.
        rt.update(|_, tx| tx.scroll_center("display-encoder-DP-2-trigger"));
        settle(&mut rt);
        rt.click("display-encoder-DP-2-trigger");
        settle(&mut rt);
        rt.click("display-encoder-DP-2-option-qsv:0000:00:02.0");
        settle(&mut rt);
        assert_eq!(
            rt.state
                .cfg
                .display_encoders
                .get("DP-2")
                .map(|e| (e.backend, e.gpu.as_deref())),
            Some((EncoderBackend::Qsv, Some("0000:00:02.0")))
        );

        // Round-trip through Settings capture & apply.
        let saved = settings::Settings::capture(&rt.state);
        rt.state.cfg.encoder_routing = EncoderRouting::Global;
        rt.state.cfg.vr_encoder = None;
        rt.state.cfg.display_encoders.clear();
        saved.apply(&mut rt.state);
        assert_eq!(rt.state.cfg.encoder_routing, EncoderRouting::Nearest);
        assert_eq!(
            rt.state.cfg.vr_encoder.as_ref().map(|e| e.backend),
            Some(EncoderBackend::Nvenc)
        );
        assert_eq!(
            rt.state.cfg.display_encoders.get("DP-2").map(|e| e.backend),
            Some(EncoderBackend::Qsv)
        );

        // Pinning a specific GPU (NVENC) in the picker clears stale routing overrides
        // and hides routing & QSV controls. The per-display selector scrolled
        // the main picker out of view; reveal it before clicking.
        rt.update(|_, tx| tx.scroll_center("encoder-picker-trigger"));
        settle(&mut rt);
        rt.click("encoder-picker-trigger");
        settle(&mut rt);
        rt.click("encode-0000:01:00.0-Nvenc-1");
        settle(&mut rt);
        assert_eq!(rt.state.cfg.encoder_backend, EncoderBackend::Nvenc);
        assert_eq!(rt.state.cfg.encoder_routing, EncoderRouting::Global);
        assert!(rt.state.cfg.vr_encoder.is_none());
        assert!(rt.state.cfg.display_encoders.is_empty());
        assert!(rt.find("qsv-matrix").is_none());
        assert!(rt.find("encoder-routing").is_none());
        assert!(rt.find("vr-encoder-trigger").is_none());
        assert!(rt.find("display-encoder-DP-2-trigger").is_none());
    }

    #[test]
    fn gui_switches_newly_localized_labels_between_zh_and_en() {
        use rune::Key;
        let has = |rt: &Runtime<Gui>, needle: &str| {
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some(needle))
        };
        let has_prefix = |rt: &Runtime<Gui>, prefix: &str| {
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|t| t.starts_with(prefix)))
        };

        // Overview: HMD / IPD
        let mut rt = scene("overview");
        rt.state.lang = Lang::Zh;
        settle(&mut rt);
        assert!(has(&rt, "头显"));
        assert!(has(&rt, "瞳距"));
        rt.state.lang = Lang::En;
        settle(&mut rt);
        assert!(has(&rt, "HMD"));
        assert!(has(&rt, "IPD"));

        // Protocol selector options
        rt.click("global-protocol-version-trigger");
        settle(&mut rt);
        assert!(has(&rt, "10.6.6 · Legacy"));
        assert!(has(&rt, "20.6.7.8 · Modern"));
        rt.state.lang = Lang::Zh;
        settle(&mut rt);
        assert!(has(&rt, "10.6.6 · 旧版"));
        assert!(has(&rt, "20.6.7.8 · 新版"));
        press(&mut rt, Key::Escape);

        // SteamVR log tabs
        rt.state.page = Page::SteamVr;
        rt.state.lang = Lang::Zh;
        settle(&mut rt);
        for tab in ["启动输出", "VR 服务", "合成器", "监视器", "VR 启动", "Steam 控制台"] {
            assert!(has(&rt, tab), "missing zh SteamVR tab: {tab}");
        }
        rt.state.lang = Lang::En;
        settle(&mut rt);
        for tab in ["Launcher", "VR Server", "Compositor", "Monitor", "VR Startup", "Steam Console"] {
            assert!(has(&rt, tab), "missing en SteamVR tab: {tab}");
        }

        // Streaming VR presets & Desktop capture options
        rt.state.page = Page::Stream;
        rt.state.stream_tab = pages::stream::StreamTab::Vr;
        rt.state.lang = Lang::Zh;
        settle(&mut rt);
        assert!(has(&rt, "流畅"));
        assert!(has(&rt, "DP 最高"));
        rt.state.lang = Lang::En;
        settle(&mut rt);
        assert!(has(&rt, "Smooth"));
        assert!(has(&rt, "DP Max"));

        // Tracking body card summary
        rt.state.page = Page::Tracking;
        rt.state.lang = Lang::Zh;
        settle(&mut rt);
        assert!(has_prefix(&rt, "关节 "));
        rt.state.lang = Lang::En;
        settle(&mut rt);
        assert!(has_prefix(&rt, "joints "));

        // Finder alias for restart tools
        rt.click("find-settings");
        settle(&mut rt);
        press(&mut rt, Key::Text("重启 Steam".into()));
        assert!(rt.find("find-result-0").is_some());
        press(&mut rt, Key::Escape);
        rt.click("find-settings");
        settle(&mut rt);
        press(&mut rt, Key::Text("restart steam".into()));
        assert!(rt.find("find-result-0").is_some());
    }

    #[test]
    fn gui_tick_skips_redundant_redraw_when_state_revision_unchanged() {
        let mut s = Gui::new(false);
        assert!(s.tick(1.0));
        assert!(!s.tick(1.5));
        if let Ok(mut g) = s.core.status.write() {
            g.running = true;
            g.mark_changed();
        }
        assert!(s.tick(2.0));
        assert!(s.st.running);
        assert!(!s.tick(2.5));
        s.toast("hello", true);
        assert!(s.tick(2.5 + crate::state::TOAST_SECS + 0.1));
        assert!(s.toast.is_none());
    }
}
