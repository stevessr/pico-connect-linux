use rune::{El, row, text};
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
    page(k, "SteamVR", None, vec![status, driver, haptics])
}
