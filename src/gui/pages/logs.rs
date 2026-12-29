use std::cell::{Ref, RefCell};
use std::collections::VecDeque;
use std::sync::Arc;

use rune::{El, ScrollSpec, TextEdit, Tx, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit, TextInput};

use crate::state::Gui;
use crate::ui::{HEADLINE, Tone, muted, pill};

#[derive(Default)]
struct FilteredCache {
    valid: bool,
    arc_ptr: usize,
    len: usize,
    front_ptr: Option<usize>,
    back_ptr: Option<usize>,
    query: String,
    indices: Vec<usize>,
}

#[derive(Default)]
pub struct LogView {
    query: TextEdit,
    // Freeze just the view, not the producer or the service's bounded log.
    frozen: Option<Arc<VecDeque<String>>>,
    cache: RefCell<FilteredCache>,
}

fn source_arc(s: &Gui) -> &Arc<VecDeque<String>> {
    s.logs.frozen.as_ref().unwrap_or(&s.st.logs)
}

fn contains_ascii_case_insensitive(haystack: &str, needle_lower_ascii: &[u8]) -> bool {
    if needle_lower_ascii.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    if needle_lower_ascii.len() > h.len() {
        return false;
    }
    let first = needle_lower_ascii[0];
    let rest = &needle_lower_ascii[1..];
    let end = h.len() - needle_lower_ascii.len();
    for i in 0..=end {
        if h[i].to_ascii_lowercase() == first
            && h[i + 1..i + needle_lower_ascii.len()]
                .iter()
                .zip(rest)
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return true;
        }
    }
    false
}

fn filtered_indices(s: &Gui) -> Ref<'_, [usize]> {
    let src = source_arc(s);
    let arc_ptr = Arc::as_ptr(src) as usize;
    let len = src.len();
    let front_ptr = src.front().map(|l| l.as_ptr() as usize);
    let back_ptr = src.back().map(|l| l.as_ptr() as usize);
    let raw_query = s.logs.query.text.as_str();
    {
        let mut cache = s.logs.cache.borrow_mut();
        if !cache.valid
            || cache.arc_ptr != arc_ptr
            || cache.len != len
            || cache.front_ptr != front_ptr
            || cache.back_ptr != back_ptr
            || cache.query != raw_query
        {
            cache.valid = true;
            cache.arc_ptr = arc_ptr;
            cache.len = len;
            cache.front_ptr = front_ptr;
            cache.back_ptr = back_ptr;
            cache.query.clear();
            cache.query.push_str(raw_query);
            cache.indices.clear();
            let trimmed = raw_query.trim();
            if trimmed.is_empty() {
                cache.indices.extend(0..len);
            } else if trimmed.is_ascii() {
                let needle = trimmed.to_ascii_lowercase();
                let needle_bytes = needle.as_bytes();
                for (i, line) in src.iter().enumerate() {
                    if contains_ascii_case_insensitive(line, needle_bytes) {
                        cache.indices.push(i);
                    }
                }
            } else {
                let needle = trimmed.to_lowercase();
                for (i, line) in src.iter().enumerate() {
                    if line.to_lowercase().contains(&needle) {
                        cache.indices.push(i);
                    }
                }
            }
        }
    }
    Ref::map(s.logs.cache.borrow(), |c| c.indices.as_slice())
}

fn copy(s: &mut Gui, tx: &mut Tx) {
    let joined = {
        let src = source_arc(s);
        let indices = filtered_indices(s);
        if indices.is_empty() {
            return;
        }
        let mut out = String::new();
        for (pos, &idx) in indices.iter().enumerate() {
            if let Some(line) = src.get(idx) {
                if pos > 0 {
                    out.push('\n');
                }
                out.push_str(line);
            }
        }
        out
    };
    tx.copy_then(joined, |s: &mut Gui, result, _| {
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
    let src = source_arc(s);
    let indices = filtered_indices(s);
    let count = indices.len();
    let lines = col()
        .w_full()
        .min_w(0.0)
        .gap(4.0)
        .padding(16.0)
        .children(indices.iter().filter_map(|&i| {
            let line = src.get(i)?;
            Some(
                text(line.as_str())
                    .w_full()
                    .wrap_anywhere()
                    .font(k.ty.mono)
                    .color(k.c.text_base)
                    .selectable(true)
                    .key(format!("log-{i}")),
            )
        }));
    let body = if count == 0 {
        let hint = if src.is_empty() {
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
                .child(muted(k, format!("{count} / {}", src.len())).key("log-count")),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_case_insensitive_and_unicode_log_filter_cache() {
        assert!(contains_ascii_case_insensitive("SteamVR connected", b"vr"));
        assert!(contains_ascii_case_insensitive("VR", b"vr"));
        assert!(!contains_ascii_case_insensitive("V", b"vr"));
        assert!(contains_ascii_case_insensitive("anything", b""));

        let mut s = Gui::new(true);
        s.st.logs = Arc::new(VecDeque::from([
            "VR stream started".to_owned(),
            "audio ready".to_owned(),
            "Über-mode enabled".to_owned(),
        ]));
        s.logs.query = TextEdit::new("  vR ".to_owned());
        assert_eq!(&*filtered_indices(&s), &[0]);
        // Same Arc/len/query hits cache.
        assert_eq!(&*filtered_indices(&s), &[0]);
        // Non-ASCII query falls back to Unicode case-folding.
        s.logs.query = TextEdit::new("über".to_owned());
        assert_eq!(&*filtered_indices(&s), &[2]);
        // Pushing a new log invalidates cache even when Arc is mutated in place.
        Arc::make_mut(&mut s.st.logs).push_back("ÜBER second".to_owned());
        assert_eq!(&*filtered_indices(&s), &[2, 3]);
    }
}
