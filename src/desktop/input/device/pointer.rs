use std::io::Write;
use std::time::Duration;

use tracing::debug;

use super::super::joystick::is_modifier;
use super::super::uinput::{
    BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_KEY, EV_REL, EV_SYN, InputEvent, REL_HWHEEL, REL_WHEEL,
    REL_X, REL_Y, SYN_REPORT, encode_report,
};
use super::{CursorPolicy, Press, VirtualInputDevice};
use crate::desktop::{
    display::fill_missing_display_rects,
    pointer::{LayoutBounds, point_with_bounds},
};

impl VirtualInputDevice {
    /// Queue one event: pointer events go to the pointer backend, everything else (keyboard)
    /// into the report routed at sync time.
    pub(in crate::desktop::input) fn emit(&mut self, type_: u16, code: u16, value: i32) {
        match (type_, code) {
            (EV_KEY, BTN_LEFT | BTN_RIGHT | BTN_MIDDLE) => {
                let mask = 1u8 << (code - BTN_LEFT);
                if self.native_seam.trace && code == BTN_LEFT
                    && (self.pointer_buttons & mask != 0) != (value != 0)
                {
                    tracing::info!(target: "pico_connect_linux::input_seam",
                        kind = "left_button", down = value != 0, native_pointer = self.pointer.native());
                }
                if value != 0 {
                    self.pointer_buttons |= mask;
                } else {
                    self.pointer_buttons &= !mask;
                }
                self.pointer.button(&mut self.pending, code, value != 0)
            }
            (EV_REL, REL_HWHEEL | REL_WHEEL) => self.pointer.scroll(
                &mut self.pending,
                code == REL_HWHEEL,
                f64::from(value),
                false,
            ),
            (EV_REL, REL_X) => self.pointer.relative(&mut self.pending, value.into(), 0.),
            (EV_REL, REL_Y) => self.pointer.relative(&mut self.pending, 0., value.into()),
            _ => self.pending.push(InputEvent::new(type_, code, value)),
        }
    }

    pub(in crate::desktop::input) fn sync(&mut self) {
        self.pointer.frame();
        if self.pending.is_empty() {
            return;
        }
        if let Some(kb) = self.keyboard.as_mut() {
            if let Err(err) = kb.submit(&mut self.pending) {
                tracing::warn!(%err, "Wayland keyboard disconnected; switching to uinput");
                kb.restore_modifiers(&mut self.pending);
                self.keyboard = None;
                if self.file.is_none() {
                    self.file = Self::create_uinput(false)
                        .map_err(|err| tracing::warn!(%err, "uinput keyboard unavailable"))
                        .ok();
                }
            }
            if self.pending.is_empty() { return; }
        }
        let Some(ref mut f) = self.file else {
            self.pending.clear();
            return;
        };
        self.pending.push(InputEvent::new(EV_SYN, SYN_REPORT, 0));
        let report = encode_report(&self.pending);
        if let Err(err) = f.write_all(report) {
            debug!(%err, "{}", crate::i18n::tr("desktop input report write failed", "写入桌面输入报告失败"));
        }
        self.pending.clear();
    }

    pub(in crate::desktop::input) fn move_abs_norm(&mut self, x_norm: f32, y_norm: f32) {
        self.pointer
            .absolute_norm(&mut self.pending, x_norm, y_norm);
    }

    pub fn set_cursor_policy(&mut self, policy: CursorPolicy) {
        self.cursor_policy = Some(policy);
    }

    pub fn cursor_policy(&self) -> CursorPolicy {
        self.cursor_policy.unwrap_or_else(|| CursorPolicy::for_touch_mode(self.kde_touch.is_some()))
    }

    /// All three headset event formats report passive ray positions. Remember
    fn set_last_aim(&mut self, id: &str, x: f32, y: f32) {
        if let Some((prev_id, px, py)) = &mut self.last_aim {
            if prev_id != id {
                prev_id.clear();
                prev_id.push_str(id);
            }
            *px = x;
            *py = y;
        } else {
            self.last_aim = Some((id.to_owned(), x, y));
        }
    }

    /// them even without moving the mouse: button and stick events have no XY.
    pub(in crate::desktop::input) fn hover(&mut self, id: &str, x: f32, y: f32) {
        if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
            return;
        }
        let native = self.pointer.native();
        if native && let Some((Press::Pending, _, _, _, origin)) = &self.press {
            // The first packet from another panel can be a hover rather than
            // an ACTION_MOVE. Resolve it before aiming, so even Always mode
            // doesn't move the still-uncommitted press to the destination.
            if origin != id {
                self.pointer_press(id, 2, x, y);
            } else if self.mapped_aim(id, x, y).is_some() {
                // Keep the latest ray for independent wheel handling without
                // moving the cursor until the press has been classified.
                self.set_last_aim(id, x, y);
            }
            return;
        }
        let synthetic = self.click_release.map_or(0, |(code, _)| 1 << (code - BTN_LEFT));
        let dragging = self.press.as_ref().is_some_and(|(p, ..)| *p == Press::LeftDown)
            || (native && self.pointer_buttons & !synthetic != 0)
            || self.controller_held.iter().flatten().any(|v| {
                v.iter().any(|code| (BTN_LEFT..=BTN_MIDDLE).contains(code))
            });
        if self.cursor_policy() == CursorPolicy::Always || dragging {
            if self.aim(id, x, y) {
                self.sync();
            }
        } else if self.outputs.contains_key(id) || !self.pointer.native() {
            self.set_last_aim(id, x, y);
        }
    }

    /// uinput path: pick up a newer cached layout, and ask for a fresh one every 2 s.
    pub(in crate::desktop::input) fn sync_layout(&mut self) {
        // Only once `set_layout` has established a uinput layout.
        let Some(checked) = self.layout_checked.filter(|_| !self.pointer.native()) else {
            return;
        };
        let now = std::time::Instant::now();
        if now.duration_since(checked) >= Duration::from_secs(2) {
            self.layout_checked = Some(now);
            crate::desktop::display::request_logical_rects_refresh();
        }
        let Some((gen_, mut rects)) =
            crate::desktop::display::cached_logical_rects_if_newer(self.layout_gen)
        else {
            return;
        };
        self.layout_gen = gen_;
        fill_missing_display_rects(&mut rects, &self.layout_displays);
        if rects != self.rects {
            debug!(?rects, "{}", crate::i18n::tr("desktop layout changed; remapping pointer input", "桌面布局已变化，正在重新映射指针输入"));
            self.bounds = LayoutBounds::from_rects(&rects);
            self.rects = rects;
        }
    }

    pub(in crate::desktop::input) fn mapped_aim(&self, id: &str, x: f32, y: f32) -> Option<(u32, u32, u32, u32)> {
        // Out-of-range values can be sent as position sentinels. The layout
        // mapper clamps for uinput compatibility; a native drag must not jump
        // to an output edge on a packet that carries no usable position.
        if self.pointer.native()
            && (!(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y))
        {
            return None;
        }
        let output = self.outputs.get(id)?;
        point_with_bounds(&self.rects, self.bounds, output, x, y)
    }

    pub(in crate::desktop::input) fn aim(&mut self, id: &str, x: f32, y: f32) -> bool {
        self.sync_layout();
        let Some((px, py, w, h)) = self.mapped_aim(id, x, y) else {
            // Preserve upstream KDE/X11 direct uinput positioning when display_id is
            // empty or the output rect wasn't mapped (e.g. X11 or early events).
            if !self.pointer.native() && x.is_finite() && y.is_finite() {
                self.move_abs_norm(x, y);
                self.set_last_aim(id, x, y);
                return true;
            }
            return false;
        };
        self.pointer.absolute(&mut self.pending, px, py, w, h);
        self.set_last_aim(id, x, y);
        true
    }

    /// Put the pointer where the headset ray is currently pointing (or last pointed).
    /// `ControllerButtonEvent` carries thumbstick axes without cursor coordinates; the APK
    /// streams the live cursor position separately via hover `MotionEvent`s (action 7/9).
    /// Re-aiming on every scroll tick keeps the host cursor tracking the headset ray even
    /// when only following during input (niri default).
    pub(in crate::desktop::input) fn reaim_last_position(&mut self) -> bool {
        if self.last_aim.is_none() {
            return false;
        }
        self.sync_layout();
        let Some((id, x, y)) = self.last_aim.as_ref() else {
            return false;
        };
        let (x, y) = (*x, *y);
        if let Some((px, py, w, h)) = self.mapped_aim(id, x, y) {
            self.pointer.absolute(&mut self.pending, px, py, w, h);
            true
        } else if !self.pointer.native() && x.is_finite() && y.is_finite() {
            self.move_abs_norm(x, y);
            true
        } else {
            false
        }
    }

    // Keyboard reports carry no coordinates. In OnInput mode commit the latest
    // ray in a separate pointer frame *before* the actual key down. Never use
    // the unmapped uinput fallback for an unknown or retired screen.
    pub(in crate::desktop::input) fn reaim_for_key(&mut self, code: u16) -> bool {
        if is_modifier(code)
            || self.cursor_policy() != CursorPolicy::OnInput
            || self.press.is_some()
            || self.click_release.is_some()
            || self.pointer_buttons != 0
            || self.touch.as_ref().is_some_and(|touch| touch.down)
            || self.kde_touch.as_ref().is_some_and(|screens| {
                screens.values().any(|(touch, _)| touch.down)
            })
        {
            return false;
        }
        self.sync_layout();
        let Some((id, x, y)) = &self.last_aim else { return false };
        if !(0.0..=1.0).contains(x) || !(0.0..=1.0).contains(y) {
            return false;
        }
        let Some((px, py, w, h)) = self.mapped_aim(id, *x, *y) else {
            return false;
        };
        // sync() flushes a native pointer *before* pending uinput keys.
        // Give a chord's modifiers their own report first, then issue a
        // pointer-only frame. This orders host submission, not OS focus.
        if !self.pending.is_empty() {
            self.sync();
        }
        self.pointer.absolute(&mut self.pending, px, py, w, h);
        self.sync();
        true
    }

    pub(in crate::desktop::input) fn stop_smooth_scroll(&mut self) {
        self.pointer.stop_smooth_scroll();
    }

    pub(in crate::desktop::input) fn emit_scroll_ticks(&mut self, horizontal: bool, ticks: f64, continuous: bool) {
        if !ticks.is_finite() || ticks.abs() < 1e-4 {
            return;
        }
        self.pointer
            .scroll(&mut self.pending, horizontal, ticks, continuous);
    }
}
