//! ANSI 104 layout with extended function and media rows. Key identities are Linux evdev codes, not character codes.
use super::{Gui, Hand, IDS, Kit, muted};
use pico_connect_linux::desktop::input::{
    BUTTON_NATIVE, EXTENDED_FUNCTION_KEYS, KEY_CAMERA_ACCESS_DISABLE, KEY_CAMERA_ACCESS_ENABLE,
    KEY_CAMERA_ACCESS_TOGGLE, KEY_TOUCHPAD_TOGGLE, sort_binding,
};
use rune::{Color, El, col, el, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Dialog};

type Key = (u16, &'static str);
const MAIN: &[&[Key]] = &[
    &[
        (1, "Esc"),
        (59, "F1"),
        (60, "F2"),
        (61, "F3"),
        (62, "F4"),
        (63, "F5"),
        (64, "F6"),
        (65, "F7"),
        (66, "F8"),
        (67, "F9"),
        (68, "F10"),
        (87, "F11"),
        (88, "F12"),
    ],
    &[
        (41, "`"),
        (2, "1"),
        (3, "2"),
        (4, "3"),
        (5, "4"),
        (6, "5"),
        (7, "6"),
        (8, "7"),
        (9, "8"),
        (10, "9"),
        (11, "0"),
        (12, "-"),
        (13, "="),
        (14, "Backspace"),
    ],
    &[
        (15, "Tab"),
        (16, "Q"),
        (17, "W"),
        (18, "E"),
        (19, "R"),
        (20, "T"),
        (21, "Y"),
        (22, "U"),
        (23, "I"),
        (24, "O"),
        (25, "P"),
        (26, "["),
        (27, "]"),
        (43, "\\"),
    ],
    &[
        (58, "Caps"),
        (30, "A"),
        (31, "S"),
        (32, "D"),
        (33, "F"),
        (34, "G"),
        (35, "H"),
        (36, "J"),
        (37, "K"),
        (38, "L"),
        (39, ";"),
        (40, "'"),
        (28, "Enter"),
    ],
    &[
        (42, "Shift"),
        (44, "Z"),
        (45, "X"),
        (46, "C"),
        (47, "V"),
        (48, "B"),
        (49, "N"),
        (50, "M"),
        (51, ","),
        (52, "."),
        (53, "/"),
        (54, "Shift"),
    ],
    &[
        (29, "Ctrl"),
        (125, "Win"),
        (56, "Alt"),
        (57, "Space"),
        (100, "Alt"),
        (126, "Win"),
        (127, "Menu"),
        (97, "Ctrl"),
    ],
];
const NAV: &[&[Key]] = &[
    &[(99, "Prt"), (70, "Scr"), (119, "Pause")],
    &[(110, "Ins"), (102, "Home"), (104, "Pg↑")],
    &[(111, "Del"), (107, "End"), (109, "Pg↓")],
    &[],
    &[(103, "↑")],
    &[(105, "←"), (108, "↓"), (106, "→")],
];
const PAD: &[&[Key]] = &[
    &[(69, "Num"), (98, "/"), (55, "*"), (74, "-")],
    &[(71, "7"), (72, "8"), (73, "9"), (78, "+")],
    &[(75, "4"), (76, "5"), (77, "6")],
    &[(79, "1"), (80, "2"), (81, "3"), (96, "Ent")],
    &[(82, "0"), (83, ".")],
];

const MEDIA: &[(u16, &str, &str)] = &[
    (165, "上一曲", "Previous"),
    (164, "播放/暂停", "Play/Pause"),
    (163, "下一曲", "Next"),
    (166, "停止", "Stop"),
    (113, "静音", "Mute"),
    (114, "音量−", "Volume −"),
    (115, "音量+", "Volume +"),
    (248, "麦克风静音", "Mic mute"),
];

const LIGHTING: &[(u16, &str, &str)] = &[
    (224, "亮度−", "Dimmer"),
    (225, "亮度+", "Brighter"),
    (244, "自动亮度", "Auto light"),
    (245, "关闭屏幕", "Screen off"),
    (227, "切换显示", "Display"),
    (228, "背光开关", "Keys on/off"),
    (229, "键盘背光−", "Key light −"),
    (230, "键盘背光+", "Key light +"),
];

const SYSTEM: &[(u16, &str, &str)] = &[
    (KEY_CAMERA_ACCESS_TOGGLE, "摄像头开关", "Cam toggle"),
    (KEY_CAMERA_ACCESS_ENABLE, "启用摄像头", "Cam on"),
    (KEY_CAMERA_ACCESS_DISABLE, "禁用摄像头", "Cam off"),
    (KEY_TOUCHPAD_TOGGLE, "触控板开关", "Touchpad"),
    (152, "锁屏", "Lock"),
    (142, "睡眠", "Sleep"),
    (140, "计算器", "Calculator"),
    (217, "搜索", "Search"),
];

fn name(s: &Gui, code: u16) -> String {
    match code {
        BUTTON_NATIVE => s.t("默认行为", "Default").into(),
        0 => s.t("禁用", "Disabled").into(),
        272 => s.t("鼠标左键", "Mouse left").into(),
        273 => s.t("鼠标右键", "Mouse right").into(),
        274 => s.t("鼠标中键", "Mouse middle").into(),
        158 => s.t("后退", "Back").into(),
        159 => s.t("前进", "Forward").into(),
        97 => "R Ctrl".into(),
        54 => "R Shift".into(),
        100 => "R Alt".into(),
        126 => "R Win".into(),
        _ => {
            if let Some(&(_, label)) = EXTENDED_FUNCTION_KEYS.iter().find(|k| k.0 == code) {
                return label.into();
            }
            if let Some(&(_, zh, en)) = [MEDIA, LIGHTING, SYSTEM].into_iter().flatten().find(|k| k.0 == code) {
                return s.t(zh, en).into();
            }
            for (rows, numpad) in [(MAIN, false), (NAV, false), (PAD, true)] {
                for &(key, label) in rows.iter().flat_map(|r| r.iter()) {
                    if key == code {
                        return if numpad && code != 69 {
                            format!("Num {label}")
                        } else {
                            label.into()
                        };
                    }
                }
            }
            format!("evdev {code}")
        }
    }
}

fn caption(s: &Gui, keys: &[u16]) -> String {
    keys.iter()
        .map(|&key| name(s, key))
        .collect::<Vec<_>>()
        .join(" + ")
}

pub(super) fn open(s: &mut Gui, hand: Hand, slot: usize) {
    s.binding_draft = s
        .cfg
        .desktop_input_tuning
        .as_ref()
        .map_or_else(|| vec![BUTTON_NATIVE], |t| t.binding(hand as usize, slot));
    s.open = Some(IDS[hand as usize][slot]);
}

fn close(s: &mut Gui) {
    s.open = None;
    s.binding_draft.clear();
}

fn toggle(keys: &mut Vec<u16>, code: u16) {
    if matches!(code, 0 | BUTTON_NATIVE) {
        keys.clear();
        keys.push(code);
        return;
    }
    keys.retain(|&v| !matches!(v, 0 | BUTTON_NATIVE));
    if let Some(i) = keys.iter().position(|&v| v == code) {
        keys.remove(i);
    } else {
        keys.push(code);
        sort_binding(keys);
    }
}

struct Picker<'a> {
    s: &'a Gui,
    k: &'a Kit,
    id: &'static str,
}
impl Picker<'_> {
    fn key(&self, code: u16, label: &str) -> El {
        let k = self.k;
        let on = self.s.binding_draft.contains(&code);
        let title = name(self.s, code);
        row()
            .center()
            .radius(5.)
            .fill(if on { k.c.bg_accent } else { k.c.layer_03 })
            .border(1., if on { k.c.bg_accent } else { k.c.border_base })
            .hover_fill(if on {
                k.c.bg_accent.alpha(0.85)
            } else {
                k.c.layer_04
            })
            .child(
                text(label.to_owned())
                    .font(k.ty.text_xsmall_medium)
                    .color(if on { Color::WHITE } else { k.c.text_base }),
            )
            .key(format!("{}-option-{code}", self.id))
            .label(title.clone())
            .help(title)
            .on_press(move |s: &mut Gui| toggle(&mut s.binding_draft, code))
    }

    fn mouse(&self) -> El {
        let k = self.k;
        let mut mouse = el()
            .size(88., 122.)
            .radius(44.)
            .fill(k.c.layer_03)
            .border(1., k.c.border_strong)
            .clip_rounded(44.);
        for (code, x, corners) in [(272, 0., [44., 0., 0., 0.]), (273, 45., [0., 44., 0., 0.])] {
            mouse = mouse.child(
                self.key(code, "")
                    .absolute(x, 0.)
                    .size(43., 55.)
                    .corners(corners),
            );
        }
        mouse
            .child(el().absolute(0., 55.).size(88., 1.).fill(k.c.border_strong))
            .child(
                self.key(274, "")
                    .absolute(36., 14.)
                    .size(16., 32.)
                    .radius(8.)
                    .child(
                        col()
                            .gap(3.)
                            .children((0..5).map(|_| el().size(7., 1.).fill(k.c.text_muted))),
                    ),
            )
            .child(
                el().absolute(42., 83.)
                    .size(4., 10.)
                    .radius(2.)
                    .fill(k.c.border_strong),
            )
    }

    fn keyboard(&self) -> El {
        let mut main = col().grow(1.).w(0.).gap(4.);
        for (i, keys) in MAIN.iter().enumerate() {
            let mut line = row().w_full().gap(3.).h(29.);
            for &(code, label) in *keys {
                let weight = match code {
                    14 | 28 => 2.4,
                    15 | 43 | 58 => 1.6,
                    42 | 54 => 2.5,
                    57 => 6.,
                    _ => 1.,
                };
                if i == 0 && matches!(code, 59 | 63 | 67) {
                    line = line.child(el().w(10.));
                }
                line = line.child(self.key(code, label).w(0.).grow(weight).h(29.));
            }
            main = main.child(line);
        }
        let mut nav = el().size(114., 194.);
        for (i, keys) in NAV.iter().enumerate() {
            for (j, &(code, label)) in keys.iter().enumerate() {
                let x = if i == 4 { 1 } else { j };
                nav = nav.child(
                    self.key(code, label)
                        .absolute(x as f32 * 39., i as f32 * 33.)
                        .size(36., 29.),
                );
            }
        }
        let mut pad = el().size(141., 194.);
        for (i, keys) in PAD.iter().enumerate() {
            for (j, &(code, label)) in keys.iter().enumerate() {
                let x = if code == 83 { 2 } else { j };
                pad = pad.child(
                    self.key(code, label)
                        .absolute(x as f32 * 36., (i + 1) as f32 * 33.)
                        .size(
                            if code == 82 { 69. } else { 33. },
                            if matches!(code, 78 | 96) { 62. } else { 29. },
                        ),
                );
            }
        }
        row().w_full().gap(10.).child(main).child(nav).child(pad)
    }

    fn extended_keys(&self) -> El {
        let keys = |label: &'static str, codes: &[Key]| {
            row().w_full().gap(4.).center_y()
                .child(muted(self.k, label).w(76.))
                .children(codes.iter().map(|&(code, title)| {
                    self.key(code, title).w(0.).grow(1.).h(24.)
                }))
        };
        let mut rows = col().w_full().gap(3.)
            .child(keys(self.s.t("扩展键", "Extended"), &EXTENDED_FUNCTION_KEYS));
        for (label, group) in [
            (self.s.t("媒体键", "Media"), MEDIA),
            (self.s.t("屏幕与背光", "Lighting"), LIGHTING),
            (self.s.t("系统与设备", "System"), SYSTEM),
        ] {
            let localized: Vec<_> = group.iter()
                .map(|&(code, zh, en)| (code, self.s.t(zh, en)))
                .collect();
            rows = rows.child(keys(label, &localized));
        }
        rows
    }

    fn dialog(&self, layer: &mut Vec<El>, title: &str, hand: Hand, slot: usize) {
        let (s, k) = (self.s, self.k);
        let mut options = row().gap(6.);
        for code in [BUTTON_NATIVE, 0, 158, 159] {
            options = options.child(self.key(code, &name(s, code)).px(12.).h(29.));
        }
        let summary = caption(s, &s.binding_draft);
        let summary = if summary.is_empty() {
            s.t("请选择按键", "Select a key").to_owned()
        } else {
            summary
        };
        let body=col().w_full().px(16.).pb(4.).gap(7.)
            .child(row().w_full().center_y().gap(22.).child(self.mouse()).child(
                col().grow(1.).min_w(0.).gap(10.).child(options)
                    .child(row().gap(5.).center_y().child(muted(k,s.t("组合操作","Combination")))
                        .child(crate::ui::info(k,s.t("点击可多选或取消。修饰键先按下，最后松开。系统快捷键需桌面环境和硬件支持。","Click to toggle actions. Modifiers press first and release last. System keys require desktop and hardware support."))))
                    .child(text(summary.clone()).w_full().font(k.ty.body_medium).color(k.c.text_strong).help(summary))
            )).child(self.keyboard()).child(self.extended_keys());
        let buttons = row()
            .w_full()
            .gap(8.)
            .center_y()
            .child(
                Button::new(s.t("清空", "Clear"))
                    .variant(ButtonVariant::Ghost)
                    .on_press(|s: &mut Gui| s.binding_draft.clear())
                    .build(k)
                    .key("binding-clear"),
            )
            .child(spacer())
            .child(
                Button::new(s.t("取消", "Cancel"))
                    .variant(ButtonVariant::Outline)
                    .on_press(close)
                    .build(k)
                    .key("binding-cancel"),
            )
            .child(
                Button::new(s.t("确认", "Confirm"))
                    .variant(ButtonVariant::Submit)
                    .disabled(s.binding_draft.is_empty())
                    .on_press(move |s: &mut Gui| {
                        if s.binding_draft.is_empty() {
                            return;
                        }
                        s.cfg
                            .desktop_input_tuning
                            .get_or_insert_with(Default::default)
                            .set_binding(hand as usize, slot, &s.binding_draft);
                        close(s);
                    })
                    .build(k)
                    .key("binding-confirm"),
            );
        Dialog::new("binding-picker", title.to_owned())
            .width(850.)
            .fit()
            .open(true)
            .on_close(close)
            .close_label(s.t("关闭", "Close"))
            .child(body)
            .footer(buttons)
            .build(k, layer);
    }
}

pub(super) fn binding(
    s: &Gui,
    k: &Kit,
    layer: &mut Vec<El>,
    hand: Hand,
    slot: usize,
    title: String,
) -> El {
    let id = IDS[hand as usize][slot];
    let current = s
        .cfg
        .desktop_input_tuning
        .as_ref()
        .map_or_else(|| vec![BUTTON_NATIVE], |t| t.binding(hand as usize, slot));
    let label = caption(s, &current);
    if s.open == Some(id) {
        Picker { s, k, id }.dialog(layer, &title, hand, slot);
    }
    row()
        .size(132., 27.)
        .radius(6.)
        .center()
        .px(5.)
        .clip_rounded(6.)
        .fill(k.c.layer_01)
        .hover_fill(k.c.hover)
        .child(muted(k, label.clone()).shrink().min_w(0.))
        .help(label)
        .label(title)
        .key(format!("{id}-trigger"))
        .on_press(move |s: &mut Gui| open(s, hand, slot))
}

#[test]
fn full_keyboard_has_unique_evdev_codes() {
    let mut keys: std::collections::HashSet<_> = [MAIN, NAV, PAD]
        .into_iter()
        .flatten()
        .flat_map(|r| r.iter().map(|v| v.0))
        .collect();
    assert_eq!(keys.len(), 104);
    for code in EXTENDED_FUNCTION_KEYS.iter().map(|k| k.0).chain([MEDIA, LIGHTING, SYSTEM].into_iter().flatten().map(|k| k.0)) {
        assert!(keys.insert(code), "duplicate evdev key {code}");
        let mut tuning = pico_connect_linux::desktop::input::DesktopInputTuning::default();
        tuning.set_binding(0, 0, &[code]);
        assert_eq!(tuning.binding(0, 0), [code]);
    }
}
