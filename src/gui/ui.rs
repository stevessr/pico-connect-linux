//! Theme, icons and the small set of building blocks every page is made of.

use std::sync::OnceLock;

use rune::tok::TextStyle;
use rune::{Color, El, Icon, Tx, col, el, icon, row, spacer, text};
use rune_kit::{
    Kit, PaletteSeed, SegmentedControl, Select, SelectAppearance, SelectOption, Slider, Switch,
};

use crate::state::Gui;

// ---- Theme ------------------------------------------------------------------------------

pub fn kit(dark: bool) -> &'static Kit {
    static D: OnceLock<Kit> = OnceLock::new();
    static L: OnceLock<Kit> = OnceLock::new();
    let hex = |c: &str| rune::color::hex(c).unwrap();
    let seed = |bg: &str, fg: &str, accent: &str| PaletteSeed {
        bg: hex(bg),
        fg: hex(fg),
        accent: hex(accent),
    };
    let make = |s: PaletteSeed| {
        let mut k = Kit::from_palette(s);
        k.c.knob_on = Color::WHITE;
        k
    };
    if dark {
        D.get_or_init(|| make(seed("#0c0d10", "#ecedf1", "#6f7dff")))
    } else {
        L.get_or_init(|| make(seed("#f6f6f8", "#15161a", "#4b5bef")))
    }
}

pub const DISPLAY: TextStyle = TextStyle::new(30.0, 650.0).tracking(-0.6);
pub const HEADLINE: TextStyle = TextStyle::new(22.0, 640.0).tracking(-0.3);
pub const METRIC: TextStyle = TextStyle::new(20.0, 600.0).features("'tnum' 1");
pub const EYEBROW: TextStyle = TextStyle::new(11.0, 600.0).tracking(0.4);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Busy,
    Bad,
    Idle,
}

pub fn tone_color(k: &Kit, tone: Tone) -> Color {
    match tone {
        Tone::Good => k.c.success.icon,
        Tone::Busy => k.c.bg_accent,
        Tone::Bad => k.c.danger.icon,
        Tone::Idle => k.c.text_faint,
    }
}

// ---- Icons ------------------------------------------------------------------------------

macro_rules! glyph {
    ($name:ident, $id:literal, $body:literal) => {
        pub static $name: Icon = Icon {
            name: $id,
            view: 16.0,
            body: $body,
        };
    };
}

glyph!(
    I_OVERVIEW,
    "pc-overview",
    r#"<path d="M2.75 9.25A5.25 5.25 0 0 1 13.25 9.25" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" fill="none"/><path d="M8 9.25L10.6 6.4" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/><circle cx="8" cy="9.25" r="1.1" fill="currentColor"/><path d="M3.5 12.5H12.5" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/>"#
);
glyph!(
    I_STREAM,
    "pc-stream",
    r#"<rect x="2" y="3.5" width="12" height="8.5" rx="2" stroke="currentColor" stroke-width="1.3" fill="none"/><path d="M6.75 6V9.5L9.75 7.75Z" fill="currentColor"/><path d="M5.5 14H10.5" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/>"#
);
glyph!(
    I_DP,
    "pc-dp",
    r#"<path d="M3 5.5H13V10L11.5 11.5H4.5L3 10Z" stroke="currentColor" stroke-width="1.3" stroke-linejoin="round" fill="none"/><path d="M5.5 8H10.5" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/><path d="M6 3V5.5M10 3V5.5" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/>"#
);
glyph!(
    I_DESKTOP,
    "pc-desktop",
    r#"<rect x="1.75" y="3" width="8.5" height="6.5" rx="1.5" stroke="currentColor" stroke-width="1.3" fill="none"/><rect x="11.5" y="5.5" width="2.75" height="7" rx="1.2" stroke="currentColor" stroke-width="1.3" fill="none"/><path d="M4 12.5H8M6 9.5V12.5" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/>"#
);
glyph!(
    I_FACE,
    "pc-face",
    r#"<path d="M1.75 8C3.2 5.2 5.4 3.75 8 3.75S12.8 5.2 14.25 8C12.8 10.8 10.6 12.25 8 12.25S3.2 10.8 1.75 8Z" stroke="currentColor" stroke-width="1.3" stroke-linejoin="round" fill="none"/><circle cx="8" cy="8" r="2" stroke="currentColor" stroke-width="1.3" fill="none"/>"#
);
glyph!(
    I_VR,
    "pc-vr",
    r#"<path d="M2.5 5.5H13.5A1 1 0 0 1 14.5 6.5V10A1.5 1.5 0 0 1 13 11.5H10.6L8.9 9.6A1.2 1.2 0 0 0 7.1 9.6L5.4 11.5H3A1.5 1.5 0 0 1 1.5 10V6.5A1 1 0 0 1 2.5 5.5Z" stroke="currentColor" stroke-width="1.3" stroke-linejoin="round" fill="none"/>"#
);
glyph!(
    I_TUNING,
    "pc-tuning",
    r#"<path d="M2.5 4.5H13.5M2.5 8H13.5M2.5 11.5H13.5" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/><circle cx="5.5" cy="4.5" r="1.4" fill="currentColor"/><circle cx="10.5" cy="8" r="1.4" fill="currentColor"/><circle cx="6.5" cy="11.5" r="1.4" fill="currentColor"/>"#
);
glyph!(
    I_LOGS,
    "pc-logs",
    r#"<path d="M3 4.5H13M3 8H10.5M3 11.5H12" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/>"#
);
glyph!(
    I_POWER,
    "pc-power",
    r#"<path d="M8 2.5V7.5" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/><path d="M4.6 4.6A4.75 4.75 0 1 0 11.4 4.6" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" fill="none"/>"#
);
glyph!(
    I_MARK,
    "pc-mark",
    r#"<path fill-rule="evenodd" d="M3.5 4H12.5A2 2 0 0 1 14.5 6V10A2 2 0 0 1 12.5 12H10.4L8.9 10.3A1.2 1.2 0 0 0 7.1 10.3L5.6 12H3.5A2 2 0 0 1 1.5 10V6A2 2 0 0 1 3.5 4ZM5.25 6.75A1.25 1.25 0 1 0 5.25 9.25A1.25 1.25 0 1 0 5.25 6.75ZM10.75 6.75A1.25 1.25 0 1 0 10.75 9.25A1.25 1.25 0 1 0 10.75 6.75Z" fill="currentColor"/>"#
);

// ---- Layout pieces ----------------------------------------------------------------------

/// Keep anchors with the actual panels: capability-gated panels must never
/// leave dead links in the sidebar.
pub struct PageContent {
    pub body: El,
    pub sections: Vec<(&'static str, &'static str)>,
}

pub fn page(
    k: &Kit,
    title: &str,
    trailing: Option<El>,
    body: Vec<(&'static str, &'static str, El)>,
) -> PageContent {
    let mut head = row()
        .w_full()
        .flex_wrap()
        .center_y()
        .gap(12.0)
        .child(text(title.to_owned()).font(HEADLINE).color(k.c.text_strong));
    if let Some(t) = trailing {
        head = head.child(spacer()).child(t);
    }
    let sections = body.iter().map(|&(key, label, _)| (key, label)).collect();
    let body = col()
        .w_full()
        .max_w(880.0)
        .gap(22.0)
        .px(36.0)
        .pt(30.0)
        .pb(40.0)
        .child(head)
        .children(body.into_iter().map(|(key, _, panel)| panel.key(key)))
        .key("page-content");
    PageContent { body, sections }
}

/// A titled list of rows on one surface, separated by hairlines.
pub fn group(k: &Kit, title: &str, tag: Option<El>, rows: Vec<El>) -> El {
    let mut head = row().gap(8.0).center_y().px(4.0);
    if !title.is_empty() {
        head = head.child(
            text(title.to_uppercase())
                .font(EYEBROW)
                .color(k.c.text_faint),
        );
    }
    if let Some(t) = tag {
        head = head.child(t);
    }
    let n = rows.len();
    let mut body = col()
        .w_full()
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .radius(12.0)
        .clip_rounded(12.0);
    for (i, r) in rows.into_iter().enumerate() {
        body = body.child(r);
        if i + 1 < n {
            body = body.child(el().w_full().h(1.0).fill(k.c.border_weak));
        }
    }
    col().w_full().gap(8.0).child(head).child(body)
}

/// A surface without a title, for free-form content.
pub fn panel(k: &Kit) -> El {
    col()
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_weak)
        .radius(12.0)
        .padding(18.0)
        .gap(14.0)
}

/// One setting: label on the left, control on the right.
pub fn item(k: &Kit, label: &str, control: El) -> El {
    item_row(k, label, control.label(label))
}

/// An action already has a name such as “Remove”. Keep that verb rather
/// than replacing it with the setting's name in the accessibility tree.
pub fn item_row(k: &Kit, label: &str, control: El) -> El {
    row()
        .w_full()
        .flex_wrap()
        .min_h(48.0)
        .px(16.0)
        .py(8.0)
        .gap(12.0)
        .center_y()
        .child(
            text(label.to_owned())
                .font(k.ty.ui)
                .color(k.c.text_base)
                .grow(1.0)
                .min_w(0.0)
                .wrap(),
        )
        .child(control)
}

/// Raised, hoverable note. Keep the full text available to assistive technology.
pub fn info(k: &Kit, hint: &str) -> El {
    col().size(18.0, 22.0).items_start().child(
        row().size(15.0, 15.0).radius(7.5).center()
            .border(1.0, k.c.border_strong).hover_fill(k.c.hover)
            .child(text("?").font(k.ty.text_xsmall_medium).color(k.c.text_muted))
    ).label(hint.to_owned()).help(hint.to_owned()).help_delay(0.18)
}

pub fn explained(k: &Kit, label: &str, hint: &str, control: El) -> El {
    row().w_full().min_h(48.0).px(16.0).py(8.0).gap(6.0).center_y()
        .child(text(label.to_owned()).font(k.ty.ui).color(k.c.text_base).shrink().min_w(0.0).wrap())
        .child(info(k, hint)).child(spacer()).child(control.label(label))
}

/// A setting whose control sits under its label (wide controls).
pub fn item_block(k: &Kit, label: &str, trailing: Option<El>, control: El) -> El {
    let mut head = row()
        .w_full()
        .center_y()
        .child(text(label.to_owned()).font(k.ty.ui).color(k.c.text_base));
    if let Some(t) = trailing {
        head = head.child(spacer()).child(t);
    }
    col()
        .w_full()
        .px(16.0)
        .py(14.0)
        .gap(12.0)
        .child(head)
        .child(control)
}

pub fn row_pad(content: El) -> El {
    row()
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(10.0)
        .center_y()
        .child(content.shrink().min_w(0.0).wrap())
}

pub fn dot(c: Color, size: f32) -> El {
    el().size(size, size).radius(size / 2.0).fill(c)
}

/// A status pill: coloured dot and a short label.
pub fn pill(k: &Kit, label: &str, tone: Tone) -> El {
    let c = tone_color(k, tone);
    row()
        .self_start()
        .gap(7.0)
        .center_y()
        .px(10.0)
        .h(24.0)
        .radius(12.0)
        .fill(c.alpha(0.12))
        .child(dot(c, 7.0))
        .child(
            text(label.to_owned())
                .font(k.ty.small_medium)
                .color(k.c.text_base),
        )
}

/// A tiny tag next to a group title.
pub fn tag(k: &Kit, label: &str) -> El {
    row()
        .px(6.0)
        .h(17.0)
        .center_y()
        .radius(5.0)
        .border(1.0, k.c.border_base)
        .child(
            text(label.to_owned())
                .font(k.ty.text_xsmall_medium)
                .color(k.c.text_muted),
        )
}

pub fn metric(k: &Kit, value: String, label: &str) -> El {
    col()
        .gap(3.0)
        .child(text(value).font(METRIC).color(k.c.text_strong))
        .child(
            text(label.to_owned())
                .font(k.ty.small)
                .color(k.c.text_muted),
        )
}

pub fn muted(k: &Kit, s: impl Into<String>) -> El {
    text(s.into()).font(k.ty.small).color(k.c.text_muted)
}

/// A caution about the settings above it.
pub fn warning(k: &Kit, s: impl Into<String>) -> El {
    text(s.into())
        .font(k.ty.small)
        .color(k.c.warning.fg)
        .w_full()
}

pub fn mono(k: &Kit, s: impl Into<String>) -> El {
    text(s.into()).font(k.ty.mono).color(k.c.text_muted)
}

/// A labelled horizontal meter.
pub fn meter(k: &Kit, label: &str, value: f32) -> El {
    let v = value.clamp(0.0, 1.0);
    row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            text(label.to_owned())
                .font(k.ty.small)
                .color(k.c.text_muted)
                .w(132.0),
        )
        .child(
            el().grow(1.0)
                .h(6.0)
                .radius(3.0)
                .fill(k.c.layer_03)
                .child(el().w_frac(v).h_full().radius(3.0).fill(k.c.bg_accent)),
        )
        .child(
            text(format!("{:.0}%", value * 100.0))
                .font(k.ty.small)
                .color(k.c.text_muted)
                .w(38.0)
                .align(rune::Align::End),
        )
}

// ---- Controls ---------------------------------------------------------------------------

pub fn switch(k: &Kit, on: bool, f: impl Fn(&mut Gui) + 'static) -> El {
    switch_with(k, on, false, f)
}

/// A switch that can be greyed out (`disabled`: shown, not operable).
pub fn switch_with(k: &Kit, on: bool, disabled: bool, f: impl Fn(&mut Gui) + 'static) -> El {
    Switch::new(on)
        .hide_label()
        .disabled(disabled)
        .on_toggle(f)
        .build(k)
}

pub fn seg<S: AsRef<str>>(
    k: &Kit,
    labels: &[S],
    sel: Option<usize>,
    f: impl Fn(&mut Gui, usize) + Clone + 'static,
) -> El {
    SegmentedControl::new(labels, sel)
        .fit()
        .on_pick(move |s: &mut Gui, i, _: &mut Tx| f(s, i))
        .build(k)
}

pub fn slider_item(
    k: &Kit,
    label: &str,
    key: &'static str,
    value: f32,
    range: std::ops::RangeInclusive<f32>,
    step: f32,
    shown: String,
    f: impl Fn(&mut Gui, f32, bool) + 'static,
) -> El {
    item(k, label, slider(k, label, key, value, range, step, shown, f))
}

pub fn slider(
    k: &Kit,
    label: &str,
    key: &'static str,
    value: f32,
    range: std::ops::RangeInclusive<f32>,
    step: f32,
    shown: String,
    f: impl Fn(&mut Gui, f32, bool) + 'static,
) -> El {
    slider_with(k, label, key, value, range, step, shown, false, f)
}

/// A slider that can be greyed out (`disabled`: shown, not operable).
#[allow(clippy::too_many_arguments)]
pub fn slider_with(
    k: &Kit,
    label: &str,
    key: &'static str,
    value: f32,
    range: std::ops::RangeInclusive<f32>,
    step: f32,
    shown: String,
    disabled: bool,
    f: impl Fn(&mut Gui, f32, bool) + 'static,
) -> El {
    Slider::new(key, value)
        .label(label)
        .range(range)
        .step(step)
        .disabled(disabled)
        .hide_label()
        .value_text(shown.clone())
        .width(240.0)
        .on_change(f)
        .build(k)
        .key(key)
        .pipe(|s| {
            row().gap(12.0).center_y().child(s).child(
                text(shown)
                    .font(k.ty.small_medium)
                    .color(k.c.text_muted)
                    .w(76.0),
            )
        })
}

/// A dropdown whose options are `(id, label)`; the open state lives in `Gui::open`.
pub fn select(
    s: &Gui,
    k: &Kit,
    layer: &mut Vec<El>,
    key: &'static str,
    opts: Vec<(&'static str, String)>,
    current: &str,
    f: impl Fn(&mut Gui, &str) + Clone + 'static,
) -> El {
    select_owned(s, k, layer, key, opts.into_iter().map(|(id, label)| (id.to_owned(), label)).collect(), current, f)
}

/// Select with runtime-discovered stable identifiers (e.g. monitor connector names).
pub fn select_owned(
    s: &Gui,
    k: &Kit,
    layer: &mut Vec<El>,
    key: &'static str,
    opts: Vec<(String, String)>,
    current: &str,
    f: impl Fn(&mut Gui, &str) + Clone + 'static,
) -> El {
    select_owned_width(s, k, layer, key, opts, current, 250.0, f)
}

pub fn select_owned_width(s: &Gui, k: &Kit, layer: &mut Vec<El>, key: &'static str, opts: Vec<(String, String)>, current: &str, width: f32, f: impl Fn(&mut Gui, &str) + Clone + 'static) -> El {
    let options: Vec<SelectOption> = opts
        .into_iter()
        .map(|(id, l)| SelectOption::new(id, l))
        .collect();
    Select::options(key, options)
        .appearance(SelectAppearance::Field)
        .width(width)
        .menu_width(width)
        .current(Some(current))
        .open(s.open == Some(key))
        .on_toggle(move |s: &mut Gui| s.open = if s.open == Some(key) { None } else { Some(key) })
        .on_close(|s: &mut Gui| s.open = None)
        .on_choose(move |s: &mut Gui, v: &str, _: &mut Tx| {
            s.open = None;
            f(s, v);
        })
        .build(k, layer)
}

pub fn select_dynamic(
    s: &Gui,
    k: &Kit,
    layer: &mut Vec<El>,
    key: String,
    opts: Vec<(String, String)>,
    current: &str,
    f: impl Fn(&mut Gui, &str) + Clone + 'static,
) -> El {
    let options: Vec<SelectOption> = opts
        .into_iter()
        .map(|(id, l)| SelectOption::new(id, l))
        .collect();
    let is_open = s.open == Some("display-encoder")
        && s.open_display.as_deref() == Some(key.as_str());
    let toggle_key = key.clone();
    Select::options(key, options)
        .appearance(SelectAppearance::Field)
        .width(250.0)
        .menu_width(250.0)
        .current(Some(current))
        .open(is_open)
        .on_toggle(move |s: &mut Gui| {
            let same = s.open == Some("display-encoder")
                && s.open_display.as_deref() == Some(toggle_key.as_str());
            if same {
                s.open = None;
                s.open_display = None;
            } else {
                s.open = Some("display-encoder");
                s.open_display = Some(toggle_key.clone());
            }
        })
        .on_close(|s: &mut Gui| {
            s.open = None;
            s.open_display = None;
        })
        .on_choose(move |s: &mut Gui, v: &str, _: &mut Tx| {
            s.open = None;
            s.open_display = None;
            f(s, v);
        })
        .build(k, layer)
}

pub fn icon_el(i: &'static Icon, size: f32, c: Color) -> El {
    icon(i, size).color(c)
}

/// Small helper so builder chains can hand themselves to a closure.
pub trait Pipe: Sized {
    fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
}
impl Pipe for El {}
