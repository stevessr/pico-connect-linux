use rune::{El, col, el, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit, TextInput};

use pico_connect_linux::vr::face_tracking::{
    FaceTrackingMode, PICO_BLENDSHAPE_NAMES, VrcftOutputMode,
};
use pico_connect_linux::vr::session::{HandSnapshot, TrackingOriginLevel};
use pico_connect_linux::vr::steamvr_install::HandGestures;

use crate::state::Gui;
use crate::ui::{Tone, group, item, meter, mono, page, panel, pill, select, select_owned, switch};

const BLENDSHAPES: [usize; 12] = [7, 28, 38, 19, 21, 10, 34, 43, 51, 3, 1, 5];

pub fn view(s: &Gui, k: &Kit, layer: &mut Vec<El>) -> crate::ui::PageContent {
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

    let face_supported = c.supports_face_tracking(s.peer_name());
    let eye_supported = c.supports_eye_tracking(s.peer_name());
    let mut rows = vec![item(
        k,
        s.t("面部 / 唇动追踪", "Face / lip tracking"),
        if face_supported { switch(k, c.enable_face_tracking, |s| {
            s.cfg.enable_face_tracking = !s.cfg.enable_face_tracking;
            s.push_tracking();
        }) } else { crate::ui::muted(k,s.t("禁用（硬件不支持）","Disabled (hardware unsupported)")) },
    )];
    if face_supported && c.enable_face_tracking {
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
    rows.push(item(
        k,
        s.t("眼动追踪", "Eye tracking"),
        if !eye_supported {
            crate::ui::muted(k, s.t("禁用（硬件不支持）", "Disabled (hardware unsupported)"))
        } else {
            switch(k, c.enable_eye_tracking, |s| {
                s.cfg.enable_eye_tracking = !s.cfg.enable_eye_tracking;
                s.push_tracking();
            })
        },
    ));
    rows.push(item(
        k,
        s.t("手势追踪", "Hand tracking"),
        switch(k, c.enable_hand_tracking, |s| {
            s.cfg.enable_hand_tracking = !s.cfg.enable_hand_tracking;
            s.push_tracking();
        }),
    ));
    rows.push(item(
        k,
        s.t("体感追踪 (Motion Tracker)", "Body tracking (Motion Tracker)"),
        switch(k, c.enable_body_tracking, |s| {
            s.cfg.enable_body_tracking = !s.cfg.enable_body_tracking;
            s.push_tracking();
        }),
    ));
    if c.enable_body_tracking {
        let alg_modes = [
            ("swift", 0i32, s.t("低功耗模式", "Swift / low power")),
            ("full", 1i32, s.t("高精度全身", "High accuracy")),
        ];
        let alg_id = alg_modes
            .iter()
            .find(|m| m.1 == c.body_tracking_alg_mode)
            .map_or("full", |m| m.0);
        let alg_ids = alg_modes.map(|m| (m.0, m.1));
        rows.push(item(
            k,
            s.t("体感算法模式", "Body tracking mode"),
            select(
                s,
                k,
                layer,
                "body-alg",
                alg_modes.iter().map(|m| (m.0, m.2.to_owned())).collect(),
                alg_id,
                move |s, v| {
                    if let Some(m) = alg_ids.iter().find(|m| m.0 == v) {
                        s.cfg.body_tracking_alg_mode = m.1;
                        s.push_tracking();
                    }
                },
            ),
        ));
        rows.push(crate::ui::item_row(
            k,
            s.t("头显体感校准", "Body tracker calibration"),
            Button::new(s.t("启动头显校准", "Launch calib app"))
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut Gui| {
                    s.start_body_calib(1);
                })
                .build(k),
        ));
    }
    let tracking = group(
        k,
        s.t("追踪", "Tracking"),
        Some(crate::ui::info(k, s.t("实时生效", "Live"))),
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
        Some(crate::ui::info(k, s.t("实时生效", "Live"))),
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
                            .label(s.t("OSC 目标地址", "OSC target address"))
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
            crate::ui::item_row(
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
                "{} {:.2} {:.2}   {} {:.2} {:.2}",
                s.t("左", "L"),
                vr.eye.left_gaze_2d[0],
                vr.eye.left_gaze_2d[1],
                s.t("右", "R"),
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

    // ---- VR Space, Tracking Origin & Pose Calibration -----------------------------------
    let origin_modes = [
        ("floor", TrackingOriginLevel::FloorLevel, s.t("地面原点 (Floor)", "Floor level")),
        ("eye", TrackingOriginLevel::EyeLevel, s.t("眼平原点 (Eye)", "Eye level")),
        ("stage", TrackingOriginLevel::StageLevel, s.t("舞台边界 (Stage)", "Stage level")),
    ];
    let origin_id = origin_modes
        .iter()
        .find(|m| m.1 == c.tracking_origin)
        .map_or("floor", |m| m.0);
    let origin_ids = origin_modes.map(|m| (m.0, m.1));
    let space_group = group(
        k,
        s.t("VR 空间与校准", "VR Space & Calibration"),
        Some(crate::ui::info(k, s.t("实时生效", "Live"))),
        vec![
            item(
                k,
                s.t("追踪原点", "Tracking origin"),
                select(
                    s,
                    k,
                    layer,
                    "tracking-origin",
                    origin_modes.iter().map(|m| (m.0, m.2.to_owned())).collect(),
                    origin_id,
                    move |s, v| {
                        if let Some(m) = origin_ids.iter().find(|m| m.0 == v) {
                            s.cfg.tracking_origin = m.1;
                            s.push_space_calibration();
                        }
                    },
                ),
            ),
            item(
                k,
                s.t(
                    "地面高度微调 (m)",
                    "Height offset (m)",
                ),
                row()
                    .gap(8.0)
                    .center_y()
                    .child(
                        Button::new("-0.05")
                            .variant(ButtonVariant::Outline)
                            .on_press(|s: &mut Gui| {
                                s.cfg.height_offset_m = (s.cfg.height_offset_m - 0.05).clamp(-1.5, 1.5);
                                s.push_space_calibration();
                            })
                            .build(k),
                    )
                    .child(mono(k, format!("{:+.2} m", c.height_offset_m)))
                    .child(
                        Button::new("+0.05")
                            .variant(ButtonVariant::Outline)
                            .on_press(|s: &mut Gui| {
                                s.cfg.height_offset_m = (s.cfg.height_offset_m + 0.05).clamp(-1.5, 1.5);
                                s.push_space_calibration();
                            })
                            .build(k),
                    ),
            ),
            item(
                k,
                s.t("空间重置 / 居前", "Recenter / reset VR space"),
                row()
                    .gap(8.0)
                    .child(
                        Button::new(s.t("以当前朝向居前", "Recenter here"))
                            .variant(ButtonVariant::Outline)
                            .on_press(|s: &mut Gui| {
                                s.recenter_vr_space();
                            })
                            .build(k),
                    )
                    .child(
                        Button::new(s.t("清除校准", "Reset calibration"))
                            .variant(ButtonVariant::Outline)
                            .on_press(|s: &mut Gui| {
                                s.reset_vr_space_calibration();
                            })
                            .build(k),
                    ),
            ),
        ],
    );

    let body_valid = vr
        .body_tracking
        .joints
        .iter()
        .filter(|j| j.valid)
        .count();
    let origin_label = match vr.tracking_origin {
        TrackingOriginLevel::Undefined => s.t("未定义", "Undefined"),
        TrackingOriginLevel::FloorLevel => s.t("地面", "Floor"),
        TrackingOriginLevel::EyeLevel => s.t("眼平", "Eye"),
        TrackingOriginLevel::StageLevel => s.t("舞台", "Stage"),
    };
    let mut body_card = panel(k)
        .w_full()
        .child(card_head(
            k,
            s.t("体感追踪 (24 关节 / 8 追踪器)", "Body Tracking (24 joints / 8 trackers)"),
            live(vr.body_tracking.active),
        ))
        .child(mono(
            k,
            format!(
                "{} {body_valid}/24 · {}={} · {}={:?} · {}={origin_label} ({:+.2}m)",
                s.t("关节", "joints"),
                s.t("已校准", "calibrated"),
                if vr.body_tracking.calibrated { s.t("是", "yes") } else { s.t("否", "no") },
                s.t("追踪器", "trackers"),
                vr.body_tracking.connected_tracker_ids,
                s.t("原点", "origin"),
                vr.local_space_height,
            ),
        ));

    if s.st.connected_peer.is_some() {
        let tracker_word = s.t("追踪器", "Tracker");
        if let Some(req) = &s.st.motion_tracker_request {
            body_card = body_card.child(mono(k, format!(
                "{}: {}={} · {}={:?} · {}={}",
                s.t("追踪器设备申请结果（原始值）", "Tracker device request result (raw)"),
                s.t("数量", "count"),
                req.tracker_count,
                s.t("编号", "ids"),
                req.tracker_ids,
                s.t("结果", "result"),
                req.result
            )));
        }
        if let Some(inventory) = &s.st.motion_tracker_inventory {
            body_card = body_card.child(mono(k, format!("{}: {} · {}",
                s.t("设备清单（头显报告）", "Tracker inventory (peer-reported)"),
                inventory.tracker_sum, inventory.tracker_sn.join(", "))));
        }
        for (id, connected) in &s.st.motion_tracker_connections {
            body_card = body_card.child(mono(k, format!("{tracker_word} {id} · {}",
                if *connected { s.t("已连接", "Connected") } else { s.t("已断开", "Disconnected") })));
        }
        for (id, (at, long_click)) in &s.st.motion_tracker_power_keys {
            if at.elapsed().as_secs() >= 10 { continue; }
            body_card = body_card.child(mono(k, format!("{tracker_word} {id} · {}",
                if *long_click { s.t("电源键长按", "Power key: long press") }
                else { s.t("电源键短按", "Power key: short press") })));
        }
        if !vr.body_tracking.connected_tracker_sns.is_empty() {
            body_card = body_card.child(mono(k, format!("{}: {}", s.t("追踪器序列号", "Tracker serials"), vr.body_tracking.connected_tracker_sns.join(", "))));
        }
        for (id, (at, loc)) in &s.st.motion_tracker_locations {
            if at.elapsed().as_secs() >= 5 { continue; }
            let position = loc.pose.as_ref().and_then(|p| p.position.as_ref())
                .filter(|p| p.x.is_finite() && p.y.is_finite() && p.z.is_finite())
                .map(|p| format!("{:+.3}, {:+.3}, {:+.3}", p.x, p.y, p.z)).unwrap_or_else(|| "—".into());
            body_card = body_card.child(mono(k, format!("{tracker_word} {id} · {}: 0x{:X} · {}: {position}", s.t("原始位置标志", "Raw location flags"), loc.location_flags, s.t("原始坐标", "Raw position"))));
        }
    }

    if s.st.connected_peer.is_some() && (!s.st.motion_tracker_connections.is_empty() || !s.st.motion_tracker_locations.is_empty() || s.st.motion_tracker_request.is_some() || !vr.body_tracking.connected_tracker_ids.is_empty() || vr.motion_trackers.roles.iter().any(Option::is_some)) {
        let tracker_word = s.t("追踪器", "Tracker");
        let keys = ["motion-waist","motion-chest","motion-lfoot","motion-rfoot","motion-lknee","motion-rknee","motion-lelbow","motion-relbow"];
        let labels = [s.t("腰部", "Waist"),s.t("胸部", "Chest"),s.t("左脚", "Left foot"),s.t("右脚", "Right foot"),s.t("左膝", "Left knee"),s.t("右膝", "Right knee"),s.t("左肘", "Left elbow"),s.t("右肘", "Right elbow")];
        let mut ids: std::collections::BTreeSet<u32> = s.st.motion_tracker_connections.keys().filter_map(|id| u32::try_from(*id).ok()).collect();
        ids.extend(s.st.motion_tracker_locations.keys().copied());
        ids.extend(vr.body_tracking.connected_tracker_ids.iter().copied());
        if let Some(req) = &s.st.motion_tracker_request { ids.extend(req.tracker_ids.iter().filter_map(|id| u32::try_from(*id).ok())); }
        ids.extend(vr.motion_trackers.roles.iter().flatten().copied());
        body_card = body_card.child(row().center_y().gap(5.0).child(mono(k, s.t("实体追踪器映射", "Physical tracker mapping"))).child(crate::ui::info(k,s.t("实验性：仅在 VR 与体感追踪开启时生效；坐标系待实机确认。","Experimental physical tracker mapping: active only during VR and body tracking; coordinate convention requires hardware validation."))));
        for (slot,label) in labels.iter().enumerate() {
            let mut choices = vec![("body".to_owned(), s.t("身体骨骼（默认）","Body skeleton (default)").to_owned())];
            for id in &ids {
                let status = match s.st.motion_tracker_connections.get(&u64::from(*id)) {
                    Some(true) => s.t("已连接", "Connected"),
                    Some(false) => s.t("已断开", "Disconnected"),
                    None if vr.body_tracking.connected_tracker_ids.contains(id) => s.t("身体追踪清单", "Body tracker inventory"),
                    None => s.t("连接状态未知", "Connection unknown"),
                };
                choices.push((id.to_string(), format!("{tracker_word} {id} · {status}")));
            }
            let current = vr.motion_trackers.roles[slot].map(|id| id.to_string()).unwrap_or_else(|| "body".to_owned());
            body_card = body_card.child(item(k,label,select_owned(s,k,layer,keys[slot],choices,&current,move |s,id| s.assign_motion_tracker(slot,id.parse::<u32>().ok()))));
        }
    }
    let mut panels = vec![
        ("tracking-devices", s.t("追踪开关", "Tracking options"), tracking),
        ("tracking-gestures", s.t("手势", "Gestures"), gestures),
        ("tracking-space", s.t("VR 空间与校准", "VR space & calibration"), space_group),
    ];
    if face_supported || eye_supported {
        panels.push(("tracking-osc", "VRChat", osc));
        let mut preview=row().w_full().gap(12.0).items_start();
        if face_supported { preview=preview.child(face); }
        if eye_supported { preview=preview.child(eyes); }
        panels.push(("tracking-face", s.t("追踪预览", "Tracking preview"), preview));
    }
    panels.push(("tracking-hands", s.t("手部状态", "Hand status"), hands));
    panels.push(("tracking-body", s.t("体感追踪", "Body tracking"), body_card));
    page(k,s.t("追踪","Tracking"),None,panels)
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
