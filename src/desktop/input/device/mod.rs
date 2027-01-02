mod layout;
mod pointer;
mod setup;
mod wayland_keyboard;

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use tracing::warn;

use super::joystick::{BINDING_COUNT, JoystickScroller, StickFlick};
use super::seam::NativeControllerSeam;
use super::uinput::{InputEvent, Touchscreen, UI_DEV_DESTROY};
use crate::desktop::{
    display::LogicalMonitorRect,
    pointer::{LayoutBounds, PointerBackend},
};
use crate::proto::ps_rpc::pico_connect::{DisplayInfo, InputDeviceType};

/// Press-and-hold on the headset that is released without dragging becomes a right click.
/// The headset only forwards Android touch actions (down/move/up, see
/// `DesktopGLSurfaceView.h()`) and never a button state, so a long press can only be
/// recognised by timing here. Override the threshold with `PICO_LONG_PRESS_MS`.
pub(in crate::desktop::input) const LONG_PRESS_MIN: Duration = Duration::from_millis(450);
/// Movement beyond this fraction of the display turns the press into a (left) drag. Pulling
/// a controller trigger or pinching jerks the ray by 1-4 % of the panel (measured), so the
/// first moments of a press allow more before a click becomes a drag.
pub(in crate::desktop::input) const PRESS_SLOP: f32 = 0.025;
pub(in crate::desktop::input) const PRESS_SLOP_EARLY: f32 = 0.05;
pub(in crate::desktop::input) const PRESS_SLOP_EARLY_FOR: Duration = Duration::from_millis(150);
/// A synthesized click keeps the button down this long. Press and release in the same input
/// frame (a zero-length click) is dropped by KDE: quick trigger taps never clicked.
pub(in crate::desktop::input) const CLICK_HOLD: Duration = Duration::from_millis(40);

/// Whether a press that moved `(dx, dy)` (display fractions) `held` after going down is a drag.
pub(in crate::desktop::input) fn beyond_slop(held: Duration, dx: f32, dy: f32) -> bool {
    let slop = if held < PRESS_SLOP_EARLY_FOR {
        PRESS_SLOP_EARLY
    } else {
        PRESS_SLOP
    };
    dx.abs() > slop || dy.abs() > slop
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::desktop::input) enum Press {
    /// Button still held; becomes a right click if held long enough, otherwise left.
    Pending,
    /// Left button is down and was reported to the host.
    LeftDown,
}

pub(in crate::desktop::input) fn parse_long_press_ms(val: Option<&str>, default: Duration) -> Duration {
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
    pub(in crate::desktop::input) fn has_explicit_output(&self, env_touch_output: Option<&str>) -> bool {
        self.output.as_deref().is_some_and(|s| !s.trim().is_empty())
            || env_touch_output.is_some_and(|s| !s.trim().is_empty())
    }

    pub(in crate::desktop::input) fn is_explicitly_requested(&self, _env_touch_output: Option<&str>) -> bool {
        match self.enabled {
            Some(true) => true,
            Some(false) => false,
            None => self.has_explicit_output(None),
        }
    }

    /// Native touch is opt-in: only `--touch` / `--touch-output` (`Some(true)`) enables it.
    /// `PICO_TOUCH_OUTPUT` only picks the target output and no longer switches touch on by
    /// itself, so a leftover variable can never hijack the mouse pointer unexpectedly.
    pub(in crate::desktop::input) fn should_enable(&self, _native_pointer: bool, _env_touch_output: Option<&str>) -> bool {
        self.enabled.unwrap_or_else(|| self.has_explicit_output(None))
    }

    pub(in crate::desktop::input) fn adaptive(&self, env: Option<&str>) -> bool {
        self.output.as_deref().map(str::trim).filter(|s| !s.is_empty())
            .or_else(|| env.map(str::trim).filter(|s| !s.is_empty()))
            .is_some_and(|s| s.eq_ignore_ascii_case("auto"))
    }

    pub(in crate::desktop::input) fn resolve_output(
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
    pub(in crate::desktop::input) keyboard: Option<wayland_keyboard::NativeKeyboard>,
    pub(in crate::desktop::input) file: Option<File>,
    pub(in crate::desktop::input) pointer: Box<dyn PointerBackend>,
    pub(in crate::desktop::input) outputs: HashMap<String, String>,
    pub(in crate::desktop::input) rects: HashMap<String, LogicalMonitorRect>,
    pub(in crate::desktop::input) bounds: Option<LayoutBounds>,
    /// Per-display horizontal scale (`(content_w + pad_right) / content_w`) applied
    /// when the encoded video stream has right-side black padding for encoder CTU
    /// alignment, so HMD `[0, 1]` stream coordinates map back to `[0, 1]` on the
    /// unpadded desktop/panel.
    pub(in crate::desktop::input) stream_x_scales: HashMap<String, f32>,
    /// uinput path: the displays `rects` were filled from, the layout cache generation they
    /// came from, and when a background refresh was last requested. Outputs that are not
    /// shared with the headset (e.g. the HMD's own DP output toggling for DP-VR) still move
    /// the workspace, so the layout is re-checked while the pointer is in use.
    pub(in crate::desktop::input) layout_displays: Vec<DisplayInfo>,
    pub(in crate::desktop::input) layout_gen: u64,
    pub(in crate::desktop::input) layout_checked: Option<std::time::Instant>,
    /// Explicit selection or environment override; otherwise follow the current backend/mode.
    pub(in crate::desktop::input) cursor_policy: Option<CursorPolicy>,
    /// Latest valid position aimed by the headset (display id + normalized x/y).
    /// Updated from hover events even in OnInput mode, so joystick scrolling
    /// tracks the headset ray without moving the host cursor during passive hover.
    pub(in crate::desktop::input) last_aim: Option<(String, f32, f32)>,
    pub(in crate::desktop::input) joystick: JoystickScroller,
    pub(in crate::desktop::input) last_scroll_log: Option<(Instant, u8, i32, i32)>,
    pub(in crate::desktop::input) touch_config: TouchConfig,
    pub(in crate::desktop::input) touch: Option<Touchscreen>,
    pub(in crate::desktop::input) touch_target: Option<(String, String)>,
    /// Press-and-hold gesture recogniser for the headset pointer (`None` = no press).
    pub(in crate::desktop::input) press: Option<(Press, Instant, f32, f32, String)>,
    pub(in crate::desktop::input) native_seam: NativeControllerSeam,
    /// Buttons actually sent to the pointer, including raw mouse/multi-motion
    /// paths which do not go through the headset press recogniser.
    pub(in crate::desktop::input) pointer_buttons: u8,
    /// Button of a synthesized click still held, and when to release it.
    pub(in crate::desktop::input) click_release: Option<(u16, Instant)>,
    /// A / X held per hand (bit 0 left, bit 1 right): the right mouse button.
    pub(in crate::desktop::input) ax_held: u8,
    // Empty = native, [0] = disabled, otherwise an ordered chord.
    pub(in crate::desktop::input) controller_bindings: [[Vec<u16>; BINDING_COUNT]; 2],
    pub(in crate::desktop::input) flick: [StickFlick; 2],
    // Per physical button held mapping. Multiple buttons mapped to the same
    // key share one logical press; release only after the last owner.
    pub(in crate::desktop::input) controller_held: [[Vec<u16>; BINDING_COUNT]; 2],
    /// Touch input mode (KDE): presses become touches, on one virtual touchscreen per output
    /// (KWin maps a touchscreen to a single output), keyed by output name with the output's
    /// transform. By default the headset draws its own cursor in this mode.
    /// `None` when off.
    pub(in crate::desktop::input) kde_touch: Option<HashMap<String, (Touchscreen, String)>>,
    pub(in crate::desktop::input) long_press_min: Duration,
    pub(in crate::desktop::input) back_button_key: Option<u16>,
    pub(in crate::desktop::input) back_button_down: bool,
    // The physical keyboard and PicoIME can hold the same Linux key concurrently.
    pub(in crate::desktop::input) headset_keys: std::collections::HashSet<(InputDeviceType, u16)>,
    /// Coalesce all events of one input report into a single uinput write.
    /// A click otherwise costs one write for the button, one per axis and one
    /// for SYN_REPORT, adding avoidable syscall latency to the control path.
    pub(in crate::desktop::input) pending: Vec<InputEvent>,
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
