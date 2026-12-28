use std::time::{Duration, Instant};

use tracing::debug;

use super::device::{CLICK_HOLD, Press, VirtualInputDevice, beyond_slop};
use super::input_now;
use super::joystick::{
    CONTROLLER_BUTTON_MASKS, FlickPhase, FlickTime, JOYSTICK_STALE_TIMEOUT, JoystickScroller,
    STICK_CLICK, map_joystick_axes, sort_binding,
};
use super::keymap::{XR_SHELL_BUTTON_BACK, is_input_reset, map_basic_keycode};
use super::seam::{NativeControllerSeam, NativeRayOwner};
use super::uinput::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_KEY, REL_HWHEEL, REL_WHEEL};
use crate::proto::ps_rpc::{
    ControllerButtonEvent, SideType,
    pico_connect::{
        InputDeviceEvent, InputDeviceType, MotionEvent, MultiMotionActionMasked,
        MultiMotionEvent, MultipleTouchEvent, TouchEventType, XrShellInputButtonEvent,
    },
};

pub(super) fn scroll_motion(action: i32, axis: i32, value: i32) -> Option<(u16, i32)> {
    // Android AXIS_VSCROLL=9, AXIS_HSCROLL=10. A legacy ACTION_SCROLL
    // without the Android axis number is vertical.
    if value == 0 || !(action == 8 || matches!(action, 2 | 7) && matches!(axis, 9 | 10)) {
        return None;
    }
    Some((
        if axis == 10 { REL_HWHEEL } else { REL_WHEEL },
        value.clamp(-120, 120),
    ))
}

pub(super) fn motion_scroll_ticks(value: i32) -> f64 {
    if value.abs() <= 12 {
        f64::from(value)
    } else {
        (f64::from(value) / 120.0).clamp(-12.0, 12.0)
    }
}

impl VirtualInputDevice {
    pub(crate) fn pause_desktop_pointer(&mut self) {
        self.reset_joystick_scroll();
        // Do not emit synthetic mouse releases for non-native backends that
        // have no seam owner. Only the last desktop stream calls this.
        if self.native_seam.owner.is_some() {
            self.finish_seam_drag("all desktop streams stopped");
        }
        self.native_seam.reports = [None; 2];
    }

    pub(crate) fn trace_seam_boundary(&self, reason: &'static str) {
        if self.native_seam.trace {
            tracing::info!(target: "pico_connect_linux::input_seam",
                kind = "boundary", reason, left_held = self.pointer_buttons & 1 != 0);
        }
    }

    pub fn release_buttons(&mut self) {
        self.trace_seam_boundary("cancel_or_reset");
        self.reset_joystick_scroll();
        // Cancel, disconnect and PCH take-over retire the previous ray.
        self.last_aim = None;
        // Forget any press still being classified so it cannot fire a click afterwards.
        self.press = None;
        self.native_seam.retire_owner();
        self.native_seam.reports = [None; 2];
        self.click_release = None;
        self.ax_held = 0;
        let mapped = std::mem::take(&mut self.controller_held);
        let mut keys: Vec<_> = mapped.into_iter().flatten().flatten().collect();
        keys.sort_unstable();
        keys.dedup();
        sort_binding(&mut keys);
        for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
            self.emit(EV_KEY, code, 0);
        }
        for code in keys.into_iter().rev() {
            if !(BTN_LEFT..=BTN_MIDDLE).contains(&code) && !self.keyboard_owned(code) {
                self.emit(EV_KEY, code, 0);
            }
        }
        if let Some(touch) = &mut self.touch {
            touch.report(3, None);
        }
        for (touch, _) in self.kde_touch.iter_mut().flat_map(|m| m.values_mut()) {
            touch.report(3, None);
        }
        if self.back_button_down {
            self.back_button_down = false;
            if let Some(code) = self.back_button_key {
                if !self.keyboard_owned(code) {self.emit(EV_KEY, code, 0);}
            }
        }
        self.sync();
    }

    pub fn release_headset_keys(&mut self) {
        let keys: std::collections::HashSet<_> =
            self.headset_keys.drain().map(|(_, code)| code).collect();
        for code in keys {
            if !self.keyboard_owned(code) {
                self.emit(EV_KEY, code, 0);
            }
        }
        self.sync();
    }

    pub fn handle_xr_shell_input_button(&mut self, ev: &XrShellInputButtonEvent) {
        if ev.source_type == 99 || ev.button_id != XR_SHELL_BUTTON_BACK {
            return;
        }
        let Some(code) = self.back_button_key else {
            return;
        };
        if ev.active == self.back_button_down {
            return;
        }
        let was_owned=self.keyboard_owned(code);
        self.back_button_down = ev.active;
        debug!(
            source_type = ev.source_type,
            button_id = ev.button_id,
            active = ev.active,
            evdev_keycode = code,
            "{}", crate::i18n::tr("controller back button -> evdev key", "手柄返回键已映射到 evdev 按键")
        );
        let owned=self.keyboard_owned(code);
        if owned != was_owned {
            if owned { self.reaim_for_key(code); }
            self.emit(EV_KEY, code, i32::from(owned));
        }
        self.sync();
    }

    pub(super) fn should_log_scroll(&mut self, kind: u8, a: i32, b: i32) -> bool {
        let now = Instant::now();
        let emit = match self.last_scroll_log {
            Some((prev_t, pk, pa, pb)) => {
                pk != kind
                    || pa != a
                    || pb != b
                    || now.saturating_duration_since(prev_t) >= Duration::from_millis(500)
            }
            None => true,
        };
        if emit {
            self.last_scroll_log = Some((now, kind, a, b));
        }
        emit
    }

    pub(super) fn set_controller_binding(&mut self, side: usize, slot: usize, down: bool) {
        let configured = &self.controller_bindings[side][slot];
        let held = !self.controller_held[side][slot].is_empty();
        if down == held { return; }
        if down {
            let keys = match configured.as_slice() {
                [] if slot == 0 => vec![BTN_RIGHT],
                [] | [0] => return,
                _ => configured.clone(),
            };
            let mut aimed = false;
            for &code in &keys {
                if !self.keyboard_owned(code) {
                    if (BTN_LEFT..=BTN_MIDDLE).contains(&code) {
                        // Flush keyboard modifiers before native compositor pointer events.
                        self.sync();
                        if !aimed { aimed = self.reaim_last_position(); }
                    } else if !aimed {
                        aimed = self.reaim_for_key(code);
                    }
                    self.emit(EV_KEY, code, 1);
                }
            }
            self.controller_held[side][slot] = keys;
        } else {
            let keys = std::mem::take(&mut self.controller_held[side][slot]);
            for code in keys.into_iter().rev() {
                if !self.keyboard_owned(code) { self.emit(EV_KEY, code, 0); }
            }
        }
        self.sync();
    }

    pub fn handle_controller_button(&mut self, ev: &ControllerButtonEvent, legacy_10_6_6: bool) {
        let Ok(hand) = SideType::try_from(ev.hand_side) else {
            return;
        };
        // Retain the fork's per-firmware axis convention; environment override wins.
        let side = match hand { SideType::KSideLeft=>0,SideType::KSideRight=>1,_=>return };
        self.record_seam_trigger(side, ev);
        let swapped = self.joystick.profiles[side].swap_axes.unwrap_or(legacy_10_6_6);
        let (hx, vy) = map_joystick_axes(ev.joystick_x, ev.joystick_y, swapped);
        if ev.active
            && (ev.joystick_x.abs() > 0.2 || ev.joystick_y.abs() > 0.2)
            && self.should_log_scroll(3, ev.hand_side, 0)
        {
            debug!(
                hand = ev.hand_side,
                jx = ev.joystick_x,
                jy = ev.joystick_y,
                hx,
                vy,
                swapped,
                "{}", crate::i18n::tr("desktop joystick ControllerButtonEvent", "桌面摇杆事件 ControllerButtonEvent")
            );
        }
        let bit = 1u8 << side;
        let mut suppress_select=false;
        self.flick[side].buttons = if ev.active { ev.state } else { 0 };
        self.flick[side].blocked &= self.flick[side].buttons;
        for (slot, mask) in CONTROLLER_BUTTON_MASKS.into_iter().enumerate() {
            let down = ev.active && ev.state & mask != 0 && self.flick[side].blocked & mask == 0;
            if down && (slot == 0 || (slot == 3 && !self.controller_bindings[side][slot].is_empty())) {
                suppress_select = true;
            }
            self.set_controller_binding(side, slot, down);
        }
        let now = Instant::now();
        self.flick[side].last_report = ev.active.then_some(now);
        let sample = FlickTime { received: now, source_ms: ev.timestamp_ms };
        if let Some(slot) = self.flick[side].sample(ev.active, ev.joystick_x, ev.joystick_y, sample) {
            // Two separate reports: no held movement key, even if the next packet is lost.
            self.set_controller_binding(side, slot, true);
            self.set_controller_binding(side, slot, false);
        }
        if suppress_select {
            // If the compositor already delivered a touch before the button
            // event, cancel that contact rather than leave a stuck touch.
            if self.ax_held & bit == 0 {
                if let Some(touch)=&mut self.touch {touch.report(3,None);}
                for (touch,_) in self.kde_touch.iter_mut().flat_map(|m|m.values_mut()) {touch.report(3,None);}
            }
            self.ax_held |= bit;
            if self.press.as_ref().is_some_and(|(p,..)|*p==Press::Pending) {
                self.press = None;
                self.native_seam.owner = None;
            }
        } else {self.ax_held &= !bit;}
        // Never replay a failed gesture.
        let (sx, sy) = if self.flick[side].allow_scroll() { (hx, vy) } else { (0., 0.) };
        self.joystick.update_hand(hand, ev.active, sx, sy, now);
        let (vx, vy) = self.joystick.pick_velocity(now);
        if vx == 0.0 && vy == 0.0 {
            self.joystick.reset_accel();
            if self.joystick.scrolling {
                self.stop_smooth_scroll();
                self.pointer.reset_scroll();
                self.sync();
                self.joystick.scrolling = false;
                self.joystick.wheel_acc = (0.0, 0.0);
                self.joystick.last_tick = None;
            }
        }
    }

    pub fn joystick_scroll_active(&self) -> bool {
        self.joystick.is_active_at(Instant::now())
            || self.controller_held.iter().any(|hand| !hand[STICK_CLICK].is_empty())
    }

    pub(super) fn expire_stick_clicks(&mut self, now: Instant) {
        for side in 0..self.flick.len() {
            if !self.controller_held[side][STICK_CLICK].is_empty()
                && self.flick[side].last_report.is_none_or(|at| now.saturating_duration_since(at) >= JOYSTICK_STALE_TIMEOUT)
            {
                self.set_controller_binding(side, STICK_CLICK, false);
                self.flick[side].blocked |= CONTROLLER_BUTTON_MASKS[STICK_CLICK];
            }
        }
    }

    pub fn tick_joystick_scroll(&mut self) {
        let now = Instant::now();
        self.expire_stick_clicks(now);
        let (vx, vy) = self.joystick.tick_velocity(now);
        if vx != 0.0 || vy != 0.0 {
            let dt = self.joystick.last_tick.map(|t| now.saturating_duration_since(t).as_secs_f64().clamp(0.001, 0.050)).unwrap_or(0.016);
            self.joystick.last_tick = Some(now);
            self.reaim_last_position();
            if self.pointer.native() {
                self.emit_scroll_ticks(false, vy * dt, true);
                self.emit_scroll_ticks(true, vx * dt, true);
            } else {
                let ny = JoystickScroller::take_notches(&mut self.joystick.wheel_acc.1, vy, dt);
                let nx = JoystickScroller::take_notches(&mut self.joystick.wheel_acc.0, vx, dt);
                self.emit_scroll_ticks(false, ny, false);
                self.emit_scroll_ticks(true, nx, false);
            }
            self.sync();
            self.joystick.scrolling = true;
        } else if self.joystick.scrolling {
            self.stop_smooth_scroll();
            self.pointer.reset_scroll();
            self.sync();
            self.joystick.scrolling = false;
            self.joystick.wheel_acc = (0.0, 0.0);
            self.joystick.last_tick = None;
        }
    }

    pub fn reset_joystick_scroll(&mut self) {
        self.joystick.clear_sticks();
        for state in &mut self.flick { state.phase = FlickPhase::WaitForCenter; state.last_report = None; }
        self.expire_stick_clicks(Instant::now());
        self.pointer.reset_scroll();
        if self.joystick.scrolling {
            self.joystick.scrolling = false;
            self.joystick.wheel_acc = (0.0, 0.0);
            self.stop_smooth_scroll();
            self.sync();
        }
    }

    pub fn handle_motion(&mut self, ev: &MotionEvent) {
        debug!(
            display = %ev.display_id,
            action = ev.action_event,
            x = ev.normalized_x,
            y = ev.normalized_y,
            axis_type = ev.axis_type,
            axis_value = ev.axis_value,
            "{}", crate::i18n::tr("Desktop MotionEvent", "桌面运动事件 MotionEvent")
        );
        if (ev.action_event == 8 || ev.axis_type != 0 || ev.axis_value != 0)
            && self.should_log_scroll(1, ev.action_event, ev.axis_type)
        {
            debug!(
                display = %ev.display_id,
                action = ev.action_event,
                axis_type = ev.axis_type,
                axis_value = ev.axis_value,
                x = ev.normalized_x,
                y = ev.normalized_y,
                mapped = ?scroll_motion(ev.action_event, ev.axis_type, ev.axis_value),
                "{}", crate::i18n::tr("desktop scroll MotionEvent", "桌面滚动事件 MotionEvent")
            );
        }
        let x = self.unpad_x(&ev.display_id, ev.normalized_x);
        if let Some((axis, steps)) = scroll_motion(ev.action_event, ev.axis_type, ev.axis_value) {
            // Scrolling is independent of hover/touch mode. Some packets carry only
            // the axis delta: do not require a usable absolute position in that case.
            if self.outputs.contains_key(&ev.display_id)
                || ev.display_id.is_empty()
                || !self.pointer.native()
            {
                let has_pos = (0.0..=1.0).contains(&x)
                    && (0.0..=1.0).contains(&ev.normalized_y)
                    && (x != 0.0 || ev.normalized_y != 0.0);
                if has_pos {
                    self.aim(&ev.display_id, x, ev.normalized_y);
                } else {
                    self.reaim_last_position();
                }
                self.joystick.note_native_scroll(Instant::now());
                self.emit_scroll_ticks(axis == REL_HWHEEL, motion_scroll_ticks(steps), false);
                self.sync();
            }
            return;
        }
        self.trace_controller_seam_motion(ev, x);
        if self.route_controller_seam(ev, x) {
            return;
        }
        match ev.action_event {
            0..=2 => {
                let starting = self.native_seam.enabled && ev.action_event == 0 && self.press.is_none();
                self.route_contact(&ev.display_id, ev.action_event, x, ev.normalized_y);
                if self.press.is_none() {
                    self.native_seam.owner = None;
                } else if starting {
                    self.native_seam.owner = NativeControllerSeam::source(ev)
                        .map(|side| NativeRayOwner {
                            side,
                            trigger_edge: self.native_seam.matching_edge(side, input_now()),
                            bridged: false,
                            deadline: None,
                        });
                    if self.native_seam.trace {
                        tracing::info!(target: "pico_connect_linux::input_seam", kind = "contact_started",
                            controller = self.native_seam.owner.is_some(),
                            matched_trigger = self.native_seam.owner.is_some_and(|owner| owner.trigger_edge.is_some()));
                    }
                }
            }
            3 => self.release_buttons(),
            7 | 9 => self.hover(&ev.display_id, x, ev.normalized_y),
            _ => {} // Hover exit carries no actionable position.
        }
    }

    /// One step of a press gesture (Android action 0 = down, 1 = up, 2 = move) at `(x, y)`
    /// on display `id`. A quick press is a left click, a press held still is a right click and
    /// a press that moves is a left drag. Until that is known the pointer stays where the
    /// press went down, so trigger / pinch jitter neither moves the click nor starts a drag.
    pub(super) fn route_contact(&mut self, id: &str, action: i32, x: f32, y: f32) {
        if !self.native_touch(id, action, x, y) {
            self.pointer_press(id, action, x, y);
        }
    }

    pub(super) fn pointer_press(&mut self, id: &str, action: i32, x: f32, y: f32) {
        let now = input_now();
        let native = self.pointer.native();
        if action == 0 {
            if native && (self.press.is_some() || self.mapped_aim(id, x, y).is_none()) {
                // A duplicate DOWN or an invalid target must not retarget a grab.
                return;
            }
            // A new press must not overlap the previous click's release.
            self.flush_click_release(None);
        }
        // A pointer press while A / X is held is the headset's select for that button: the
        // right click already handles it, so only move the pointer.
        if action == 0 && self.ax_held != 0 {
            if self.aim(id, x, y) {
                self.sync();
            }
            return;
        }
        if let Some((Press::Pending, started, sx, sy, origin)) = &self.press {
            if native && self.mapped_aim(id, x, y).is_none() {
                // An invalid MOVE is ignorable; an invalid UP cancels a press
                // not yet sent to the host, rather than clicking at stale XY.
                if action == 1 {
                    self.press = None;
                }
                return;
            }
            // Identical normalized coordinates can be different desktop points.
            let crossed = native && origin != id;
            let within_slop = !crossed
                && !beyond_slop(now.saturating_duration_since(*started), x - sx, y - sy);
            if within_slop && matches!(action, 1 | 2) {
                if action == 1 {
                    if native && !self.restore_press_origin() {
                        self.press = None;
                        return;
                    }
                    self.press_end(now);
                }
                self.sync();
                return;
            }
            if action == 2 || (crossed && action == 1) {
                if native && !self.restore_press_origin() {
                    self.press = None;
                    return;
                }
                // Start the drag at the origin, before sending destination XY.
                self.commit_left();
                self.sync();
                if action == 1 {
                    // UP can be the first destination packet. Finish the
                    // drag there, instead of synthesizing a click on that panel.
                    if self.aim(id, x, y) {
                        self.sync();
                    }
                    self.press_end(now);
                    self.sync();
                    return;
                }
            }
        }
        if !self.aim(id, x, y) && action != 1 {
            return;
        }
        match action {
            0 => self.press_begin(now, x, y, id),
            1 => self.press_end(now),
            _ => {}
        }
        self.sync();
    }

    /// A wheel event can have moved the pointer while a click was still pending.
    /// Re-establish a valid origin in a separate frame before submitting the button.
    pub(super) fn restore_press_origin(&mut self) -> bool {
        let Some((Press::Pending, _, x, y, id)) = &self.press else {
            return false;
        };
        if self.mapped_aim(id, *x, *y).is_none() {
            return false;
        }
        if self.last_aim.as_ref().is_some_and(|(last_id, last_x, last_y)| {
            last_id == id && last_x == x && last_y == y
        }) {
            return true;
        }
        let (id, x, y) = (id.clone(), *x, *y);
        if !self.aim(&id, x, y) {
            return false;
        }
        self.sync();
        true
    }

    /// Press `code` now (in its own input frame) and release it `CLICK_HOLD` later, from
    /// `flush_click_release`.
    pub(super) fn click(&mut self, code: u16, now: Instant) {
        self.flush_click_release(None);
        if self.pointer_buttons & (1 << (code - BTN_LEFT)) != 0 {
            return;
        }
        self.emit(EV_KEY, code, 1);
        self.sync();
        self.click_release = Some((code, now + CLICK_HOLD));
    }

    /// Release a synthesized click's button if it is due at `now` (always with `None`).
    pub(super) fn flush_click_release(&mut self, now: Option<Instant>) {
        let Some((code, due)) = self.click_release else {
            return;
        };
        if now.is_some_and(|n| n < due) {
            return;
        }
        self.click_release = None;
        self.emit(EV_KEY, code, 0);
        self.sync();
    }

    pub(super) fn finish_click_before_mouse_down(&mut self, code: u16) {
        if self.click_release.is_some_and(|(button, _)| button == code) {
            self.flush_click_release(None);
        }
    }

    /// Whether a click still waits for its button release (drive `tick_click_release`).
    pub fn click_release_pending(&self) -> bool {
        self.click_release.is_some()
    }

    pub fn pointer_release_pending(&self) -> bool {
        self.click_release_pending() || self.native_seam.parked()
    }

    pub fn tick_click_release(&mut self) {
        let now = input_now();
        self.flush_click_release(Some(now));
        self.expire_seam_drag(now);
    }

    /// Pointer went down. The button is chosen when the intent is known: a quick tap or a
    /// drag is the left button, a press that is held without moving and then released is the
    /// right button.
    pub(super) fn press_begin(&mut self, now: Instant, x: f32, y: f32, id: &str) {
        // A second down without an up in between: keep whatever the host already sees.
        if self.press.is_some() {
            return;
        }
        self.press = Some((Press::Pending, now, x, y, id.to_owned()));
    }

    /// Resolve a pending press to a held left button once the pointer actually moves,
    /// i.e. the gesture turned out to be a click or a drag rather than a long press.
    pub(super) fn commit_left(&mut self) {
        if self.press.as_ref().is_some_and(|(p, ..)| *p == Press::Pending) {
            self.emit(EV_KEY, BTN_LEFT, 1);
            if let Some((p, ..)) = self.press.as_mut() {
                *p = Press::LeftDown;
            }
        }
    }

    pub(super) fn press_end(&mut self, now: Instant) {
        let Some((state, started, ..)) = self.press.take() else {
            return;
        };
        match state {
            Press::Pending if now.saturating_duration_since(started) >= self.long_press_min => {
                // Long press released: a right click where the press went down.
                self.click(BTN_RIGHT, now);
            }
            Press::Pending => self.click(BTN_LEFT, now),
            Press::LeftDown => self.emit(EV_KEY, BTN_LEFT, 0),
        }
    }

    pub fn handle_multi_motion(&mut self, ev: &MultiMotionEvent) {
        if self.native_seam.trace && matches!(ev.action_masked, 0 | 1 | 3 | 4 | 9 | 10 | 11 | 12) {
            tracing::info!(target: "pico_connect_linux::input_seam",
                kind = "multi_motion", action = ev.action_masked);
        }
        if ev.action_masked == 3 {
            self.release_buttons();
            return;
        }
        if !matches!(ev.action_masked, 0 | 1 | 2 | 5 | 6 | 7 | 9 | 11 | 12) {
            return;
        }
        if matches!(ev.action_masked, 1 | 12) && ev.pointers.is_empty() {
            self.release_buttons();
            return;
        }
        if let Some(p) = usize::try_from(ev.action_index)
            .ok()
            .and_then(|i| ev.pointers.get(i))
            .or_else(|| ev.pointers.first())
        {
            let x = self.unpad_x(&ev.display_id, p.x_norm);
            if matches!(ev.action_masked, 7 | 9) {
                self.hover(&ev.display_id, x, p.y_norm);
                return;
            }
            let is_mouse = p.tool_type == 3 || (ev.source & 0x2002) == 0x2002;
            if !is_mouse && matches!(p.tool_type, 1 | 2 | 4) {
                if matches!(ev.action_masked, 0..=2) {
                    // MOVE uses the first contact, not a secondary action index.
                    let primary = ev.pointers.first().unwrap_or(p);
                    self.route_contact(&ev.display_id, ev.action_masked, self.unpad_x(&ev.display_id, primary.x_norm), primary.y_norm);
                    return;
                }
                if matches!(ev.action_masked, 5 | 6) {
                    return;
                }
            }
            let action = MultiMotionActionMasked::try_from(ev.action_masked).ok();
            let btn = match ev.buttons.unwrap_or(1) {
                2 => BTN_RIGHT,
                4 => BTN_MIDDLE,
                _ => BTN_LEFT,
            };
            if matches!(action, Some(
                MultiMotionActionMasked::KMultiMotionActionDown
                | MultiMotionActionMasked::KMultiMotionActionButtonPress
            )) {
                self.finish_click_before_mouse_down(btn);
            }
            if !self.aim(&ev.display_id, x, p.y_norm) && !matches!(ev.action_masked, 1 | 12) {
                return;
            }

            match action {
                Some(MultiMotionActionMasked::KMultiMotionActionDown)
                | Some(MultiMotionActionMasked::KMultiMotionActionButtonPress) => {
                    self.emit(EV_KEY, btn, 1);
                }
                Some(MultiMotionActionMasked::KMultiMotionActionUp)
                | Some(MultiMotionActionMasked::KMultiMotionActionButtonRelease) => {
                    self.emit(EV_KEY, BTN_LEFT, 0);
                    self.emit(EV_KEY, BTN_RIGHT, 0);
                    self.emit(EV_KEY, BTN_MIDDLE, 0);
                }
                _ => {}
            }
            self.sync();
        }
    }

    pub fn handle_touch(&mut self, ev: &MultipleTouchEvent) {
        for t in &ev.events {
            let x = self.unpad_x(&ev.display_id, t.pos_x);
            let action = match TouchEventType::try_from(t.event_type).ok() {
                Some(TouchEventType::KTouchEventTypeDown) => 0,
                Some(TouchEventType::KTouchEventTypeUp) => 1,
                Some(TouchEventType::KTouchEventTypeMove) => 2,
                Some(TouchEventType::KTouchEventTypeHover) => {
                    self.hover(&ev.display_id, x, t.pos_y);
                    continue;
                }
                _ => continue,
            };
            if self.native_seam.trace && matches!(action, 0 | 1) {
                tracing::info!(target: "pico_connect_linux::input_seam", kind = "multiple_touch", action);
            }
            self.route_contact(&ev.display_id, action, x, t.pos_y);
        }
    }

    pub(super) fn headset_key(&mut self, source: InputDeviceType, code: u16, down: bool) {
        let owner = (source, code);
        if down {
            let held = self.keyboard_owned(code);
            if !self.headset_keys.insert(owner) {
                self.emit(EV_KEY, code, 2);
            } else if !held {
                self.reaim_for_key(code);
                self.emit(EV_KEY, code, 1);
            }
        } else if self.headset_keys.remove(&owner) && !self.keyboard_owned(code) {
            self.emit(EV_KEY, code, 0);
        }
        self.sync();
    }

    pub fn handle_input_device(&mut self, ev: &InputDeviceEvent) {
        let Ok(dev_type) = InputDeviceType::try_from(ev.r#type) else {
            debug!(device_type = ev.r#type, "{}", crate::i18n::tr("unknown headset input device type", "未知的头显输入设备类型"));
            return;
        };
        if is_input_reset(ev) {
            self.release_headset_keys();
            if dev_type == InputDeviceType::KInputDeviceNone {
                self.release_buttons();
            }
            return;
        }
        // Allow diagnosing delivery without logging what the user typed.
        debug!(?dev_type, "{}", crate::i18n::tr("Desktop InputDeviceEvent", "桌面输入事件 InputDeviceEvent"));
        match dev_type {
            InputDeviceType::KInputDeviceMouse => {
                if (ev.keycode == 101 || ev.relative.as_ref().is_some_and(|r| r.z != 0.0))
                    && self.should_log_scroll(2, ev.keycode, 0)
                {
                    debug!(
                        keycode = ev.keycode,
                        down = ev.down,
                        rel = ?ev.relative,
                        "{}", crate::i18n::tr("desktop scroll InputDeviceEvent", "桌面滚动事件 InputDeviceEvent")
                    );
                }
                if ev.keycode == 101 {
                    // Official PICO ReverseControlProcessor: keycode 101 = wheel (relative.x=hwheel, relative.y/z=vwheel)
                    if let Some(rel) = ev.relative.as_ref() {
                        let vx = f64::from(rel.x);
                        let vy = f64::from(if rel.y != 0.0 { rel.y } else { rel.z });
                        let mut scrolled = false;
                        if vx.is_finite() && vx != 0.0 {
                            self.emit_scroll_ticks(true, vx, false);
                            scrolled = true;
                        }
                        if vy.is_finite() && vy != 0.0 {
                            self.emit_scroll_ticks(false, vy, false);
                            scrolled = true;
                        }
                        if scrolled {
                            self.joystick.note_native_scroll(Instant::now());
                            self.sync();
                        }
                    }
                    return;
                }
                let btn = match ev.keycode {
                    1 | 272 => Some(BTN_LEFT),
                    2 | 273 => Some(BTN_RIGHT),
                    3 | 274 => Some(BTN_MIDDLE),
                    _ => None,
                };
                if self.native_seam.trace && btn == Some(BTN_LEFT) {
                    tracing::info!(target: "pico_connect_linux::input_seam", kind = "raw_mouse_left", down = ev.down);
                }
                if ev.down && let Some(btn) = btn {
                    self.finish_click_before_mouse_down(btn);
                }
                if let Some(rel) = ev
                    .relative
                    .as_ref()
                    .filter(|r| r.x != 0. || r.y != 0. || r.z != 0.)
                {
                    self.pointer
                        .relative(&mut self.pending, rel.x.into(), rel.y.into());
                    if rel.z.is_finite() && rel.z != 0.0 {
                        self.joystick.note_native_scroll(Instant::now());
                        self.emit_scroll_ticks(false, f64::from(rel.z), false);
                    }
                } else if let Some(abs) = &ev.absolute {
                    self.move_abs_norm(abs.x, abs.y);
                }
                if let Some(btn) = btn {
                    self.emit(EV_KEY, btn, if ev.down { 1 } else { 0 });
                }
                self.sync();
            }
            InputDeviceType::KInputDeviceKeyboardUInput => {
                // The 10.6.x desktop-surface patch sends Android's Linux scan code.
                if (1..=248).contains(&ev.keycode) {
                    self.headset_key(dev_type, ev.keycode as u16, ev.down);
                }
            }
            InputDeviceType::KInputDeviceKeyboardAndroid
            | InputDeviceType::KInputDeviceKeyboardWindows
            | InputDeviceType::KInputDeviceKeyboardApple => {
                if let Some(code) = map_basic_keycode(dev_type, ev.keycode) {
                    self.headset_key(dev_type, code, ev.down);
                }
            }
            _ => {}
        }
    }
}
