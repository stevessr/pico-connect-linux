use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use super::joystick::{
    BINDING_COUNT, BUTTON_NATIVE, CONTROLLER_BUTTON_MASKS, DesktopInputTuning,
    EXTRA_CONTROLLER_KEYS, FlickCalibration, FlickPhase, JoystickScroller, STICK_FIRST, StickFlick,
    is_modifier,
};
use super::keymap::DEFAULT_BACK_BUTTON_KEYCODE;
use super::seam::NativeControllerSeam;
use super::uinput::{
    ABS_MAX, ABS_X, ABS_Y, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_ABS, EV_KEY, EV_REL, EV_SYN,
    InputAbsinfo, InputEvent, InputId, REL_HWHEEL, REL_HWHEEL_HI_RES, REL_WHEEL,
    REL_WHEEL_HI_RES, REL_X, REL_Y, SYN_REPORT, Touchscreen, UI_ABS_SETUP, UI_DEV_CREATE,
    UI_DEV_DESTROY, UI_DEV_SETUP, UI_SET_ABSBIT, UI_SET_EVBIT, UI_SET_KEYBIT, UI_SET_RELBIT,
    UinputAbsSetup, UinputPointer, UinputSetup, bind_touchscreen_to_output, encode_report,
    panel_position,
};
use crate::desktop::{
    display::{LogicalMonitorRect, fill_missing_display_rects},
    pointer::{LayoutBounds, Pointer, PointerBackend, point_with_bounds},
};
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, InputDeviceType};

/// Press-and-hold on the headset that is released without dragging becomes a right click.
/// The headset only forwards Android touch actions (down/move/up, see
/// `DesktopGLSurfaceView.h()`) and never a button state, so a long press can only be
/// recognised by timing here. Override the threshold with `PICO_LONG_PRESS_MS`.
pub(super) const LONG_PRESS_MIN: Duration = Duration::from_millis(450);
/// Movement beyond this fraction of the display turns the press into a (left) drag. Pulling
/// a controller trigger or pinching jerks the ray by 1-4 % of the panel (measured), so the
/// first moments of a press allow more before a click becomes a drag.
pub(super) const PRESS_SLOP: f32 = 0.025;
pub(super) const PRESS_SLOP_EARLY: f32 = 0.05;
pub(super) const PRESS_SLOP_EARLY_FOR: Duration = Duration::from_millis(150);
/// A synthesized click keeps the button down this long. Press and release in the same input
/// frame (a zero-length click) is dropped by KDE: quick trigger taps never clicked.
pub(super) const CLICK_HOLD: Duration = Duration::from_millis(40);

/// Whether a press that moved `(dx, dy)` (display fractions) `held` after going down is a drag.
pub(super) fn beyond_slop(held: Duration, dx: f32, dy: f32) -> bool {
    let slop = if held < PRESS_SLOP_EARLY_FOR {
        PRESS_SLOP_EARLY
    } else {
        PRESS_SLOP
    };
    dx.abs() > slop || dy.abs() > slop
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Press {
    /// Button still held; becomes a right click if held long enough, otherwise left.
    Pending,
    /// Left button is down and was reported to the host.
    LeftDown,
}

pub(super) fn parse_long_press_ms(val: Option<&str>, default: Duration) -> Duration {
    val.and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_millis)
        .filter(|d| !d.is_zero())
        .unwrap_or(default)
}

/// Whether merely pointing at the desktop moves the host cursor. This does
/// not change how contacts, relative mouse input or PCH handovers are routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum CursorPolicy {
    Always,
    OnInput,
}

impl CursorPolicy {
    /// Use the same desktop default in the GUI and device, even if opening
    /// the compositor pointer fails and the session falls back to uinput.
    pub fn platform_override() -> Option<Self> {
        match std::env::var("PICO_POINTER_HOVER").as_deref() {
            Ok("1") => Some(Self::Always),
            Ok("0") => Some(Self::OnInput),
            _ if crate::desktop::backend::primary().native_pointer() => Some(Self::OnInput),
            _ => None,
        }
    }

    pub fn for_touch_mode(touch_input: bool) -> Self {
        if touch_input {
            Self::OnInput
        } else {
            Self::Always
        }
    }
}

/// Configuration for native single-contact touch input on compositor-native backends (niri).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TouchConfig {
    /// `None` leaves native touch off (mouse pointer mode) even on compositor-native backends;
    /// `Some(true)` forces native touch on (and warns if the backend is not compositor-native);
    /// `Some(false)` disables native touch even when `PICO_TOUCH_OUTPUT` is set.
    pub enabled: Option<bool>,
    /// Optional target output name (e.g. `eDP-1`, `DP-1`), or `auto` for
    /// adaptive routing. None preserves the environment/primary behavior.
    pub output: Option<String>,
}

impl TouchConfig {
    pub(super) fn has_explicit_output(&self, env_touch_output: Option<&str>) -> bool {
        self.output.as_deref().is_some_and(|s| !s.trim().is_empty())
            || env_touch_output.is_some_and(|s| !s.trim().is_empty())
    }

    pub(super) fn is_explicitly_requested(&self, _env_touch_output: Option<&str>) -> bool {
        match self.enabled {
            Some(true) => true,
            Some(false) => false,
            None => self.has_explicit_output(None),
        }
    }

    /// Native touch is opt-in: only `--touch` / `--touch-output` (`Some(true)`) enables it.
    /// `PICO_TOUCH_OUTPUT` only picks the target output and no longer switches touch on by
    /// itself, so a leftover variable can never hijack the mouse pointer unexpectedly.
    pub(super) fn should_enable(&self, _native_pointer: bool, _env_touch_output: Option<&str>) -> bool {
        self.enabled.unwrap_or_else(|| self.has_explicit_output(None))
    }

    pub(super) fn adaptive(&self, env: Option<&str>) -> bool {
        self.output.as_deref().map(str::trim).filter(|s| !s.is_empty())
            .or_else(|| env.map(str::trim).filter(|s| !s.is_empty()))
            .is_some_and(|s| s.eq_ignore_ascii_case("auto"))
    }

    pub(super) fn resolve_output(
        &self,
        env_touch_output: Option<&str>,
        displays: &[DisplayInfo],
    ) -> Option<String> {
        if !self.should_enable(true, env_touch_output) {
            return None;
        }
        if self.adaptive(env_touch_output) {
            // Niri's output_for_touch() uses one configured output or the
            // first output; it does not support a global touchscreen union.
            // Native touch is safe only when there is exactly one output.
            let mut names = displays.iter().map(|d| d.display_name.as_str()).filter(|n| !n.is_empty());
            let first = names.next()?;
            return names.all(|n| n == first).then(|| first.to_owned());
        }
        let explicit = self
            .output
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| env_touch_output.map(str::trim).filter(|s| !s.is_empty()));
        if let Some(target) = explicit {
            return Some(
                displays
                    .iter()
                    .find(|d| d.display_name.eq_ignore_ascii_case(target))
                    .map(|d| d.display_name.clone())
                    .unwrap_or_else(|| target.to_string()),
            );
        }
        let primary = displays
            .iter()
            .find(|d| d.main_display)
            .or_else(|| displays.first())
            .map(|d| d.display_name.clone());
        if primary.is_none() && !displays.is_empty() {
            warn!(
                outputs = ?displays.iter().map(|d| d.display_name.as_str()).collect::<Vec<_>>(),
                "{}",
                crate::i18n::tr("native touch enabled but no output reports main_display; falling back to the first output", "已启用原生触摸，但没有输出被标记为主显示器；回退到第一个输出")
            );
        }
        primary
    }
}

pub struct VirtualInputDevice {
    pub(super) file: Option<File>,
    pub(super) pointer: Box<dyn PointerBackend>,
    pub(super) outputs: HashMap<String, String>,
    pub(super) rects: HashMap<String, LogicalMonitorRect>,
    pub(super) bounds: Option<LayoutBounds>,
    /// Per-display horizontal scale (`(content_w + pad_right) / content_w`) applied
    /// when the encoded video stream has right-side black padding for encoder CTU
    /// alignment, so HMD `[0, 1]` stream coordinates map back to `[0, 1]` on the
    /// unpadded desktop/panel.
    pub(super) stream_x_scales: HashMap<String, f32>,
    /// uinput path: the displays `rects` were filled from, the layout cache generation they
    /// came from, and when a background refresh was last requested. Outputs that are not
    /// shared with the headset (e.g. the HMD's own DP output toggling for DP-VR) still move
    /// the workspace, so the layout is re-checked while the pointer is in use.
    pub(super) layout_displays: Vec<DisplayInfo>,
    pub(super) layout_gen: u64,
    pub(super) layout_checked: Option<std::time::Instant>,
    /// Explicit selection or environment override; otherwise follow the current backend/mode.
    pub(super) cursor_policy: Option<CursorPolicy>,
    /// Latest valid position aimed by the headset (display id + normalized x/y).
    /// Updated from hover events even in OnInput mode, so joystick scrolling
    /// tracks the headset ray without moving the host cursor during passive hover.
    pub(super) last_aim: Option<(String, f32, f32)>,
    pub(super) joystick: JoystickScroller,
    pub(super) last_scroll_log: Option<(Instant, u8, i32, i32)>,
    pub(super) touch_config: TouchConfig,
    pub(super) touch: Option<Touchscreen>,
    pub(super) touch_target: Option<(String, String)>,
    /// Press-and-hold gesture recogniser for the headset pointer (`None` = no press).
    pub(super) press: Option<(Press, Instant, f32, f32, String)>,
    pub(super) native_seam: NativeControllerSeam,
    /// Buttons actually sent to the pointer, including raw mouse/multi-motion
    /// paths which do not go through the headset press recogniser.
    pub(super) pointer_buttons: u8,
    /// Button of a synthesized click still held, and when to release it.
    pub(super) click_release: Option<(u16, Instant)>,
    /// A / X held per hand (bit 0 left, bit 1 right): the right mouse button.
    pub(super) ax_held: u8,
    // Empty = native, [0] = disabled, otherwise an ordered chord.
    pub(super) controller_bindings: [[Vec<u16>; BINDING_COUNT]; 2],
    pub(super) flick: [StickFlick; 2],
    // Per physical button held mapping. Multiple buttons mapped to the same
    // key share one logical press; release only after the last owner.
    pub(super) controller_held: [[Vec<u16>; BINDING_COUNT]; 2],
    /// Touch input mode (KDE): presses become touches, on one virtual touchscreen per output
    /// (KWin maps a touchscreen to a single output), keyed by output name with the output's
    /// transform. By default the headset draws its own cursor in this mode.
    /// `None` when off.
    pub(super) kde_touch: Option<HashMap<String, (Touchscreen, String)>>,
    pub(super) long_press_min: Duration,
    pub(super) back_button_key: Option<u16>,
    pub(super) back_button_down: bool,
    // The physical keyboard and PicoIME can hold the same Linux key concurrently.
    pub(super) headset_keys: std::collections::HashSet<(InputDeviceType, u16)>,
    /// Coalesce all events of one input report into a single uinput write.
    /// A click otherwise costs one write for the button, one per axis and one
    /// for SYN_REPORT, adding avoidable syscall latency to the control path.
    pub(super) pending: Vec<InputEvent>,
}

impl VirtualInputDevice {
    pub fn try_open() -> Self {
        Self::try_open_with_touch(TouchConfig::default())
    }

    pub fn try_open_with_touch(touch_config: TouchConfig) -> Self {
        let backend = crate::desktop::backend::primary();
        let native = if backend.native_pointer() {
            Pointer::open()
                .map_err(|e| {
                    warn!(
                        backend = backend.name(),
                        err = %e,
                        "{}",
                        crate::i18n::tr("Wayland virtual pointer unavailable", "Wayland 虚拟指针不可用")
                    )
                })
                .ok()
        } else {
            None
        };
        let x11 = if native.is_none()
            && std::env::var_os("DISPLAY").is_some()
            && std::env::var_os("WAYLAND_DISPLAY").is_none()
            && std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland")
        {
            crate::desktop::x11_pointer::X11Pointer::open()
                .map_err(|e| warn!("XTEST unavailable, using uinput mouse: {e}"))
                .ok()
        } else {
            None
        };
        let file = Self::create_uinput(native.is_none() && x11.is_none())
            .map_err(|e| warn!(err = %e, "{}", crate::i18n::tr("uinput unavailable", "uinput 不可用")))
            .ok();
        let pointer: Box<dyn PointerBackend> = match (native, x11) {
            (Some(p), _) => {
                info!(
                    backend = backend.name(),
                    "{}",
                    crate::i18n::tr("desktop mouse uses the Wayland virtual pointer", "桌面鼠标使用 Wayland 虚拟指针")
                );
                Box::new(p)
            }
            (None, Some(p)) => {
                info!("desktop mouse uses X11 XTEST");
                Box::new(p)
            }
            (None, None) => Box::new(UinputPointer::default()),
        };
        let native_pointer = pointer.native();
        let env_touch = std::env::var("PICO_TOUCH_OUTPUT").ok();
        let want_touch = touch_config.should_enable(native_pointer, env_touch.as_deref());
        if touch_config.is_explicitly_requested(env_touch.as_deref()) && !native_pointer {
            warn!(
                backend = backend.name(),
                "{}",
                crate::i18n::tr(
                    "native touch is only supported on compositor-native backends (niri); using mouse pointer",
                    "原生触摸仅支持合成器原生后端 (niri)；改用鼠标指针",
                )
            );
        }
        Self::with_backend(file, pointer, touch_config, native_pointer && want_touch)
    }

    /// Discovery-only sessions must not create virtual keyboards or touchscreens.
    pub(crate) fn inactive() -> Self {
        Self::with_backend(
            None,
            Box::new(UinputPointer::default()),
            TouchConfig::default(),
            false,
        )
    }

    pub(super) fn with_backend(
        file: Option<File>,
        pointer: Box<dyn PointerBackend>,
        touch_config: TouchConfig,
        want_touch: bool,
    ) -> Self {
        let seam_enabled = pointer.native()
            && std::env::var("PICO_NIRI_CONTROLLER_SEAM_HOLD").as_deref() != Ok("0");
        Self {
            file,
            pointer,
            outputs: HashMap::new(),
            rects: HashMap::new(),
            bounds: None,
            stream_x_scales: HashMap::new(),
            layout_displays: Vec::new(),
            layout_gen: 0,
            layout_checked: None,
            cursor_policy: CursorPolicy::platform_override(),
            last_aim: None,
            joystick: JoystickScroller::from_env(),
            last_scroll_log: None,
            pending: Vec::with_capacity(8),
            touch: want_touch
                .then(|| {
                    Touchscreen::open()
                        .map_err(|e| warn!(err = %e, "{}", crate::i18n::tr("native touch unavailable", "原生触摸不可用")))
                        .ok()
                })
                .flatten(),
            touch_config,
            touch_target: None,
            press: None,
            native_seam: NativeControllerSeam {
                enabled: seam_enabled,
                trace: std::env::var("PICO_NIRI_SEAM_TRACE").as_deref() == Ok("1"),
                ..Default::default()
            },
            pointer_buttons: 0,
            click_release: None,
            ax_held: 0,
            controller_bindings: Default::default(),
            flick: Default::default(),
            controller_held: Default::default(),
            kde_touch: None,
            long_press_min: parse_long_press_ms(
                std::env::var("PICO_LONG_PRESS_MS").ok().as_deref(),
                LONG_PRESS_MIN,
            ),
            back_button_key: Some(DEFAULT_BACK_BUTTON_KEYCODE),
            back_button_down: false,
            headset_keys: Default::default(),
        }
    }

    pub fn configure_desktop_input(&mut self, tuning: Option<&DesktopInputTuning>, back: Option<u16>, calibration: Option<FlickCalibration>) {
        self.set_back_button_key(back);
        self.apply_input_config(tuning.unwrap_or(&DesktopInputTuning::default()), calibration);
        if tuning.is_none() {
            self.joystick = JoystickScroller::from_env();
            self.long_press_min = parse_long_press_ms(std::env::var("PICO_LONG_PRESS_MS").ok().as_deref(), LONG_PRESS_MIN);
        }
    }

    pub fn apply_input_tuning(&mut self, tuning: &DesktopInputTuning) {
        self.apply_input_config(tuning, None);
    }

    pub(super) fn apply_input_config(&mut self, tuning: &DesktopInputTuning, calibration: Option<FlickCalibration>) {
        let tuning = tuning.clone().normalized();
        let bindings: [[Vec<u16>; BINDING_COUNT]; 2] = std::array::from_fn(|side| std::array::from_fn(|slot| {
            let codes = tuning.binding(side, slot);
            if codes == [BUTTON_NATIVE] { Vec::new() } else { codes }
        }));
        for (side, enabled) in tuning.stick_flick.into_iter().enumerate() {
            for (slot, mask) in CONTROLLER_BUTTON_MASKS.into_iter().enumerate() {
                if self.controller_bindings[side][slot] != bindings[side][slot] {
                    self.set_controller_binding(side, slot, false);
                    self.flick[side].blocked |= self.flick[side].buttons & mask;
                }
            }
            let state = &mut self.flick[side];
            let cal = calibration.as_ref().filter(|c| c.side == side);
            let same_cal = match (&state.calibration, cal) {
                (None, None) => true,
                (Some(a), Some(b)) => std::sync::Arc::ptr_eq(&a.measured, &b.measured),
                _ => false,
            };
            let changed = !same_cal || state.enabled != enabled
                || state.legacy_axes != tuning.stick_flick_legacy_axes
                || state.limits != Some(tuning.stick_flick_limits_ms)
                || self.controller_bindings[side][STICK_FIRST..] != bindings[side][STICK_FIRST..];
            if changed {
                state.phase = FlickPhase::WaitForCenter;
                state.calibration = cal.cloned();
                state.enabled = enabled;
                state.legacy_axes = tuning.stick_flick_legacy_axes;
                state.limits = Some(tuning.stick_flick_limits_ms);
            }
            let j = &mut self.joystick;
            let was_enabled = j.enabled && [j.left_enabled, j.right_enabled][side];
            let will_enable = tuning.scroll_enabled && [tuning.left_stick_enabled, tuning.right_stick_enabled][side];
            if changed || was_enabled != will_enable || &j.profiles[side] != tuning.profile(side) {
                j.clear_hand(side);
                j.profiles[side] = tuning.profile(side).clone();
            }
        }
        self.joystick.enabled = tuning.scroll_enabled;
        self.joystick.left_enabled = tuning.left_stick_enabled;
        self.joystick.right_enabled = tuning.right_stick_enabled;
        self.controller_bindings = bindings;
        self.long_press_min = Duration::from_millis(tuning.long_press_ms);
    }

    // Keyboard ownership across physical mappings, XR Back and the HMD
    // keyboard. Never release a key still owned by another input source.
    pub(super) fn keyboard_owned(&self, code:u16)->bool {
        self.headset_keys.iter().any(|&(_, key)| key == code)
            || (self.back_button_down && self.back_button_key==Some(code))
            || self.controller_held.iter().flatten().any(|keys| keys.contains(&code))
    }

    pub fn set_back_button_key(&mut self, key: Option<u16>) {
        if self.back_button_down && self.back_button_key != key {
            self.back_button_down = false;
            if let Some(old_code) = self.back_button_key {
                if !self.keyboard_owned(old_code) {self.emit(EV_KEY, old_code, 0);}
                self.sync();
            }
        }
        self.back_button_key = key;
    }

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
            self.layout_gen = crate::desktop::display::cached_logical_rects().0;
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
    pub(super) fn refresh_touchscreens(&mut self) {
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

    pub(super) fn native_touch(&mut self, id: &str, action: i32, x: f32, y: f32) -> bool {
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

    pub(super) fn create_uinput(mouse: bool) -> anyhow::Result<File> {
        let file = OpenOptions::new().write(true).open("/dev/uinput")?;
        let fd = file.as_raw_fd();

        unsafe {
            let ioctl_u = |req: libc::c_ulong, val: libc::c_int| -> anyhow::Result<()> {
                if libc::ioctl(fd, req, val) < 0 {
                    Err(std::io::Error::last_os_error().into())
                } else {
                    Ok(())
                }
            };

            ioctl_u(UI_SET_EVBIT, EV_KEY as i32)?;
            ioctl_u(UI_SET_EVBIT, EV_SYN as i32)?;
            for key in 1..=248 {
                let _ = ioctl_u(UI_SET_KEYBIT, key);
            }
            for code in EXTRA_CONTROLLER_KEYS {
                ioctl_u(UI_SET_KEYBIT, i32::from(code))?;
            }
            if mouse {
                ioctl_u(UI_SET_EVBIT, EV_REL as i32)?;
                ioctl_u(UI_SET_EVBIT, EV_ABS as i32)?;
                for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                    ioctl_u(UI_SET_KEYBIT, code as i32)?;
                }
                ioctl_u(UI_SET_RELBIT, REL_X as i32)?;
                ioctl_u(UI_SET_RELBIT, REL_Y as i32)?;
                ioctl_u(UI_SET_RELBIT, REL_WHEEL as i32)?;
                ioctl_u(UI_SET_RELBIT, REL_HWHEEL as i32)?;
                ioctl_u(UI_SET_RELBIT, REL_WHEEL_HI_RES as i32)?;
                ioctl_u(UI_SET_RELBIT, REL_HWHEEL_HI_RES as i32)?;

                ioctl_u(UI_SET_ABSBIT, ABS_X as i32)?;
                ioctl_u(UI_SET_ABSBIT, ABS_Y as i32)?;

                for code in [ABS_X, ABS_Y] {
                    let abs = UinputAbsSetup {
                        code,
                        absinfo: InputAbsinfo {
                            value: 0,
                            minimum: 0,
                            maximum: ABS_MAX,
                            fuzz: 0,
                            flat: 0,
                            resolution: 0,
                        },
                    };
                    if libc::ioctl(fd, UI_ABS_SETUP, &abs as *const UinputAbsSetup) < 0 {
                        return Err(std::io::Error::last_os_error().into());
                    }
                }
            }
            let mut name = [0u8; 80];
            let label = b"PICO Connect Virtual Input";
            name[..label.len()].copy_from_slice(label);
            let setup = UinputSetup {
                id: InputId {
                    bustype: 0x06, // BUS_VIRTUAL
                    vendor: 0x2D40,
                    product: 0x0001,
                    version: 1,
                },
                name,
                ff_effects_max: 0,
            };
            if libc::ioctl(fd, UI_DEV_SETUP, &setup as *const UinputSetup) < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if libc::ioctl(fd, UI_DEV_CREATE) < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(file)
    }

    /// Queue one event: pointer events go to the pointer backend, everything else (keyboard)
    /// into the uinput report.
    pub(super) fn emit(&mut self, type_: u16, code: u16, value: i32) {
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

    pub(super) fn sync(&mut self) {
        self.pointer.frame();
        if self.pending.is_empty() {
            return;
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

    pub(super) fn move_abs_norm(&mut self, x_norm: f32, y_norm: f32) {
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
    /// them even without moving the mouse: button and stick events have no XY.
    pub(super) fn hover(&mut self, id: &str, x: f32, y: f32) {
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
                self.last_aim = Some((id.to_owned(), x, y));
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
            self.last_aim = Some((id.to_owned(), x, y));
        }
    }

    /// uinput path: pick up a newer cached layout, and ask for a fresh one every 2 s.
    pub(super) fn sync_layout(&mut self) {
        // Only once `set_layout` has established a uinput layout.
        let Some(checked) = self.layout_checked.filter(|_| !self.pointer.native()) else {
            return;
        };
        let now = std::time::Instant::now();
        if now.duration_since(checked) >= Duration::from_secs(2) {
            self.layout_checked = Some(now);
            crate::desktop::display::request_logical_rects_refresh();
        }
        let (gen_, rects) = crate::desktop::display::cached_logical_rects();
        if gen_ == self.layout_gen {
            return;
        }
        self.layout_gen = gen_;
        let mut rects = rects;
        fill_missing_display_rects(&mut rects, &self.layout_displays);
        if rects != self.rects {
            debug!(?rects, "{}", crate::i18n::tr("desktop layout changed; remapping pointer input", "桌面布局已变化，正在重新映射指针输入"));
            self.bounds = LayoutBounds::from_rects(&rects);
            self.rects = rects;
        }
    }

    pub(super) fn mapped_aim(&self, id: &str, x: f32, y: f32) -> Option<(u32, u32, u32, u32)> {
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

    pub(super) fn aim(&mut self, id: &str, x: f32, y: f32) -> bool {
        self.sync_layout();
        let Some((px, py, w, h)) = self.mapped_aim(id, x, y) else {
            // Preserve upstream KDE/X11 direct uinput positioning when display_id is
            // empty or the output rect wasn't mapped (e.g. X11 or early events).
            if !self.pointer.native() && x.is_finite() && y.is_finite() {
                self.move_abs_norm(x, y);
                self.last_aim = Some((id.to_owned(), x, y));
                return true;
            }
            return false;
        };
        self.pointer.absolute(&mut self.pending, px, py, w, h);
        self.last_aim = Some((id.to_owned(), x, y));
        true
    }

    /// Put the pointer where the headset ray is currently pointing (or last pointed).
    /// `ControllerButtonEvent` carries thumbstick axes without cursor coordinates; the APK
    /// streams the live cursor position separately via hover `MotionEvent`s (action 7/9).
    /// Re-aiming on every scroll tick keeps the host cursor tracking the headset ray even
    /// when only following during input (niri default).
    pub(super) fn reaim_last_position(&mut self) -> bool {
        let Some((id, x, y)) = self.last_aim.clone() else {
            return false;
        };
        self.aim(&id, x, y)
    }

    // Keyboard reports carry no coordinates. In OnInput mode commit the latest
    // ray in a separate pointer frame *before* the actual key down. Never use
    // the unmapped uinput fallback for an unknown or retired screen.
    pub(super) fn reaim_for_key(&mut self, code: u16) -> bool {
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

    pub(super) fn stop_smooth_scroll(&mut self) {
        self.pointer.stop_smooth_scroll();
    }

    pub(super) fn emit_scroll_ticks(&mut self, horizontal: bool, ticks: f64, continuous: bool) {
        if !ticks.is_finite() || ticks.abs() < 1e-4 {
            return;
        }
        self.pointer
            .scroll(&mut self.pending, horizontal, ticks, continuous);
    }

}

impl Drop for VirtualInputDevice {
    fn drop(&mut self) {
        self.trace_seam_boundary("pointer_device_drop");
        self.release_headset_keys();
        if let Some(ref f) = self.file {
            unsafe {
                let _ = libc::ioctl(f.as_raw_fd(), UI_DEV_DESTROY);
            }
        }
    }
}
