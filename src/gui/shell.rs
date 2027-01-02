use super::*;

pub(super) fn page_icon(p: Page) -> &'static rune::Icon {
    match p {
        Page::Overview => &I_OVERVIEW,
        Page::Stream => &I_STREAM,
        Page::DpVr => &I_DP,
        Page::Desktop => &I_DESKTOP,
        Page::Tracking => &I_FACE,
        Page::SteamVr => &I_VR,
        Page::Tuning => &I_TUNING,
        Page::Logs => &I_LOGS,
    }
}

// Keep all seven links on the longest pages visible at the minimum window size.
pub(super) const COMPACT_HEIGHT: f32 = 750.0;
pub(super) const SECTION_INSET: f32 = 16.0;
// The scroll spring approaches its target over several frames.
pub(super) const SCROLL_TOLERANCE: f32 = 4.0;

pub(super) fn section_index(s: &Gui, k: &Kit, cx: &Cx<Gui>, sections: &[(&'static str, &'static str)]) -> El {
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

pub(super) fn sidebar(
    s: &Gui,
    k: &Kit,
    layer: &mut Vec<El>,
    cx: &Cx<Gui>,
    sections: &[(&'static str, &'static str)],
) -> El {
    let compact = cx.window_size().1 < COMPACT_HEIGHT;
    let (status, tone) = pages::overview::status_line(s);
    let status = pages::overview::headset_name(s).unwrap_or(status);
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

pub(super) fn toast(s: &Gui, k: &Kit) -> Option<El> {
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

pub(super) fn navigate(s: &mut Gui, page: Page, tx: &mut Tx) {
    if s.page == page && page != Page::Logs {
        tx.scroll_to(format!("page-{page:?}"), 0.0, 0.0);
    }
    s.set_page(page);
}

pub(super) fn page_content(s: &Gui, k: &Kit, page: Page, layer: &mut Vec<El>) -> ui::PageContent {
    match page {
        Page::Overview => pages::overview::view(s, k),
        Page::Stream => pages::stream::view(s, k, layer),
        Page::DpVr => pages::dpvr::view(s, k),
        Page::Desktop => pages::desktop::view(s, k, layer),
        Page::Tracking => pages::tracking::view(s, k, layer),
        Page::SteamVr => pages::steamvr::view(s, k),
        Page::Tuning => pages::tuning::view(s, k),
        Page::Logs => ui::PageContent {
            body: pages::logs::view(s, k),
            sections: vec![],
        },
    }
}

pub(super) fn view(s: &Gui, cx: &mut Cx<Gui>) -> El {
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

