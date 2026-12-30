//! Service actions are always reachable, even at the bottom of a settings page.
use rune::{El, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, Dialog, Kit};

use crate::{pages, state::Gui, ui};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Stop,
    Restart,
    Baseline,
}

impl Gui {
    /// Compare against the service start, not the last autosave. Editing a
    /// setting back to its active value clears its group without a restart.
    pub fn pending_groups(&self) -> Vec<&'static str> {
        let Some(base) = &self.service_settings else {
            return vec![];
        };
        let c = &self.cfg;
        let mut groups = Vec::new();
        if c.app_version_name != base.app_version_name {
            groups.push(self.t("协议版本", "Protocol"));
        }
        if c.device_name != base.device_name
            || c.device_os_type != base.device_os_type
            || self.bind_port != base.port
            || self.enable_usb != base.usb
            || c.network_priority != base.network_priority
        {
            groups.push(self.t("主机与网络", "Host & network"));
        }
        if c.codec as i32 != base.codec
            || c.bit_depth_10 != base.bit_depth_10
            || c.encoder_backend != base.encoder_backend
            || c.encoder_gpu != base.encoder_gpu
            || c.encoder_routing != base.encoder_routing
            || c.display_encoders != base.display_encoders
            || c.vr_encoder != base.vr_encoder
            || c.nvenc_vulkan_fallback != base.nvenc_vulkan_fallback
            || c.qsv_low_power != base.qsv_low_power
            || c.qsv_color != base.qsv_color
            || c.package_type as i32 != base.package_type
            || c.experimental_1067_dynamic_extension != base.experimental_1067_dynamic_extension
        {
            groups.push(self.t("编码与封包", "Encoding & packets"));
        }
        if c.vr_frame_source != base.vr_frame_source
            || c.vr_bitrate_kbps != base.vr_bitrate_kbps
            || c.p4u_tcp_max_bitrate_kbps != base.p4u_tcp_max_bitrate_kbps
        {
            groups.push(self.t("VR 来源与码率", "VR source & bitrate"));
        }
        if c.capture_source != base.capture_source
            || c.desktop_fps != base.desktop_fps
            || c.desktop_dynamic_resolution != base.desktop_dynamic_resolution
            || c.desktop_bitrate_kbps != base.desktop_bitrate_kbps
            || c.desktop_budget != base.desktop_budget
            || (c.desktop_budget.follow_vr && c.vr_bitrate_kbps != base.vr_bitrate_kbps)
        {
            groups.push(self.t("桌面串流", "Desktop streaming"));
        }
        if c.primary_display != base.primary_display
            || c.max_virtual_displays != base.max_virtual_displays
            || c.virtual_display_fps != base.virtual_display_fps
            || c.touch_enabled != base.touch_enabled
            || c.touch_output != base.touch_output
            || c.experimental_niri_pch != base.experimental_niri_pch
        {
            groups.push(self.t("多屏与触控", "Displays & touch"));
        }
        groups
    }

    pub fn request(&mut self, action: Action) {
        self.open = None;
        if action == Action::Baseline
            || self.st.connected_peer.is_some()
            || (action == Action::Restart && !self.pending_groups().is_empty())
        {
            self.confirm = Some(action);
        } else {
            self.perform(action);
        }
    }

    fn perform(&mut self, action: Action) {
        self.confirm = None;
        match action {
            Action::Stop => self.stop_service(),
            Action::Restart => self.restart_service(),
            Action::Baseline => {
                pages::stream::apply_profile(self);
                let msg = if self.running() {
                    self.t(
                        "已载入 P4U 配置，请重启服务以应用全部设置",
                        "P4U settings loaded. Restart the service to apply all changes.",
                    )
                } else {
                    self.t(
                        "已载入 P4U 配置，启动服务后生效",
                        "P4U settings loaded. Start the service to apply them.",
                    )
                };
                self.toast(msg.to_owned(), true);
            }
        }
    }
}

pub fn service_buttons(s: &Gui, k: &Kit) -> El {
    if s.pending_start.is_some() {
        return Button::new(s.t("取消启动", "Cancel start"))
            .variant(ButtonVariant::Outline)
            .on_press(Gui::stop_service)
            .build(k)
            .w_full()
            .key("cancel-start");
    }
    if !s.running() {
        return Button::new(s.t("启动服务", "Start service"))
            .variant(ButtonVariant::Submit)
            .icon(&ui::I_POWER)
            .on_press(Gui::start_service)
            .build(k)
            .press_on_return()
            .w_full()
            .key("service");
    }
    let pending = s.pending_groups();
    let restart = s.t("重启服务", "Restart service");
    let (label, hint, variant) = if pending.is_empty() {
        (
            s.t("重启", "Restart").to_owned(),
            restart.to_owned(),
            ButtonVariant::Outline,
        )
    } else {
        (
            format!("{} ({})", s.t("应用", "Apply"), pending.len()),
            format!(
                "{}: {}",
                s.t("重启并应用", "Restart to apply"),
                pending.join(" · ")
            ),
            ButtonVariant::Submit,
        )
    };
    row()
        .w_full()
        .gap(8.0)
        .child(
            Button::new(s.t("停止", "Stop"))
                .icon(&ui::I_POWER)
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut Gui| s.request(Action::Stop))
                .build(k)
                .press_on_return()
                .w(88.0)
                .label(s.t("停止服务", "Stop service"))
                .key("service"),
        )
        .child(
            Button::new(label)
                .variant(variant)
                .on_press(|s: &mut Gui| s.request(Action::Restart))
                .build(k)
                .press_on_return()
                .grow(1.0)
                .help(hint.clone())
                .label(hint)
                .key("restart"),
        )
}

pub fn dialog(s: &Gui, k: &Kit, layer: &mut Vec<El>) {
    let Some(action) = s.confirm else { return };
    let (title, submit) = match action {
        Action::Stop => (
            s.t("停止服务？", "Stop the service?"),
            s.t("停止服务", "Stop service"),
        ),
        Action::Restart => (
            s.t("重启并应用设置？", "Restart and apply settings?"),
            s.t("重启服务", "Restart service"),
        ),
        Action::Baseline => (
            s.t("载入 P4U 推荐配置？", "Load the P4U baseline?"),
            s.t("载入配置", "Load settings"),
        ),
    };
    let message = if action == Action::Baseline {
        s.t("这会覆盖当前的编码、分辨率、码率、画质与追踪设置，并关闭 DP-VR。协议版本和按键映射不变。", "Replaces encoding, resolution, bitrate, picture and tracking settings, and turns off DP-VR. Protocol and button bindings are kept.")
    } else if s.st.connected_peer.is_none() {
        s.t(
            "服务将短暂中断，随后使用新设置启动。",
            "The service will briefly stop, then start with the new settings.",
        )
    } else if action == Action::Stop {
        s.t("停止服务会断开头显并结束当前串流。再次连接前，需要先启动服务。", "This disconnects the headset and ends the stream. Start the service again before reconnecting.")
    } else {
        s.t("重启会断开头显并中断当前串流。服务启动后，请在头显中重新连接。", "Restarting disconnects the headset and interrupts the stream. Reconnect from the headset after the service starts.")
    };
    let mut body = col().w_full().px(16.0).pb(16.0).gap(12.0).child(
        text(message)
            .w_full()
            .wrap()
            .font(k.ty.ui)
            .color(k.c.text_base),
    );
    if action == Action::Restart {
        let pending = s.pending_groups();
        if !pending.is_empty() {
            let changes = format!("{}: {}", s.t("待应用", "Pending"), pending.join(" · "));
            body = body.child(
                text(changes)
                    .font(k.ty.ui_medium)
                    .color(k.c.text_accent)
                    .w_full()
                    .wrap()
                    .key("pending-groups"),
            );
        }
    }
    let cancel = s.t("取消", "Cancel");
    let buttons = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(spacer())
        .child(
            Button::new(cancel)
                .variant(ButtonVariant::Outline)
                .on_press(|s: &mut Gui| s.confirm = None)
                .build(k)
                .press_on_return()
                .autofocus()
                .key("confirm-cancel"),
        )
        .child(
            Button::new(submit)
                .variant(if action == Action::Stop {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Submit
                })
                .on_press(move |s: &mut Gui| s.perform(action))
                .build(k)
                .press_on_return()
                .key("confirm-action"),
        );
    Dialog::new("confirm", title)
        .open(true)
        .width(424.0)
        .fit()
        .on_close(|s: &mut Gui| s.confirm = None)
        .close_label(cancel)
        .child(body)
        .footer(buttons)
        .build(k, layer);
}
