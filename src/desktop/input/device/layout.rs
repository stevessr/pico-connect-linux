use std::collections::HashMap;
use std::time::Duration;

use tracing::{debug, info, warn};

use super::super::uinput::{Touchscreen, bind_touchscreen_to_output, panel_position};
use super::{Press, VirtualInputDevice};
use crate::desktop::{display::fill_missing_display_rects, pointer::LayoutBounds};
use crate::proto::ps_rpc::pico_connect::DisplayInfo;

impl VirtualInputDevice {
    pub fn set_layout(&mut self, displays: &[DisplayInfo]) {
        let previous_outputs = std::mem::take(&mut self.outputs);
        self.outputs = displays
            .iter()
            .map(|d| (d.display_id.clone(), d.display_name.clone()))
            .collect();
        if self.last_aim.as_ref().is_some_and(|(id, _, _)| {
            !self.outputs.contains_key(id) || previous_outputs.get(id) != self.outputs.get(id)
        }) {
            self.last_aim = None;
        }
        if self.pointer.native() && self.press.as_ref().is_some_and(|(state, _, _, _, id)| {
            *state == Press::Pending && previous_outputs.get(id) != self.outputs.get(id)
        }) {
            // A reused display id is not the screen on which this press started.
            self.press = None;
            self.native_seam.owner = None;
        }
        self.stream_x_scales
            .retain(|id, _| self.outputs.get(id).is_some() && previous_outputs.get(id) == self.outputs.get(id));
        let backend = crate::desktop::backend::primary();
        if self.pointer.native() {
            // Compositor-native pointer: positions live in the compositor's logical layout.
            self.rects = backend.logical_rects();
            if let Some(touch) = &mut self.touch {
                touch.report(3, None);
                let env_touch = std::env::var("PICO_TOUCH_OUTPUT").ok();
                let next_target = (|| {
                    let output = self
                        .touch_config
                        .resolve_output(env_touch.as_deref(), displays)?;
                    let transform = backend.output_transform(&output)?;
                    panel_position(&transform, 0., 0.)?;
                    Some((output, transform))
                })();
                if next_target != self.touch_target {
                    match &next_target {
                        Some((output, transform)) => info!(
                            output = %output,
                            transform = %transform,
                            "{}",
                            crate::i18n::tr("native touch enabled for niri output", "已为 niri 输出启用原生触摸")
                        ),
                        None if self.touch_config.adaptive(env_touch.as_deref()) => info!(
                            "{}", crate::i18n::tr("adaptive touch: multi-output Niri uses display-aware pointer input", "自适应触控：Niri 多屏环境下使用按显示器映射的指针输入")
                        ),
                        None if !displays.is_empty() => warn!(
                            configured = ?self.touch_config.output.as_deref().or(env_touch.as_deref()),
                            "{}",
                            crate::i18n::tr(
                                "native touch enabled, but target niri output is unavailable; falling back to mouse pointer",
                                "已启用原生触摸，但目标 niri 输出不可用；回退到鼠标指针",
                            )
                        ),
                        None => {}
                    }
                    self.touch_target = next_target;
                }
            }
        } else {
            // Runs on the session event loop: never let a slow kscreen-doctor stall it.
            self.rects = crate::desktop::display::detect_logical_rects_bounded(Duration::from_millis(400));
            self.layout_gen = crate::desktop::display::cached_logical_rects_gen();
            self.layout_displays = displays.to_vec();
            self.layout_checked = Some(std::time::Instant::now());
            fill_missing_display_rects(&mut self.rects, displays);
        }
        self.bounds = LayoutBounds::from_rects(&self.rects);
        self.refresh_touchscreens();
        if self.native_seam.trace {
            tracing::info!(target: "pico_connect_linux::input_seam",
                kind = "layout", native_pointer = self.pointer.native(),
                niri_touch = self.touch_target.is_some(), kde_touch = self.kde_touch.is_some(),
                panels = self.outputs.len(), seam_enabled = self.native_seam.enabled);
        }
    }

    /// Turn touch input mode on or off (uinput backends, i.e. KDE; niri uses
    /// `PICO_TOUCH_OUTPUT`).
    pub fn set_touch_mode(&mut self, on: bool) {
        if self.pointer.native() || on == self.kde_touch.is_some() {
            return;
        }
        if on {
            self.kde_touch = Some(HashMap::new());
            self.refresh_touchscreens();
            info!("{}", crate::i18n::tr("desktop touch input on", "已开启桌面触控输入"));
        } else {
            for (touch, _) in self
                .kde_touch
                .take()
                .into_iter()
                .flat_map(|m| m.into_values())
            {
                let mut touch = touch;
                touch.report(3, None);
            }
            info!("{}", crate::i18n::tr("desktop touch input off", "已关闭桌面触控输入"));
        }
    }

    /// Runtime mode selection also applies to compositor-native pointers.
    pub fn switch_touch_mode(&mut self, on: bool, displays: &[DisplayInfo]) {
        self.release_buttons();
        if !self.pointer.native() {
            self.set_touch_mode(on);
            return;
        }
        self.touch_config.enabled = Some(on);
        if on {
            if self.touch.is_none() {
                self.touch = Touchscreen::open()
                    .map_err(|e| warn!(err = %e, "{}", crate::i18n::tr("native touch unavailable", "原生触控不可用")))
                    .ok();
            }
            self.set_layout(displays);
        } else {
            self.touch = None;
            self.touch_target = None;
        }
    }

    /// One touchscreen per output of the current layout, bound to it in KWin.
    pub(in crate::desktop::input) fn refresh_touchscreens(&mut self) {
        let Some(screens) = self.kde_touch.as_mut() else {
            return;
        };
        let wanted: std::collections::HashSet<String> = self.outputs.values().cloned().collect();
        screens.retain(|name, _| wanted.contains(name));
        let backend = crate::desktop::backend::primary();
        for name in wanted {
            let transform = backend
                .output_transform(&name)
                .unwrap_or_else(|| "Normal".into());
            if let Some(entry) = screens.get_mut(&name) {
                entry.1 = transform;
                continue;
            }
            match Touchscreen::open() {
                Ok(touch) => {
                    if let Some(sys) = touch.sysname() {
                        let output = name.clone();
                        std::thread::spawn(move || bind_touchscreen_to_output(&sys, &output));
                    }
                    screens.insert(name, (touch, transform));
                }
                Err(e) => warn!(output = %name, "{}", crate::tr_fmt!("virtual touchscreen unavailable: {e}", "虚拟触摸屏不可用：{e}")),
            }
        }
    }

    /// Record right-side black padding on a streamed display so normalized HMD
    /// coordinates (`0..=1` across `content_width + pad_right`) map back to the
    /// unpadded desktop (`0..=1` across `content_width`).
    pub fn set_display_stream_x_scale(
        &mut self,
        display_id: &str,
        content_width: u32,
        pad_right: u32,
    ) {
        let previous = self.stream_x_scales.get(display_id).copied();
        let next = if pad_right > 0 && content_width > 0 {
            let scale = (f64::from(content_width) + f64::from(pad_right)) / f64::from(content_width);
            Some(scale as f32)
        } else { None };
        if previous == next { return; }
        // Cached positions have already been compensated using the previous
        // geometry. Never replay them after changing the coordinate space.
        if self.last_aim.as_ref().is_some_and(|(id, _, _)| id == display_id) {
            self.last_aim = None;
        }
        if let Some(scale) = next {
            self.stream_x_scales.insert(display_id.to_string(), scale);
            debug!(display = %display_id, content_width, coded_width = u64::from(content_width) + u64::from(pad_right),
                scale, "{}", crate::i18n::tr("desktop input alignment compensation enabled", "已启用桌面输入对齐补偿"));
        } else {
            self.stream_x_scales.remove(display_id);
        }
    }

    pub fn clear_display_stream_x_scale(&mut self, display_id: &str) {
        self.set_display_stream_x_scale(display_id, 0, 0);
    }

    pub fn clear_all_display_stream_x_scales(&mut self) {
        if self.last_aim.as_ref().is_some_and(|(id, _, _)| self.stream_x_scales.contains_key(id)) {
            self.last_aim = None;
        }
        self.stream_x_scales.clear();
    }

    pub(crate) fn unpad_x(&self, display_id: &str, x: f32) -> f32 {
        if !x.is_finite() || !(0.0..=1.0).contains(&x) {
            return x;
        }
        match self.stream_x_scales.get(display_id) {
            Some(&scale) => (x * scale).clamp(0.0, 1.0),
            None => x,
        }
    }

    /// Inverse map used when handing a host-local cursor back to the APK.
    pub(crate) fn pad_x(&self, display_id: &str, x: f32) -> f32 {
        if !x.is_finite() || !(0.0..=1.0).contains(&x) { return x; }
        match self.stream_x_scales.get(display_id) {
            Some(&scale) => x / scale,
            None => x,
        }
    }

    pub(in crate::desktop::input) fn native_touch(&mut self, id: &str, action: i32, x: f32, y: f32) -> bool {
        // The raw pointer path also suppresses duplicate select for a
        // controller binding. Native touch must follow the same policy.
        if action==0 && self.ax_held!=0 {return true;}
        if let Some(screens) = self.kde_touch.as_mut() {
            let Some((touch, transform)) = self.outputs.get(id).and_then(|o| screens.get_mut(o))
            else {
                return false;
            };
            // KWin maps touch positions on the panel's native orientation.
            touch.report(action, panel_position(transform, x, y));
            return true;
        }
        let Some((output, transform)) = &self.touch_target else {
            return false;
        };
        let Some(touch) = &mut self.touch else {
            return false;
        };
        if self.outputs.get(id) != Some(output) {
            // Never leak a contact to another screen or leave a touch down
            // when the headset sends its release on a different display.
            if touch.down && action != 0 {
                if action == 1 || action == 3 { touch.report(3,None); }
                return true;
            }
            if touch.down { touch.report(3,None); }
            return false;
        }
        touch.report(action, panel_position(transform, x, y));
        true
    }
}
