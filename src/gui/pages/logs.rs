use std::collections::VecDeque;

use rune::{El, ScrollSpec, TextEdit, Tx, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit, TextInput};

use crate::state::Gui;
use crate::ui::{HEADLINE, Tone, muted, pill};

#[derive(Default)]
pub struct LogView {
    query: TextEdit,
    // Freeze just the view, not the producer or the service's bounded log.
    frozen: Option<std::sync::Arc<VecDeque<String>>>,
}

fn source(s: &Gui) -> &VecDeque<String> {
    s.logs.frozen.as_ref().unwrap_or(&s.st.logs)
}

fn visible(s: &Gui) -> impl Iterator<Item = (usize, &str)> {
    let query = s.logs.query.text.trim().to_lowercase();
    source(s).iter().enumerate().filter_map(move |(i, line)| {
        (query.is_empty() || line.to_lowercase().contains(&query)).then_some((i, line.as_str()))
    })
}

fn copy(s: &mut Gui, tx: &mut Tx) {
    let lines = visible(s).map(|(_, line)| line).collect::<Vec<_>>();
    if lines.is_empty() {
        return;
    }
    tx.copy_then(lines.join("\n"), |s: &mut Gui, result, _| {
        let msg = if result.is_ok() {
            s.t("已复制筛选出的日志", "Matching logs copied")
        } else {
            s.t(
                "无法写入剪贴板，请选中文字后手动复制",
                "Clipboard unavailable. Select the text and copy manually.",
            )
        };
        s.toast(msg.to_owned(), result.is_ok());
    });
}

pub fn view(s: &Gui, k: &Kit) -> El {
    let paused = s.logs.frozen.is_some();
    let mut count = 0;
    let lines = col()
        .w_full()
        .min_w(0.0)
        .gap(4.0)
        .padding(16.0)
        .children(visible(s).map(|(i, line)| {
            count += 1;
            text(line)
                .w_full()
                .wrap_anywhere()
                .font(k.ty.mono)
                .color(k.c.text_base)
                .selectable(true)
                .key(format!("log-{i}"))
        }));
    let body = if count == 0 {
        let hint = if source(s).is_empty() {
            s.t("暂无日志", "No logs yet")
        } else {
            s.t(
                "没有匹配的日志，请修改或清除筛选条件",
                "No matching logs. Edit or clear the filter.",
            )
        };
        col()
            .w_full()
            .grow(1.0)
            .center()
            .child(muted(k, hint))
            .key("log-empty")
    } else {
        col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::stick_bottom())
            .child(lines)
            .key("log-scroll")
    };
    let status = if paused {
        pill(k, s.t("显示已暂停", "Paused"), Tone::Busy)
    } else {
        pill(k, s.t("实时", "Live"), Tone::Good)
    };
    let filter = TextInput::new(&s.logs.query)
        .label(s.t("筛选日志", "Filter logs"))
        .placeholder(s.t("筛选日志  Ctrl+F", "Filter logs  Ctrl+F"))
        .on_edit(|s: &mut Gui| &mut s.logs.query)
        .clear_button()
        .clear_button_label(s.t("清除筛选", "Clear filter"))
        .width(None)
        .build(k)
        .key("log-filter");
    let toolbar = row()
        .w_full()
        .center_y()
        .gap(10.0)
        .child(col().grow(1.0).min_w(0.0).child(filter))
        .child(
            Button::new(if paused {
                s.t("恢复实时", "Resume")
            } else {
                s.t("暂停显示", "Pause")
            })
            .variant(if paused {
                ButtonVariant::Submit
            } else {
                ButtonVariant::Outline
            })
            .on_press(|s: &mut Gui| {
                s.logs.frozen = s.logs.frozen.is_none().then(|| s.st.logs.clone());
            })
            .build(k)
            .press_on_return()
            .key("log-pause"),
        )
        .child(
            Button::new(s.t("复制结果", "Copy results"))
                .variant(ButtonVariant::Outline)
                .disabled(count == 0)
                .on_press_tx(copy)
                .build(k)
                .press_on_return()
                .key("log-copy"),
        );
    col()
        .w_full()
        .h_full()
        .gap(16.0)
        .px(36.0)
        .pt(30.0)
        .pb(24.0)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(12.0)
                .child(
                    text(s.t("日志", "Logs"))
                        .font(HEADLINE)
                        .color(k.c.text_strong),
                )
                .child(status)
                .child(spacer())
                .child(muted(k, format!("{count} / {}", source(s).len())).key("log-count")),
        )
        .child(toolbar)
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
