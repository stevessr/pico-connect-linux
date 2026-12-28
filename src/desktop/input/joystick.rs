use std::time::{Duration, Instant};

use super::device::LONG_PRESS_MIN;
use super::uinput::{BTN_LEFT, BTN_MIDDLE};
use crate::proto::ps_rpc::SideType;

pub(super) const JOYSTICK_DEADZONE: f64 = 0.20;
/// `ControllerButtonEvent.state` bit of the A / X button (as the SteamVR driver reads it).
pub(super) const CONTROLLER_AX_CLICK: u32 = 1 << 0;
pub const CONTROLLER_BUTTON_MASKS: [u32; 7] = [CONTROLLER_AX_CLICK, 1<<2, 1<<5, 1<<6, 1<<9, 1<<8, 1<<12];
// Linux input-event-codes.h: these are not KEY_CAMERA (launch camera).
pub const KEY_CAMERA_ACCESS_ENABLE: u16 = 0x24b;
pub const KEY_CAMERA_ACCESS_DISABLE: u16 = 0x24c;
pub const KEY_CAMERA_ACCESS_TOGGLE: u16 = 0x24d;
pub const KEY_TOUCHPAD_TOGGLE: u16 = 0x212;
pub(super) const EXTRA_CONTROLLER_KEYS: [u16; 4] = [
    KEY_CAMERA_ACCESS_ENABLE, KEY_CAMERA_ACCESS_DISABLE, KEY_CAMERA_ACCESS_TOGGLE,
    KEY_TOUCHPAD_TOGGLE,
];

/// Preserve native/default behavior; 0 disables the button.
pub const BUTTON_NATIVE: u16 = u16::MAX;
pub(super) fn valid_button_binding(code:u16)->bool {
    matches!(code, BUTTON_NATIVE | 0..=248 | 272..=274) || EXTRA_CONTROLLER_KEYS.contains(&code)
}
pub(super) fn default_button_bindings()->[u16;7] { [BUTTON_NATIVE;7] }
const JOYSTICK_DOMINANT_THRESHOLD: f64 = 0.40;
const JOYSTICK_CROSS_SUPPRESS: f64 = 0.35;
pub(super) const JOYSTICK_MAX_RATE_TICKS_PER_SEC: f64 = 18.0;
pub(super) const JOYSTICK_ACCEL_DELAY_SECS: f64 = 0.15;
pub(super) const JOYSTICK_ACCEL_RAMP_SECS: f64 = 1.15;
pub(super) const JOYSTICK_ACCEL_MAX_DEFAULT: f64 = 5.0;
const JOYSTICK_ACCEL_DEFLECTION_THRESHOLD: f64 = 0.30;
pub(super) const JOYSTICK_STALE_TIMEOUT: Duration = Duration::from_millis(300);
pub(super) const NATIVE_SCROLL_SUPPRESS: Duration = Duration::from_millis(500);

pub(super) fn map_joystick_axes(jx: f32, jy: f32, swapped_legacy: bool) -> (f32, f32) {
    if swapped_legacy { (-jy, -jx) } else { (jx, jy) }
}

/// Virtual binding slots follow the physical buttons, in up/down/left/right order.
pub const STICK_FIRST: usize = CONTROLLER_BUTTON_MASKS.len();
pub(super) const STICK_ARROWS: [u16; 4] = [103, 108, 105, 106];
pub(super) const BINDING_COUNT: usize = STICK_FIRST + STICK_ARROWS.len();
pub(super) const STICK_CLICK: usize = 2;

#[derive(Clone, Copy)]
pub(super) struct FlickTime {
    pub(super) received: Instant,
    pub(super) source_ms: i64,
}

impl FlickTime {
    // Both clocks bound the gesture. Source milliseconds also catch batched
    // slow pushes; zero indicates that only host monotonic time is available.
    fn elapsed(self, start: Self) -> Option<u64> {
        let host = self.received.checked_duration_since(start.received)?.as_millis() as u64;
        let source = if self.source_ms > 0 && start.source_ms > 0 {
            u64::try_from(self.source_ms.checked_sub(start.source_ms)?).ok()?
        } else { 0 };
        Some(host.max(source))
    }
}

pub const FLICK_MIN_MS: u64 = 40;
pub const FLICK_MAX_MS: u64 = 1500;
const FLICK_DEFAULT_MS: [u64; 2] = [220, 280];

// Read the draft's single total as 44% outbound / 56% return. Keep the
// aggregate unchanged even for the old minimum (100 ms) and odd totals.
fn read_flick_limits<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u64; 2], D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Limits { Stages([u64; 2]), Total(u64) }
    Ok(match <Limits as serde::Deserialize>::deserialize(d)? {
        Limits::Stages(pair) => pair.map(|ms| ms.clamp(FLICK_MIN_MS, FLICK_MAX_MS)),
        Limits::Total(ms) => {
            let ms = ms.clamp(100, 1500);
            let outbound = (ms * 44 + 50) / 100;
            [outbound, ms - outbound]
        }
    })
}

#[derive(Clone, Debug)]
pub struct FlickCalibration {
    pub side: usize,
    deadline: Instant,
    pub(super) measured: std::sync::Arc<std::sync::OnceLock<[u64; 2]>>,
}

impl FlickCalibration {
    pub fn new(side: usize) -> Self {
        Self { side, deadline: Instant::now() + Duration::from_secs(10), measured: Default::default() }
    }
    pub fn expired(&self) -> bool { Instant::now() >= self.deadline }
    pub fn measured_ms(&self) -> Option<[u64; 2]> { self.measured.get().copied() }
    pub fn suggested_ms(&self) -> Option<[u64; 2]> {
        Some(self.measured_ms()?.map(|ms| (ms + 25).clamp(FLICK_MIN_MS, FLICK_MAX_MS)))
    }
}

#[derive(Default, Clone, Copy)]
pub(super) enum FlickPhase {
    #[default]
    WaitForCenter,
    Ready(FlickTime),
    Outbound(FlickTime),
    Returning { start: FlickTime, peak: FlickTime, slot: usize },
    // After a failed candidate, pass only live positions to the ordinary
    // scroller. Do not replay suppressed samples or retry before neutral.
    Scroll,
}

#[derive(Default)]
pub(super) struct StickFlick {
    // Axis history may be invalidated by a profile edit while a click is held.
    pub(super) last_report: Option<Instant>,
    pub(super) enabled: bool,
    pub(super) legacy_axes: bool,
    pub(super) limits: Option<[u64; 2]>,
    pub(super) phase: FlickPhase,
    pub(super) last_source: Option<i64>,
    pub(super) last_tap: Option<FlickTime>,
    pub(super) blocked: u32,
    pub(super) buttons: u32,
    pub(super) calibration: Option<FlickCalibration>,
}

impl StickFlick {
    pub(super) fn sample(&mut self, active: bool, x: f32, y: f32, now: FlickTime) -> Option<usize> {
        use FlickPhase::*;
        if !self.enabled || !active || !x.is_finite() || !y.is_finite() || now.source_ms < 0 {
            self.phase = WaitForCenter;
            self.last_source = None;
            return None;
        }
        if now.source_ms > 0 && self.last_source.replace(now.source_ms).is_some_and(|t| t > now.source_ms) {
            self.phase = WaitForCenter;
            return None;
        }
        if self.calibration.as_ref().is_some_and(|cal| now.received >= cal.deadline) {
            self.calibration = None;
            self.phase = WaitForCenter;
        }
        let (x, y) = map_joystick_axes(x, y, self.legacy_axes);
        let (ax, ay) = (x.abs(), y.abs());
        let extent = ax.max(ay);
        let [out_limit, back_limit] = if self.calibration.is_some() {
            [FLICK_MAX_MS; 2]
        } else {
            self.limits.unwrap_or(FLICK_DEFAULT_MS)
        };
        if extent <= 0.18 {
            let previous = std::mem::replace(&mut self.phase, Ready(now));
            if let Returning { start, peak, slot } = previous {
                let outbound = peak.elapsed(start)?;
                let back = now.elapsed(peak)?;
                if back > back_limit || (now.source_ms > 0 && start.source_ms == now.source_ms) {
                    return None;
                }
                self.last_tap = Some(now);
                if let Some(cal) = &self.calibration {
                    if outbound > 0 && back > 0 {
                        let _ = cal.measured.set([outbound, back]);
                    }
                    return None;
                }
                return Some(slot);
            }
            return None;
        }
        let start = match self.phase {
            WaitForCenter | Scroll => return None,
            Ready(center) => {
                if self.last_tap.and_then(|t| now.elapsed(t)).is_some_and(|ms| ms < 40) {
                    self.phase = WaitForCenter;
                    return None;
                }
                // Do not charge a long idle period to a device that suppresses identical samples.
                if now.received.saturating_duration_since(center.received) > Duration::from_millis(FLICK_MAX_MS) { now } else { center }
            }
            Outbound(start) => start,
            Returning { peak, slot, .. } => {
                // The first threshold crossing starts the return clock. Holding
                // the stick at full travel cannot refresh the deadline.
                if now.elapsed(peak).is_none_or(|ms| ms > back_limit)
                    || (extent >= 0.55 && [y, -y, -x, x][slot - STICK_FIRST] < extent - 0.12)
                {
                    self.phase = Scroll;
                }
                return None;
            }
        };
        self.phase = if now.elapsed(start).is_none_or(|ms| ms > out_limit) {
            Scroll
        } else if extent < 0.90 {
            Outbound(start)
        } else if (ax - ay).abs() < 0.12 {
            Scroll
        } else {
            let direction = if ay > ax { usize::from(y < 0.) } else { 2 + usize::from(x > 0.) };
            Returning { start, peak: now, slot: STICK_FIRST + direction }
        };
        None
    }

    pub(super) fn allow_scroll(&self) -> bool {
        !self.enabled || (self.calibration.is_none() && matches!(self.phase, FlickPhase::Scroll))
    }
}

/// Both the editor and the scroller use travel normalized after the deadzone.
/// Endpoints are implicit; old profiles with no interior knots retain the power law.
pub fn stick_response(x: f64, power: f64, points: &[[f64; 2]]) -> f64 {
    let x = x.clamp(0.0, 1.0);
    if points.is_empty() { return x.powf(power); }
    // Monotone cubic Hermite interpolation. Adjacent spans share a tangent
    // at every knot; zero it at extrema so edits never cause overshoot.
    let knot = |i: usize| match i {
        0 => [0.0, 0.0],
        i if i > points.len() => [1.0, 1.0],
        i => points[i - 1],
    };
    let slope = |i: usize| {
        let [x0, y0] = knot(i);
        let [x1, y1] = knot(i + 1);
        (y1 - y0) / (x1 - x0)
    };
    let tangent = |i: usize| {
        if i == 0 { return 0.0; } // smooth transition out of the deadzone
        if i > points.len() { return slope(i - 1); }
        let (a, b) = (slope(i - 1), slope(i));
        if a * b <= 0.0 { 0.0 } else { 2.0 / (1.0 / a + 1.0 / b) }
    };
    let i = points.partition_point(|p| p[0] < x);
    let [ax, ay] = knot(i);
    let [bx, by] = knot(i + 1);
    let h = bx - ax;
    let t = (x - ax) / h;
    let u = 1.0 - t;
    ay + (by - ay) * t * t * (3.0 - 2.0 * t)
        + h * t * u * (u * tangent(i) - t * tangent(i + 1))
}

pub(super) fn joystick_scroll_velocity_with_norm(
    x: f32,
    y: f32,
    speed: f64,
    invert_y: bool,
    deadzone: f64,
    response_curve: f64,
    points: &[[f64; 2]],
) -> (f64, f64, f64) {
    let mut ax = if x.is_finite() { f64::from(x) } else { 0.0 };
    let mut ay = if y.is_finite() { f64::from(y) } else { 0.0 };
    if ay.abs() > JOYSTICK_DOMINANT_THRESHOLD && ax.abs() < JOYSTICK_CROSS_SUPPRESS {
        ax = 0.0;
    } else if ax.abs() > JOYSTICK_DOMINANT_THRESHOLD && ay.abs() < JOYSTICK_CROSS_SUPPRESS {
        ay = 0.0;
    }
    let curve = |v: f64| -> (f64, f64) {
        let mag = v.abs();
        if mag <= deadzone {
            (0.0, 0.0)
        } else {
            let norm = ((mag - deadzone) / (1.0 - deadzone)).clamp(0.0, 1.0);
            let vel = v.signum() * stick_response(norm, response_curve, points) * JOYSTICK_MAX_RATE_TICKS_PER_SEC * speed;
            (vel, norm)
        }
    };
    let (vx, nx) = curve(ax);
    let (mut vy, ny) = curve(ay);
    if invert_y {
        vy = -vy;
    }
    (vx, vy, nx.max(ny))
}

#[cfg(test)]
pub(super) fn joystick_scroll_velocity(x: f32, y: f32, speed: f64, invert_y: bool) -> (f64, f64) {
    let (vx, vy, _) = joystick_scroll_velocity_with_norm(x, y, speed, invert_y, JOYSTICK_DEADZONE, 1.6, &[]);
    (vx, vy)
}

pub(super) fn joystick_accel_multiplier(hold_secs: f64, norm: f64, accel_max: f64) -> f64 {
    if !hold_secs.is_finite()
        || !norm.is_finite()
        || !accel_max.is_finite()
        || accel_max <= 1.0
        || hold_secs <= JOYSTICK_ACCEL_DELAY_SECS
        || norm <= JOYSTICK_ACCEL_DEFLECTION_THRESHOLD
    {
        return 1.0;
    }
    let deflection_weight = ((norm - JOYSTICK_ACCEL_DEFLECTION_THRESHOLD)
        / (1.0 - JOYSTICK_ACCEL_DEFLECTION_THRESHOLD))
        .clamp(0.0, 1.0);
    let progress =
        ((hold_secs - JOYSTICK_ACCEL_DELAY_SECS) / JOYSTICK_ACCEL_RAMP_SECS).clamp(0.0, 1.0);
    let smooth = progress * progress * (3.0 - 2.0 * progress);
    1.0 + (accel_max - 1.0) * deflection_weight * smooth
}

pub(super) fn parse_joystick_invert(val: Option<&str>) -> bool {
    val != Some("0")
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct StickProfile {
    pub scroll_speed: f64,
    pub scroll_acceleration: f64,
    pub invert_scroll_y: bool,
    pub swap_axes: Option<bool>,
    pub stick_deadzone: f64,
    pub stick_curve: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stick_points: Vec<[f64; 2]>,
}

impl Default for StickProfile {
    fn default() -> Self {
        Self {
            scroll_speed: 1.0,
            scroll_acceleration: JOYSTICK_ACCEL_MAX_DEFAULT,
            invert_scroll_y: true,
            swap_axes: None,
            stick_deadzone: JOYSTICK_DEADZONE, stick_curve: 1.6, stick_points: Vec::new(),
        }
    }
}

impl StickProfile {
    fn normalize(&mut self) {
        let defaults = Self::default();
        self.scroll_speed = if self.scroll_speed.is_finite() { self.scroll_speed.clamp(0.1, 5.0) } else { defaults.scroll_speed };
        self.scroll_acceleration = if self.scroll_acceleration.is_finite() { self.scroll_acceleration.clamp(1.0, 10.0) } else { defaults.scroll_acceleration };
        self.stick_deadzone = if self.stick_deadzone.is_finite() { self.stick_deadzone.clamp(0.0,0.8) } else { JOYSTICK_DEADZONE };
        self.stick_curve = if self.stick_curve.is_finite() { self.stick_curve.clamp(0.5,3.0) } else { 1.6 };
        self.stick_points.retain(|&[x, y]| x > 0.0 && x < 1.0 && y.is_finite());
        self.stick_points.sort_by(|a, b| a[0].total_cmp(&b[0]));
        self.stick_points.dedup_by(|a, b| a[0] == b[0]);
        for p in &mut self.stick_points { p[1] = p[1].clamp(0.0, 1.0); }
    }
}

/// Optional GUI override of the existing environment-based desktop input tuning.
/// When absent, the CLI and GUI keep the original environment/default behavior.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DesktopInputTuning {
    pub scroll_enabled: bool,
    // Keep the original JSON keys for old settings and shared mode.
    #[serde(flatten)]
    pub shared: StickProfile,
    pub split_sticks: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hand_profiles: Option<[StickProfile; 2]>,
    pub long_press_ms: u64,
    pub left_buttons: [u16;7],
    pub right_buttons: [u16;7],
    /// First action remains in the legacy arrays for single-key profile compatibility.
    pub button_extras: [[Vec<u16>; 7]; 2],
    /// Independent opt-in; keep old profiles and the other hand scrolling.
    pub stick_flick: [bool; 2],
    /// [neutral to 90%, first 90% to neutral], in milliseconds.
    #[serde(alias = "stick_flick_ms", deserialize_with = "read_flick_limits")]
    pub stick_flick_limits_ms: [u64; 2],
    pub stick_flick_legacy_axes: bool,
    pub stick_bindings: [[Vec<u16>; 4]; 2],
    pub left_stick_enabled: bool,
    pub right_stick_enabled: bool,

}

impl Default for DesktopInputTuning {
    fn default() -> Self {
        Self {
            scroll_enabled: true,
            shared: StickProfile::default(),
            split_sticks: false,
            hand_profiles: None,
            long_press_ms: LONG_PRESS_MIN.as_millis() as u64,
            left_buttons: default_button_bindings(),
            right_buttons: default_button_bindings(),
            button_extras: Default::default(),
            stick_flick: [false; 2],
            stick_flick_limits_ms: FLICK_DEFAULT_MS,
            stick_flick_legacy_axes: false,
            stick_bindings: Default::default(),
            left_stick_enabled: true, right_stick_enabled: true,

        }
    }
}

pub(super) fn is_modifier(code: u16) -> bool {
    matches!(code, 29 | 97 | 42 | 54 | 56 | 100 | 125 | 126)
}

/// Shortcuts press modifiers first and pointer buttons last, independent of pick order.
pub fn sort_binding(keys: &mut [u16]) {
    keys.sort_by_key(|code| match *code {
        c if is_modifier(c) => 0,
        BTN_LEFT..=BTN_MIDDLE => 2,
        _ => 1,
    });
}

impl DesktopInputTuning {
    pub fn profile(&self, side: usize) -> &StickProfile {
        if self.split_sticks && let Some(hands) = &self.hand_profiles {
            return &hands[side];
        }
        &self.shared
    }

    pub fn profile_mut(&mut self, side: usize) -> &mut StickProfile {
        if !self.split_sticks { return &mut self.shared; }
        &mut self.hand_profiles.get_or_insert_with(|| [self.shared.clone(), self.shared.clone()])[side]
    }

    pub fn toggle_scroll(&mut self, side: usize) {
        if !self.scroll_enabled {
            self.scroll_enabled = true;
            self.left_stick_enabled = false;
            self.right_stick_enabled = false;
        }
        let enabled = if side == 0 { &mut self.left_stick_enabled } else { &mut self.right_stick_enabled };
        *enabled = !*enabled;
    }

    pub fn binding(&self, side: usize, slot: usize) -> Vec<u16> {
        let (first, extra) = if slot >= STICK_FIRST {
            let dir = slot - STICK_FIRST;
            let Some((&first, extra)) = self.stick_bindings[side][dir].split_first() else {
                return vec![STICK_ARROWS[dir]];
            };
            if first == BUTTON_NATIVE || !valid_button_binding(first) {
                return vec![STICK_ARROWS[dir]];
            }
            (first, extra)
        } else {
            ([self.left_buttons, self.right_buttons][side][slot], self.button_extras[side][slot].as_slice())
        };
        if !valid_button_binding(first) { return vec![BUTTON_NATIVE]; }
        let mut codes = vec![first];
        if first != BUTTON_NATIVE && first != 0 {
            for &code in extra {
                if valid_button_binding(code) && code != 0 && code != BUTTON_NATIVE && !codes.contains(&code) {
                    codes.push(code);
                }
            }
            sort_binding(&mut codes);
        }
        codes
    }

    pub fn set_binding(&mut self, side: usize, slot: usize, codes: &[u16]) {
        if slot >= STICK_FIRST {
            let dir = slot - STICK_FIRST;
            self.stick_bindings[side][dir] = if codes == [STICK_ARROWS[dir]] || codes == [BUTTON_NATIVE] {
                Vec::new()
            } else {
                codes.to_vec()
            };
            return;
        }
        let (&first, extra) = codes.split_first().unwrap_or((&BUTTON_NATIVE, &[]));
        [ &mut self.left_buttons, &mut self.right_buttons ][side][slot] = first;
        self.button_extras[side][slot] = extra.to_vec();
    }

    pub fn normalized(mut self) -> Self {
        self.stick_flick_limits_ms = self.stick_flick_limits_ms.map(|v| v.clamp(FLICK_MIN_MS, FLICK_MAX_MS));
        self.shared.normalize();
        if let Some(hands) = &mut self.hand_profiles {
            for profile in hands { profile.normalize(); }
        }
        self.long_press_ms = self.long_press_ms.clamp(100, 2000);
        for side in 0..2 {
            for slot in 0..BINDING_COUNT {
                self.set_binding(side, slot, &self.binding(side, slot));
            }
        }
        self
    }
}

pub(super) struct JoystickScroller {
    pub(super) enabled: bool,
    pub(super) profiles: [StickProfile; 2],
    pub(super) active_hand: Option<usize>,
    pub(super) left_enabled: bool,
    pub(super) right_enabled: bool,
    pub(super) left: Option<(f32, f32, Instant)>,
    pub(super) right: Option<(f32, f32, Instant)>,
    pub(super) last_tick: Option<Instant>,
    pub(super) accel_started: Option<Instant>,
    pub(super) last_dir: Option<(f64, f64)>,
    pub(super) last_native_scroll: Option<Instant>,
    pub(super) scrolling: bool,
    /// Wheel notches owed per axis (horizontal, vertical): the stick scrolls like a mouse
    /// wheel, whole notches at a rate set by how far it is pushed.
    pub(super) wheel_acc: (f64, f64),
}

impl JoystickScroller {
    pub(super) fn from_env() -> Self {
        let enabled = std::env::var("PICO_JOYSTICK_SCROLL").as_deref() != Ok("0");
        let speed = std::env::var("PICO_JOYSTICK_SCROLL_SPEED")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.1, 5.0))
            .unwrap_or(1.0);
        let accel_max = std::env::var("PICO_JOYSTICK_SCROLL_ACCEL")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(1.0, 10.0))
            .unwrap_or(JOYSTICK_ACCEL_MAX_DEFAULT);
        let invert_y =
            parse_joystick_invert(std::env::var("PICO_JOYSTICK_SCROLL_INVERT").ok().as_deref());
        let swap_axes_override = match std::env::var("PICO_JOYSTICK_SWAP_AXES").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        };
        Self {
            enabled,
            profiles: std::array::from_fn(|_| StickProfile {
                scroll_speed: speed, scroll_acceleration: accel_max,
                invert_scroll_y: invert_y, swap_axes: swap_axes_override, ..Default::default()
            }),
            active_hand: None,
            left_enabled: true, right_enabled: true,
            left: None,
            right: None,
            last_tick: None,
            accel_started: None,
            last_dir: None,
            last_native_scroll: None,
            scrolling: false,
            wheel_acc: (0.0, 0.0),
        }
    }

    /// Whole wheel notches to send for velocity `v` (notches/s) over `dt` seconds on one axis.
    /// The first notch of a push is sent at once, the rest at the stick's rate.
    pub(super) fn take_notches(acc: &mut f64, v: f64, dt: f64) -> f64 {
        if v == 0.0 {
            *acc = 0.0;
            return 0.0;
        }
        if *acc == 0.0 || acc.signum() != v.signum() {
            *acc = v.signum() * 0.999;
        }
        *acc += v * dt;
        let n = acc.trunc();
        *acc -= n;
        n
    }

    pub(super) fn note_native_scroll(&mut self, now: Instant) {
        self.last_native_scroll = Some(now);
        self.reset_accel();
    }

    pub(super) fn reset_accel(&mut self) {
        self.accel_started = None;
        self.last_dir = None;
    }

    pub(super) fn update_hand(&mut self, hand: SideType, active: bool, x: f32, y: f32, now: Instant) {
        let slot = match hand {
            SideType::KSideLeft => &mut self.left,
            SideType::KSideRight => &mut self.right,
            _ => return,
        };
        if active && x.is_finite() && y.is_finite() {
            *slot = Some((x, y, now));
        } else {
            *slot = None;
        }
    }

    pub(super) fn pick_velocity_with_norm(&self, now: Instant) -> Option<(usize, f64, f64, f64)> {
        if !self.enabled || self.last_native_scroll.is_some_and(|t|
            now.saturating_duration_since(t) < NATIVE_SCROLL_SUPPRESS) { return None; }
        let mut best = None;
        let mut strongest = 0.;
        for (side, sample) in [self.left.filter(|_| self.left_enabled),
                                self.right.filter(|_| self.right_enabled)].into_iter().enumerate() {
            let Some((x, y, ts)) = sample else { continue };
            let strength = x*x + y*y;
            if now.saturating_duration_since(ts) >= JOYSTICK_STALE_TIMEOUT || strength <= strongest { continue; }
            let p = &self.profiles[side];
            let (vx, vy, norm) = joystick_scroll_velocity_with_norm(x, y,
                p.scroll_speed, p.invert_scroll_y, p.stick_deadzone, p.stick_curve, &p.stick_points);
            if vx != 0. || vy != 0. {
                strongest = strength;
                best = Some((side, vx, vy, norm));
            }
        }
        best
    }

    pub(super) fn pick_velocity(&self, now: Instant) -> (f64, f64) {
        self.pick_velocity_with_norm(now).map_or((0.,0.), |(_,x,y,_)| (x,y))
    }

    pub(super) fn tick_velocity(&mut self, now: Instant) -> (f64, f64) {
        let Some((side, vx, vy, norm)) = self.pick_velocity_with_norm(now) else {
            self.reset_accel();
            return (0.0, 0.0);
        };
        if self.active_hand.replace(side) != Some(side) {
            self.reset_accel();
            self.wheel_acc = (0., 0.);
        }
        let reversed = self
            .last_dir
            .is_some_and(|(px, py)| vx * px + vy * py <= 0.0);
        if self.accel_started.is_none() || reversed {
            self.accel_started = Some(now);
        }
        self.last_dir = Some((vx, vy));
        let hold_secs = self
            .accel_started
            .map(|t| now.saturating_duration_since(t).as_secs_f64())
            .unwrap_or(0.0);
        let mult = joystick_accel_multiplier(hold_secs, norm, self.profiles[side].scroll_acceleration);
        (vx * mult, vy * mult)
    }

    pub(super) fn is_active_at(&self, now: Instant) -> bool {
        if !self.enabled {
            return false;
        }
        if self.scrolling {
            return true;
        }
        let (vx, vy) = self.pick_velocity(now);
        vx != 0.0 || vy != 0.0
    }

    pub(super) fn clear_hand(&mut self, side: usize) {
        if side == 0 { self.left = None; } else { self.right = None; }
        if self.active_hand == Some(side) {
            self.active_hand = None;
            self.last_tick = None;
            self.wheel_acc = (0., 0.);
            self.reset_accel();
        }
    }

    pub(super) fn clear_sticks(&mut self) {
        self.active_hand = None;
        self.left = None;
        self.right = None;
        self.last_tick = None;
        self.reset_accel();
    }
}
