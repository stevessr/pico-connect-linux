//! A bitrate has a slider and exactly one value slot, editable in place.
use rune::{El, Key, row};
use rune_kit::{Button, ButtonVariant, Kit, NumberField, NumberFieldState, Slider};

use super::{Gui, mbps_to_kbps};
use pico_connect_linux::session::MAX_DESKTOP_BITRATE_KBPS;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bitrate {
    Desktop,
    Wifi,
}

impl Bitrate {
    fn bounds(self, s: &Gui) -> (u32, u32) {
        match self {
            Self::Desktop => (5_000, MAX_DESKTOP_BITRATE_KBPS),
            Self::Wifi => (20_000, s.cfg.wireless_vr_initial_max_kbps()),
        }
    }

    fn set(self, s: &mut Gui, mbps: f64) {
        let (min, max) = self.bounds(s);
        let kbps = mbps_to_kbps(mbps, min, max);
        match self {
            Self::Desktop => s.cfg.desktop_bitrate_kbps = kbps,
            Self::Wifi => s.cfg.p4u_tcp_max_bitrate_kbps = kbps,
        }
        s.sync_bitrate_fields();
    }

    fn editor(self, s: &mut Gui) -> &mut NumberFieldState {
        match self {
            Self::Desktop => &mut s.desktop_bitrate_field,
            Self::Wifi => &mut s.wifi_vr_bitrate_field,
        }
    }

    pub(super) fn control(self, s: &Gui, k: &Kit) -> El {
        let (label, key, kbps, field) = match self {
            Self::Desktop => (
                s.t("桌面码率", "Desktop bitrate"),
                "desk-br",
                s.cfg.desktop_bitrate_kbps,
                &s.desktop_bitrate_field,
            ),
            Self::Wifi => (
                s.t(
                    "无线 VR 初始总码率上限",
                    "Wi-Fi VR initial total bitrate limit",
                ),
                "p4u-wifi-cap",
                s.cfg.wireless_vr_initial_kbps(),
                &s.wifi_vr_bitrate_field,
            ),
        };
        let (min, max) = self.bounds(s);
        let mbps = kbps as f64 / 1000.0;
        let shown = format!("{mbps} Mbps");
        let mut control = row().center_y().gap(8.0);
        if max > min {
            control = control.child(
                Slider::new(key, mbps as f32)
                    .label(label)
                    .range(min as f32 / 1000.0..=max as f32 / 1000.0)
                    .step(1.0)
                    .hide_label()
                    .value_text(shown.clone())
                    .width(240.0)
                    .on_change(move |s: &mut Gui, v, _| self.set(s, v as f64))
                    .build(k)
                    .key(key),
            );
        }
        let value_key = format!("{key}-value");
        let number_key = format!("{key}-number");
        let slot = if s.bitrate_edit == Some(self) {
            NumberField::new(field)
                .label(label)
                .on_edit(move |s: &mut Gui| self.editor(s))
                .range(min as f64 / 1000.0..=max as f64 / 1000.0)
                .decimals(3)
                .step(1.0)
                .allow_empty(false)
                .suffix(" Mbps")
                .on_key(move |s: &mut Gui, ev, tx| match ev.key {
                    Key::Escape => {
                        s.bitrate_edit = None;
                        s.sync_bitrate_fields();
                        tx.focus(value_key.clone(), true);
                        true
                    }
                    Key::Enter => {
                        tx.focus(value_key.clone(), true);
                        false // NumberField validates and commits the draft.
                    }
                    _ => false,
                })
                .on_commit(move |s: &mut Gui, v| {
                    if let Some(v) = v {
                        self.set(s, v);
                    }
                    s.bitrate_edit = None;
                })
                .on_focus_change(|s: &mut Gui, focused, _| {
                    if !focused {
                        s.bitrate_edit = None;
                    }
                })
                .build(k)
                .key(number_key)
        } else {
            Button::new(&shown)
                .variant(ButtonVariant::GhostMuted)
                .on_press_tx(move |s: &mut Gui, tx| {
                    s.bitrate_edit = Some(self);
                    let field = self.editor(s);
                    field.set_value(Some(mbps));
                    let len = field.text().len();
                    field.edit_mut().set_selection(0, len);
                    tx.focus(number_key.clone(), true);
                })
                .build(k)
                .press_on_return()
                .key(value_key)
                .label(format!("{label}: {shown}"))
        };
        control.child(slot.w(132.0))
    }
}
