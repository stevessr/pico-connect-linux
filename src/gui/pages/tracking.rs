use rune::{El, col, el, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit, TextInput};

use pico_connect_linux::vr::face_tracking::{
    FaceTrackingMode, PICO_BLENDSHAPE_NAMES, VrcftOutputMode,
};
use pico_connect_linux::vr::session::HandSnapshot;
use pico_connect_linux::vr::steamvr_install::HandGestures;

use crate::state::Gui;
use crate::ui::{Tone, group, item, meter, mono, page, panel, pill, select, switch};

const BLENDSHAPES: [usize; 12] = [7, 28, 38, 19, 21, 10, 34, 43, 51, 3, 1, 5];

pub fn view(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &s.cfg;
    let vr = &s.vr;

    let face_modes = [
        (
            "hybrid",
            FaceTrackingMode::HybridFaceAndLips,
            s.t("面部 + 唇动 (72)", "Face + lips (72)"),
        ),
        (
            "face",
            FaceTrackingMode::FaceOnly,
            s.t("仅面部 (52)", "Face only (52)"),
        ),
        (
            "facelips",
            FaceTrackingMode::FaceAndLips,
            s.t("面部 + 唇动，无眼动", "Face + lips, no eyes"),
        ),
        (
            "lips",
            FaceTrackingMode::LipsOnly,
            s.t("仅唇动 (20)", "Lips only (20)"),
        ),
    ];
    let face_id = face_modes
        .iter()
        .find(|m| m.1 == c.face_tracking_mode)
        .map_or("hybrid", |m| m.0);
    let face_opts = face_modes.iter().map(|m| (m.0, m.2.to_owned())).collect();
    let mode_ids = face_modes.map(|m| (m.0, m.1));

    // Face and eye tracking only on headsets that have the cameras.
    let f = s.features();
    let mut rows = Vec::new();
    if f.face_tracking {
        rows.push(item(
            k,
            s.t("面部追踪", "Face tracking"),
            switch(k, c.enable_face_tracking, |s| {
                s.cfg.enable_face_tracking = !s.cfg.enable_face_tracking;
                s.push_tracking();
            }),
        ));
    }
    if f.face_tracking && c.enable_face_tracking {
        rows.push(item(
            k,
            s.t("面捕模式", "Face mode"),
            select(s, k, layer, "face-mode", face_opts, face_id, move |s, v| {
                if let Some(m) = mode_ids.iter().find(|m| m.0 == v) {
                    s.cfg.face_tracking_mode = m.1;
                    s.push_tracking();
                }
            }),
        ));
    }
    if f.eye_tracking {
        rows.push(item(
            k,
            s.t("眼动追踪", "Eye tracking"),
            switch(k, c.enable_eye_tracking, |s| {
                s.cfg.enable_eye_tracking = !s.cfg.enable_eye_tracking;
                s.push_tracking();
            }),
        ));
    }
    rows.push(item(
        k,
        s.t("手势追踪", "Hand tracking"),
        switch(k, c.enable_hand_tracking, |s| {
            s.cfg.enable_hand_tracking = !s.cfg.enable_hand_tracking;
            s.push_tracking();
        }),
    ));
    if f.body_tracking {
        rows.push(item(
            k,
            s.t("全身追踪", "Full body tracking"),
            switch(k, c.enable_body_tracking, |s| {
                s.cfg.enable_body_tracking = !s.cfg.enable_body_tracking;
                s.push_tracking();
            }),
        ));
    }
    let tracking = group(
        k,
        s.t("追踪", "Tracking"),
        Some(crate::ui::tag(k, s.t("实时生效", "Live"))),
        rows,
    );

    // ---- Bare-hand input in the SteamVR driver ----------------------------------------
    type Flag = fn(&mut HandGestures) -> &mut bool;
    let flags: [(&str, &str, bool, Flag); 4] = [
        (
            "手部防抖",
            "Hand smoothing",
            c.hand_gestures.smoothing,
            |g| &mut g.smoothing,
        ),
        (
            "左手掌心朝上捏合 1 秒打开菜单",
            "Left palm up, pinch 1 s: Dashboard",
            c.hand_gestures.dashboard,
            |g| &mut g.dashboard,
        ),
        (
            "捏合点击防偏移",
            "Steady pinch clicks",
            c.hand_gestures.click_stabilize,
            |g| &mut g.click_stabilize,
        ),
        (
            "握拳当握把",
            "Fist as grip",
            c.hand_gestures.fist_grip,
            |g| &mut g.fist_grip,
        ),
    ];
    let gestures = group(
        k,
        s.t("手势", "Gestures"),
        Some(crate::ui::tag(k, s.t("实时生效", "Live"))),
        flags
            .into_iter()
            .map(|(zh, en, on, flag)| {
                item(
                    k,
                    s.t(zh, en),
                    switch(k, on, move |s| {
                        let v = flag(&mut s.cfg.hand_gestures);
                        *v = !*v;
                        s.apply_hand_gestures();
                    }),
                )
            })
            .collect(),
    );

    // ---- VRCFT / OSC -------------------------------------------------------------------
    let vrcft_modes = [
        (
            "standalone",
            VrcftOutputMode::VrcftStandalone,
            s.t("内置 VRCFT", "Built-in VRCFT"),
        ),
        (
            "external",
            VrcftOutputMode::ExternalVrcftUdp,
            s.t("外部 VRCFT (UDP 29763)", "External VRCFT (UDP 29763)"),
        ),
        ("dual", VrcftOutputMode::Dual, s.t("同时输出", "Both")),
    ];
    let vrcft_id = vrcft_modes
        .iter()
        .find(|m| m.1 == c.vrcft_output_mode)
        .map_or("standalone", |m| m.0);
    let vrcft_ids = vrcft_modes.map(|m| (m.0, m.1));
    // Gaze angle that moves the avatar's eyes all the way (`EyeX/Y` = ±1).
    let eye_ranges: [(&'static str, f32, String); 5] = [
        ("20", 20.0, "20°".into()),
        ("25", 25.0, "25°".into()),
        ("30", 30.0, "30°".into()),
        ("40", 40.0, "40°".into()),
        (
            "raw",
            0.0,
            s.t("原始（VRCFT，45°）", "Raw (VRCFT, 45°)").to_owned(),
        ),
    ];
    let eye_range_id = eye_ranges
        .iter()
        .find(|r| (r.1 - c.vrcft_eye_range_deg).abs() < 0.5)
        .map_or("30", |r| r.0);
    let eye_range_ids = eye_ranges.clone().map(|r| (r.0, r.1));
    let osc = group(
        k,
        "VRChat",
        None,
        vec![
            item(
                k,
                s.t("输出协议", "Output"),
                select(
                    s,
                    k,
                    layer,
                    "vrcft",
                    vrcft_modes.iter().map(|m| (m.0, m.2.to_owned())).collect(),
                    vrcft_id,
                    move |s, v| {
                        if let Some(m) = vrcft_ids.iter().find(|m| m.0 == v) {
                            s.cfg.vrcft_output_mode = m.1;
                            s.apply_vrcft_mode();
                        }
                    },
                ),
            ),
            item(
                k,
                s.t("眼球转动满幅角度", "Eye look angle for full avatar range"),
                select(
                    s,
                    k,
                    layer,
                    "vrcft-eye-range",
                    eye_ranges.iter().map(|r| (r.0, r.2.clone())).collect(),
                    eye_range_id,
                    move |s, v| {
                        if let Some(r) = eye_range_ids.iter().find(|r| r.0 == v) {
                            s.cfg.vrcft_eye_range_deg = r.1;
                            s.apply_vrcft_eye();
                        }
                    },
                ),
            ),
            item(
                k,
                s.t("双眼视线同步", "Sync both eyes"),
                switch(k, c.vrcft_eye_sync, |s| {
                    s.cfg.vrcft_eye_sync = !s.cfg.vrcft_eye_sync;
                    s.apply_vrcft_eye();
                }),
            ),
            item(
                k,
                "OSC",
                switch(k, c.osc_enabled, |s| {
                    s.cfg.osc_enabled = !s.cfg.osc_enabled;
                    s.apply_osc();
                }),
            ),
            item(
                k,
                s.t("OSC 目标", "OSC target"),
                row()
                    .gap(8.0)
                    .center_y()
                    .child(
                        TextInput::new(&s.osc_target)
                            .on_edit(|s: &mut Gui| &mut s.osc_target)
                            .on_submit(|s: &mut Gui, _| s.apply_osc())
                            .width(Some(180.0))
                            .build(k)
                            .key("osc-target"),
                    )
                    .child(
                        Button::new(s.t("应用", "Apply"))
                            .variant(ButtonVariant::Outline)
                            .on_press(|s: &mut Gui| s.apply_osc())
                            .build(k),
                    ),
            ),
            item(
                k,
                s.t(
                    "重新查找 VRChat 并同步模型参数",
                    "Find VRChat again and re-sync avatar parameters",
                ),
                Button::new(s.t("刷新 VRCFT", "Refresh VRCFT"))
                    .variant(ButtonVariant::Outline)
                    .on_press(|s: &mut Gui| s.refresh_vrcft())
                    .build(k),
            ),
        ],
    );

    // ---- Live data ---------------------------------------------------------------------
    let live = |active: bool| {
        if active {
            pill(k, s.t("活跃", "Active"), Tone::Good)
        } else {
            pill(k, s.t("等待数据", "Waiting"), Tone::Idle)
        }
    };
    let face = BLENDSHAPES.iter().fold(
        panel(k)
            .grow(1.0)
            .min_w(260.0)
            .clip_rounded(12.0)
            .gap(9.0)
            .child(card_head(
                k,
                s.t("面部", "Face"),
                live(vr.face.active),
            )),
        |p, &i| {
            p.child(meter(
                k,
                PICO_BLENDSHAPE_NAMES.get(i).copied().unwrap_or("?"),
                vr.face.weight(i),
            ))
        },
    );
    let gx = (0.5 * (vr.eye.left_gaze_2d[0] + vr.eye.right_gaze_2d[0])).clamp(0.0, 1.0);
    let gy = (0.5 * (vr.eye.left_gaze_2d[1] + vr.eye.right_gaze_2d[1])).clamp(0.0, 1.0);
    let (cw, ch) = (220.0, 150.0);
    let gaze = el()
        .size(cw, ch)
        .radius(10.0)
        .fill(k.c.layer_02)
        .child(
            el().absolute(cw / 2.0, 10.0)
                .size(1.0, ch - 20.0)
                .fill(k.c.border_base),
        )
        .child(
            el().absolute(10.0, ch / 2.0)
                .size(cw - 20.0, 1.0)
                .fill(k.c.border_base),
        )
        .child(
            el().absolute(gx * cw - 7.0, gy * ch - 7.0)
                .size(14.0, 14.0)
                .radius(7.0)
                .fill(k.c.bg_accent)
                .key("gaze-dot"),
        );
    let eyes = panel(k)
        .grow(1.0)
        .min_w(260.0)
        .clip_rounded(12.0)
        .gap(12.0)
        .child(card_head(k, s.t("眼动", "Eyes"), live(vr.eye.active)))
        .child(meter(k, s.t("左眼睁开", "Left open"), vr.eye.left_openness))
        .child(meter(
            k,
            s.t("右眼睁开", "Right open"),
            vr.eye.right_openness,
        ))
        .child(row().w_full().justify_center().pt(6.0).child(gaze))
        .child(mono(
            k,
            format!(
                "L {:.2} {:.2}   R {:.2} {:.2}",
                vr.eye.left_gaze_2d[0],
                vr.eye.left_gaze_2d[1],
                vr.eye.right_gaze_2d[0],
                vr.eye.right_gaze_2d[1]
            ),
        ));
    let hand = |name: &str, h: &HandSnapshot| {
        col()
            .grow(1.0)
            .min_w(200.0)
            .gap(9.0)
            .child(
                row()
                    .w_full()
                    .center_y()
                    .child(
                        text(name.to_owned())
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base),
                    )
                    .child(spacer())
                    .child(mono(k, format!("{}/26", h.valid_joint_count()))),
            )
            .child(meter(
                k,
                s.t("食指捏合 (扳机)", "Index pinch (trigger)"),
                h.pinch_index.max(h.click_strength),
            ))
            .child(meter(
                k,
                s.t("握拳 (握把)", "Grasp (grip)"),
                h.grasp_value.max(h.pinch_middle),
            ))
            .child(meter(k, s.t("无名指 (A/X)", "Ring (A/X)"), h.pinch_ring))
            .child(meter(
                k,
                s.t("小指 (菜单)", "Little (menu)"),
                h.pinch_little,
            ))
    };
    let hands = panel(k)
        .w_full()
        .child(card_head(
            k,
            s.t("手势", "Hands"),
            live(vr.hand_tracking_active),
        ))
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(20.0)
                .child(hand(s.t("左手", "Left"), &vr.left_hand))
                .child(hand(s.t("右手", "Right"), &vr.right_hand)),
        );

    page(
        k,
        s.t("面部与眼动", "Face & Eyes"),
        None,
        vec![
            tracking,
            gestures,
            osc,
            row()
                .w_full()
                .flex_wrap()
                .gap(12.0)
                .items_start()
                .children(f.face_tracking.then_some(face))
                .children(f.eye_tracking.then_some(eyes)),
            hands,
        ],
    )
}

fn card_head(k: &Kit, title: &str, trailing: El) -> El {
    row()
        .w_full()
        .center_y()
        .pb(4.0)
        .child(
            text(title.to_owned())
                .font(k.ty.body_medium)
                .color(k.c.text_strong),
        )
        .child(spacer())
        .child(trailing)
}
