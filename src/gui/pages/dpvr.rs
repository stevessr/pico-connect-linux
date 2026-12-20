use rune::{col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit};

use crate::actions::VrChange;
use crate::state::Gui;
use crate::ui::{DISPLAY, Tone, group, item, page, pill, seg, switch};

const CLARITY: [(u32, &str, &str, &str); 3] = [
    (1, "超清", "Ultra", "2800×2588"),
    (2, "极清+", "UHD+", "4200×3882"),
    (3, "传奇+", "Legend+", "5600×5176"),
];

fn apply(s: &mut Gui) {
    s.apply_vr(VrChange::DpMode);
    s.push_config();
}

pub fn view(s: &Gui, k: &Kit) -> crate::ui::PageContent {
    if !s.modern_protocol() {
        let title = s.t("协议兼容性", "Protocol compatibility");
        let message = crate::ui::row_pad(crate::ui::muted(k, s.t("当前 10.x 兼容基线不启用 DP-VR。请在左侧协议版本中选择 20.6.7.8 后重启服务。", "DP-VR is disabled in the 10.x compatibility baseline. Select 20.6.7.8 in the sidebar and restart.")));
        return page(k, "DP-VR", None, vec![("dp-compat", title, group(k, title, None, vec![message]))]);
    }
    let c = &s.cfg;
    let on = c.dpvr_mode;

    let hero = col()
        .w_full()
        .padding(26.0)
        .gap(18.0)
        .radius(16.0)
        .border(1.0, k.c.border_weak)
        .linear_gradient(
            160.0,
            [
                (0.0, k.c.bg_accent.alpha(if on { 0.2 } else { 0.06 })),
                (0.6, k.c.layer_01),
                (1.0, k.c.layer_01),
            ],
        )
        .child(
            row()
                .w_full()
                .center_y()
                .child(if on {
                    pill(k, s.t("DP 直连", "DisplayPort direct"), Tone::Good)
                } else {
                    pill(k, s.t("串流模式", "Streaming mode"), Tone::Idle)
                })
                .child(spacer())
                .child(switch(k, on, |s| {
                    s.cfg.dpvr_mode = !s.cfg.dpvr_mode;
                    apply(s);
                }).label(s.t("DP 直连", "DisplayPort direct"))),
        )
        .child(
            col()
                .gap(4.0)
                .child(text("5176×2804").font(DISPLAY).color(k.c.text_strong))
                .child(
                    text("90 Hz   DisplayPort 1.4 + DSC")
                        .font(k.ty.ui)
                        .color(k.c.text_muted),
                ),
        );

    let tiles = row()
        .w_full()
        .flex_wrap()
        .gap(10.0)
        .children(CLARITY.iter().map(|&(mode, zh, en, res)| {
            let sel = c.dpvr_clarity_mode == mode;
            let mut t = col()
                .grow(1.0)
                .min_w(140.0)
                .clip_rounded(10.0)
                .gap(4.0)
                .padding(14.0)
                .radius(10.0)
                .border(1.0, if sel { k.c.bg_accent } else { k.c.border_weak })
                .fill(if sel {
                    k.c.bg_accent.alpha(0.12)
                } else {
                    k.c.layer_02
                })
                .child(
                    text(s.t(zh, en).to_owned())
                        .font(k.ty.body_medium)
                        .color(k.c.text_strong),
                )
                .child(text(res).font(k.ty.small).color(k.c.text_muted))
                .key(format!("clarity-{mode}"));
            if mode == 3 {
                t = t.child(
                    text(s.t("注视点增强", "Foveated enhancement").to_owned())
                        .wrap()
                        .font(k.ty.small)
                        .color(k.c.text_accent),
                );
            }
            if on {
                t = t
                    .hover_fill(if sel {
                        k.c.bg_accent.alpha(0.16)
                    } else {
                        k.c.hover
                    })
                    .on_press(move |s: &mut Gui| {
                        s.cfg.dpvr_clarity_mode = mode;
                        apply(s);
                    });
            } else {
                t = t.opacity(0.45);
            }
            t
        }));

    let rotations = [
        s.t("顺时针 90°", "90° CW"),
        s.t("逆时针 90°", "90° CCW"),
        "0°",
        "180°",
    ];
    let mut rot = seg(k, &rotations, Some(c.dpvr_rotation as usize), |s, i| {
        if s.cfg.dpvr_mode {
            s.cfg.dpvr_rotation = i as u32;
            apply(s);
        }
    });
    if !on {
        rot = rot.opacity(0.45);
    }

    let clarity = col()
        .w_full()
        .gap(8.0)
        .child(
            text(s.t("清晰度", "Clarity").to_uppercase())
                .font(crate::ui::EYEBROW)
                .color(k.c.text_faint)
                .px(4.0),
        )
        .child(tiles);
    let mut reconnect = Button::new(s.t("重连 DP", "Reconnect DP")).variant(ButtonVariant::Outline);
    if on {
        reconnect = reconnect.on_press(|s: &mut Gui| s.reconnect_dp());
    }
    let mut reconnect = reconnect.build(k);
    if !on {
        reconnect = reconnect.opacity(0.45);
    }
    let panel = group(
        k,
        s.t("面板", "Panel"),
        None,
        vec![
            item(k, s.t("单眼面板旋转", "Eye panel rotation"), rot),
            crate::ui::item_row(
                k,
                s.t("头显卡在加载画面时", "Headset stuck on the loading screen"),
                reconnect,
            ),
        ],
    );

    page(k, "DP-VR", None, vec![
        ("dp-mode", s.t("连接模式", "Connection mode"), hero),
        ("dp-clarity", s.t("清晰度", "Clarity"), clarity),
        ("dp-panel", s.t("面板", "Panel"), panel),
    ])
}
