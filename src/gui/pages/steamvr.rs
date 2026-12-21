use rune::{El, ScrollSpec, col, row, text};
use rune_kit::{Button, ButtonVariant, Kit};

use crate::state::Gui;
use crate::ui::{Tone, group, item, page, panel, pill};

pub fn view(s: &Gui, k: &Kit) -> El {
    let sv = &s.steamvr;
    let chip = |label: String, ok: bool| pill(k, &label, if ok { Tone::Good } else { Tone::Idle });
    let mut chips = row()
        .w_full()
        .gap(8.0)
        .flex_wrap()
        .child(chip("vrserver".into(), sv.vrserver_running))
        .child(chip(
            s.t("驱动已安装", "Driver installed").into(),
            sv.driver_installed,
        ))
        .child(chip(
            s.t("驱动已注册", "Driver registered").into(),
            sv.driver_registered,
        ))
        .child(chip(
            s.t("驱动已连接", "Driver connected").into(),
            s.st.steamvr_driver_connected,
        ))
        .child(chip(
            format!("{} {}", s.captured, s.t("帧", "frames")),
            s.captured > 0,
        ));
    if sv.vk_layer_installed {
        chips = chips.child(chip(
            s.t("旧版 Vulkan Layer", "Legacy Vulkan layer").into(),
            true,
        ));
    }
    let status = panel(k)
        .w_full()
        .child(
            text(s.t("状态", "Status").to_owned())
                .font(k.ty.body_medium)
                .color(k.c.text_strong),
        )
        .child(chips);

    let driver = group(
        k,
        s.t("驱动", "Driver"),
        None,
        vec![
            item(
                k,
                s.t("安装并注册驱动", "Install and register driver"),
                row()
                    .flex_wrap()
                    .gap(8.0)
                    .child(
                        Button::new(s.t("安装", "Install"))
                            .variant(ButtonVariant::Submit)
                            .on_press(|s: &mut Gui| s.install_steamvr(false))
                            .build(k),
                    )
                    .child(
                        Button::new(s.t("含 Vulkan Layer", "With Vulkan layer"))
                            .variant(ButtonVariant::Ghost)
                            .on_press(|s: &mut Gui| s.install_steamvr(true))
                            .build(k),
                    ),
            ),
            item(
                k,
                s.t("取消注册", "Unregister"),
                Button::new(s.t("取消注册", "Unregister"))
                    .variant(ButtonVariant::Outline)
                    .on_press(|s: &mut Gui| s.unregister_steamvr())
                    .build(k),
            ),
            item(
                k,
                s.t("启动 SteamVR", "Launch SteamVR"),
                Button::new(s.t("启动", "Launch"))
                    .variant(ButtonVariant::Outline)
                    .on_press(|s: &mut Gui| s.launch_steamvr())
                    .build(k),
            ),
        ],
    );
    let busy = s.steam_restarting;
    let armed = s.steam_restart_armed();
    let tools = group(
        k,
        s.t(
            "卡住时：先等正常退出，不行再强制结束，然后重新启动",
            "When stuck: clean exit, then kill, then start again",
        ),
        None,
        vec![
            item(
                k,
                s.t(
                    "重启 SteamVR（Steam 不受影响）",
                    "Restart SteamVR (Steam keeps running)",
                ),
                Button::new(s.t("重启 SteamVR", "Restart SteamVR"))
                    .variant(ButtonVariant::Outline)
                    .disabled(busy)
                    .on_press(|s: &mut Gui| s.restart_steamvr())
                    .build(k),
            ),
            item(
                k,
                s.t(
                    "重启 Steam（结束所有 Steam 进程，含 SteamVR 和游戏）",
                    "Restart Steam (ends every Steam process, SteamVR and games too)",
                ),
                Button::new(if armed {
                    s.t("再按一次确认", "Press again to confirm")
                } else {
                    s.t("重启 Steam", "Restart Steam")
                })
                .variant(if armed {
                    ButtonVariant::Submit
                } else {
                    ButtonVariant::Outline
                })
                .disabled(busy)
                .on_press(|s: &mut Gui| s.restart_steam())
                .build(k),
            ),
        ],
    );
    let haptics = group(
        k,
        s.t("手柄", "Controllers"),
        None,
        vec![item(
            k,
            s.t("测试振动", "Test haptics"),
            row()
                .gap(8.0)
                .child(
                    Button::new(s.t("左手柄", "Left"))
                        .variant(ButtonVariant::Outline)
                        .on_press(|s: &mut Gui| s.test_haptic(true))
                        .build(k),
                )
                .child(
                    Button::new(s.t("右手柄", "Right"))
                        .variant(ButtonVariant::Outline)
                        .on_press(|s: &mut Gui| s.test_haptic(false))
                        .build(k),
                ),
        )],
    );
    page(
        k,
        "SteamVR",
        None,
        vec![status, driver, tools, haptics, logs_panel(s, k)],
    )
}

/// Tail of SteamVR's log files plus our own VR log, one source at a time.
fn logs_panel(s: &Gui, k: &Kit) -> El {
    let tabs = row()
        .w_full()
        .gap(5.0)
        .flex_wrap()
        .children(s.steamvr_logs.iter().enumerate().map(|(i, l)| {
            Button::new(l.name)
                .variant(if i == s.steamvr_log_source {
                    ButtonVariant::Submit
                } else {
                    ButtonVariant::Outline
                })
                .on_press(move |s: &mut Gui| s.steamvr_log_source = i)
                .build(k)
        }));
    let source = s.steamvr_logs.get(s.steamvr_log_source);
    let detail = source
        .and_then(|l| l.path.as_ref())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| {
            s.t(
                "进程内日志 / 尚无日志文件",
                "In-process log / no log file yet",
            )
            .to_owned()
        });
    let body =
        match source.filter(|l| !l.lines.is_empty()) {
            None => col().w_full().h(300.0).center().child(
                text(s.t("暂无该来源的日志", "No logs from this source yet")).color(k.c.text_faint),
            ),
            Some(l) => col()
                .w_full()
                .h(300.0)
                .min_h(0.0)
                .scroll(ScrollSpec::stick_bottom())
                .child(col().w_full().gap(3.0).padding(8.0).children(
                    l.lines.iter().enumerate().map(|(i, line)| {
                        text(line.clone())
                            .font(k.ty.mono)
                            .color(k.c.text_base)
                            .selectable(true)
                            .key(format!("vr-log-{i}"))
                    }),
                ))
                .key(format!("steamvr-log-scroll-{}", s.steamvr_log_source)),
        };
    panel(k)
        .w_full()
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    text(s.t("SteamVR 日志", "SteamVR logs"))
                        .font(k.ty.body_medium)
                        .color(k.c.text_strong),
                )
                .child(
                    Button::new(s.t("刷新", "Refresh"))
                        .variant(ButtonVariant::Outline)
                        .on_press(|s: &mut Gui| s.poll_steamvr())
                        .build(k),
                ),
        )
        .child(tabs)
        .child(
            text(detail)
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .selectable(true),
        )
        .child(
            col()
                .w_full()
                .border(1.0, k.c.border_weak)
                .radius(8.0)
                .clip_rounded(8.0)
                .child(body),
        )
        .child(
            text(s.t(
                "每 2 秒刷新 · 每个来源保留最近 160 行 · 可选中文字复制",
                "Refreshes every 2 seconds · latest 160 lines per source · select text to copy",
            ))
            .font(k.ty.ui)
            .color(k.c.text_muted),
        )
}
