use rune::{El, ScrollSpec, col, text};
use rune_kit::Kit;

use crate::state::Gui;
use crate::ui::HEADLINE;

/// Full-height log view that follows the newest line.
pub fn view(s: &Gui, k: &Kit) -> El {
    let lines = col()
        .w_full()
        .min_w(0.0)
        .gap(3.0)
        .padding(16.0)
        .children(s.st.logs.iter().enumerate().map(|(i, l)| {
            text(l.clone())
                .w_full()
                .wrap_anywhere()
                .font(k.ty.mono)
                .color(k.c.text_base)
                .selectable(true)
                .key(format!("log-{i}"))
        }));
    let body = if s.st.logs.is_empty() {
        col()
            .w_full()
            .grow(1.0)
            .center()
            .child(text(s.t("暂无日志", "No logs yet").to_owned()).color(k.c.text_faint))
    } else {
        col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::stick_bottom())
            .child(lines)
            .key("log-scroll")
    };
    col()
        .w_full()
        .h_full()
        .gap(18.0)
        .px(36.0)
        .pt(30.0)
        .pb(24.0)
        .child(
            text(s.t("日志", "Logs").to_owned())
                .font(HEADLINE)
                .color(k.c.text_strong),
        )
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_weak)
                .radius(12.0)
                .clip_rounded(12.0)
                .child(body),
        )
}
