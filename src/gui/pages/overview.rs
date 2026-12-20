use pico_connect_linux::headset::PeerProtocol;
use rune::{El, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Kit};

use crate::state::Gui;
use crate::ui::{self, DISPLAY, Tone, group, metric, muted, page, pill, row_pad, tag};

pub fn view(s: &Gui, k: &Kit) -> El {
    let st = &s.st;
    let vr = &s.vr;

    let (status, tone) = status_line(s);
    let hero = {
        let mut card = col()
            .w_full()
            .padding(26.0)
            .gap(22.0)
            .radius(16.0)
            .clip_rounded(16.0)
            .border(1.0, k.c.border_weak)
            .linear_gradient(
                160.0,
                [
                    (0.0, k.c.bg_accent.alpha(0.16)),
                    (0.55, k.c.layer_01),
                    (1.0, k.c.layer_01),
                ],
            );
        let head = col()
            .gap(8.0)
            .child(pill(k, &status, tone))
            .child(text(hero_title(s)).font(DISPLAY).color(k.c.text_strong));
        card = card.child(head);
        if let Some(peer) = &st.connected_peer {
            let mode = match (peer.desktop_streaming, peer.vr_streaming) {
                (true, true) => s.t("桌面 + VR", "Desktop + VR"),
                (true, false) => s.t("桌面串流", "Desktop"),
                (false, true) => s.t("VR 串流", "VR"),
                (false, false) => s.t("待机", "Idle"),
            };
            let link = if peer.is_usb { "USB" } else { "Wi-Fi" };
            let connect10 = peer.protocol == PeerProtocol::Connect10;
            // 10.6.x does not take part in clock sync.
            let clock_offset = if connect10 || vr.clock_offset_us.abs() > 10_000_000 {
                "—".to_owned()
            } else {
                format!("{:.2} ms", vr.clock_offset_us as f64 / 1000.0)
            };
            card = card.child(
                row()
                    .w_full()
                    .flex_wrap()
                    .gap(24.0)
                    .child(metric(
                        k,
                        battery_label(vr.hmd_battery_percent),
                        s.t("电量", "Battery"),
                    ))
                    .child(metric(k, mode.to_owned(), s.t("模式", "Mode")))
                    .child(metric(k, link.to_owned(), s.t("连接方式", "Link")))
                    .child(metric(
                        k,
                        if connect10 { "10.6" } else { "20" }.to_owned(),
                        s.t("互联协议", "Protocol"),
                    ))
                    .child(metric(k, clock_offset, s.t("时钟偏移", "Clock offset"))),
            );
            card = card.child(muted(k, format!("{} · {}", peer.hmd_name, peer.peer_addr)));
        } else if s.running() {
            card = card.child(muted(
                k,
                s.t(
                    "在头显中打开 PICO 互联并选择本机",
                    "Open PICO Connect on the headset and choose this PC",
                ),
            ));
        } else {
            card = card.child(
                row().child(
                    Button::new(s.t("启动服务", "Start service"))
                        .variant(ButtonVariant::Submit)
                        .icon(&ui::I_POWER)
                        .on_press(|s: &mut Gui| s.start_service())
                        .build(k),
                ),
            );
        }
        card
    };

    // Headsets found on the network (read-only; the headset always initiates the connection).
    let connected_ip = st
        .connected_peer
        .as_ref()
        .and_then(|p| p.peer_addr.parse::<std::net::SocketAddr>().ok())
        .map(|a| a.ip());
    let mut found = Vec::new();
    for peer in &st.discovered_peers {
        let here = connected_ip == Some(peer.addr.ip());
        let mut r = row()
            .w_full()
            .gap(12.0)
            .center_y()
            .child(ui::dot(
                if here {
                    k.c.success.icon
                } else {
                    k.c.text_faint
                },
                7.0,
            ))
            .child(
                text(peer.addr.to_string())
                    .font(k.ty.mono)
                    .color(k.c.text_base),
            )
            .child(
                muted(k, peer.service_id.clone())
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .truncate(),
            );
        if here {
            r = r.child(pill(k, s.t("已连接", "Connected"), Tone::Good));
        }
        r = r.child(tag(k, peer.method));
        found.push(row_pad(r).key(format!("peer-{}", peer.addr)));
    }
    if found.is_empty() && s.running() {
        found.push(row_pad(muted(k, s.t("暂未发现", "None yet"))));
    }
    let discovered = (!found.is_empty())
        .then(|| group(k, s.t("已发现的头显", "Discovered headsets"), None, found));

    // Live tracking.
    let pos = |p: [f32; 3]| format!("{:+.2}  {:+.2}  {:+.2}", p[0], p[1], p[2]);
    let hmd = tile(
        k,
        "HMD",
        vec![
            (s.t("位置 (m)", "Position (m)"), pos(vr.hmd.position)),
            ("IPD", format!("{:.1} mm", vr.ipd * 1000.0)),
        ],
    );
    let ctrl = |name: &str, c: &pico_connect_linux::vr::session::ControllerSnapshot| {
        tile(
            k,
            name,
            vec![
                (s.t("扳机", "Trigger"), format!("{:.0}%", c.trigger * 100.0)),
                (s.t("握把", "Grip"), format!("{:.0}%", c.grip * 100.0)),
                (
                    s.t("摇杆", "Stick"),
                    format!("{:+.2}  {:+.2}", c.joystick_x, c.joystick_y),
                ),
                (s.t("电量", "Battery"), battery_label(c.battery_percent)),
            ],
        )
    };
    let tracking = col()
        .w_full()
        .gap(8.0)
        .child(
            text(s.t("实时追踪", "Live tracking").to_uppercase())
                .font(ui::EYEBROW)
                .color(k.c.text_faint)
                .px(4.0),
        )
        .child(
            row()
                .w_full()
                .flex_wrap()
                .gap(12.0)
                .child(hmd)
                .child(ctrl(s.t("左手柄", "Left"), &vr.left_controller))
                .child(ctrl(s.t("右手柄", "Right"), &vr.right_controller)),
        );

    let mut body = vec![hero];
    body.extend(discovered);
    body.push(tracking);
    page(k, s.t("概览", "Overview"), None, body)
}

fn tile(k: &Kit, title: &str, rows: Vec<(&str, String)>) -> El {
    let mut c = ui::panel(k)
        .grow(1.0)
        .min_w(210.0)
        .clip_rounded(12.0)
        .gap(10.0)
        .child(
            text(title.to_owned())
                .font(k.ty.ui_medium)
                .color(k.c.text_strong),
        );
    for (l, v) in rows {
        c = c.child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(muted(k, l.to_owned()))
                .child(spacer())
                .child(text(v).font(k.ty.mono).color(k.c.text_base)),
        );
    }
    c
}

pub fn status_line(s: &Gui) -> (String, Tone) {
    if s.st.connected_peer.is_some() {
        (s.t("已连接", "Connected").to_owned(), Tone::Good)
    } else if s.st.running {
        (
            s.t("等待头显", "Waiting for headset").to_owned(),
            Tone::Busy,
        )
    } else {
        (s.t("服务未运行", "Service stopped").to_owned(), Tone::Bad)
    }
}

fn hero_title(s: &Gui) -> String {
    match &s.st.connected_peer {
        Some(p) if p.hmd_model != pico_connect_linux::headset::HeadsetModel::Unknown => {
            p.hmd_model.display_name().to_owned()
        }
        Some(p) => p.hmd_name.clone(),
        None if s.st.running => format!("TCP {}", s.st.listening_port),
        None => "PICO Connect".to_owned(),
    }
}

fn battery_label(percent: i32) -> String {
    if (0..=100).contains(&percent) {
        format!("{percent}%")
    } else {
        "—".into()
    }
}
